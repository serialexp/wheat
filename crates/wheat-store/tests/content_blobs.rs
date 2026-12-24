//! Content kept in an embedder's own blob storage, through `ContentStore::over_blobs`.

use std::{
    collections::HashMap,
    io,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use wheat_core::{ContentId, VerifiedContent};
use wheat_store::{
    BlobPage, BlobRead, ContentBlobStore, ContentItem, ContentStore, ContentStoreError,
    PackedObjectStore, RecordReferences, RepositoryStore, SeparateRepositoryStore, record_info,
    record_logical_length,
};

/// Blobs in memory, as an embedder would write them, counting what is read and how
/// many writes are under way at once.
#[derive(Debug, Default)]
struct MemoryBlobs {
    records: Mutex<HashMap<ContentId, Vec<u8>>>,
    puts_under_way: AtomicUsize,
    most_puts_at_once: AtomicUsize,
    gets: AtomicUsize,
    range_reads: AtomicUsize,
    pages_listed: AtomicUsize,
    range_bytes: AtomicUsize,
    /// Page size when listing; `None` for a store that does not list.
    page: Option<usize>,
}

impl MemoryBlobs {
    fn listing(page: usize) -> Self {
        Self {
            page: Some(page),
            ..Self::default()
        }
    }

    fn record(&self, id: ContentId) -> Option<Vec<u8>> {
        self.records.lock().unwrap().get(&id).cloned()
    }

    fn set_record(&self, id: ContentId, record: Vec<u8>) {
        self.records.lock().unwrap().insert(id, record);
    }
}

#[async_trait]
impl ContentBlobStore for MemoryBlobs {
    async fn put(&self, id: ContentId, record: Vec<u8>) -> io::Result<()> {
        let under_way = self.puts_under_way.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_puts_at_once
            .fetch_max(under_way, Ordering::SeqCst);
        // An upload waits on the network: the store goes on with others meanwhile.
        tokio::task::yield_now().await;
        self.set_record(id, record);
        self.puts_under_way.fetch_sub(1, Ordering::SeqCst);
        Ok(())
    }

    async fn get(&self, id: ContentId) -> io::Result<Option<Vec<u8>>> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        Ok(self.record(id))
    }

    async fn get_range(&self, id: ContentId, range: Range<u64>) -> io::Result<Option<BlobRead>> {
        self.range_reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.record(id).map(|record| {
            let end = (range.end as usize).min(record.len());
            let bytes = record[(range.start as usize).min(end)..end].to_vec();
            self.range_bytes.fetch_add(bytes.len(), Ordering::Relaxed);
            BlobRead {
                bytes,
                size: record.len() as u64,
            }
        }))
    }

    async fn list_page(
        &self,
        cursor: Option<String>,
        limit: usize,
    ) -> io::Result<Option<BlobPage>> {
        let Some(page) = self.page else {
            return Ok(None);
        };
        self.pages_listed.fetch_add(1, Ordering::Relaxed);
        let mut ids = self
            .records
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect::<Vec<_>>();
        ids.sort();
        let start = cursor.map_or(0, |cursor| cursor.parse().unwrap());
        let end = (start + page.min(limit)).min(ids.len());
        Ok(Some(BlobPage {
            ids: ids[start..end].to_vec(),
            next: (end < ids.len()).then(|| end.to_string()),
        }))
    }
}

fn over(blobs: &Arc<MemoryBlobs>) -> ContentStore {
    ContentStore::over_blobs(blobs.clone())
}

/// `len` bytes that don't compress, from `seed`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn content_in_an_embedders_blob_store_reads_back() {
    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let small = b"small".to_vec();
    let large = vec![7_u8; 256 * 1024];
    let small_id = content.put(&small).unwrap();
    let large_id = content.put(&large).unwrap();

    assert_eq!(content.get(small_id).unwrap(), small);
    assert_eq!(content.get(large_id).unwrap(), large);
    // The large content is stored compressed.
    assert!(blobs.record(large_id).unwrap().len() < large.len() / 10);
    assert_eq!(
        content.logical_length(large_id).unwrap(),
        large.len() as u64
    );
    assert!(content.observed_contains(small_id));
    assert!(matches!(
        content.get_bounded(large_id, large.len() - 1),
        Err(ContentStoreError::TooLarge { .. })
    ));

    let missing = ContentId::of(b"never stored");
    assert!(!content.observed_contains(missing));
    assert!(matches!(
        content.get(missing),
        Err(ContentStoreError::Missing(id)) if id == missing
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_length_reads_only_the_records_header() {
    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let bytes = noise(1, 64 * 1024);
    let id = content.put(&bytes).unwrap();

    assert_eq!(content.logical_length(id).unwrap(), bytes.len() as u64);
    assert!(content.observed_contains(id));
    assert_eq!(blobs.gets.load(Ordering::Relaxed), 0);
    assert_eq!(blobs.range_reads.load(Ordering::Relaxed), 2);
    assert!(blobs.range_bytes.load(Ordering::Relaxed) < 2 * 128);
}

#[tokio::test(flavor = "multi_thread")]
async fn content_close_to_stored_content_is_kept_as_a_delta() {
    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let base = noise(2, 64 * 1024);
    let mut changed = base.clone();
    changed[1000..1010].copy_from_slice(b"0123456789");
    let base_id = content.put(&base).unwrap();
    let changed_content = VerifiedContent::new(changed.as_slice());

    content.put_with_base(changed_content, base_id).unwrap();

    let id = changed_content.id();
    assert!(blobs.record(id).unwrap().len() < 1024);
    assert_eq!(content.get(id).unwrap(), changed);
}

/// Deltas of one batch go to the blob store together, not one upload after another.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_of_deltas_is_uploaded_together() {
    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let changed: Vec<(ContentId, Vec<u8>)> = (0..8)
        .map(|n| {
            let base = noise(10 + n, 16 * 1024);
            let base_id = content.put(&base).unwrap();
            let mut changed = base;
            changed[100..110].copy_from_slice(b"0123456789");
            (base_id, changed)
        })
        .collect();
    blobs.most_puts_at_once.store(0, Ordering::SeqCst);

    let items: Vec<ContentItem<'_>> = changed
        .iter()
        .map(|(base, bytes)| ContentItem::new(VerifiedContent::new(bytes.as_slice()), Some(*base)))
        .collect();
    content.put_many_with_bases(&items, 4).unwrap();

    assert!(blobs.most_puts_at_once.load(Ordering::SeqCst) > 1);
    for (_, bytes) in &changed {
        let id = ContentId::of(bytes);
        assert!(blobs.record(id).unwrap().len() < 1024, "stored as a delta");
        assert_eq!(&content.get(id).unwrap(), bytes);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_holds_other_content_is_refused() {
    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let stored = content.put(b"what was stored").unwrap();
    let claimed = ContentId::of(b"what was asked for");
    blobs.set_record(claimed, blobs.record(stored).unwrap());

    assert!(matches!(
        content.get(claimed),
        Err(ContentStoreError::Corrupt { expected, actual }) if expected == claimed && actual == stored
    ));

    let mut truncated = blobs.record(stored).unwrap();
    truncated.pop();
    blobs.set_record(stored, truncated);
    assert!(matches!(
        content.get(stored),
        Err(ContentStoreError::InvalidFormat { .. })
    ));
}

/// A few IDs are checked one read each, however large the store, rather than by
/// listing it all.
#[tokio::test(flavor = "multi_thread")]
async fn a_few_ids_are_checked_one_read_each() {
    for blobs in [MemoryBlobs::listing(3), MemoryBlobs::default()] {
        let blobs = Arc::new(blobs);
        let content = over(&blobs);
        let stored = (0..8_u8)
            .map(|byte| content.put(&[byte]).unwrap())
            .collect::<Vec<_>>();
        let absent = ContentId::of(b"absent");
        let mut candidates = vec![stored[1], stored[6], absent];
        let found = content.existing_ids(&candidates).unwrap();

        candidates.pop();
        assert_eq!(found, candidates.into_iter().collect());
        assert_eq!(blobs.range_reads.load(Ordering::Relaxed), 3);
        // Listing the eight blobs takes three pages, more than the one round of reads.
        assert!(blobs.pages_listed.load(Ordering::Relaxed) <= 1);
    }
}

/// Many IDs against a store that lists them in fewer requests come from the listing.
#[tokio::test(flavor = "multi_thread")]
async fn many_ids_come_from_a_listing_when_it_is_shorter() {
    let blobs = Arc::new(MemoryBlobs::listing(3));
    let content = over(&blobs);
    let stored = (0..8_u8)
        .map(|byte| content.put(&[byte]).unwrap())
        .collect::<Vec<_>>();
    // 40 IDs take three rounds of reads; listing the eight blobs takes three pages.
    let mut candidates = stored.clone();
    candidates.extend((0..32_u8).map(|n| ContentId::of(&[n, n])));
    let found = content.existing_ids(&candidates).unwrap();

    assert_eq!(found, stored.into_iter().collect());
    assert_eq!(blobs.range_reads.load(Ordering::Relaxed), 0);
    assert_eq!(blobs.pages_listed.load(Ordering::Relaxed), 3);
}

/// An embedder keeps structure in a packed store on disk and content in its blobs.
#[tokio::test(flavor = "multi_thread")]
async fn a_repository_store_can_keep_its_content_in_blobs() {
    let root = tempfile::tempdir().unwrap();
    let objects = PackedObjectStore::create(root.path().join("storage")).unwrap();
    let blobs = Arc::new(MemoryBlobs::default());
    let store = SeparateRepositoryStore::new(objects.clone(), over(&blobs));
    let bytes = b"published content".to_vec();
    let item = ContentItem::new(VerifiedContent::new(bytes.as_slice()), None);

    store.put_publication(&[], &[item]).await.unwrap();

    assert!(blobs.record(item.id()).is_some());
    assert!(!objects.content_store().observed_contains(item.id()));
    assert_eq!(store.content_store().get(item.id()).unwrap(), bytes);
}

/// A large blob goes to the blobs as its chunks and a small manifest, and reads back
/// a chunk at a time; writing it again uploads nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_blob_is_kept_in_blobs_as_chunks() {
    use std::io::{Read, Write};

    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let bytes = noise(9, 40 << 20);
    let mut writer = content.writer();
    writer.write_all(&bytes).unwrap();
    let id = writer.finish(Some(ContentId::of(&bytes))).unwrap();

    let records = blobs.records.lock().unwrap().len();
    let chunks = records - 1;
    assert!((10..=40).contains(&chunks), "{chunks} chunks");
    assert!(blobs.record(id).unwrap().len() < 4096);
    assert_eq!(content.logical_length(id).unwrap(), bytes.len() as u64);

    let gets = blobs.gets.load(Ordering::Relaxed);
    let mut read_back = Vec::new();
    content
        .reader(id)
        .unwrap()
        .read_to_end(&mut read_back)
        .unwrap();
    assert!(read_back == bytes);
    assert_eq!(blobs.gets.load(Ordering::Relaxed) - gets, chunks + 1);

    let mut again = content.writer();
    again.write_all(&bytes).unwrap();
    assert_eq!(again.finish(None).unwrap(), id);
    assert_eq!(blobs.records.lock().unwrap().len(), records);
}

/// What a blob store is given to write answers the same length as the store reads
/// back, for a whole record, a delta and a chunked blob's manifest.
#[tokio::test(flavor = "multi_thread")]
async fn a_records_length_comes_from_the_record_alone() {
    use std::io::Write;

    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let empty = content.put(b"").unwrap();
    let small = content.put(&vec![7_u8; 256 * 1024]).unwrap();
    let base = noise(10, 64 * 1024);
    let mut changed = base.clone();
    changed[1000..1010].copy_from_slice(b"0123456789");
    let base_id = content.put(&base).unwrap();
    let delta = VerifiedContent::new(changed.as_slice());
    content.put_with_base(delta, base_id).unwrap();
    let long = noise(11, 20 << 20);
    let mut writer = content.writer();
    writer.write_all(&long).unwrap();
    let chunked = writer.finish(None).unwrap();

    for (id, length) in [
        (empty, 0),
        (small, 256 * 1024),
        (delta.id(), changed.len() as u64),
        (chunked, long.len() as u64),
    ] {
        let record = blobs.record(id).unwrap();
        assert_eq!(record_logical_length(id, &record).unwrap(), length);
        assert_eq!(content.logical_length(id).unwrap(), length);
        // A record cut short, or with bytes after it, is refused.
        assert!(record_logical_length(id, &record[..record.len() - 1]).is_err());
        let mut longer = record.clone();
        longer.push(0);
        assert!(record_logical_length(id, &longer).is_err());
    }
    assert!(record_logical_length(empty, b"").is_err());
    assert!(record_logical_length(empty, b"not a record").is_err());
}

/// A record names the content it needs to be read: none when whole, its base when a
/// delta, its chunks or parts when a chunked blob's manifest.
#[tokio::test(flavor = "multi_thread")]
async fn a_records_references_come_from_the_record_alone() {
    use std::io::Write;

    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let small = content.put(&vec![7_u8; 256 * 1024]).unwrap();
    let base = noise(10, 64 * 1024);
    let mut changed = base.clone();
    changed[1000..1010].copy_from_slice(b"0123456789");
    let base_id = content.put(&base).unwrap();
    let delta = VerifiedContent::new(changed.as_slice());
    content.put_with_base(delta, base_id).unwrap();
    let long = noise(11, 20 << 20);
    let mut writer = content.writer();
    writer.write_all(&long).unwrap();
    let chunked = writer.finish(None).unwrap();

    let info = |id| record_info(id, &blobs.record(id).unwrap()).unwrap();
    assert_eq!(info(small).references, RecordReferences::None);
    assert_eq!(info(small).logical_length, 256 * 1024);
    assert_eq!(
        info(delta.id()).references,
        RecordReferences::Delta { base: base_id }
    );
    let RecordReferences::Chunks(chunks) = info(chunked).references else {
        panic!("a chunked blob's record lists its chunks");
    };
    // Its chunks are every other record the long blob wrote, in order.
    let mut read = Vec::new();
    for chunk in &chunks {
        read.extend_from_slice(&content.get(*chunk).unwrap());
    }
    assert!(read == long);
    assert_eq!(blobs.records.lock().unwrap().len(), 4 + chunks.len());

    // A long blob's manifest lists parts; one is written here as the store would.
    let part_length =
        wheat_core::MIN_CONTENT_PART_CHUNKS as u64 * u64::from(wheat_core::MIN_CONTENT_CHUNK_BYTES);
    let parts: Vec<_> = (0..3_u8)
        .map(|n| wheat_core::ContentPartRecord {
            id: ContentId::from_digest([n + 1; 32]),
            length: part_length,
        })
        .collect();
    let manifest =
        wheat_core::encode_content_chunk_manifest(&wheat_core::ContentChunkManifestRecord {
            logical_length: 3 * part_length,
            entries: wheat_core::ContentManifestEntries::Parts(parts.clone()),
        })
        .unwrap();
    let mut record =
        wheat_core::encode_content_envelope_header(&wheat_core::ContentEnvelopeHeaderRecord {
            codec: 5,
            stored_length: manifest.len() as u64,
            logical_length: 3 * part_length,
        })
        .unwrap();
    record.extend_from_slice(&manifest);
    let long_id = ContentId::from_digest([9; 32]);
    let info = record_info(long_id, &record).unwrap();
    assert_eq!(info.logical_length, 3 * part_length);
    assert_eq!(
        info.references,
        RecordReferences::Parts(parts.iter().map(|part| part.id).collect())
    );
    // A delta too short to name its base, and a manifest that does not decode, are
    // refused.
    let delta_record = blobs.record(delta.id()).unwrap();
    let header = wheat_core::CONTENT_ENVELOPE_HEADER_ENCODED_SIZE;
    let mut cut =
        wheat_core::encode_content_envelope_header(&wheat_core::ContentEnvelopeHeaderRecord {
            codec: delta_record[5],
            stored_length: 16,
            logical_length: changed.len() as u64,
        })
        .unwrap();
    cut.extend_from_slice(&delta_record[header..header + 16]);
    assert!(record_info(delta.id(), &cut).is_err());
    let mut garbled = record.clone();
    garbled[header] ^= 0xff;
    assert!(record_info(long_id, &garbled).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_reading_content_needs_is_found_from_headers_and_manifests() {
    use std::collections::HashSet;
    use std::io::Write;

    let blobs = Arc::new(MemoryBlobs::default());
    let content = over(&blobs);
    let reads = || {
        (
            blobs.range_reads.swap(0, Ordering::Relaxed),
            blobs.gets.swap(0, Ordering::Relaxed),
        )
    };
    let set = |ids: Vec<ContentId>| ids.into_iter().collect::<HashSet<_>>();

    // Whole content needs nothing else: one ranged read.
    let small = content.put(&noise(1, 4096)).unwrap();
    reads();
    assert_eq!(content.needed_to_read([small, small], []).unwrap(), [small]);
    assert_eq!(reads(), (1, 0));

    // A delta needs its base, and the base's base: one ranged read each.
    let base = noise(2, 64 * 1024);
    let base_id = content.put(&base).unwrap();
    let mut first = base.clone();
    first[100..110].copy_from_slice(b"0123456789");
    let first = VerifiedContent::new(first.as_slice());
    content.put_with_base(first, base_id).unwrap();
    let mut second = first.bytes().to_vec();
    second[5000..5010].copy_from_slice(b"9876543210");
    let second = VerifiedContent::new(second.as_slice());
    content.put_with_base(second, first.id()).unwrap();
    assert_eq!(
        record_info(second.id(), &blobs.record(second.id()).unwrap())
            .unwrap()
            .references,
        RecordReferences::Delta { base: first.id() }
    );
    reads();
    assert_eq!(
        content.needed_to_read([second.id()], []).unwrap(),
        [second.id(), first.id(), base_id]
    );
    assert_eq!(reads(), (3, 0));

    // A chunked blob needs its chunks, which are not read: its manifest is.
    let mut writer = content.writer();
    writer.write_all(&noise(3, 20 << 20)).unwrap();
    let chunked = writer.finish(None).unwrap();
    let RecordReferences::Chunks(chunks) = record_info(chunked, &blobs.record(chunked).unwrap())
        .unwrap()
        .references
    else {
        panic!("a chunked blob's record lists its chunks");
    };
    reads();
    let needed = content.needed_to_read([chunked], []).unwrap();
    assert_eq!(needed[0], chunked);
    assert_eq!(set(needed[1..].to_vec()), set(chunks.clone()));
    assert_eq!(reads(), (1, 1));
    // As a possible delta base it is left out: a chunked blob is no delta's base.
    // A whole base is kept, with its own base.
    assert_eq!(
        content
            .needed_to_read([small], [chunked, second.id(), small])
            .unwrap(),
        [small, second.id(), first.id(), base_id]
    );
    reads();

    // A long blob needs its parts and each part's chunks: each part is read once.
    let chunk = |n: u8| wheat_core::ContentChunkRecord {
        id: ContentId::from_digest([n; 32]),
        length: wheat_core::MIN_CONTENT_CHUNK_BYTES,
    };
    let part_length =
        wheat_core::MIN_CONTENT_PART_CHUNKS as u64 * u64::from(wheat_core::MIN_CONTENT_CHUNK_BYTES);
    let parts: Vec<_> = (0..2_u8)
        .map(|n| {
            let record = wheat_core::ContentChunkPartRecord {
                chunks: vec![chunk(10 + n), chunk(20 + n)],
            };
            let id = content
                .put(&wheat_core::encode_content_chunk_part(&record).unwrap())
                .unwrap();
            wheat_core::ContentPartRecord {
                id,
                length: part_length,
            }
        })
        .collect();
    let manifest =
        wheat_core::encode_content_chunk_manifest(&wheat_core::ContentChunkManifestRecord {
            logical_length: 2 * part_length,
            entries: wheat_core::ContentManifestEntries::Parts(parts.clone()),
        })
        .unwrap();
    let mut record =
        wheat_core::encode_content_envelope_header(&wheat_core::ContentEnvelopeHeaderRecord {
            codec: 5,
            stored_length: manifest.len() as u64,
            logical_length: 2 * part_length,
        })
        .unwrap();
    record.extend_from_slice(&manifest);
    let long = ContentId::from_digest([9; 32]);
    blobs.set_record(long, record);
    reads();
    let needed = content.needed_to_read([long, small], []).unwrap();
    let mut expected = vec![long];
    for (part, n) in parts.iter().zip(0_u8..) {
        expected.extend([part.id, chunk(10 + n).id, chunk(20 + n).id]);
    }
    expected.push(small);
    assert_eq!(needed, expected);
    // The two headers, the manifest, and each part.
    assert_eq!(reads(), (2, 3));

    // Nothing is needed of content that is not stored: the caller is told.
    let unknown = ContentId::from_digest([1; 32]);
    assert!(matches!(
        content.needed_to_read([small], [unknown]),
        Err(ContentStoreError::Missing(id)) if id == unknown
    ));
}
