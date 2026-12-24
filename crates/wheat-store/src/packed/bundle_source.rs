//! Read-only content authority of a finalized V1 network bundle. This never opens
//! a writer catalog, recovers an active log, or consults a locator in the source.

use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use rusqlite::{Connection, OptionalExtension, params};
use tempfile::NamedTempFile;
use wheat_core::{
    ACTIVE_LOG_HEADER_ENCODED_SIZE, CHUNKED_CONTENT_THRESHOLD, ContentId,
    PhysicalSegmentDescriptor, VerifiedContent, decode_active_log_header,
    decode_physical_catalog_head, decode_physical_catalog_snapshot,
};

use super::{
    catalog::{
        ACTIVE_FILE, CATALOG_HEAD_FILE, CATALOGS_DIRECTORY, CatalogError, MAX_SNAPSHOT_BYTES,
        NEXT_ACTIVE_FILE, REPACK_INTENT_FILE, SEGMENTS_DIRECTORY, SESSION_FILE,
        catalog_snapshot_name, no_content_generation, sealed_segment_name,
    },
    segment::{CONTENT_NAMESPACE, SegmentReader},
};
use crate::{
    ContentStore, ContentStoreError, Durability, ObjectStoreError,
    codec::{self, Codec, EnvelopeHeader},
    content_store::{ContentReadBackend, StoredContent, codec_error, envelope_file_error},
    directory_fs::Directory,
};

// Keep memory proportional to the catalog's segment references, one segment's
// decoded index, and the SQLite page cache, not to the number of content IDs.
// The disk index adds O(records) metadata; a hit does one B-tree lookup and one
// range read, even when the segment's descriptor had to be reopened.
const SEGMENT_HANDLES: usize = 8;
// PhysicalCatalogHeadV1: magic, version, optional tag and at most one reference.
const MAX_HEAD_BYTES: u64 = 4 + 2 + 1 + 8 + 32;

const SCHEMA: &str = "
    PRAGMA journal_mode = OFF;
    PRAGMA synchronous = OFF;
    PRAGMA cache_size = -4096;
    CREATE TABLE records (
        id BLOB PRIMARY KEY, segment INTEGER NOT NULL, offset INTEGER NOT NULL,
        stored INTEGER NOT NULL, logical INTEGER NOT NULL, codec INTEGER NOT NULL
    ) WITHOUT ROWID;
";
const INSERT: &str =
    "INSERT INTO records VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT(id) DO NOTHING";
const LOOKUP: &str = "SELECT segment, offset, stored, logical, codec FROM records WHERE id=?1";
const LENGTH: &str = "SELECT logical FROM records WHERE id=?1";

/// One row of the private index, derived only from a fully authenticated segment.
struct Location {
    segment: usize,
    offset: u64,
    stored: usize,
    logical: u64,
    codec: u8,
}

#[derive(Debug)]
struct Scratch {
    db: Connection,
    _file: NamedTempFile,
    handles: VecDeque<(usize, File)>,
    handle_limit: usize,
    #[cfg(test)]
    work: Work,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct Work {
    authenticated: usize,
    authenticated_bytes: u64,
    peak_indexed_entries: usize,
    reopened: usize,
    peak_handles: usize,
    range_reads: usize,
    range_bytes: usize,
}

impl Scratch {
    fn new(handle_limit: usize) -> Result<Self, CatalogError> {
        let file = NamedTempFile::new()?;
        let db = Connection::open(file.path())?;
        db.execute_batch(SCHEMA)?;
        Ok(Self {
            db,
            _file: file,
            handles: VecDeque::with_capacity(handle_limit),
            handle_limit,
            #[cfg(test)]
            work: Work::default(),
        })
    }

    fn touch(&mut self, position: usize) -> &mut File {
        let entry = self.handles.remove(position).expect("a cached descriptor");
        self.handles.push_back(entry);
        &mut self.handles.back_mut().expect("just touched").1
    }

    fn evict_if_full(&mut self) {
        if self.handles.len() == self.handle_limit {
            self.handles.pop_front();
        }
    }

    fn remember(&mut self, segment: usize, file: File) -> &mut File {
        self.handles.push_back((segment, file));
        #[cfg(test)]
        {
            self.work.peak_handles = self.work.peak_handles.max(self.handles.len());
        }
        &mut self.handles.back_mut().expect("just inserted").1
    }

    fn location(&self, id: ContentId) -> rusqlite::Result<Option<Location>> {
        self.db
            .prepare_cached(LOOKUP)?
            .query_row([id.as_bytes().as_slice()], |row| {
                Ok(Location {
                    segment: row.get(0)?,
                    offset: row.get(1)?,
                    stored: row.get(2)?,
                    logical: row.get(3)?,
                    codec: row.get(4)?,
                })
            })
            .optional()
    }
}

#[derive(Debug)]
pub(crate) struct BundleSource {
    segments: Directory,
    descriptors: Vec<PhysicalSegmentDescriptor>,
    loose: Option<Directory>,
    scratch: Mutex<Scratch>,
}

impl BundleSource {
    #[tracing::instrument(level = "debug", skip_all)]
    pub(crate) fn open(
        content: &Directory,
        path: PathBuf,
    ) -> Result<ContentStore, ObjectStoreError> {
        Self::open_with_handle_limit(content, path, SEGMENT_HANDLES)
    }

    /// Export validation holds a second packed reader; leave its descriptors room.
    pub(crate) fn open_for_validation(
        content: &Directory,
        path: PathBuf,
    ) -> Result<ContentStore, ObjectStoreError> {
        Self::open_with_handle_limit(content, path, 2)
    }

    fn open_with_handle_limit(
        content: &Directory,
        path: PathBuf,
        handle_limit: usize,
    ) -> Result<ContentStore, ObjectStoreError> {
        let source =
            Self::index_with_handle_limit(content, handle_limit).map_err(|error| match error {
                CatalogError::Io(error) => ObjectStoreError::Io(error),
                CatalogError::Database(error) => ObjectStoreError::Backend(error.to_string()),
                error => ObjectStoreError::Integrity(error.to_string()),
            })?;
        Ok(ContentStore::with_read_backend(
            path,
            Arc::new(source),
            Durability::Deferred,
        ))
    }

    #[cfg(all(test, unix))]
    fn index(content: &Directory) -> Result<Self, CatalogError> {
        Self::index_with_handle_limit(content, SEGMENT_HANDLES)
    }

    fn index_with_handle_limit(
        content: &Directory,
        handle_limit: usize,
    ) -> Result<Self, CatalogError> {
        let packed = content.child(OsStr::new("packed"))?;
        for unfinished in [SESSION_FILE, REPACK_INTENT_FILE, NEXT_ACTIVE_FILE] {
            if packed.contains(OsStr::new(unfinished))? {
                return Err(CatalogError::Corrupt(
                    "bundle content store is not finalized",
                ));
            }
        }
        let mut active = packed.read_file(OsStr::new(ACTIVE_FILE))?;
        let mut header = [0; ACTIVE_LOG_HEADER_ENCODED_SIZE];
        active.read_exact(&mut header)?;
        decode_active_log_header(&header)?;
        if active.read(&mut [0])? != 0 {
            return Err(CatalogError::Corrupt(
                "bundle content has a nonempty active log",
            ));
        }
        drop(active);

        let head = read_small(&packed, CATALOG_HEAD_FILE, MAX_HEAD_BYTES)?;
        let catalogs = packed.child(OsStr::new(CATALOGS_DIRECTORY))?;
        let descriptors = if let Some(head) = decode_physical_catalog_head(&head)? {
            let name = catalog_snapshot_name(head.generation, &head.digest);
            let bytes = read_small(&catalogs, &name, MAX_SNAPSHOT_BYTES)?;
            if blake3::hash(&bytes).as_bytes() != &head.digest {
                return Err(CatalogError::Corrupt("catalog snapshot identity"));
            }
            let snapshot = decode_physical_catalog_snapshot(&bytes)?;
            if snapshot.generation != head.generation
                || snapshot.segments.is_empty()
                || snapshot
                    .segments
                    .last()
                    .is_some_and(|last| last.generation > head.generation)
            {
                return Err(CatalogError::Corrupt("bundle catalog snapshot generation"));
            }
            if snapshot.content != no_content_generation() {
                return Err(CatalogError::Corrupt(
                    "bundle content generations are unsupported",
                ));
            }
            snapshot.segments
        } else {
            Vec::new()
        };
        let segments = packed.child(OsStr::new(SEGMENTS_DIRECTORY))?;
        let loose = match content.child(OsStr::new("loose-content")) {
            Ok(directory) => Some(directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };

        let mut scratch = Scratch::new(handle_limit)?;
        // One private build transaction, not a durable commit per row or segment.
        let transaction = scratch.db.transaction()?;
        let mut insert = transaction.prepare(INSERT)?;
        for (index, source) in descriptors.iter().enumerate() {
            if scratch.handles.len() == handle_limit {
                scratch.handles.pop_front();
            }
            let reader = SegmentReader::open(open_segment(&segments, source)?)?;
            let metadata = reader.metadata();
            if reader.id().0 != source.segment || metadata.total_length != source.stored_length {
                return Err(CatalogError::Corrupt(
                    "segment identity disagrees with catalog",
                ));
            }
            let entries = reader.authenticated_entries();
            #[cfg(test)]
            {
                scratch.work.authenticated += 1;
                scratch.work.authenticated_bytes += metadata.total_length;
                scratch.work.peak_indexed_entries =
                    scratch.work.peak_indexed_entries.max(entries.len());
            }
            for entry in entries {
                let codec =
                    Codec::from_byte(entry.codec).map_err(super::segment::SegmentError::from)?;
                let logical = entry.logical_length;
                let stored = entry.stored_length;
                if entry.namespace != CONTENT_NAMESPACE
                    || !matches!(codec, Codec::Raw | Codec::Zstd)
                    || logical > CHUNKED_CONTENT_THRESHOLD
                    || stored > logical
                    || (codec == Codec::Raw && stored != logical)
                {
                    return Err(CatalogError::Corrupt("unsupported bundle segment entry"));
                }
                // Current bundle export deduplicates its records before publishing.
                if insert.execute(params![
                    entry.digest.as_slice(),
                    index,
                    entry.offset,
                    stored,
                    logical,
                    entry.codec
                ])? == 0
                {
                    return Err(CatalogError::Corrupt(
                        "duplicate content ID across bundle segments",
                    ));
                }
            }
            // Retain only the file. Drop this segment's authenticated entry arrays
            // before reading the next segment, even if its descriptor stays cached.
            scratch.handles.push_back((index, reader.into_file()?));
            #[cfg(test)]
            {
                scratch.work.peak_handles = scratch.work.peak_handles.max(scratch.handles.len());
            }
        }
        drop(insert);
        transaction.commit()?;
        Ok(Self {
            segments,
            descriptors,
            loose,
            scratch: Mutex::new(scratch),
        })
    }

    fn scratch(&self) -> MutexGuard<'_, Scratch> {
        self.scratch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_packed(&self, id: ContentId) -> Result<Option<StoredContent>, ContentStoreError> {
        let mut scratch = self.scratch();
        let Some(place) = scratch.location(id).map_err(io::Error::other)? else {
            return Ok(None);
        };
        let mut stored = vec![0; place.stored];
        let file = if let Some(position) = scratch
            .handles
            .iter()
            .position(|&(segment, _)| segment == place.segment)
        {
            scratch.touch(position)
        } else {
            scratch.evict_if_full();
            let file = open_segment(&self.segments, &self.descriptors[place.segment])?;
            #[cfg(test)]
            {
                scratch.work.reopened += 1;
            }
            scratch.remember(place.segment, file)
        };
        // The authenticated index supplied the range. A reopened file (or an
        // in-place modification) still cannot supply bytes for another ID.
        file.seek(SeekFrom::Start(place.offset))?;
        file.read_exact(&mut stored)?;
        #[cfg(test)]
        {
            scratch.work.range_reads += 1;
            scratch.work.range_bytes += stored.len();
        }
        drop(scratch);
        let decode_error = |error| codec_error(id, CHUNKED_CONTENT_THRESHOLD as usize, error);
        let codec = Codec::from_byte(place.codec).map_err(decode_error)?;
        let bytes = codec::decode(
            codec,
            stored,
            place.logical,
            CHUNKED_CONTENT_THRESHOLD as usize,
        )
        .map_err(decode_error)?;
        Ok(Some(StoredContent::Verified(VerifiedContent::check(
            id, bytes,
        )?)))
    }

    fn loose_header(&self, id: ContentId) -> Result<(File, EnvelopeHeader), ContentStoreError> {
        let directory = self.loose.as_ref().ok_or(ContentStoreError::Missing(id))?;
        let mut hex = [0; 64];
        hex::encode_to_slice(id.as_bytes(), &mut hex).expect("a digest has 64 hex digits");
        let hex = std::str::from_utf8(&hex).expect("hex is ASCII");
        let missing = |error: io::Error| {
            if error.kind() == io::ErrorKind::NotFound {
                ContentStoreError::Missing(id)
            } else {
                error.into()
            }
        };
        let mut file = directory
            .child(OsStr::new(&hex[..2]))
            .map_err(missing)?
            .read_file(OsStr::new(&hex[2..]))
            .map_err(missing)?;
        let length = file.metadata()?.len();
        let header = codec::read_envelope_file_header(&mut file, length)
            .map_err(|error| envelope_file_error(id, error))?;
        if !matches!(header.codec, Codec::Raw | Codec::Zstd | Codec::Chunked) {
            return Err(ContentStoreError::InvalidFormat {
                id,
                reason: "unsupported loose bundle codec".into(),
            });
        }
        header
            .validate(length, CHUNKED_CONTENT_THRESHOLD as usize)
            .map_err(|error| codec_error(id, CHUNKED_CONTENT_THRESHOLD as usize, error))?;
        Ok((file, header))
    }
}

impl ContentReadBackend for BundleSource {
    fn get_stored(&self, id: ContentId) -> Result<StoredContent, ContentStoreError> {
        if let Some(stored) = self.read_packed(id)? {
            return Ok(stored);
        }
        let (mut file, header) = self.loose_header(id)?;
        let stored = codec::read_envelope_stored_payload(&mut file, header)
            .map_err(|error| envelope_file_error(id, error))?;
        Ok(StoredContent::Envelope(header, stored))
    }

    fn logical_length(&self, id: ContentId) -> Result<u64, ContentStoreError> {
        let length = self
            .scratch()
            .db
            .prepare_cached(LENGTH)
            .and_then(|mut query| {
                query
                    .query_row([id.as_bytes().as_slice()], |row| row.get(0))
                    .optional()
            })
            .map_err(io::Error::other)?;
        length.map_or_else(
            || {
                self.loose_header(id)
                    .map(|(_, header)| header.logical_length)
            },
            Ok,
        )
    }
}

fn open_segment(directory: &Directory, source: &PhysicalSegmentDescriptor) -> io::Result<File> {
    let name = sealed_segment_name(source.generation, source.sequence, &source.segment);
    let file = directory.read_file(OsStr::new(&name))?;
    if file.metadata()?.len() != source.stored_length {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bundle segment length disagrees with catalog",
        ));
    }
    Ok(file)
}

fn read_small(directory: &Directory, name: &str, max: u64) -> io::Result<Vec<u8>> {
    let file = directory.read_file(OsStr::new(name))?;
    let mut bytes = Vec::new();
    if file.metadata()?.len() > max {
        return Err(authority_too_large());
    }
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(authority_too_large());
    }
    Ok(bytes)
}

fn authority_too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "bundle authority record is too large",
    )
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, io::Write};

    use wheat_core::{
        PhysicalCatalogRef, PhysicalCatalogSnapshot, encode_active_log_header,
        encode_physical_catalog_head, encode_physical_catalog_snapshot,
    };

    use super::*;
    use crate::packed::segment::{CheckedRecord, SegmentBuilder};

    const SEGMENTS: usize = 3 * SEGMENT_HANDLES + 1;
    const RECORDS: usize = 512;

    fn bytes(segment: usize, record: usize) -> [u8; 8] {
        let text = format!("{:08}", segment * RECORDS + record);
        text.into_bytes().try_into().unwrap()
    }

    fn fixture(segments: usize) -> (tempfile::TempDir, Vec<PhysicalSegmentDescriptor>) {
        let dir = tempfile::tempdir().unwrap();
        let packed = dir.path().join("packed");
        let segments_dir = packed.join(SEGMENTS_DIRECTORY);
        fs::create_dir_all(&segments_dir).unwrap();
        fs::create_dir(packed.join(CATALOGS_DIRECTORY)).unwrap();
        fs::write(
            packed.join(ACTIVE_FILE),
            encode_active_log_header(0).unwrap(),
        )
        .unwrap();
        let mut sources = Vec::new();
        for segment in 0..segments {
            let mut builder = SegmentBuilder::new(&segments_dir).unwrap();
            for record in 0..RECORDS {
                let raw = bytes(segment, record);
                let verified = VerifiedContent::check(ContentId::of(&raw), raw.as_slice()).unwrap();
                builder.push(*CheckedRecord::content(verified)).unwrap();
            }
            let sealed = builder.seal().unwrap();
            let generation = segment as u64;
            let digest = sealed.id.0;
            sealed
                .file
                .persist(segments_dir.join(sealed_segment_name(generation, 0, &digest)))
                .unwrap();
            sources.push(PhysicalSegmentDescriptor {
                generation,
                sequence: 0,
                segment: digest,
                stored_length: sealed.metadata.total_length,
            });
        }
        publish_head(&packed, sources.clone(), no_content_generation());
        (dir, sources)
    }

    fn publish_head(
        packed: &std::path::Path,
        segments: Vec<PhysicalSegmentDescriptor>,
        content: wheat_core::PhysicalContentGeneration,
    ) {
        let generation = segments.last().unwrap().generation;
        let encoded = encode_physical_catalog_snapshot(&PhysicalCatalogSnapshot {
            generation,
            segments,
            content,
        })
        .unwrap();
        let digest = *blake3::hash(&encoded).as_bytes();
        fs::write(
            packed
                .join(CATALOGS_DIRECTORY)
                .join(catalog_snapshot_name(generation, &digest)),
            encoded,
        )
        .unwrap();
        fs::write(
            packed.join(CATALOG_HEAD_FILE),
            encode_physical_catalog_head(Some(PhysicalCatalogRef { generation, digest })).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn many_sealed_segments_authenticate_once_and_read_only_requested_ranges() {
        let (dir, descriptors) = fixture(SEGMENTS);
        let source = BundleSource::index(&Directory::open(dir.path()).unwrap()).unwrap();
        let count = source
            .scratch()
            .db
            .query_row("SELECT count(*) FROM records", [], |row| {
                row.get::<_, usize>(0)
            })
            .unwrap();
        assert_eq!(count, SEGMENTS * RECORDS);
        // One sweep all the way past the initial cache, then one repeat per
        // segment to exercise hits; no payload work at all for length reads.
        for segment in 0..SEGMENTS {
            for record in [0, 1] {
                let raw = bytes(segment, record);
                let id = ContentId::of(&raw);
                assert_eq!(source.logical_length(id).unwrap(), raw.len() as u64);
                let StoredContent::Verified(verified) = source.get_stored(id).unwrap() else {
                    panic!("expected a verified range");
                };
                assert_eq!(verified.bytes(), raw);
            }
        }
        let scratch = source.scratch();
        assert_eq!(scratch.work.authenticated, SEGMENTS);
        assert_eq!(
            scratch.work.authenticated_bytes,
            descriptors
                .iter()
                .map(|item| item.stored_length)
                .sum::<u64>()
        );
        assert_eq!(scratch.work.peak_indexed_entries, RECORDS);
        assert_eq!(scratch.work.peak_handles, SEGMENT_HANDLES);
        assert_eq!(scratch.work.reopened, SEGMENTS);
        assert_eq!(scratch.work.range_reads, 2 * SEGMENTS);
        assert_eq!(scratch.work.range_bytes, 2 * SEGMENTS * 8);
    }

    #[test]
    fn export_validation_reuses_a_small_segment_cache() {
        let (dir, _) = fixture(SEGMENTS);
        let held = Directory::open(dir.path()).unwrap();
        let source = BundleSource::index_with_handle_limit(&held, 2).unwrap();
        for segment in 0..SEGMENTS {
            let raw = bytes(segment, 0);
            let StoredContent::Verified(blob) = source.get_stored(ContentId::of(&raw)).unwrap()
            else {
                panic!("expected a verified range");
            };
            assert_eq!(blob.bytes(), raw);
        }
        let scratch = source.scratch();
        assert_eq!(scratch.work.peak_handles, 2);
        assert_eq!(scratch.work.authenticated, SEGMENTS);
        assert_eq!(scratch.work.range_reads, SEGMENTS);
    }

    #[test]
    fn an_authenticated_range_still_checks_bytes_after_its_descriptor_is_evicted() {
        let (dir, descriptors) = fixture(SEGMENT_HANDLES + 1);
        let source = BundleSource::index(&Directory::open(dir.path()).unwrap()).unwrap();
        let first = &descriptors[0];
        let id = ContentId::of(&bytes(0, 0));
        let place = source.scratch().location(id).unwrap().unwrap();
        let packed = dir.path().join("packed");
        let original = packed.join(SEGMENTS_DIRECTORY).join(sealed_segment_name(
            first.generation,
            first.sequence,
            &first.segment,
        ));
        fs::rename(&original, packed.join("original")).unwrap();
        fs::copy(packed.join("original"), &original).unwrap();
        let mut replacement = fs::OpenOptions::new().write(true).open(original).unwrap();
        replacement.seek(SeekFrom::Start(place.offset)).unwrap();
        replacement.write_all(&[0xff; 8]).unwrap();
        assert!(
            matches!(source.get_stored(id), Err(ContentStoreError::Corrupt { expected, .. }) if expected == id)
        );
        assert_eq!(source.scratch().work.reopened, 1);
    }

    #[test]
    fn refuses_catalog_that_selects_a_content_generation() {
        let (dir, descriptors) = fixture(1);
        publish_head(
            &dir.path().join("packed"),
            descriptors,
            wheat_core::PhysicalContentGeneration {
                generation: 1,
                manifest: [1; 32],
            },
        );
        assert!(matches!(
            BundleSource::index(&Directory::open(dir.path()).unwrap()),
            Err(CatalogError::Corrupt(
                "bundle content generations are unsupported"
            ))
        ));
    }
}
