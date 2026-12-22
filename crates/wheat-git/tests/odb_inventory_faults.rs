use gix::{hash as gix_hash, objs as gix_object};
use gix_object::{Find, FindHeader};
use gix_odb::fault::{Fault, Site};
use std::process::Command;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

fn open(path: &Path) -> gix_odb::store::Handle<Arc<gix_odb::Store>> {
    Arc::new(
        gix_odb::Store::at_opts(
            path.join("objects"),
            gix_hash::Kind::Sha1,
            &mut std::iter::empty(),
            Default::default(),
        )
        .unwrap(),
    )
    .to_handle_arc()
}

fn packed(tmp: &Path, n: usize) -> (PathBuf, PathBuf, gix_hash::ObjectId) {
    let path = history(tmp, n);
    git(&path, &["repack", "-adq"]);
    let pack = fs::read_dir(path.join("objects/pack"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "pack"))
        .unwrap();
    let head = git(&path, &["rev-parse", "HEAD"]);
    (
        path,
        pack,
        gix_hash::ObjectId::from_hex(head.trim().as_bytes()).unwrap(),
    )
}

#[test]
fn missing_index_with_retained_pack_never_certifies_absence() {
    for never in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (path, pack, head) = packed(tmp.path(), 2);
        let idx = pack.with_extension("idx");
        let saved = tmp.path().join("saved");
        let mut repo = open(&path);
        if never {
            repo.refresh_never();
        }
        let dest = saved.clone();
        let pause = Fault::pause(&idx, Site::IndexOpen, 1, move |path, _| {
            fs::rename(path, dest).unwrap()
        });
        let result = repo.try_header(&head);
        assert!(pause.fired().is_some());
        assert!(result.is_err(), "never={never}: {result:?}");
        assert!(repo.iter().is_err());
        let prefix = gix_hash::Prefix::new(&head, 8).unwrap();
        assert!(repo.lookup_prefix(prefix, None).is_err());
        fs::rename(saved, idx).unwrap();
        assert!(repo.try_find(&head, &mut Vec::new()).unwrap().is_some());
    }
}

#[test]
fn index_published_before_its_pack_keeps_healthy_hits_searchable() {
    for never in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (path, pack, head) = packed(tmp.path(), 2);
        let pending = pack.with_file_name("pack-pending.idx");
        fs::copy(pack.with_extension("idx"), &pending).unwrap();

        let mut repo = open(&path);
        if never {
            repo.refresh_never();
        }
        assert!(repo.try_contains(&head).unwrap());
        assert!(repo.try_find(&head, &mut Vec::new()).unwrap().is_some());
        let absent = gix_hash::ObjectId::Sha1([42; 20]);
        assert!(repo.try_contains(&absent).is_err());
        assert!(repo.try_find(&absent, &mut Vec::new()).is_err());
        assert!(repo.iter().is_err());
        assert!(
            repo.lookup_prefix(gix_hash::Prefix::new(&absent, 8).unwrap(), None)
                .is_err()
        );

        fs::copy(&pack, pending.with_extension("pack")).unwrap();
        assert!(!repo.try_contains(&absent).unwrap());
    }
}

#[test]
fn staging_pack_names_do_not_make_inventory_incomplete() {
    let tmp = tempfile::tempdir().unwrap();
    let (path, pack, head) = packed(tmp.path(), 2);
    fs::write(pack.with_file_name(".tmp-publishing.idx"), b"partial index").unwrap();
    fs::write(pack.with_file_name(".tmp-other.pack"), b"partial pack").unwrap();

    let repo = open(&path);
    assert!(repo.try_contains(&head).unwrap());
    assert!(
        !repo
            .try_contains(&gix_hash::ObjectId::Sha1([42; 20]))
            .unwrap()
    );
    assert!(repo.iter().unwrap().all(|entry| entry.is_ok()));
}

#[test]
fn loose_object_shaped_directory_is_not_an_object() {
    let tmp = tempfile::tempdir().unwrap();
    let path = history(tmp.path(), 1);
    let id = gix_hash::ObjectId::Sha1([42; 20]);
    let hex = id.to_string();
    fs::create_dir_all(path.join("objects").join(&hex[..2]).join(&hex[2..])).unwrap();
    let repo = open(&path);
    let prefix = gix_hash::Prefix::new(&id, 8).unwrap();
    assert!(repo.lookup_prefix(prefix, None).is_err());
    assert!(repo.iter().unwrap().any(|item| item.is_err()));
}

#[test]
fn loose_entry_enoent_is_not_an_empty_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let path = history(tmp.path(), 1);
    let head = git(&path, &["rev-parse", "HEAD"]);
    let id = gix_hash::ObjectId::from_hex(head.trim().as_bytes()).unwrap();
    let repo = open(&path);
    let prefix = gix_hash::Prefix::new(&id, 8).unwrap();
    let fault = Fault::at(
        &path.join("objects").join(&head[..2]),
        Site::DirectoryEntry,
        1,
        2,
    );
    assert!(repo.lookup_prefix(prefix, None).is_err());
    assert!(fault.fired().is_some());
}

#[test]
fn cold_pack_lock_revalidates_reused_slot() {
    for via_empty in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (path, pack, head) = packed(tmp.path(), 2);
        let work = path.parent().unwrap();
        commit_more(work, 2, 1);
        let new_head =
            gix_hash::ObjectId::from_hex(git(&path, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap();
        let store = Arc::new(
            gix_odb::Store::at_opts(
                path.join("objects"),
                gix_hash::Kind::Sha1,
                &mut std::iter::empty(),
                gix_odb::store::init::Options {
                    slots: gix_odb::store::init::Slots::Given(1),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let reader = store.to_handle_arc();
        assert!(reader.try_contains(&head).unwrap());
        let expected = git(&path, &["cat-file", "commit", &head.to_string()]);
        let root = path.clone();
        let fault = Fault::pause(&path, Site::BeforePackLock, 1, move |_, _| {
            if via_empty {
                let dir = root.join("objects/pack");
                let saved = root.join("saved");
                fs::rename(&dir, &saved).unwrap();
                fs::create_dir(&dir).unwrap();
                assert!(
                    !store
                        .to_handle_arc()
                        .try_contains(&gix_hash::ObjectId::Sha1([42; 20]))
                        .unwrap()
                );
                fs::remove_dir(&dir).unwrap();
                fs::rename(&saved, &dir).unwrap();
            }
            git(&root, &["repack", "-adq"]);
            assert!(!pack.exists());
            assert!(store.to_handle_arc().try_contains(&new_head).unwrap());
        });
        let mut buf = Vec::new();
        let obj = reader.try_find(&head, &mut buf).unwrap().unwrap();
        assert!(fault.fired().is_some());
        assert_eq!(
            std::str::from_utf8(obj.data).unwrap().trim(),
            expected.trim()
        );
    }
}
#[test]
fn warm_other_pack_does_not_mask_a_missing_index() {
    for never in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let (path, first, old) = packed(tmp.path(), 2);
        commit_more(path.parent().unwrap(), 2, 1);
        git(&path, &["repack", "-dq"]);
        let new =
            gix_hash::ObjectId::from_hex(git(&path, &["rev-parse", "HEAD"]).trim().as_bytes())
                .unwrap();
        let other = fs::read_dir(path.join("objects/pack"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "pack") && *p != first)
            .unwrap();
        let mut reader = open(&path);
        if never {
            reader.refresh_never();
        }
        assert!(reader.try_header(&old).unwrap().is_some());
        let idx = other.with_extension("idx");
        let saved = tmp.path().join("saved");
        fs::rename(&idx, &saved).unwrap();
        let result = reader.try_header(&new);
        assert!(result.is_err(), "never={never}: {result:?}");
        assert!(reader.iter().is_err());
        assert!(
            reader
                .lookup_prefix(gix_hash::Prefix::new(&new, 8).unwrap(), None)
                .is_err()
        );
        fs::rename(saved, idx).unwrap();
        assert!(reader.try_header(&new).unwrap().is_some());
        assert!(open(&path).try_header(&new).unwrap().is_some());
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// A repository of `commits` commits, each changing one of 150 files in one
/// directory: a wide tree with many nearly equal versions, and blobs that
/// grow a line at a time. Every object is loose.
pub(super) fn history(root: &Path, commits: usize) -> PathBuf {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("wide")).unwrap();
    git(&work, &["init", "-q", "-b", "main", "--object-format=sha1"]);
    git(&work, &["config", "gc.auto", "0"]);
    for file in 0..150 {
        std::fs::write(
            work.join(format!("wide/file-number-{file:03}.txt")),
            format!("file {file}\n"),
        )
        .unwrap();
    }
    commit_more(&work, 0, commits);
    work.join(".git")
}

/// Add commits `first..first + count` to the work tree [`history`] made.
pub(super) fn commit_more(work: &Path, first: usize, count: usize) {
    for commit in first..first + count {
        let path = work.join(format!("wide/file-number-{:03}.txt", (commit * 7) % 150));
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&format!("a line added by commit {commit}\n"));
        std::fs::write(&path, text).unwrap();
        git(work, &["add", "."]);
        git(work, &["commit", "-qm", &format!("commit {commit}")]);
    }
}

// Real delta-compressed trees. Store the base first and use level zero so
// changing an OID in an equally sized tree preserves physical data offsets.
fn tree_pack(work: &Path, prefix: &Path, ids: &[gix_hash::ObjectId]) -> PathBuf {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("git")
        .current_dir(work)
        .args([
            "pack-objects",
            "--threads=1",
            "--compression=0",
            "--delta-base-offset",
            "--no-reuse-object",
        ])
        .arg(prefix)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for id in ids {
        writeln!(input, "{id}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let hash = std::str::from_utf8(&out.stdout).unwrap().trim();
    prefix.with_file_name(format!("pack-{hash}.idx"))
}

fn check_decoded(id: &gix_hash::ObjectId, obj: gix_object::Data<'_>, api: &str, round: usize) {
    let actual = gix_object::compute_hash(id.kind(), obj.kind, obj.data).unwrap();
    assert_eq!(
        &actual, id,
        "{api} after repack {round}: returned {actual} for {id}"
    );
}

/// Hold the request views across the same publish/retire boundary as gitd.
/// Eviction from the handle LRU cannot revoke a view already in a worker.
#[test]
fn decode_integrity_across_structural_retirement() {
    use gix_pack::cache::lru::StaticLinkedList;
    let tmp = tempfile::tempdir().unwrap();
    let source = history(tmp.path(), 10);
    let trees: Vec<_> = (0..10)
        .map(|n| {
            let hex = git(&source, &["rev-parse", &format!("HEAD~{n}:wide")]);
            gix_hash::ObjectId::from_hex(hex.trim().as_bytes()).unwrap()
        })
        .collect();
    let objects = tmp.path().join("objects");
    let live = objects.join("pack");
    fs::create_dir_all(&live).unwrap();
    let store = Arc::new(
        gix_odb::Store::at_opts(
            objects,
            gix_hash::Kind::Sha1,
            &mut std::iter::empty(),
            gix_odb::store::init::Options {
                slots: gix_odb::store::init::Slots::Given(1),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    // Match ViewCaches::HEAVY and INTERACTIVE in gitd/handle_cache.rs.
    let heavy = store
        .to_cache_arc()
        .with_pack_cache(|| Box::new(StaticLinkedList::<64>::new(16 << 20)))
        .with_object_cache(|| {
            Box::new(gix_pack::cache::object::MemoryCappedHashmap::new(16 << 20))
        });
    let interactive = store
        .to_cache_arc()
        .with_pack_cache(|| Box::new(StaticLinkedList::<64>::new(4 << 20)));
    let handle = store.to_handle_arc();
    let mut external = StaticLinkedList::<64>::new(16 << 20);
    let mut buf = Vec::new();
    let mut previous: Option<PathBuf> = None;
    let mut offsets = std::collections::HashSet::new();
    let mut collisions = 0;
    for (round, &next) in trees[1..].iter().enumerate() {
        let ids = [trees[0], next];
        let idx = tree_pack(&source, &tmp.path().join("pack"), &ids);
        let bundle = gix_pack::Bundle::at(&idx, gix_hash::Kind::Sha1).unwrap();
        for entry in bundle.index.iter() {
            let raw = bundle.pack.entry(entry.pack_offset).unwrap();
            if raw.header.is_delta() && !offsets.insert(raw.data_offset) {
                collisions += 1;
            }
        }
        let dest = live.join(idx.file_name().unwrap());
        let old = previous.replace(dest.clone());
        let pause = Fault::pause(&live, Site::DirectoryOpen, 1, move |_, _| {
            fs::rename(idx.with_extension("pack"), dest.with_extension("pack")).unwrap();
            fs::rename(idx, dest).unwrap();
            if let Some(old) = old {
                fs::remove_file(&old).unwrap();
                fs::remove_file(old.with_extension("pack")).unwrap();
            }
        });
        // Alternate which API triggers refresh. A header or presence lookup
        // can replace the snapshot without ever seeing a caller's pack cache.
        match round % 3 {
            0 => assert!(heavy.try_contains(&next).unwrap()),
            1 => assert!(heavy.try_header(&next).unwrap().is_some()),
            _ => check_decoded(
                &next,
                heavy.try_find(&next, &mut buf).unwrap().unwrap(),
                "refresh",
                round,
            ),
        }
        assert!(pause.fired().is_some());
        drop(pause);
        // Raw pack-copy APIs require stable locations. Pin only for this
        // round, otherwise a one-slot store could not retire any pack.
        let mut pinned = store.to_handle_arc();
        pinned.prevent_pack_unload();
        for id in &ids {
            let loc = pinned.try_location_by_oid(id, &mut buf).unwrap().unwrap();
            let offset = bundle
                .index
                .pack_offset_at_index(bundle.index.lookup(id).unwrap());
            assert_eq!(loc.pack_offset, offset);
            let raw = gix_pack::Find::entry_by_location(&pinned, &loc).unwrap();
            assert_eq!(
                raw.data,
                bundle.pack.entry_slice(loc.entry_range(offset)).unwrap()
            );
            assert!(
                gix_pack::Find::pack_offsets_and_oid(&pinned, loc.pack_id)
                    .unwrap()
                    .contains(&(offset, *id))
            );
            for (api, view) in [("heavy", &heavy), ("interactive", &interactive)] {
                let obj = view.try_find(id, &mut buf).unwrap().unwrap();
                check_decoded(id, obj, api, round);
                let header = view.try_header(id).unwrap().unwrap();
                assert_eq!(
                    (header.kind, header.size),
                    (obj.kind, obj.data.len() as u64)
                );
                let rich = gix_odb::Header::try_header(view, id).unwrap().unwrap();
                assert_eq!((rich.kind(), rich.size()), (header.kind, header.size));
                let (obj, _) = gix_pack::Find::try_find(view, id, &mut buf)
                    .unwrap()
                    .unwrap();
                check_decoded(id, obj, "pack view", round);
            }
            let (obj, _) = gix_pack::Find::try_find_cached(&handle, id, &mut buf, &mut external)
                .unwrap()
                .unwrap();
            check_decoded(id, obj, "caller cache", round);
            check_decoded(
                id,
                handle.try_find(id, &mut buf).unwrap().unwrap(),
                "unwrapped",
                round,
            );
        }
    }
    assert!(collisions > 0, "fixture must reuse a delta offset");
}

#[test]
fn same_mtime_midx_replacement_cannot_hide_a_new_pack() {
    let tmp = tempfile::tempdir().unwrap();
    let (path, _, old) = packed(tmp.path(), 2);
    let midx = path.join("objects/pack/multi-pack-index");
    git(&path, &["multi-pack-index", "write"]);
    let modified = fs::metadata(&midx).unwrap().modified().unwrap();
    let reader = open(&path);
    check_decoded(
        &old,
        reader.try_find(&old, &mut Vec::new()).unwrap().unwrap(),
        "old MIDX",
        0,
    );
    commit_more(path.parent().unwrap(), 2, 1);
    let new =
        gix_hash::ObjectId::from_hex(git(&path, &["rev-parse", "HEAD"]).trim().as_bytes()).unwrap();
    git(&path, &["repack", "-dq"]);
    git(&path, &["multi-pack-index", "write"]);
    fs::File::open(&midx)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(fs::metadata(&midx).unwrap().modified().unwrap(), modified);
    let mut buf = Vec::new();
    let obj = reader
        .try_find(&new, &mut buf)
        .unwrap()
        .expect("replacement MIDX covers the new pack");
    check_decoded(&new, obj, "replacement MIDX", 1);
}

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

struct CountingAllocator;

thread_local! {
    // Const TLS is allocation-free; try_with also permits allocator calls during thread teardown.
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn count_allocation() {
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get().wrapping_add(1)));
}

// SAFETY: Forward all allocator operations to System without changing their arguments or results.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Exercise actual decode-cache hits, not just a full commit or an OID cache.
#[test]
fn tiny_delta_cache_budget_does_not_underflow() {
    use gix_pack::cache::{DecodeEntry, lru::StaticLinkedList};

    let mut cache = StaticLinkedList::<10>::new(10);
    for (offset, data) in [(1, &[1][..]), (2, &[2, 3][..]), (3, &[4][..])] {
        cache.put(0, offset, data, gix_object::Kind::Blob, data.len());
    }
    let mut out = Vec::new();
    assert_eq!(cache.get(0, 3, &mut out), Some((gix_object::Kind::Blob, 1)));
    assert_eq!(out, [4]);
}

#[test]
fn delta_cache_evicts_only_the_least_recent_entries() {
    use gix_pack::cache::{DecodeEntry, lru::StaticLinkedList};

    let mut cache = StaticLinkedList::<3>::new(24);
    let pack = u64::from(u32::MAX) + 1;
    let kind = gix_object::Kind::Blob;
    for offset in 1..=3 {
        cache.put(pack, offset, &[1; 8], kind, 8);
    }
    let mut out = Vec::new();
    assert!(cache.get(pack, 1, &mut out).is_some());
    cache.put(pack, 4, &[4; 8], kind, 8);
    assert!(cache.get(pack, 2, &mut out).is_none());
    assert!(cache.get(pack, 3, &mut out).is_some());
    assert!(cache.get(pack, 1, &mut out).is_some());
    cache.put(pack, 4, &[5; 16], kind, 16);
    assert!(cache.get(pack, 3, &mut out).is_none());
    assert!(cache.get(pack, 1, &mut out).is_some());
    assert_eq!(cache.get(pack, 4, &mut out), Some((kind, 16)));
    assert_eq!(out, [5; 16]);
    assert!(cache.get(0, 4, &mut out).is_none());
}

#[test]
fn warm_delta_cache_hits() {
    use gix_object::Find;
    use gix_odb::gothab_seam::{incomplete_check_count, lock_count};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main", "--object-format=sha1"]);
    let mut data = vec![b'a'; 32 * 1024];
    for n in 0..32 {
        data[n * 997] = b'b';
        std::fs::write(root.join("file"), &data).unwrap();
        git(root, &["add", "file"]);
        git(root, &["commit", "-qm", "version"]);
    }
    git(root, &["repack", "-adfq", "--threads=1"]);
    let objects = root.join(".git/objects");
    let index = std::fs::read_dir(objects.join("pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "idx"))
        .unwrap();
    let bundle = gix_pack::Bundle::at(index, gix_hash::Kind::Sha1).unwrap();
    let id = bundle
        .index
        .iter()
        .find(|e| bundle.pack.entry(e.pack_offset).unwrap().header.is_delta())
        .expect("packed delta")
        .oid;
    let store = std::sync::Arc::new(
        gix_odb::Store::at_opts(
            objects,
            gix_hash::Kind::Sha1,
            &mut std::iter::empty(),
            Default::default(),
        )
        .unwrap(),
    );
    let view = store
        .to_cache_arc()
        .with_pack_cache(|| Box::new(gix_pack::cache::lru::StaticLinkedList::<64>::new(16 << 20)));
    let mut buf = Vec::new();
    let obj = view.try_find(&id, &mut buf).unwrap().unwrap();
    assert_eq!(
        gix_object::compute_hash(id.kind(), obj.kind, obj.data).unwrap(),
        id
    );
    let before = (ALLOCATIONS.get(), lock_count(), incomplete_check_count());
    const N: usize = 100_000;
    for _ in 0..N {
        std::hint::black_box(view.try_find(&id, &mut buf).unwrap().unwrap());
    }
    let after = (ALLOCATIONS.get(), lock_count(), incomplete_check_count());
    assert_eq!(
        before, after,
        "warm delta allocations, locks and inventory checks"
    );
}
