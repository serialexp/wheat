//! Keeping the catalog's record of loose files (see `catalog::loose_index`) in step
//! with the loose directories: settling what a crash left pending, and listing the
//! directories once for a new index.

#[cfg(test)]
use std::path::PathBuf;
use std::{collections::HashSet, ffi::OsStr, io, path::Path, sync::Arc};

use wheat_core::ContentId;

use crate::{Durability, PublicationBarrier, directory_fs::PrivateDirectory};

use super::catalog::{CatalogError, LooseKind, PackedCatalog};

type LooseLength = ([u8; 32], Option<u64>);

/// The loose directories of a packed store.
pub(super) struct LooseDirectories {
    pub(super) root: Arc<PrivateDirectory>,
    #[cfg(test)]
    objects: PathBuf,
    #[cfg(test)]
    content: PathBuf,
}

impl LooseDirectories {
    #[cfg(test)]
    pub(super) fn of(root: &Path) -> io::Result<Self> {
        Ok(Self::from_held_root(
            root,
            PrivateDirectory::open(root, false)?,
        ))
    }

    pub(super) fn from_held_root(_path: &Path, root: PrivateDirectory) -> Self {
        Self {
            root: Arc::new(root),
            #[cfg(test)]
            objects: _path.join("loose-objects"),
            #[cfg(test)]
            content: _path.join("loose-content"),
        }
    }

    fn open_kind(&self, kind: LooseKind) -> io::Result<Option<PrivateDirectory>> {
        let leaf = match kind {
            LooseKind::Object => "loose-objects",
            LooseKind::Content => "loose-content",
        };
        if_present(self.root.open_child(OsStr::new(leaf)))
    }

    /// Where the loose file of `id` is: `{first two hex digits}/{the rest}`, as
    /// `LooseObjectStore::path` and `ContentStore::path` name it.
    #[cfg(test)]
    pub(super) fn path(&self, kind: LooseKind, id: &[u8; 32]) -> PathBuf {
        let hex = hex::encode(id);
        match kind {
            LooseKind::Object => &self.objects,
            LooseKind::Content => &self.content,
        }
        .join(&hex[..2])
        .join(&hex[2..])
    }

    /// Read-only repack inventory, under the same root as the held loose reader.
    pub(super) fn content_ids(&self) -> io::Result<Vec<ContentId>> {
        let mut ids = Vec::new();
        if let Some(root) = self.open_kind(LooseKind::Content)? {
            visit_loose_shards(&root, |prefix, shard| {
                scan_shard(shard, |_, text| {
                    if let Some(id) = loose_id(prefix, text) {
                        ids.push(ContentId::from_digest(id));
                    }
                    Ok(())
                })
            })?;
        }
        Ok(ids)
    }

    /// What is on disk for each of `ids`, to settle them without scanning shards.
    pub(super) fn lengths(
        &self,
        kind: LooseKind,
        ids: &[[u8; 32]],
    ) -> io::Result<Vec<LooseLength>> {
        self.measure(kind, ids, None, false)
    }

    fn measure(
        &self,
        kind: LooseKind,
        ids: &[[u8; 32]],
        recovery: Option<&PublicationBarrier<'_>>,
        remove_temporaries: bool,
    ) -> io::Result<Vec<LooseLength>> {
        let mut lengths: Vec<_> = ids.iter().map(|&id| (id, None)).collect();
        let pending = remove_temporaries.then(|| ids.iter().copied().collect::<HashSet<_>>());
        self.visit_shards(kind, ids, recovery, |prefix, _, shard, indices| {
            if let Some(pending) = &pending {
                scan_shard(shard, |name, text| {
                    if temporary_id(kind, prefix, text).is_some_and(|id| pending.contains(&id)) {
                        if_present(shard.unlink(name))?;
                    }
                    Ok(())
                })?;
            }
            let mut hex = [0; 62];
            for index in indices {
                let leaf = encode_name(&ids[index][1..], &mut hex);
                lengths[index].1 = shard.regular_file_len(leaf)?;
            }
            Ok(())
        })?;
        Ok(lengths)
    }

    /// Unlink or move catalogued files with a single held pair per affected shard.
    /// The destination is process-local and deliberately not synced.
    pub(super) fn retire(
        &self,
        kind: LooseKind,
        ids: &[[u8; 32]],
        target: Option<&PrivateDirectory>,
        barrier: Option<&PublicationBarrier<'_>>,
    ) -> io::Result<(u64, u64)> {
        let (mut count, mut bytes) = (0, 0);
        self.visit_shards(kind, ids, barrier, |_, prefix, shard, indices| {
            let mut destination = None;
            let mut hex = [0; 62];
            for index in indices {
                let leaf = encode_name(&ids[index][1..], &mut hex);
                let Some(length) = shard.regular_file_len(leaf)? else {
                    continue;
                };
                if let Some(target) = target {
                    let destination = match &destination {
                        Some(destination) => destination,
                        None => destination.insert(target.provision_child(prefix, false)?),
                    };
                    shard.install_into(leaf, destination, leaf)?;
                } else {
                    shard.unlink(leaf)?;
                }
                count += 1;
                bytes += length;
            }
            Ok(())
        })?;
        Ok((count, bytes))
    }

    /// Open at most one source shard at a time. Before a durable settlement,
    /// sync what we observed, including a removal interrupted before its barrier.
    fn visit_shards(
        &self,
        kind: LooseKind,
        ids: &[[u8; 32]],
        barrier: Option<&PublicationBarrier<'_>>,
        mut visit: impl FnMut(
            u8,
            &OsStr,
            &PrivateDirectory,
            &mut dyn Iterator<Item = usize>,
        ) -> io::Result<()>,
    ) -> io::Result<()> {
        let Some(first) = ids.first() else {
            return Ok(());
        };
        if let Some(barrier) = barrier {
            barrier.check_private_directory(&self.root)?;
        }
        let Some(root) = self.open_kind(kind)? else {
            if let Some(barrier) = barrier {
                barrier.sync_private_directory(&self.root)?;
            }
            return Ok(());
        };
        if let Some(barrier) = barrier {
            barrier.check_private_directory(&root)?;
        }
        let mut shard = |prefix, indices: &mut dyn Iterator<Item = usize>| {
            let mut hex = [0; 2];
            let name = encode_name(&[prefix], &mut hex);
            // Bootstrap checks canonical spelling while listing; indexed work
            // uses the canonical slot without listing the root.
            #[cfg(test)]
            SHARD_WORK.with(|work| work.set((work.get().0 + 1, work.get().1)));
            if let Some(shard) = if_present(root.open_child(name))? {
                if let Some(barrier) = barrier {
                    barrier.check_private_directory(&shard)?;
                }
                visit(prefix, name, &shard, indices)?;
                if let Some(barrier) = barrier {
                    #[cfg(test)]
                    SHARD_WORK.with(|work| work.set((work.get().0, work.get().1 + 1)));
                    barrier.sync_private_directory(&shard)?;
                }
            }
            Ok::<_, io::Error>(())
        };
        let prefix = first[0];
        if ids.iter().all(|id| id[0] == prefix) {
            shard(prefix, &mut (0..ids.len()))?;
        } else {
            let mut groups: [Vec<usize>; 256] = std::array::from_fn(|_| Vec::new());
            for (index, id) in ids.iter().enumerate() {
                groups[usize::from(id[0])].push(index);
            }
            for (prefix, indices) in (0_u8..=255).zip(groups) {
                if !indices.is_empty() {
                    shard(prefix, &mut indices.into_iter())?;
                }
            }
        }
        if let Some(barrier) = barrier {
            // Replay previously visible enclosing links as well as shards.
            barrier.sync_private_directory(&root)?;
            barrier.sync_private_directory(&self.root)?;
        }
        Ok(())
    }

    /// Records the loose files in `catalog` as they are on disk: by one listing for a
    /// new index, else by settling only what a crash left pending. Temporary files of
    /// crashed writes go too. The caller holds the store's writer lock.
    pub(super) fn reconcile(
        &self,
        catalog: &mut PackedCatalog,
        durability: Durability,
    ) -> Result<(), CatalogError> {
        if !catalog.loose_recorded()? {
            let mut files = Vec::new();
            for kind in [LooseKind::Object, LooseKind::Content] {
                if let Some(root) = self.open_kind(kind)? {
                    list(&root, kind, &mut files)?;
                }
            }
            return catalog.record_loose(&files);
        }
        let pending = catalog.pending_loose()?;
        let mut ids = Vec::new();
        for kind in [LooseKind::Object, LooseKind::Content] {
            ids.clear();
            ids.extend(
                pending
                    .iter()
                    .filter_map(|&(k, id)| (k == kind).then_some(id)),
            );
            self.reconcile_kind(catalog, kind, &ids, durability, true)?;
        }
        Ok(())
    }

    /// Retry directory barriers before settling pending rows whose writer is done.
    pub(super) fn reconcile_kind(
        &self,
        catalog: &mut PackedCatalog,
        kind: LooseKind,
        ids: &[[u8; 32]],
        durability: Durability,
        remove_temporaries: bool,
    ) -> Result<(), CatalogError> {
        if ids.is_empty() {
            return Ok(());
        }
        let barrier = if durability == Durability::Durable {
            catalog.loose_namespace_barrier("store.packed-loose.reconcile")?
        } else {
            None
        };
        let settled = self.measure(kind, ids, barrier.as_ref(), remove_temporaries)?;
        if let Some(barrier) = barrier {
            barrier.finish()?.acknowledge();
        }
        catalog.settle_loose(kind, &settled)?;
        Ok(())
    }
}

pub(super) fn encode_name<'a>(bytes: &[u8], hex: &'a mut [u8]) -> &'a OsStr {
    hex::encode_to_slice(bytes, hex).expect("fixed-size hex buffer");
    OsStr::new(std::str::from_utf8(hex).expect("hex is ASCII"))
}

pub(super) fn if_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_lower_hex(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn canonical_decimal(number: &str) -> bool {
    !number.is_empty()
        && (number == "0" || !number.starts_with('0'))
        && number.bytes().all(|b| b.is_ascii_digit())
}

fn process_id(number: &str) -> bool {
    canonical_decimal(number) && number.parse::<u32>().is_ok()
}

/// Only recognize the names produced by the typed loose writers. In particular a
/// leading dot and `.tmp` suffix are not enough to establish ownership.
fn temporary_id(kind: LooseKind, prefix: u8, name: &str) -> Option<[u8; 32]> {
    let (digest, stamp) = name
        .strip_prefix('.')?
        .strip_suffix(".tmp")?
        .split_once('.')?;
    if digest.len() != 64 || !is_lower_hex(digest.as_bytes()) {
        return None;
    }
    let writer_stamp = match kind {
        // LooseObjectStore uses the PID and a process-local sequence.
        LooseKind::Object => stamp.split_once('.').is_some_and(|(pid, sequence)| {
            process_id(pid) && canonical_decimal(sequence) && sequence.parse::<u64>().is_ok()
        }),
        // ContentStore uses a simple UUID; old writes used just the PID.
        LooseKind::Content => {
            let bytes = stamp.as_bytes();
            process_id(stamp)
                || (bytes.len() == 32
                    && bytes[12] == b'4'
                    && matches!(bytes[16], b'8' | b'9' | b'a' | b'b')
                    && is_lower_hex(bytes))
        }
    };
    let mut id = [0_u8; 32];
    if !writer_stamp || hex::decode_to_slice(digest, &mut id).is_err() || id[0] != prefix {
        return None;
    }
    Some(id)
}

/// Visit regular UTF-8 leaves in one flat shard scan; never descend into them.
fn scan_shard(
    shard: &PrivateDirectory,
    mut visit: impl FnMut(&OsStr, &str) -> io::Result<()>,
) -> io::Result<()> {
    #[cfg(test)]
    WORK.with(|work| {
        let (scans, entries) = work.get();
        work.set((scans + 1, entries));
    });
    shard.names(|name, _, is_file| {
        #[cfg(test)]
        WORK.with(|work| {
            let (scans, entries) = work.get();
            work.set((scans, entries + 1));
        });
        let Some(text) = name.to_str().filter(|_| is_file) else {
            return Ok(());
        };
        visit(name, text)
    })
}

/// The canonical shard prefix of a typed loose file.
pub(super) fn loose_prefix(shard: &OsStr) -> Option<u8> {
    let text = shard.to_str()?;
    (text.len() == 2 && is_lower_hex(text.as_bytes()))
        .then(|| u8::from_str_radix(text, 16).expect("validated lowercase hex"))
}

pub(super) fn loose_id(prefix: u8, text: &str) -> Option<[u8; 32]> {
    if text.len() != 62 || !is_lower_hex(text.as_bytes()) {
        return None;
    }
    let mut id = [0; 32];
    id[0] = prefix;
    hex::decode_to_slice(text, &mut id[1..]).expect("validated lowercase hex");
    Some(id)
}

fn visit_loose_shards(
    root: &PrivateDirectory,
    mut visit: impl FnMut(u8, &PrivateDirectory) -> io::Result<()>,
) -> io::Result<()> {
    root.names(|name, is_dir, _| {
        let Some(prefix) = is_dir.then(|| loose_prefix(name)).flatten() else {
            return Ok(());
        };
        let Some(shard) = if_present(root.open_child(name))? else {
            return Ok(());
        };
        visit(prefix, &shard)
    })
}

/// Appends every loose file under the typed root, removing its writer temporaries.
fn list(
    root: &PrivateDirectory,
    kind: LooseKind,
    files: &mut Vec<(LooseKind, [u8; 32], u64)>,
) -> io::Result<()> {
    visit_loose_shards(root, |prefix, shard| {
        scan_shard(shard, |name, text| {
            if temporary_id(kind, prefix, text).is_some() {
                if_present(shard.unlink(name))?;
            } else if let Some(id) = loose_id(prefix, text)
                && let Some(length) = shard.regular_file_len(name)?
            {
                files.push((kind, id, length));
            }
            Ok(())
        })
    })
}

#[cfg(test)]
thread_local! {
    static SHARD_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    static WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
mod tests {
    use super::super::catalog::DEFAULT_ACTIVE_TARGET_BYTES;
    use super::*;
    use crate::Durability;
    use std::fs;

    #[test]
    fn bootstrap_only_cleans_writer_temporaries_in_valid_typed_shards() {
        let fixture = tempfile::tempdir().unwrap();
        let loose = LooseDirectories::of(fixture.path()).unwrap();
        let mut catalog = PackedCatalog::create_test(
            fixture.path().join("packed"),
            Durability::Deferred,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        let id = [0xab; 32];
        let object = loose.path(LooseKind::Object, &id);
        let content = loose.path(LooseKind::Content, &id);
        for path in [&object, &content] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"loose").unwrap();
        }
        let object_tmp = object.with_file_name(format!(".{}.4242.0.tmp", hex::encode(id)));
        let content_tmp = content.with_file_name(format!(
            ".{}.0123456789ab4def8123456789abcdef.tmp",
            hex::encode(id)
        ));
        // Older content writers used only the process ID.
        let content_pid_tmp = content.with_file_name(format!(".{}.4242.tmp", hex::encode(id)));
        let unrelated = [
            object.with_file_name(".unrelated.tmp"),
            object.with_file_name(format!(".{}.notes.tmp", hex::encode(id))),
            object.with_file_name(format!(".{}.4242.tmp", hex::encode(id))),
            content.with_file_name(format!(".{}.4242.0.tmp", hex::encode(id))),
            content.with_file_name(format!(
                ".{}.0123456789ab4def0123456789abcdef.tmp",
                hex::encode(id)
            )),
            object.with_file_name(format!(".{}.4242.0.tmp", hex::encode([0xcd; 32]))),
            loose
                .objects
                .join("CD")
                .join(format!(".{}.4242.0.tmp", hex::encode([0xcd; 32]))),
            loose
                .objects
                .join("zz")
                .join(object_tmp.file_name().unwrap()),
            loose
                .objects
                .join("abc")
                .join(object_tmp.file_name().unwrap()),
        ];
        for path in unrelated
            .iter()
            .chain([&object_tmp, &content_tmp, &content_pid_tmp])
        {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"partial").unwrap();
        }

        loose.reconcile(&mut catalog, Durability::Deferred).unwrap();
        for path in unrelated {
            assert_eq!(fs::read(path).unwrap(), b"partial");
        }
        for path in [object_tmp, content_tmp, content_pid_tmp] {
            assert!(!path.exists());
        }
        assert_eq!(catalog.loose_ids(LooseKind::Object).unwrap(), [id]);
        assert_eq!(catalog.loose_ids(LooseKind::Content).unwrap(), [id]);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn reconcile_refuses_linked_typed_root_and_pending_shard() {
        use std::os::unix::fs::symlink;

        let fixture = tempfile::tempdir().unwrap();
        let loose = LooseDirectories::of(fixture.path()).unwrap();
        let mut catalog = PackedCatalog::create_test(
            fixture.path().join("packed"),
            Durability::Deferred,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        let id = [0xab; 32];
        let outside = fixture.path().join("outside");
        let outside_shard = outside.join("ab");
        fs::create_dir_all(&outside_shard).unwrap();
        let temporary = outside_shard.join(format!(".{}.4242.0.tmp", hex::encode(id)));
        fs::write(&temporary, b"keep").unwrap();
        fs::write(outside_shard.join(&hex::encode(id)[2..]), b"keep").unwrap();
        symlink(&outside, &loose.objects).unwrap();

        assert!(loose.reconcile(&mut catalog, Durability::Deferred).is_err());
        assert_eq!(fs::read(&temporary).unwrap(), b"keep");
        assert!(!catalog.loose_recorded().unwrap());

        fs::remove_file(&loose.objects).unwrap();
        fs::create_dir(&loose.objects).unwrap();
        let shard = loose.objects.join("ab");
        symlink(&outside_shard, &shard).unwrap();
        loose.reconcile(&mut catalog, Durability::Deferred).unwrap();
        assert_eq!(fs::read(&temporary).unwrap(), b"keep");
        assert!(catalog.loose_ids(LooseKind::Object).unwrap().is_empty());

        let mut admission = catalog.admit_loose_batch().unwrap();
        catalog
            .intend_loose_writes(LooseKind::Object, &[id], &mut admission)
            .unwrap();
        assert!(loose.reconcile(&mut catalog, Durability::Deferred).is_err());
        assert_eq!(fs::read(&temporary).unwrap(), b"keep");
        assert_eq!(catalog.pending_loose().unwrap(), [(LooseKind::Object, id)]);

        // A nonregular final leaf must not settle by following its referent either.
        fs::remove_file(&shard).unwrap();
        fs::create_dir(&shard).unwrap();
        let leaf = loose.path(LooseKind::Object, &id);
        symlink(&temporary, &leaf).unwrap();
        let linked_temp = shard.join(temporary.file_name().unwrap());
        symlink(&temporary, &linked_temp).unwrap();
        assert!(loose.reconcile(&mut catalog, Durability::Deferred).is_err());
        assert!(loose.lengths(LooseKind::Object, &[id]).is_err());
        assert_eq!(fs::read_link(&linked_temp).unwrap(), temporary);
        assert_eq!(fs::read(&temporary).unwrap(), b"keep");
        assert_eq!(catalog.pending_loose().unwrap(), [(LooseKind::Object, id)]);
    }

    #[test]
    fn content_retirement_reuses_shards_and_barriers_even_on_absent_replay() {
        let fixture = tempfile::tempdir().unwrap();
        let loose = LooseDirectories::of(fixture.path()).unwrap();
        let mut ids = Vec::new();
        // Interleave shards so reusing a handle cannot depend on sorted input.
        for index in 0_u16..4096 {
            let mut id = [0; 32];
            id[0] = (index % 4) as u8;
            id[1..3].copy_from_slice(&index.to_le_bytes());
            let path = loose.path(LooseKind::Content, &id);
            if index < 4 {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            fs::write(&path, b"content").unwrap();
            ids.push(id);
        }
        let file = fs::File::create(fixture.path().join("witness")).unwrap();
        for expected in [(4096, 4096 * 7), (0, 0)] {
            let barrier = PublicationBarrier::new("test.loose-retirement", &file).unwrap();
            SHARD_WORK.with(|work| work.set((0, 0)));
            assert_eq!(
                loose
                    .retire(LooseKind::Content, &ids, None, Some(&barrier))
                    .unwrap(),
                expected
            );
            assert_eq!(SHARD_WORK.with(std::cell::Cell::get), (4, 4));
        }
        assert!(
            loose
                .lengths(LooseKind::Content, &ids)
                .unwrap()
                .into_iter()
                .all(|(_, size)| size.is_none())
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn durable_reconcile_refuses_a_witness_on_the_wrong_volume() {
        let store = tempfile::tempdir().unwrap();
        let foreign = std::env::var_os("WHEAT_TEST_OTHER_VOLUME");
        #[cfg(target_os = "linux")]
        let foreign = foreign.or_else(|| Some("/dev/shm".into()));
        let Some(foreign) = foreign else { return };
        let foreign = tempfile::tempdir_in(foreign).unwrap();
        let loose = LooseDirectories::of(foreign.path()).unwrap();
        let mut catalog = PackedCatalog::create_test(
            store.path().join("packed"),
            Durability::Durable,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        // Bootstrap only, then leave a pending row naming an absent kind root.
        loose.reconcile(&mut catalog, Durability::Durable).unwrap();
        let id = [0x45; 32];
        let mut admission = catalog.admit_loose_batch().unwrap();
        catalog
            .intend_loose_writes(LooseKind::Content, &[id], &mut admission)
            .unwrap();
        assert!(loose.reconcile(&mut catalog, Durability::Durable).is_err());
        assert_eq!(catalog.pending_loose().unwrap(), [(LooseKind::Content, id)]);
    }

    #[test]
    fn indexed_reconcile_scans_each_affected_shard_once() {
        let fixture = tempfile::tempdir().unwrap();
        let loose = LooseDirectories::of(fixture.path()).unwrap();
        let mut catalog = PackedCatalog::create_test(
            fixture.path().join("packed"),
            Durability::Deferred,
            DEFAULT_ACTIVE_TARGET_BYTES,
        )
        .unwrap();
        loose.reconcile(&mut catalog, Durability::Deferred).unwrap();

        const PER_SHARD: usize = 128;
        let mut pending = Vec::new();
        let mut installed = Vec::new();
        for prefix in [0x12, 0xab] {
            for n in 0..PER_SHARD as u8 {
                let mut id = [prefix; 32];
                id[1] = n;
                let path = loose.path(LooseKind::Object, &id);
                if n == 0 {
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                }
                fs::write(
                    path.with_file_name(format!(".{}.123.0.tmp", hex::encode(id))),
                    b"partial",
                )
                .unwrap();
                pending.push(id);
                if n % 2 == 0 {
                    fs::write(&path, b"data").unwrap();
                    installed.push(id);
                }
            }
        }
        pending.push([0xff; 32]); // The shard itself is missing.
        let mut admission = catalog.admit_loose_batch().unwrap();
        catalog
            .intend_loose_writes(LooseKind::Object, &pending, &mut admission)
            .unwrap();

        let mut unindexed = [0x12; 32];
        unindexed[1] = 0xfe;
        let unindexed_path = loose.path(LooseKind::Object, &unindexed);
        let unindexed_tmp =
            unindexed_path.with_file_name(format!(".{}.123.0.tmp", hex::encode(unindexed)));
        let malformed_tmp =
            unindexed_path.with_file_name(format!(".{}.notes.tmp", hex::encode(pending[0])));
        for path in [&unindexed_path, &unindexed_tmp, &malformed_tmp] {
            fs::write(path, b"keep").unwrap();
        }
        let untouched = [0x34; 32];
        let untouched_path = loose.path(LooseKind::Object, &untouched);
        fs::create_dir(untouched_path.parent().unwrap()).unwrap();
        for n in 0..PER_SHARD {
            fs::write(
                untouched_path.with_file_name(format!(".{}.123.{n}.tmp", hex::encode(untouched))),
                b"keep",
            )
            .unwrap();
        }

        WORK.set((0, 0));
        let present = pending[PER_SHARD];
        let absent = pending[1];
        let missing_shard = *pending.last().unwrap();
        assert_eq!(
            loose
                .lengths(
                    LooseKind::Object,
                    &[present, absent, missing_shard, present]
                )
                .unwrap(),
            [
                (present, Some(4)),
                (absent, None),
                (missing_shard, None),
                (present, Some(4))
            ]
        );
        assert_eq!(WORK.get(), (0, 0));

        loose.reconcile(&mut catalog, Durability::Deferred).unwrap();
        assert_eq!(WORK.get(), (2, 3 * PER_SHARD + 3));
        let mut indexed = catalog.loose_ids(LooseKind::Object).unwrap();
        indexed.sort_unstable();
        assert_eq!(indexed, installed);
        assert_eq!(catalog.loose_bytes().unwrap().objects, 4 * PER_SHARD as u64);
        assert!(catalog.pending_loose().unwrap().is_empty());
        for id in &pending[..2 * PER_SHARD] {
            let path = loose.path(LooseKind::Object, id);
            assert!(
                !path
                    .with_file_name(format!(".{}.123.0.tmp", hex::encode(id)))
                    .exists()
            );
        }
        for path in [unindexed_path, unindexed_tmp, malformed_tmp] {
            assert_eq!(fs::read(path).unwrap(), b"keep");
        }
        assert_eq!(
            fs::read_dir(untouched_path.parent().unwrap())
                .unwrap()
                .count(),
            PER_SHARD
        );
        WORK.set((0, 0));
        loose.reconcile(&mut catalog, Durability::Deferred).unwrap();
        assert_eq!(WORK.get(), (0, 0));
    }
}
