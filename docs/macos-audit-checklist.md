# Wheat macOS CLI audit checklist

Reviewed commit `2cb2647` · 2026-12-22 UTC

**Hold enabling the macOS CLI at this commit.** Track every operation that
acknowledges a durable change or discards recovery evidence, alongside the
filesystem calls that implement it. The packed catalog provides a model for this.
The logical repository head, workspace pins, rewrite intent, and successful
loose-content writes still have separate paths that return after directory
`fsync`.

**Gate** means the requirement must hold before enabling the CLI.
**Documentable limit** means the restriction is acceptable if the release states
it and operations outside that support boundary fail accurately. **Not
applicable** means this revision does not rely on the mechanism.

The status column uses **open**, **check exists**, or **closed**, followed by the
commit at which that status was assessed. **Check exists** means there is
substantial mechanical evidence and the residual coverage limits are stated in
the row. Record the closing commit and its evidence before marking a gate
**closed**. Paths below are relative to the Wheat repository root.

**Initial tally** — 17 gate classes, of which 15 are open and two have an existing
check. Five classes are documentable limits and one is not applicable.

## Durability and recovery

| ID | Verdict | Status / commit | Requirement, mechanical evidence and remaining sites |
| --- | --- | --- | --- |
| D1 | Gate | open · `2cb2647` | **Durable acknowledgement.** After syncing changed file data and every affected directory, complete a device flush through a retained regular file on the affected volume before acknowledging a durable operation. Packed `catalog.head` does this explicitly. Confirmed directory-only final barriers remain in logical `repository.head` and its receipts, `store.meta`, `workspace.meta`, `remote.meta`, registry pin create/replace and unchanged-pin retry, rewrite intent, and successful loose-content install and retry. Store-local and global config writes have the same shape and belong in the inventory if their success promises durability. The current matrices test selected directory failures and can pass without a terminal device-flush event. See `crates/wheat-store/src/packed/catalog.rs:3953`, `crates/wheat-store/src/publication.rs:247`, `crates/wheat-client/src/workspace_metadata.rs:453`, `crates/wheat-client/src/remote_config.rs:153`, `crates/wheat-client/src/workspace_registry.rs:345`, `crates/wheat-client/src/rewrite_transaction.rs:399`, `crates/wheat-store/src/content_store.rs:683` and `crates/wheat-client/src/authoring_metadata.rs:484`. |
| D2 | Gate | open · `2cb2647` | **Directories and volumes.** Sync every modified namespace, including newly created ancestors and both parents of a rename, and use a witness on each volume whose state the next phase relies on. Repository staging syncs destination and source parents and retains a regular-file witness. Initial `.wheat` creation syncs the workspace root separately, so that sync must precede the final witness flush. Authoring and rewrite can involve an external store and several workspace devices. A cut after head publication must leave durable workspace intent and pins sufficient for recovery. Test on separate devices, where flushing the store cannot incidentally flush the workspace. See `crates/wheat-store/src/repository_directory.rs:508`, `crates/wheat-client/src/workspace_metadata.rs:382`, `crates/wheat-client/src/authoring.rs:238` and `crates/wheat-client/src/rewrite_transaction.rs:244`. |
| D3 | Gate | open · `2cb2647` | **Atomic visibility and staged payloads.** Close or quiesce staged writers, validate and durably sync the payload, then publish with an atomic same-filesystem operation whose success has a defined retry. Atomic Git import and network install follow this sequence, with deferred durability confined to private staging. Submodule checkout has a held stage and atomic publish, with no equivalent tree sync before publication and only a destination-directory sync afterward. Define and test that checkout as a reconstructible, interruption-tolerant result, or give it the full durable-install sequence. Include both vacant and empty-exchange destinations. See `crates/wheat-store/src/durability.rs:29`, `crates/wheat-git/src/staged_import/atomic.rs:315`, `crates/wheat-store/src/network_import.rs:354` and `crates/wheat-client/src/submodules.rs:282`. |
| D4 | Gate | open · `2cb2647` | **Intent, backing data and authority order.** Persist the recovery intent and everything it references before mutating live state, and persist replacement data before an authoritative head, ref, name, or pin can select it. The packed catalog writes an intent and establishes the head barrier before retirement. Materialization journals its plan before live work. Outstanding paths include the logical head and rewrite sequence, SQLite loose intents, and fork publication across the new head directory and public name. Distinguish a phase-local success from the later operation acknowledgement. A later flush can cover an earlier directory sync when it runs on the same volume and no irreversible action intervenes. See `crates/wheat-store/src/packed/catalog.rs:2618`, `crates/wheat-client/src/materialization.rs:1861` and `crates/wheat-store/src/repositories_directory.rs:249`. |
| D5 | Gate | open · `2cb2647` | **Retry after visible but unsynced publication.** A post-rename or post-commit error must leave replayable state, and a retry that observes the requested value must finish any missing barrier before returning success. Packed recovery now establishes the selected-head barrier independently of the clean-session hint. The logical head's `initialize` accepts the already-visible matching head, and ordinary CAS can report stale after its own rename took effect. Cover same-operation and new-process retry for heads and receipts, metadata, pins, loose adoption, and installed stages. Expose a committed-but-unsynced result wherever the caller needs to distinguish it. See `crates/wheat-store/src/packed/catalog.rs:1072`, `crates/wheat-store/src/publication.rs:214`, `crates/wheat-store/src/publication.rs:308` and `crates/wheat-client/src/workspace_metadata.rs:463`. |
| D6 | Gate | open · `2cb2647` | **Retirement and repeated recovery.** Retire old payload only after the new authority is durable, and retain every recovery or ownership record until all states that depend on it are gone or can be safely replayed. Materialization's journal unlink barrier is a good example. Packed rollback, returned-error cleanup, and single-sweep reader transfer have focused tests. Include rewrite journal unlink, removal of workspace pins and names, and loose settlement in the same matrix. The successful loose path settles after shard `fsync`, while its recovered error path requests a device flush. An intentionally harmless orphan is acceptable if it cannot be mistaken for authoritative data and cleanup stays bounded. See `crates/wheat-client/src/materialization.rs:2993`, `crates/wheat-client/src/rewrite_transaction.rs:244`, `crates/wheat-client/src/workspace_registry.rs:392`, `crates/wheat-store/src/repositories_directory.rs:356`, `crates/wheat-store/src/packed/store.rs:234` and `crates/wheat-store/src/packed/loose_index.rs:70`. |
| D7 | Gate | open · `2cb2647` | **SQLite persistence policy.** Every SQLite row that authorizes a subsequent write, deletion, or acknowledged resume point needs a demonstrated Darwin persistence boundary or a proof that it can be reconstructed safely. The durable Git journal sets `synchronous=FULL`. The packed locator normally uses `NORMAL` and temporarily switches to `FULL` for loose intents. Finished content-GC marks sync the mark payload before writing the terminal SQLite row. There are no `fullfsync` or `checkpoint_fullfsync` setters in this revision. `synchronous=FULL` governs when SQLite calls its VFS and does not itself select Darwin `F_FULLFSYNC`. Verify WAL creation, commit and checkpoint boundaries using the actual bundled VFS and the ordering against external files. A stat, frontier, path-history, conflict or locator cache can stay cheap where rebuilding it is safe. The locator's pending rows require their own answer. See `crates/wheat-git/src/journal.rs:194`, `crates/wheat-store/src/packed/catalog.rs:3238`, `crates/wheat-store/src/packed/loose_index.rs:81` and `crates/wheat-store/src/content_gc.rs:333`. [SQLite sync flags](https://www.sqlite.org/c3ref/c_sync_dataonly.html) · [SQLite pragmas](https://www.sqlite.org/pragma.html#pragma_fullfsync) |
| D8 | Gate | open · `2cb2647` | **Failure outcomes and sequences.** At every persistent state change, a short operation, an error before or after a side effect, and a second failure during recovery must preserve a valid next state or fail closed with evidence intact. The hooks exercise normal unwinding and the process-exit suite exercises abrupt death. The returned-error sweeps inject one generic error at annotated occurrences on selected paths. They do not cover partial writes, all truncates, SQLite VFS internals, close-time errors, or a second failure during cleanup. Check `ENOSPC`, `EDQUOT`, `EIO`, interruption, short writes, and delayed errors at write, sync or checkpoint, especially after replacing an old value. Active-log `set_len` and the logical-head, registry and rewrite paths belong in that matrix. No full-disk or quota result was measured for this review. See `crates/wheat-store/src/publication_fault.rs:33`, `crates/wheat-store/src/packed/active.rs:389` and `docs/private-store-trace.md:257`. |
| D9 | Documentable limit | check exists · `2cb2647` | **Ordering barriers, hardware and safe batching.** Use `F_BARRIERFSYNC` only where I/O ordering suffices, and retain a successful `F_FULLFSYNC` boundary where Wheat promises durable acknowledgement. Apple describes these as distinct operations. Software fault tests can prove when Wheat requests each barrier and how failures propagate. Device persistence still depends on the filesystem and hardware. The append trace already explains nearly all sync calls as separate acknowledged frames. Any optimisation must batch work before acknowledgement or reuse an already established barrier. See `crates/wheat-store/src/durability.rs:112` and `crates/wheat-store/src/packed/active.rs:281`. [Apple storage guidance](https://developer.apple.com/videos/play/wwdc2019/419/) |

## Authority, locks and identity

| ID | Verdict | Status / commit | Requirement, mechanical evidence and remaining sites |
| --- | --- | --- | --- |
| A1 | Gate | open · `2cb2647` | **One authority root for an operation.** Lock, read, authenticate, mutate and retire under the same held root, and do not let a coherent replacement pathname supply a different authority. Packed catalog, selected generations and live loose reads now have root-move regressions. Trace the same rule across logical head and physical store, rewrite guard and registry, network ownership, and recovery in another process. Rewrite recovery still receives a `LocalRepository`, reads `repository.heads`, and separately uses a pathname-backed registry. Show that each handoff belongs to the held store or is an explicitly checked cooperative dependency. See `crates/wheat-store/src/packed/catalog_publication_tests.rs:168`, `crates/wheat-store/src/publication.rs:130` and `crates/wheat-client/src/rewrite_transaction.rs:202`. |
| A2 | Gate | open · `2cb2647` | **Lock identity, lifetime and ordering.** Cooperating writers must use the same stable lock inode and protocol, keep it for the full critical section, and release it predictably across close, exec and process death. Wheat's file locks use Rust's Unix file-lock API, which maps to `flock`. SQLite has its own POSIX record-lock lifecycle. Its no-follow entry checks deliberately avoid opening and closing an extra database descriptor. Existing two-process contention and import name-gate tests cover specific callers. Add a native contract for distinct opens versus duplicated handles, child exec and close-on-exec, a killed holder, same-volume name aliases, and lock acquisition during import publication and multi-workspace rewrite. Check that recovery never unlinks an inode used as a stable lock. See `crates/wheat-client/src/sys/verified_path.rs:67`, `crates/wheat-store/src/repositories_directory.rs:386` and `crates/wheat-client/src/rewrite_transaction.rs:162`. [Rust file-lock API](https://github.com/rust-lang/rust/blob/main/library/std/src/fs.rs) · [Darwin flock](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/flock.2.html) |
| A3 | Gate | open · `2cb2647` | **Authority vs cache and wall clock.** A cache, marker, path stamp, or clock reading may save work only when it cannot certify stale data for destructive decisions or suppress an error. The stat cache uses size, inode, device, mode, mtime and ctime, with a filesystem-clock check when recording. The content-generation validation shortcut uses length and mtime and can bypass revalidation before retiring stale generations. That requires immutable selected shard files throughout their authority lifetime. Test replacements, restored timestamps, same-size edits within one timestamp tick, clock steps and mount changes. Exercise `status` as well as a mutation that reauthenticates the bytes. No stale-answer race was reproduced here. See `crates/wheat-client/src/stat_cache.rs:110`, `crates/wheat-client/src/workspace_scan.rs:235` and `crates/wheat-store/src/packed/store.rs:1107`. |
| A4 | Gate | open · `2cb2647` | **Immutable readers, mappings and true absence.** Replace immutable files by publishing a new inode, keep old reader backing alive, and propagate an incomplete read or lookup as uncertainty. Vendored Git tests cover missing index with retained pack, slot reuse and MIDX replacement. Those tests do not prove mappings survive in-place truncation. Check which Wheat or Git-maintenance paths can write a mapped inode and which serialize with import. Test legal concurrent repack by replacement and fail-closed handling of loss of the source. In-place truncation by unrelated maintenance and out-of-band workspace writes remain outside the cooperative contract. See `vendor/gix-pack-0.74.2/src/lib.rs:67`, `crates/wheat-git/tests/odb_inventory_faults.rs` and `docs/design/workspace-name-equivalence.md`. |
| A5 | Documentable limit for this CLI gate only | closed · `109d714` | **Reader pins over repeated retirement.** `an_original_pin_reads_a_loose_object_retired_after_many_sweeps` keeps the original pin alive across 100 sweeps, reads a loose object retired by the last one, verifies a new pin cannot see it, and counts retained files and descriptor ownership. The retained suffix is reclaimed when older pins drop; the server still has no absolute fetch-pin lifetime or retained-byte limit. See [the maintenance design](design/wheat-network-maintenance.md#performance). |· `2cb2647` | **Reader pins over repeated retirement.** A fetch pin must preserve any object it could read at acquisition for the full fetch lifetime. The previous repair transfers reader handles before fallible cleanup in one sweep. A pin can still miss a loose object kept in the first sweep and retired in a second, which stores the object under the next epoch. That is a known shared-server correctness defect. Keep server fetch overlapping multiple sweeps outside this release verdict and treat it as a blocker for any guarantee that includes that sequence. See `crates/wheat-store/src/packed/sweep.rs:97`, `crates/wheat-store/src/structure_gc.rs:166` and `crates/wheat-server/src/fetch.rs:38`. |
| A6 | Documentable limit, with checked entry a gate | check exists · `2cb2647` | **Path-only dependencies.** A path-only dependency must receive the verified directory or a held cwd, only known inputs and outputs, and a documented stability obligation for its entire lifetime. The guard and trace cover checked Git stage/projection and SQLite VFS handoffs. A stable path at entry cannot prove future WAL/SHM lookup stability, rule out ABA replacement, or constrain trusted Git configuration and helpers. Inventory the dependency closures, including SQLite `-journal`, `-wal`, `-shm` and temporary files, Git child processes, `/private` aliases, and paths too long for `F_GETPATH`. Require an error if the handoff cannot be verified. See `crates/wheat-client/src/sys/verified_path.rs:13`, `crates/wheat-git/src/journal.rs:747` and `docs/design/workspace-name-equivalence.md`. |

## Workspace namespace and filesystem support

| ID | Verdict | Status / commit | Requirement, mechanical evidence and remaining sites |
| --- | --- | --- | --- |
| N1 | Gate | check exists · `2cb2647` | **Component-by-component containment.** Resolve untrusted components one at a time against held directories and validate all leaf operands before operating on them. Darwin `O_NOFOLLOW` covers the final component of an open, so a multi-component string requires a walk or an equally strong primitive. Audit the boundary between a trusted caller-selected root, where system aliases such as `/private` may be legitimate, and Wheat-owned descendants. Selected regressions and the partial source guard cover this boundary. Test final and intermediate links, trailing slash and `/.`, moved parents, mount boundaries, and errors from undecodable or overlong inputs. `O_SYMLINK` is unnecessary for the present design, which reads link values separately. See `crates/wheat-client/src/sys.rs:433`. [Darwin VFS source](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/vfs/vfs_vnops.c) |
| N2 | Gate | open · `2cb2647` | **Leaf types, hard links and exact preimages.** Before write, truncate or cleanup, authenticate the actual leaf and its permitted type and keep private mutable files single-link. A tracked symlink contributes its link value, a FIFO or device must fail without blocking, and two hard-linked names are still distinct namespace entries. Existing writer, lock and workspace fixtures cover representative leaves. Add a cross-command contract for private leaf opens, observed preimages and swap cleanup. The guarantee under cooperative writers is to preserve unexpected entries, or leave authenticated debris and return an error. See `crates/wheat-client/src/workspace_files.rs:463`, `crates/wheat-store/src/directory_fs.rs:1193` and `crates/wheat-client/src/submodules.rs:365`. |
| N3 | Gate | check exists · `2cb2647` | **Native name equivalence and spellings.** Validate the actual parent namespace, including retained siblings, protected names and file/directory boundaries, and authenticate the stored spelling by enumeration before advancing state. Both APFS variants can be normalization-insensitive. The current model probes native behavior, rejects unmatched mount policies, exercises retained and mixed shapes, and asserts pin behavior on refusal and success. Cover the same rule for every persistent user-derived key, including repository names, name locks, projections and workspace registration paths. Existing import tests check aliased lock identities. Also cover case-sensitive APFS Unicode aliases, directory respelling refusal, manual adoption, and native length or encoding rejection before intent. See `crates/wheat-client/src/workspace_names.rs:65`, `crates/wheat-client/src/workspace_names.rs:242`, `crates/wheat-cli/tests/workspace_name_equivalence_model.rs` and `crates/wheat-store/src/network_import.rs:425`. [Apple APFS filename semantics](https://developer.apple.com/library/archive/documentation/FileManagement/Conceptual/APFS_Guide/FAQ/FAQ.html) |
| N4 | Gate | open · `2cb2647` | **Rename modes and cross-volume behaviour.** An operation that requires exclusive install, swap or exact respelling must use the native atomic primitive, and refuse a cross-volume rename while preserving the old namespace and pin. Darwin uses `renameatx_np` with `RENAME_EXCL` or `RENAME_SWAP`. Workspace probing rejects mixed mounts, and submodule publication documents `EXDEV` without copy fallback. Add a real mounted-volume case for submodule, nested workspace targets, and stages so the test exercises the actual filesystem refusal. An external store can live on a different volume when the protocol uses separate publications with explicit ordering. See `crates/wheat-client/src/sys.rs:597`, `crates/wheat-client/src/submodules.rs:297` and `docs/design/workspace-name-equivalence.md`. |
| N5 | Documentable limit, with safe error handling a gate | open · `2cb2647` | **Versions, mounts, sleep and removal.** Scope the initial release to verified local APFS layouts and require unsupported, read-only, lost or replaced volumes to fail without certifying absence or consuming evidence. The name-policy backend already rejects non-APFS. There is no equivalent end-to-end capability evidence here for all entry points with an external store. Include unsupported atomic rename or flush, `EROFS`, sleep/wake with a live lock, volume disappearance and a replacement at the same mount pathname. An I/O failure on supported local APFS must preserve recovery state. SMB/NFS, cloud-managed or concurrently synced control directories, and unsupported removable-media filesystems can stay outside the contract. SQLite WAL is an independent reason to exclude network filesystems. See `crates/wheat-client/src/sys.rs:299`. [SQLite WAL support boundary](https://www.sqlite.org/wal.html) |
| N6 | Documentable limit if explicit | open · `2cb2647` | **Metadata and sparse files.** Define exactly which file properties Wheat preserves and ensure a successful read or install preserves the versioned data fork, executable kind and link value. The current regular-file capture reads bytes and executable mode, and repository copying uses byte streams. The review found no general round-trip contract for resource forks, xattrs, ACLs, Finder flags, ownership, timestamps, hard-link topology or sparse allocation layout. Document that replacing a tracked leaf can discard unversioned metadata. If the product promises to preserve those user bytes, test or refuse such a replacement before mutation. Add a sparse logical-size case so a hole cannot evade byte limits or surprise a checked copy that allocates the holes. See `crates/wheat-client/src/workspace_files.rs:480` and `crates/wheat-store/src/repository_directory.rs:255`. [Apple filesystem overview](https://developer.apple.com/documentation/technologyoverviews/files-and-directories) |
| N7 | Not applicable to the current held publication path | closed · `2cb2647` | **Clone and platform-specific copy APIs.** Any future `clonefile`, `copyfile` or accelerated copy must preserve the existing source identity, destination exclusivity, error and durability contract. The audited store-copy path uses a byte stream and has no explicit dependency on those APIs. An APFS clone by itself supplies neither the persistence guarantee nor the metadata policy. See `crates/wheat-store/src/repository_directory.rs:255`. |
| N8 | Gate | open · `2cb2647` | **Descriptor exhaustion and bounded work.** Descriptor use must stay bounded with depth, width, concurrency and helper processes, and exhaustion or short directory reads must propagate as errors. Native evidence already covers 600-commit import at 256 descriptors and deep bundle import at 64. The stage walker is bounded and the vendored ODB has typed-error coverage. Extend the contract to status, materialization, repack, recovery, SQLite sidecars and Git child startup with inherited descriptors already in use. Assert results and maximum opens instead of elapsed time. Also check path-length and entry-count ceilings with large directories and foreign entries. See `crates/wheat-store/src/durability.rs:81`, `docs/private-store-trace.md:279` and `crates/wheat-store/tests/network_import.rs:1052`. |

## Candidate progress (gate not closed)

| Classes | Covered transitions | Focused evidence and pending scope |
| --- | --- | --- |
| D1, D2, D4, D5, D8 | Prepared metadata, logical heads/receipts, and workspace intent before a head CAS | `016ad56`, `26f86fd`, `37f2ca0`: both APFS layouts and Linux; label move also checks separate-volume order. Enclosing setup links and aggregate operation coverage are pending. |
| D1, D4–D6, D8 | Materialization journal and target retry; registry publish, equality and removal | `6db6e0b`, `0a1b0d0`: both APFS layouts and Linux; child-ancestor replay and detachment are separate open rows. |
| D1, D4–D6, D8 | Rewrite intent publication and retirement (inventory A10/A11) | Red `4c6c5af0203a`; Linux `5300f7071abc` and APFS `4a91351682d8`. Returned directory/device cuts exercise both ends and retry of a visible retirement. Whole-operation native replay and compound-error coverage remain open. |
| D2, D6, D8 | Workspace detachment before independent registry pin removal (A09/N16) | Red `2d08732ac978`; Linux `9a2621ac88f3` and APFS `668a08e23a30`, 9/9 each. Any local barrier failure prevents pin removal; an uncertain detachment may conservatively leave a stale pin. |
| D1, D2, D5, D8 | Checked adoption of an existing store identity before local clone (A04) | Linux `9ee138883aba` and each APFS layout `780e44831aa0` passed 4/4. Inspection stays read-only. Local clone reflushes the exact held `store.meta` and its same-volume ancestors before publishing a workspace, not an unrelated observed inode. |
| D1, D2, D5, D8 | First workspace and owned store root enclosing links (N01/N02) | Red `f1f0f1facb28`; 26/26 in Linux `81d3ad0ffda9` and both APFS layouts `808bd1d3f35c`. Held same-volume walk covers visible but previously unsynced setup links; separately placed workspace and store retain independent witnesses. |
| D1, D2, D5, D6, D8 | Loose-content leaf and successful packed batch settlement (A28/N18 and part of A45) | Red `3fa97198aab1`; 36/36 in Linux `0fb091112b53` and each APFS layout `5b06a86af069`. Failed terminal seal leaves pending rows; same-boot adoption flushes once, and reopen reconciles them. EEXIST race, manifest dependencies, failed/removal settlement volume proof and D7 remain open. |
| D2, D5, D6, D8 | Packed loose reconciliation and retirement (A46/N48/N49) | Wrong-volume regression red on APFS; green 9/9 per APFS layout and Linux `f486b9ce53e2`. Root, kind root and every visited shard must match the held lock witness before pending rows are settled. This is the post-namespace boundary, not D7’s pre-mutation SQLite commit. |
| D1, D2, D5, D8 | Local and global config replacement (A12/A13/N04) | The CLI promises durable atomic replacement in both scopes, including same-volume enclosing links at the global path. Post-rename sync errors can leave the new bytes visible; direct editor writes are outside the guarantee. Linux `ae73e97f2363` regression passes; APFS `c325548b8d2b` passed 7/7 on each layout. |
| D1, D2, D5, D7, D8 | Seal and adopt completed content-GC marks (A51/N56) | Red `0702095b39a0`; exact Linux `8b393fcab575` and both APFS layouts `47316f2cc342` passed 4/4. Sync the owned mark DB payload before its finished marker, then the held DB and enclosing namespace before acknowledging. Merge validates the attached snapshot it uses. Unfinished files remain disposable. |
| D1–D6, D8, N4 | Journalled submodule checkout (A23/N15) | Red `a4d8c0e3245f`; 71/71 on Linux `b1fa0587bc79` and both APFS layouts `736c2e3d4d7b`, then final narrow APFS `80cbea320816` 14/14 each with return/error cuts, process exit, native checked order and byte preservation. `Current` without an intent inspects Git HEAD only, not worktree bytes or durability. A real foreign mount and aggregate replay remain open. |

The optimized [submodule staging probe](../bench/results/submodule-stage/20261222-ruth.tsv)
compares **fresh writes** on both sides: 4,096 × 4 KiB on internal APFS took
0.206 s batched vs 14.725 s with one extra full flush immediately after each item.
The 1,000-cycle changed-write calibration on internal APFS averaged 12.178 µs
with plain `fsync` and 3,119.626 µs with successful `F_FULLFSYNC`. The sparse
case-sensitive image is not independent hardware and its slower costs are
recorded separately. Do not use the earlier clean-file timing as an estimate.

## D7 proposal: checked Darwin SQLite syncs (review required)

**Status:** proposed, not implemented; **last updated:** 2026-12-21.
The existing post-commit barriers and same-boot adoption tests are necessary
at the Wheat API boundary, but they do not close the checkpoint window inside
stock SQLite. Its bundled Unix VFS falls back from a failed `F_FULLFSYNC` to
`fsync`, and its one-time WAL-parent sync does not propagate all errors. A
later successful Wheat flush cannot retroactively protect a crash after WAL
reset or unlink. Leave D7 and the publication gate open.

- [ ] **Strict VFS adapter.** On Darwin register a non-default named VFS with
  `sqlite3_vfs_register`, wrapping the bundled default Unix VFS. Keep the
  amalgamation, pager, WAL and stock locking untouched. Delegate VFS methods
  and `sqlite3_io_methods` (including the applicable SHM, mmap and locking
  callbacks) except the checked persistence boundaries. Use public ABI only:
  correctly align base file storage and honor its method version; do not infer
  a descriptor from SQLite's private `unixFile` layout or open a second DB fd.
  Each strict open has a cooperatively held parent and a stable **different**
  regular-file witness on the same volume. Track exact DB and sidecar names
  through the lifetime of that connection, including partial opens and final
  delegated `xClose`. Use `sqlite3_database_file_object` on the original WAL or
  main-journal `xOpen` name to find its owning main file. `xDelete` receives a
  different kind of name: consult the exact live registration for an owned
  DB/sidecar; never call that helper on the `xDelete` argument. Keep the holder
  shared across open/sidecar/close, with exactly-once delegation and cleanup
  even when a partially initialized base file requires `xClose`. Refuse
  unsupported/mixed strict and deferred opens, modes or ambiguous ownership;
  reopening a user-supplied pathname is not authority. Do not unwind panic
  across any C callback: map recoverable callback failures to status and latch
  poison; a panic in a callback with no status result fails closed. Linux and
  ordinary cache VFS behavior stay unchanged.
- [ ] **Checked `xSync`.** For a strict database, WAL or persistent journal
  `xSync`, delegate the ordinary data sync first (`SQLITE_SYNC_NORMAL` and
  preserve `SQLITE_SYNC_DATAONLY` where SQLite requested it). Then perform a
  checked directory sync for the tracked parent when a dependent name was
  created (conservatively retry on uncertain state) and `F_FULLFSYNC` through
  the separate held regular witness, validated to share the actual file and
  parent's device. Do not rely on the base VFS's optional directory
  sync or fall back from a failed full flush. Apple's [XNU `fcntl(2)`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/fcntl.2)
  says this drains the device queue and covers earlier data fsynced on the same
  device, not dirty host buffers for unrelated fds. Return the corresponding
  SQLite extended I/O status (`IOERR_FSYNC`, `IOERR_DIR_FSYNC`, or the base
  result). Check authority-bearing rollback-journal `xDelete` during first WAL
  transition even if SQLite passes `syncDir=0`: use its tracked parent,
  propagate delete and directory errors,
  and preserve base `IOERR_DELETE_NOENT` semantics (never reinterpret a sync
  error as absence). After a checked checkpoint, SQLite's WAL/SHM cleanup is
  repeatable; no manual removal on error. Where a pathname deletion is used
  as an authority boundary, finish the held-parent/device barrier before
  acknowledgement and retain failure in the shared latch if SQLite ignores its
  status. Verify `PRAGMA journal_mode=WAL` actually returns `wal`.
- [ ] **Checked checkpoint and close.** In the chosen bundled SQLite 3.55.0
  amalgamation (`libsqlite3-sys` 0.41.0), the default WAL hook drops the
  checkpoint return code (`sqlite3.c:195126–195129`); pager close drops the
  `sqlite3WalClose` result (`:64554–64560`); WAL close ignores the `xDelete`
  result (`:70876–70881`). The original three suppression paths still exist.
  Keep SQLite's bounded-by-policy auto-checkpoint scheduling, but latch the
  first strict I/O failure **database-wide** across both locator connections
  and `AppendJob`, including any error discarded by SQLite. Check the latch
  after every apparently successful SQL call before publishing any result;
  use one checked wrapper at all call sites, not a selected list of commits.
  SQLite still must not see successful database `xSync` before the full barrier;
  WAL frames can then be reset/reused under its own protocol. Observe partial
  and busy checkpoints, checkpoint at a reader gap when lag persists, and
  enforce a high-water write budget if readers prevent progress. `BUSY` without
  a sync failure is backpressure, not corruption. A poisoned DB refuses durable
  work and receipt claims. Roll back if still transactional; set and check
  `NO_CKPT_ON_CLOSE` on already-poisoned peers to preserve WAL, and never unlink
  ambiguous evidence. Explicit close checks the latch again *after* delegated
  close for errors first raised there. `Drop` cannot report an error; it retains
  the shared witness/holder through both peer closes, sets the failure state
  on any suppressed error, and leaves evidence for reopen rather than reporting
  a clean or acknowledged shutdown. After an error, reopened visible evidence
  must be authenticated and adopted under a fresh checked barrier. An ambiguous
  commit is never promoted to absence.
- [ ] **Policy and reconstruction.** Import journal durable WAL connections
  use the shim; schedule/prepare/promotion/rollover already operate in bounded
  transactions. Prepared hints and discovery can be reconstructed from pinned
  inputs, but acknowledged mappings, rollover identity and pruning cannot be
  classified as disposable without changing the resume contract. Keep
  `synchronous=FULL` at authoritative import and pending-intent commits; NORMAL
  is allowed for derived commits and checkpointing peers, never OFF on a shared
  WAL. Pin `fullfsync=OFF` and `checkpoint_fullfsync=OFF` where supported so the
  shim is the only full flush. Those pragmas cannot add `xSync` calls omitted by
  the synchronous policy. Use strict barriers on required checkpoint DB/WAL
  syncs regardless of the stock flag. Isolated deferred imports stay stock/OFF. Packed locator rows can generally be rebuilt from
  authenticated segments and loose files, but current shard reconciliation
  enumerates only explicit pending IDs after a normal open; loss of a pending
  row can hide an unrecorded admission/deletion. Until a tested reconstruction
  protocol covers that case, pending adds/removals require strict batched
  transactions, and both connections that can checkpoint or close their common
  WAL must participate. `open_locator` may rebuild only on positively diagnosed
  rebuildable corruption, with a tested proof pending rows can be recovered;
  transient VFS errors, barrier failure, `BUSY` and uncertain recovery must
  preserve the DB, WAL and unclean markers. Preserve import identity, mappings
  and rollover on recovery errors. Keep NORMAL for ordinary derived locator
  commits and do not add a flush per SQL row. Other disposable indexes remain
  stock. Bump the bundled engine first: SQLite's [WAL-reset fix](https://sqlite.org/wal.html#the_wal_reset_bug)
  is in 3.51.3 and newer; use `rusqlite` 0.44/`libsqlite3-sys` 0.41 whose
  downloaded bundled source identifies SQLite 3.55.0, in a separate commit.
  Content-GC marks have no WAL: unfinished files are disposable, finished
  marker relies on a separate prior payload barrier, then a held-file and
  enclosing namespace barrier before finish/observed admission. A caller can
  re-mark from the original head set; a missing or unfinished file is refused
  by both open and merge. Validate the same attached SQLite snapshot that
  supplies merged rows; a held input/parent check binds the VFS handoff. Do not
  require strict VFS on the unsynced mark loop.
- [ ] **Cost and evidence.** Internal APFS calibration is about 3.12 ms for a
  full flush of newly dirtied data; budget by VFS syncs per authoritative
  transaction or checkpoint, not SQL rows: expect about one for a nonempty
  FULL transaction plus the WAL header on creation/reuse, and about two for a
  work-performing complete checkpoint (WAL then database). Measure real frame
  and xSync counts
  and before/after native cost on both APFS layouts. Count current durable
  blob-content autocommits (`tree_diff.rs`, `journal.rs`); batch reconstructible
  hints with their enclosing prepare/discovery transaction or justify the
  measured residual rather than paying a strict flush per hint. Include first
  and recreated WAL, partial/passive and busy/full checkpoints, and last-close
  teardown. Inject returned errors at base file sync, explicit directory sync
  and terminal device sync for main DB and WAL, and at their checkpoint/order
  edges; inject suppressed errors and a second failure during reopen/close.
  Assert no protected namespace mutation, WAL reset past a failed database
  sync, false unchanged/exact receipt, or premature acknowledgement. Verify
  reopened state, WAL creation/reset/reuse, mixed strict/deferred refusal and
  stable mode; two locator connections must share poison, but normal lock and
  descriptor lifetimes must stay governed by SQLite. Capture native target
  identity, flags, sync results and ordering, and report representative throughput;
  a trace of a requested pragma or a successful `fcntl` is not a hardware
  power-cut test. Keep reconstruction/source-guard and bounded-work regressions
  for ordinary paths. Review this proposal before implementing the adapter.

### Approved extension: reconstruct locators only in unpublished copies

Steering approved this extension on 2026-12-22. This is part of the D7
implementation and review, not permission to repair an ordinary lost locator.
Repository and network copies and wire bundles deliberately omit SQLite locator
files. A fresh copy has new payload inodes and has never performed a loose
mutation; that fact, not missing database rows, proves there are no destination
intents to recover. It says nothing about pending intents in the source.

- [ ] **Stage ownership and retry.** Grant reconstruction only through a
  crate-private capability issued by the copy operation for a newly created
  held, unpublished stage. Bind the checked transfer inventory and exact
  storage/packed directories to that capability, verify the held chain before
  database handoff and installation, and close the checked database before
  installing. A generic open of an established store, or an install resume
  that already has a visible network, cannot obtain that capability. A crash
  during reconstruction can leave a private marked stage; retry may discard
  that owned stage and make a fresh one or refuse, never adopt a partial index
  as established authority. Never remove or reinterpret evidence in the source.
- [ ] **Authenticate and rebuild boundedly.** Check copied authority, selected
  catalog and segments, active log including its exact authenticated end,
  and the typed loose inventory against the staged bytes before install. Do
  not synthesize a missing required authority file, recover a copied repack
  intent as if it belonged to this writer, or admit locator/WAL/SHM/rollback
  journal payload from an untrusted bundle. Keep the source's existing
  quiescence and held-directory contract. Build rows using bounded batches or
  a private SQLite work table with prepared statements; do not hold one fd or
  decoded index per sealed segment, scan each shard per page, or add a full
  flush per row. Complete a checked WAL checkpoint/close and the stage's
  namespace/device barriers before its final rename and before publishing
  names. Validate every admitted bundle closure against the actual staged
  data, reusing the existing disk-backed verifier rather than repeating a
  full traversal per reference.
- [ ] **Cover both copy and wire boundaries.** Repository/network copies and
  installed bundle/adopt destinations retain their checked locator. Exported
  wire bundles still omit locator/sidecars and are read through the verified
  bundle reader; never make an exported bundle generally writable to bootstrap
  it. Keep ordinary opens, SQLite mode checks, and the existing 64-descriptor
  fixture contract. Run red-first copy, bundle install, crash during rebuild,
  and ordinary missing established-locator refusal, then native Linux and both
  APFS layouts with held identity, mutation/order, and bounded-work evidence.

## Evidence required to close the gate

1. **Keep an operation inventory, with a test or a stated exception for every
   row.** Include init and first `.wheat`, authoring, switch/restore, rewrite,
   pin changes, config, logical head and receipts, packed append/seal/repack/sweep,
   loose objects and chunks, name publication/deletion, fork, network and Git
   import, submodule, projection and SQLite journals. For every row record the
   lock and authoritative root, affected devices, visibility point, durable
   acknowledgement, dependent evidence, and what retry does. Include early
   returns such as *already installed*, *same pin*, *existing content*, *resume
   installed stage* and *cleanup only*. A trace matching the old fixture count
   cannot substitute for this inventory.
2. **Assert the order, then fail each boundary.** On Darwin observe file sync,
   rename or unlink, the relevant directory syncs, and terminal device flush
   where required. At each cut assert acknowledged state, persistent intent and
   roots, preserved old or unrelated bytes, the exact outcome of a retry, and
   bounded cleanup on a second recovery. Combine returned errors with process
   exits and selected fault pairs. The Linux trace is useful for pathname and
   ownership regressions. Its 34 operations and zero unclassified operands do
   not establish Darwin barrier order or cover syscalls the parser omits. The
   source guard catches recognized call forms with exact allowances and does not
   semantically follow arbitrary wrappers or dependencies. See
   `docs/private-store-trace.md:222` and
   `crates/wheat-core/tests/workspace_path_io.rs:470`.
3. **Require native evidence tied to the candidate commit.** Run default and
   case-sensitive APFS, a genuine cross-mount refusal and separate-device
   workspace/store ordering, then the low-descriptor cases and lock/child
   lifecycle tests. Include native sync evidence for successful and retried
   publications, WAL commit and checkpoint, and the known recovery cuts. A
   hardware power-cut campaign can remain a documented limit. The native suite
   must still prove that Wheat requests the required barriers, handles their
   errors, and preserves evidence.

## Evidence available at the reviewed commit

- The author retained case-sensitive APFS **320/320**, and default APFS **318**
  unchanged cases plus the **two** platform-label corrections rerun successfully.
  Both layouts ran the 600-commit import at 256 descriptors and the deep bundle
  case at 64. The eighth review independently compared 30 retained candidate
  input hashes with `2cb2647`. See `docs/private-store-trace.md:279`.
- The retained Linux trace ran **34/34** operations and classified all **3,345**
  operands. It attributed 538 to held Git checkout, 41 to held Git projection
  and 2,766 to SQLite VFS. Linux source review and the focused earlier
  regressions covered returned-error matrices, path guards and held roots,
  client metadata, the import journal and ODB, and deep low-descriptor import.
  See `docs/private-store-trace.md:231` and `docs/private-store-trace.md:274`.
- The Linux catalog returned-error matrix recorded 11 init, 19 seal, 26 repack,
  15 old-head rollback and 15 new-head recovery cuts. Packed maintenance recorded
  43 sweep, six content staging, 12 generation cleanup, three loose
  reconciliation, four retired-tree cleanup and two repacked-loose retirement
  cuts. Loose metadata exercised five. Remote and store metadata each exercised
  four publication cuts and one cleanup unlink. Git journal exercised nine
  durable-open, four deferred-open, nine rollover-open and two checkpoint cuts,
  plus a two-failure ancestor-retry regression. These are executed occurrences
  in specific fixtures. See `docs/private-store-trace.md:257`.
- The checklist review inspected committed `2cb2647` and retained evidence. It
  ran no new tests or builds and used no Mac access. Additional open sites are
  source findings or evidence gaps as marked above.
