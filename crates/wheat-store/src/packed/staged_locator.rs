//! Reconstruct the omitted locator in a new, held, unpublished copy. Never
//! recover or edit the carried authority and never use this path on a live store.

use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};

use rusqlite::params;
use wheat_core::{ContentId, ObjectId};

use super::{
    ACTIVE_FILE, BULK_FILE_PREFIX, CATALOG_LOCK_FILE, CATALOGS_DIRECTORY, CatalogError,
    LOCATOR_FILE, LOCATOR_FILES, LooseKind, NEXT_ACTIVE_FILE, REPACK_INTENT_FILE, SCHEMA,
    SEGMENTS_DIRECTORY, SESSION_FILE, STAGED_LOCATOR_MARKER, authority_sources,
    catalog_snapshot_name, insert_source_entries, is_temporary_file_name,
    locator::{finish_staged_locator, open_staged_locator},
    locator_count, no_content_generation, read_catalog_authority, read_catalog_head,
    same_segment_keys, try_lock_exclusive, u64_value, write_checkpoint,
};
use crate::{
    LooseObjectStore, ObjectStoreError, PrivateDirectory, PublicationBarrier,
    codec::{self, Codec},
    directory_fs::WalkEntry,
    packed::{
        active::ActiveSegment,
        loose_files::{loose_id, loose_prefix},
        segment::SegmentReader,
        settlement::{PROVISIONAL_FILE, mark_provisional},
        store::{object_catalog_error, validate_staged_content_generation},
    },
    repository_directory::OwnedCopyStorage,
};

const PACKED: &str = "packed";
const LOOSE_OBJECTS: &str = "loose-objects";
const LOOSE_CONTENT: &str = "loose-content";
const CONTENT_GENERATIONS: &str = "content-generations";
const READY_SITE: &str = "store.staged-locator.rows-committed";
const BEFORE_COMMIT_SITE: &str = "store.staged-locator.before-commit";

#[tracing::instrument(level = "debug", skip_all)]
pub(in crate::packed) fn reconstruct<'a>(
    stage: &OwnedCopyStorage<'_>,
    inventory: impl IntoIterator<Item = (&'a Path, u64, [u8; 32])>,
) -> Result<(), ObjectStoreError> {
    stage.verify()?;
    let packed = PrivateDirectory::from_held(stage.storage().child(OsStr::new(PACKED))?);
    let path = stage.path().join(PACKED);
    let verify = || {
        stage.verify()?;
        if !stage.storage().matches(OsStr::new(PACKED), packed.held())? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "copied packed directory changed",
            ));
        }
        Ok(())
    };
    verify()?;

    // Exact lookups also reject spelling aliases on case-insensitive volumes.
    for name in LOCATOR_FILES.into_iter().chain([
        CATALOG_LOCK_FILE,
        SESSION_FILE,
        REPACK_INTENT_FILE,
        NEXT_ACTIVE_FILE,
        STAGED_LOCATOR_MARKER,
        PROVISIONAL_FILE,
    ]) {
        if packed.held().contains(OsStr::new(name))? {
            return Err(object_catalog_error(CatalogError::Corrupt(
                "copied packed store contains writer state",
            )));
        }
    }
    let mut inventory = Inventory::new(inventory)?;

    // Create no authority files. Directory entries are not carried by the
    // inventory; an empty catalog/segments directory may need provisioning.
    for required in [super::CATALOG_HEAD_FILE, ACTIVE_FILE] {
        if inventory
            .lookup(Path::new(PACKED).join(required).as_path())
            .is_none()
        {
            return Err(object_catalog_error(CatalogError::Corrupt(
                "copied packed store is missing required authority",
            )));
        }
    }
    let head = read_catalog_head(&packed).map_err(object_catalog_error)?;
    let authority = if let Some((generation, digest)) = head {
        let name = catalog_snapshot_name(generation, &digest);
        if inventory
            .lookup(
                Path::new(PACKED)
                    .join(CATALOGS_DIRECTORY)
                    .join(name)
                    .as_path(),
            )
            .is_none()
        {
            return Err(object_catalog_error(CatalogError::Corrupt(
                "selected catalog is absent from copied inventory",
            )));
        }
        let catalogs = packed.open_child(OsStr::new(CATALOGS_DIRECTORY))?;
        read_catalog_authority(&catalogs, head).map_err(object_catalog_error)?
    } else {
        None
    };
    let sources = authority.as_ref().map_or_else(Vec::new, authority_sources);
    let content = authority
        .as_ref()
        .map_or_else(no_content_generation, |snapshot| snapshot.content);
    let mut selected_path = Path::new(PACKED).to_path_buf();
    for source in &sources {
        selected_path.push(&source.path);
        if inventory
            .lookup(&selected_path)
            .map(|index| inventory.entries[index].1)
            != Some(source.stored_length)
        {
            return Err(inventory_error(
                &selected_path,
                "missing selected segment or wrong length",
            )
            .into());
        }
        selected_path.pop();
        selected_path.pop();
    }

    // Directory-only scaffolding and the private lock are the only namespace
    // creations before the builder marker; no SQLite file exists at this point.
    packed.ensure_child(OsStr::new(SEGMENTS_DIRECTORY))?;
    packed.ensure_child(OsStr::new(CATALOGS_DIRECTORY))?;
    let lock = packed.create_file(OsStr::new(CATALOG_LOCK_FILE))?;
    try_lock_exclusive(&lock).map_err(object_catalog_error)?;
    // The copied files are not synced. Whoever opens them durably must do that.
    mark_provisional(&packed)?;
    let volume = lock.metadata()?.dev();
    if content != no_content_generation() {
        // Read-only: no ordinary check marker, retirement, or payload mutation.
        let storage = PrivateDirectory::open(stage.path(), false)?;
        storage.verify_child(OsStr::new(PACKED), &packed)?;
        verify()?;
        validate_staged_content_generation(&storage, content)?;
    }
    let barrier = PublicationBarrier::new("store.staged-locator", &lock)?;
    barrier.check_store_directory(stage.storage())?;
    barrier.check_private_directory(&packed)?;
    let marker = OsStr::new(STAGED_LOCATOR_MARKER);
    verify()?;
    packed.create_file(marker)?;
    // Keep a power-cut attempt unopenable even when its copied authority is
    // empty enough to qualify for ordinary new-store bootstrap.
    barrier.sync_private_directory(&packed)?;
    barrier.finish()?.acknowledge();

    // Keep the deepest held pathname walk separate from SQLite's DB, WAL,
    // SHM, and retained witness fds. It consumes the same unique inventory
    // once; only canonical loose rows are derived from it after verification.
    authenticate_inventory(stage, volume, &mut inventory)?;
    verify()?;
    let index = open_staged_locator(&packed, &path, &lock).map_err(object_catalog_error)?;
    let transaction = index.transaction(|index| {
        index.checked(|db| db.execute_batch(SCHEMA))?;
        index.checked(|db| Ok(insert_loose_rows(db, &inventory)))??;

        let (state, entries) =
            ActiveSegment::scan_exact(packed.read_file(OsStr::new(ACTIVE_FILE))?)?;
        // One authenticated segment (and its decoded index) at a time, in
        // locator precedence order. Reuse catalog's prepared source inserts.
        // Open this shallow directory only after the deep inventory walk.
        let segments = packed.open_child(OsStr::new(SEGMENTS_DIRECTORY))?;
        for source in &sources {
            let file = segments.read_file(source.leaf())?;
            let reader = SegmentReader::open(file)?;
            if reader.id().0 != source.segment
                || reader.metadata().total_length != source.stored_length
            {
                return Err(CatalogError::Corrupt(
                    "copied segment identity disagrees with catalog",
                ));
            }
            let sealed = reader.authenticated_entries();
            if !entries.is_empty()
                && head.is_some_and(|(generation, _)| source.generation == generation)
                && source.sequence == 0
                && same_segment_keys(sealed, &entries)
            {
                // Successful seal retires this log before releasing its writer.
                // Ordinary recovery would replace it. A copy cannot do that.
                return Err(CatalogError::Corrupt(
                    "copied active log is already sealed; reopen the source before copying",
                ));
            }
            insert_source_entries(index, &source.path, sealed)?;
        }
        insert_source_entries(index, ACTIVE_FILE, &entries)?;
        let rows = u64_value(index.checked(locator_count)?)?;
        write_checkpoint(index, head, state, rows)?;
        index.checked(|db| {
            db.execute_batch(
                "UPDATE checkpoint SET loose_recorded=1,
             loose_object_bytes=coalesce((SELECT sum(length) FROM loose_file WHERE kind=0), 0),
             loose_content_bytes=coalesce((SELECT sum(length) FROM loose_file WHERE kind=1), 0)
             WHERE singleton=1",
            )
        })?;
        verify()?;
        fault(BEFORE_COMMIT_SITE)?;
        Ok(())
    });
    transaction.map_err(object_catalog_error)?;
    fault(READY_SITE)?;
    finish_staged_locator(index).map_err(object_catalog_error)?;
    fault("store.staged-locator.after-close")?;

    verify()?;
    if !packed.has_private_file(OsStr::new(LOCATOR_FILE))? {
        return Err(object_catalog_error(CatalogError::Corrupt(
            "staged locator is missing after close",
        )));
    }
    for sidecar in &LOCATOR_FILES[1..] {
        if packed.held().contains(OsStr::new(sidecar))? {
            return Err(object_catalog_error(CatalogError::Corrupt(
                "staged locator sidecar remained after close",
            )));
        }
    }
    packed.unlink(marker)?;
    let barrier = PublicationBarrier::new("store.staged-locator", &lock)?;
    barrier.sync_private_directory(&packed)?;
    barrier.sync_store_directory(stage.storage())?;
    barrier.finish()?.acknowledge();
    verify()?;
    Ok(())
}

/// Reuse the caller's paths, with one compact sorted entry (length and digest
/// are inline) plus one bit per file. The filesystem walk is linear in actual
/// entries and performs one binary search and one transfer hash per file. Only
/// SQLite holds record locator rows, and the walk retains only its ancestors.
struct Inventory<'a> {
    entries: Vec<(&'a Path, u64, [u8; 32])>,
    seen: Vec<u64>,
}

impl<'a> Inventory<'a> {
    fn new(entries: impl IntoIterator<Item = (&'a Path, u64, [u8; 32])>) -> io::Result<Self> {
        let mut entries: Vec<_> = entries.into_iter().collect();
        if !entries.is_sorted_by(|a, b| a.0 <= b.0) {
            entries.sort_unstable_by(|a, b| a.0.cmp(b.0));
        }
        for (path, _, _) in &entries {
            validate_reserved_directory_spelling(path)?;
            if path.as_os_str().is_empty()
                || !path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                || reserved(path)
            {
                return Err(inventory_error(path, "invalid or reserved inventory path"));
            }
        }
        if let Some(items) = entries.windows(2).find(|items| items[0].0 == items[1].0) {
            return Err(inventory_error(items[0].0, "duplicate inventory path"));
        }
        let seen = vec![0; entries.len().div_ceil(u64::BITS as usize)];
        Ok(Self { entries, seen })
    }

    fn lookup(&self, path: &Path) -> Option<usize> {
        self.entries
            .binary_search_by(|entry| entry.0.cmp(path))
            .ok()
    }

    fn visit(&mut self, path: &Path) -> io::Result<(u64, [u8; 32])> {
        let index = self
            .lookup(path)
            .ok_or_else(|| inventory_error(path, "unlisted copied file"))?;
        let bucket = &mut self.seen[index / u64::BITS as usize];
        let bit = 1_u64 << (index % u64::BITS as usize);
        if *bucket & bit != 0 {
            return Err(inventory_error(path, "duplicate copied file"));
        }
        *bucket |= bit;
        let (_, length, digest) = self.entries[index];
        Ok((length, digest))
    }

    fn finish(&self) -> io::Result<()> {
        if let Some(index) = (0..self.entries.len())
            .find(|i| self.seen[i / u64::BITS as usize] & (1_u64 << (i % u64::BITS as usize)) == 0)
        {
            return Err(inventory_error(
                self.entries[index].0,
                "inventoried file is absent from copied storage",
            ));
        }
        Ok(())
    }
}

fn insert_loose_rows(
    db: &rusqlite::Connection,
    inventory: &Inventory<'_>,
) -> Result<(), CatalogError> {
    let mut insert =
        db.prepare_cached("INSERT INTO loose_file(kind,digest,length,pending) VALUES(?1,?2,?3,0)")?;
    for &(path, length, _) in &inventory.entries {
        // The same path parser checked the inventory at the trust boundary.
        // No reopened loose shard/leaf and no rows vector.
        if let Some((kind, id)) = loose_identity(path)? {
            insert.execute(params![kind.code(), id.as_slice(), length])?;
        }
    }
    Ok(())
}

fn authenticate_inventory(
    stage: &OwnedCopyStorage<'_>,
    volume: u64,
    inventory: &mut Inventory<'_>,
) -> io::Result<()> {
    let mut buffer = vec![0; crate::network_bundle::COPY_BUFFER_BYTES];
    stage.storage().walk(2, |path, entry| {
        validate_reserved_directory_spelling(path)?;
        let mut parts = path.iter();
        let root = parts.next();
        if let WalkEntry::Directory { directory, .. } = entry {
            let metadata = rustix::fs::fstat(directory)?;
            #[cfg(target_os = "macos")]
            let device = u64::from(metadata.st_dev as u32);
            #[cfg(target_os = "linux")]
            let device = metadata.st_dev;
            if device != volume {
                return Err(io::ErrorKind::CrossesDevices.into());
            }
            if root.and_then(loose_kind).is_some()
                && let Some(shard) = parts.next()
                && (loose_prefix(shard).is_none() || parts.next().is_some())
            {
                return Err(inventory_error(path, "invalid loose shard"));
            }
            // Only builder-owned empty directories may be absent from a file
            // inventory. Refuse reserved names even when supplied as directories.
            if reserved(path) {
                return Err(inventory_error(path, "reserved copied writer state"));
            }
            return Ok(());
        }
        if reserved(path) {
            if path.parent() == Some(Path::new(PACKED))
                && path.file_name().is_some_and(|name| {
                    [CATALOG_LOCK_FILE, STAGED_LOCATOR_MARKER, PROVISIONAL_FILE]
                        .iter()
                        .any(|item| name == OsStr::new(item))
                })
            {
                // These were proved absent and created by this builder. SQLite
                // has not opened the copied stage yet.
                return Ok(());
            }
            return Err(inventory_error(path, "reserved copied writer state"));
        }
        let (length, expected) = inventory.visit(path)?;
        let mut file = entry.read_private_file()?;
        let metadata = file.metadata()?;
        if metadata.dev() != volume {
            return Err(io::ErrorKind::CrossesDevices.into());
        }
        if metadata.len() != length {
            return Err(inventory_error(
                path,
                "copied length differs from inventory",
            ));
        }
        authenticate_file(
            path,
            &mut file,
            length,
            expected,
            loose_identity(path)?,
            &mut buffer,
        )
    })?;
    inventory.finish()
}

fn authenticate_file(
    path: &Path,
    file: &mut File,
    length: u64,
    expected: [u8; 32],
    typed: Option<(LooseKind, [u8; 32])>,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut digest = blake3::Hasher::new();
    let mut left = length;
    let mut raw_content = None;
    if let Some((kind, id)) = typed {
        let mut bytes = [0; codec::ENVELOPE_HEADER_LEN];
        left = length
            .checked_sub(bytes.len() as u64)
            .ok_or_else(|| inventory_error(path, "truncated loose envelope header"))?;
        file.read_exact(&mut bytes)?;
        let header = codec::parse_envelope_header(&bytes)
            .and_then(|header| {
                header.validate(length, codec::HARD_LOGICAL_RECORD_BYTES)?;
                Ok(header)
            })
            .map_err(|_| inventory_error(path, "invalid loose envelope header"))?;
        digest.update(&bytes);
        // Raw content can also authenticate its logical address in this pass.
        // Compressed, delta, and chunked envelopes are authenticated as carried
        // bytes here; the bundle's logical-closure verifier resolves references.
        if kind == LooseKind::Content && header.codec == Codec::Raw {
            raw_content = Some((id, ContentId::hasher()));
        }
        if kind == LooseKind::Object && !matches!(header.codec, Codec::Raw | Codec::Zstd) {
            return Err(inventory_error(path, "invalid loose metadata codec"));
        }
    }
    while left != 0 {
        let count = left.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count])?;
        digest.update(&buffer[..count]);
        if let Some((_, hasher)) = &mut raw_content {
            hasher.update(&buffer[..count]);
        }
        left -= count as u64;
    }
    if file.read(&mut [0])? != 0 || *digest.finalize().as_bytes() != expected {
        return Err(inventory_error(path, "copied bytes differ from inventory"));
    }
    if let Some((id, hasher)) = raw_content
        && *hasher.finalize().as_bytes() != id
    {
        return Err(inventory_error(
            path,
            "loose content address differs from filename",
        ));
    }
    if let Some((LooseKind::Object, id)) = typed {
        file.rewind()?;
        LooseObjectStore::verify_file(ObjectId::from_digest(id), file.try_clone()?)
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// Decode a typed loose file's kind/address with the same grammar used to
/// partition its enclosing directories. Unknown store data remains opaque.
fn loose_identity(path: &Path) -> io::Result<Option<(LooseKind, [u8; 32])>> {
    let mut parts = path.iter();
    let Some(kind) = parts.next().and_then(loose_kind) else {
        return Ok(None);
    };
    let prefix = parts.next().and_then(loose_prefix);
    let id = prefix
        .zip(parts.next().and_then(OsStr::to_str))
        .and_then(|(prefix, leaf)| loose_id(prefix, leaf))
        .filter(|_| parts.next().is_none())
        .ok_or_else(|| inventory_error(path, "invalid typed loose file"))?;
    Ok(Some((kind, id)))
}

fn loose_kind(name: &OsStr) -> Option<LooseKind> {
    match name.to_str()? {
        LOOSE_OBJECTS => Some(LooseKind::Object),
        LOOSE_CONTENT => Some(LooseKind::Content),
        _ => None,
    }
}

/// The same carried tree must have the same interpretation on a fold-case
/// volume. Do not let a typed root or catalog child hide among opaque files.
fn validate_reserved_directory_spelling(path: &Path) -> io::Result<()> {
    let check = |part: &str, canonical: &[&str]| {
        if canonical
            .iter()
            .any(|name| *name != part && part.eq_ignore_ascii_case(name))
        {
            Err(inventory_error(path, "noncanonical copied directory name"))
        } else {
            Ok(())
        }
    };
    let mut parts = path.iter();
    if let Some(root) = parts.next().and_then(OsStr::to_str) {
        check(
            root,
            &[PACKED, LOOSE_OBJECTS, LOOSE_CONTENT, CONTENT_GENERATIONS],
        )?;
        if root == PACKED
            && let Some(child) = parts.next().and_then(OsStr::to_str)
        {
            check(child, &[CATALOGS_DIRECTORY, SEGMENTS_DIRECTORY])?;
        }
    }
    Ok(())
}

fn reserved(path: &Path) -> bool {
    let mut parts = path.iter();
    if parts.next() != Some(OsStr::new(PACKED)) {
        return false;
    }
    let Some(name) = parts.next().and_then(OsStr::to_str) else {
        return false;
    };
    [
        CATALOG_LOCK_FILE,
        SESSION_FILE,
        REPACK_INTENT_FILE,
        NEXT_ACTIVE_FILE,
        PROVISIONAL_FILE,
    ]
    .iter()
    .any(|reserved| name.eq_ignore_ascii_case(reserved))
        || name
            .get(..LOCATOR_FILE.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(LOCATOR_FILE))
        || is_temporary_file_name(name)
        || name == SEGMENTS_DIRECTORY
            && parts.next().and_then(OsStr::to_str).is_some_and(|leaf| {
                leaf.starts_with(BULK_FILE_PREFIX) || is_temporary_file_name(leaf)
            })
}

fn inventory_error(path: &Path, reason: &'static str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{reason}: {}", path.display()),
    )
}

fn fault(site: &'static str) -> io::Result<()> {
    #[cfg(any(test, feature = "publication-test-faults"))]
    if std::env::var("WHEAT_STAGED_LOCATOR_TEST_EXIT_AT").as_deref() == Ok(site) {
        std::process::exit(86);
    }
    crate::publication_fault::before(site)?;
    crate::publication_fault::before_named_barrier(site)
}
#[cfg(test)]
#[path = "staged_locator_tests.rs"]
mod tests;
