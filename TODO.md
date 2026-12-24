# TODO

Open work. When an item is done, move it to `TODO_DONE.md` under the same heading, in
the same commit.

## Before the next release (2026-12-24)

Also due before it, with their own entries below: the three "Before a release" entries
under D7, `install.sh` on macOS, and the 20 history cases under "Benchmarks".

- [ ] **Decide whether the release ships the macOS CLI.** `docs/macos-audit-checklist.md`
  says to hold it, but `ad32f21` enabled it in the source, so the next release would ship
  it. The checklist's statuses were assessed at `2cb2647`, before D7, and rows of
  `docs/macos-publication-inventory.tsv` still say "not dispositioned". Assess the gate
  rows again at the current commit first, then decide.
- [ ] **Measure network export and import of 10,000 changes on macOS with the final D7
  code.** Only an earlier candidate was measured: export went from 16.8 to 17.7 s and
  import from 15.4 to 16.1 s (medians, internal APFS). Repeat it with
  `scripts/wheat-network-transfer-release-bench`.

## Found while measuring checkout batching (2026-12-24)

- [ ] **Switching 10,000 files away may be slow.** One paired run of
  `scripts/wheat-checkout-release-bench` takes 30 to 40 minutes on Linux, of which the
  timed commands are 4. The rest is mostly setting up fixtures, and `add` accounts for
  seconds of it. That leaves the `switch` back to an empty tree, which removes the files
  and their directories one by one. It was not timed on its own: profile it first
  (`WHEAT_TRACE_SUMMARY=1`). On macOS the whole run takes 15 minutes.

## Found while reviewing packed publication, D7 (2026-12-24)

Each is its own unit, after D7 lands. Paths are in `crates/wheat-store/src/`. The first
three come first, in this order, and must land before any Wheat release.

- [ ] **Before a release, 1: a cached shard holds two file descriptors.** On Unix each open
  shard keeps its `File` and, after the first `select`, a `try_clone` of it
  (`packed/content_read.rs:48-50`), so a store can hold 34 descriptors where 17 would do
  (`OPEN_SHARDS` plus one, `packed/generation_reader.rs:25`). Ordinary content reads reach
  this in production; D7 added it. It is bounded and returns no wrong data, but it counts
  where the limit is low (256 by default on macOS) or many stores are open. All 17 need a
  generation of more than 262,144 records. Hold one shared `Arc<File>` per shard
  (`ContentRange::shared` exists), and test by counting descriptors.
- [ ] **Before a release, 2: any `ObjectStoreAdapter` counts as durable for publication.**
  `structural_publication_store` (`object_store_adapter.rs`) returns the adapter whatever
  its backend, against the contract in `structural_admission.rs:12-14`. `InMemory` keeps
  nothing, and `LocalFileSystem` does not fsync unless asked. Only reachable through the
  API: nothing outside tests builds the adapter, and S3 in production goes through
  `RemotePackedStore`. Make a durable backend an explicit capability that publication
  admission requires; `InMemory` and a `LocalFileSystem` without fsync must not have it.
  Many test fixtures publish over `InMemory` and need an explicit substitute.
- [ ] **Before a release, 3: nothing ties a head store to the objects and content it names.**
  `RepositoryPublisher::new`, `PersistedRepositoryMutator::new`, `RepositoryRewriter::new`,
  `prepare_mutation_publication*`, `restore_snapshot*` and `finalize_import*` take the
  three separately. Given objects from A and heads from B, where B is at the expected head,
  B's head can come to name metadata only A has. Only reachable through the API: the
  client, CLI and server callers take all three from one opened repository. Replace them
  with one opened-repository value that owns objects, content and heads. Pairing an S3
  store with a local head, as an operator can configure the server, must stay possible but
  be explicit. Write a short design first and get it approved before any code.
- [ ] **A leftover head temporary blocks the repository after a crash.** Medium.
  `write_unlocked` (`publication.rs:317-326`) names its temporary
  `head.{pid}.{generation}.tmp` and creates it exclusively. A crash before the rename
  leaves it, and every later advance to that generation by a process with the same pid,
  such as pid 1 in a container, then fails with `AlreadyExists`. The head cannot move, so
  the generation never changes either. `failed_head_creation_never_removes_a_temporary_it_did_not_create`
  (`:602-615`) asserts that. Writers hold the head's lock, so a leftover belongs to
  nobody alive. Test a crash between create and rename, then an advance under the same pid.
- [ ] **Rebuilding the Linux locator forgets which loose files were pending.** After a
  database error `open_stock_locator` (`packed/catalog_locator.rs:325-360`) unlinks the
  locator and starts a new one. `reconcile` (`packed/loose_files.rs:233-241`) then lists
  the loose files and records them all as settled, without syncing any, so a write the
  crash left pending can be admitted. Sync what the listing finds before recording it as
  settled. Test a pending file, a damaged locator and a failing sync.
- [ ] **`publish_envelope` cannot tell that labels were built on another head.**
  (`repository_envelope.rs:224-241`.) It takes the envelope and the expected head
  separately, so labels computed on head X can be published over head Y and drop the
  labels Y moved: the shape of the lost update D7 closed for mutations. Make the prepared
  value carry the head it was built on.
- [ ] **Benchmark authenticating a large chunked blob in a sharded generation.** Above
  roughly 280,000 records the chunks' records no longer fit the open shards
  (`OPEN_SHARDS`, `packed/generation_reader.rs:25`), and each chunk is looked up on its
  own (`packed/checked_content.rs:250-252`), so shard manifests may be reloaded for many
  chunks. Found by reading, not measured. Count shard loads per chunk first.
- [ ] **A repack holds the catalog lock while it handles the whole replacement.**
  `execute_bound_repack` (`packed/store.rs:953`) takes the
  lock at `:1007` and keeps it to the end: it validates the entire staged content
  generation (`:1015-1017`), rewrites the structural segments, installs the new head
  and retires loose files. Staging the generation (`:1004`) runs under an earlier hold
  of the same lock. Reads and admissions that need the catalog wait for all of it, so
  the wait grows with the store; at 1 TiB it is the ceiling that matters. The
  validation looks movable to before the lock, since the staged generation is not
  selected yet: validate it unlocked, then under the lock check the physical authority
  and that the files are still the validated ones. The structural rewrite needs a
  design of its own. Test that no replacement content is read under the catalog lock,
  and benchmark how long the lock is held as the store grows.

- [ ] **A large streamed file syncs once per chunk.** `store_chunk` (`content_stream.rs:111`)
  stores each chunk on its own, so every chunk of about 2 MiB is its own loose batch, with
  its own syncs. That was so before D7; D7 adds one more per batch, for the ledger
  (`fully_synced`, `packed/loose_index.rs`). Adding a 32 MiB file takes 16 batches and 142
  syncs, 100 files of 256 KiB only 4 batches. Let the streaming writer collect several
  chunks per batch, with a bound on the bytes it holds. Test by counting batches or syncs,
  and that memory stays within the bound.
- [ ] **Publishing from a standalone loose content store settles one file at a time.**
  `checked_local_stored` (`content_store.rs:1169`) syncs each file and all its parent
  directories on their own. A publish of 5,000 small files over two such stores took 66,003
  syncs, against 4 before D7, which skipped them. Only tests, benchmarks and an example
  build that store: production keeps content packed, and the same publish there costs the
  server 25 syncs, as before. Settle a bounded batch of files together: sync the files, then
  each distinct directory once. Test by counting syncs.
- [ ] **One failed sync can block an object until the store is reopened (not macOS).**
  `fully_synced` (`packed/loose_index.rs`) syncs the store's directory after the pending
  row has committed. If that sync fails, the caller never learns which IDs were recorded,
  so nothing settles the row. A later put of the same object finds the row, writes the file
  and returns Ok, but the row stays pending, and every publication through that handle that
  reaches the object is refused. For the empty content set that is every publication that
  bootstraps a repository. It fails closed and a reopen repairs it, so no data is at risk.
  Fix: give the recorded IDs back with the error, or let a later put of a pending object
  settle it. Test: fail that one sync, put again through the same handle, then publish.
- [ ] **Windows stores are not durable.** Open defect, not cleanup. That
  `just check-windows` passes only says the code compiles; no test has ever run on
  Windows. Both parts below must be fixed, and run on real Windows, before Wheat claims
  Windows store support.
  - Directory syncs probably all fail. `sync_directory` (`durability.rs:145-147`) opens
    the directory with `File::open` and calls `sync_all`. Microsoft documents that opening
    a directory needs `FILE_FLAG_BACKUP_SEMANTICS`, which `File::open` does not set, and
    that `FlushFileBuffers` needs a handle with `GENERIC_WRITE`. Expected effect: a durable
    store fails with an error at its first directory sync. Unproven, never run.
  - Ancestors are not synced. `PublicationBarrier::sync_held_ancestors` and
    `sync_private_ancestors` (`publication_barrier.rs`) sync the directory and its parents
    on Linux and macOS, and only the directory itself on Windows.
    `PrivateDirectory::sync_ancestors` (`directory_fs.rs:1072-1093`) does walk the parents
    there, but follows the path's text, so a relative path stops at the working directory.
    Do not simply call it: flushing `C:\` or `C:\Users` needs write access an ordinary user
    often lacks, so the walk could refuse a path that opens today, and ignoring the refusal
    would hide a missing sync. Decide first which parents must be durable, and who made them.

- [ ] **`install.sh` refuses macOS, for the next release.** `install.sh:30-32` stops on every
  system but Linux with "the wheat CLI runs only on Linux for now". Since `ad32f21` the CLI
  runs on macOS, so the first release that ships it should also install there. v0.3.16's
  macOS CLI still refuses, so the script must not offer that version on a Mac.
- [ ] **`wheat-server --listen 127.0.0.1:0` logs port 0.** `server::run`
  (`crates/wheat-server/src/server.rs:158`) logs the address it was asked for, not the one it
  bound, so nobody can tell which port it got. `run_until` logs `local_addr()`.

## Found while building fork-aware Git imports (2026-12-07)

- [ ] **The packed store keeps every sealed segment's index in memory.**
  `PackedCatalog` opens a `SegmentReader` for each sealed segment it reads and never
  drops it, and each reader holds its segment's whole index (`entries_by_key`, about
  100 bytes an object, plus two parallel `Vec`s), as the deferred bulk segment does for
  its own entries. A heap profile (massif, `import_finalize` at 10,000 commits) shows
  18 MiB in sealed readers' indexes and 9 MiB in the bulk segment's, of a 50 MiB live
  heap at the end of staging; that is what makes the process grow with the history,
  every phase included: stage peaks at 75, 156 and 299 MB at 5k, 20k and 50k commits,
  and both `import_finalize` budgets, met at 5k, fail at 20k (finalize 194 MB, validate
  244 MB) and 50k (377, 442 MB). Look entries up in the segment's on-disk index, or the
  locator, instead of holding it, and bound the open readers; then budget the case at
  20k too.
- [ ] **Validating the view maps costs more per view as the maps grow.** Two
  complete-state validations took 8.3 s at 5,000 commits, 61 s at 20,000 and 249 s at
  50,000 (1.7, 3.0 and 5.0 ms a commit). At 20,000, `application_map` and
  `revision_map` are 80 of the 125 s (two runs), almost all in-process: weight order
  made their store reads about 6 a view. `PairedContextWalk` (`radix.rs`) reads and
  decodes a child on both sides before announcing it, so a pruned subtree still costs
  two node decodes, and the root's 256 children are decoded for every view; nodes grow
  with the map, so each view costs more. Announce a child from its parent's reference
  and read it only when it is not pruned, then count decodes per view in a contract.
- [ ] **The journal's `progress()` and the rollover's reachability scan grow with
  it.** `ImportJournal::progress` counts every row on each `stage_import` call, and a
  rollover's `missing_reachable` walks the whole journal. Both are once per call or
  rollover, not per commit, so they are small next to staging (80 ms over 158 calls at
  20,000 commits), but each is O(history) per call. Keep running counts in the journal
  (trigger-maintained, like `unmet_parents`) and count the work in a contract.

## Found while auditing private-store recovery (2026-12-22)

- [ ] **Pool GC fully validates shared history once per distinct head.** On 21
  heads sharing 10,000 changes, with one additional change on each of 20 forks,
  validation performs 10,185,881 structure reads for 191,007 kept objects;
  marking already reads each object once. Prefer an invocation-scoped semantic
  proof that reuses work across heads: validate a shared base completely, then
  verify extensions with the existing bounded increment validator where it
  proves the same invariants. Fall back to complete validation if no verified
  base applies. Reachability alone cannot prove lineage/composition, map or
  content invariants. Preserve concurrent-publish and fail-closed behavior;
  enforce a reads-per-kept-object contract on shared-prefix forks and add
  divergent/corrupt-head tests. Keep this separate from the macOS audit.

## Found while auditing Git lookup failures (2026-12-21)

- [ ] **Distinguish projection traversal failures from missing history.** Git push
  handles every unsuccessful `rev-list --missing=error` as incomplete, even a fatal
  error or signal, and may fetch. Use a validated missing-object result and retain
  operational failures. Also preserve errors from projection metadata and ref
  validation rather than reporting an invalid projection or tag for I/O.
- [ ] **Distinguish Wheat content misses from backend failures during staged import.**
  Staged tree-delta reuse uses `ContentStore::contains`, whose local path and remote
  length predicates also return false on I/O errors. Use a fallible existence probe
  and test a real miss separately from errors. This is separate from Git ODB lookup.

## Found while adding Git submodules (2026-12-07)

- [ ] **Recovering a materialization whose plan dropped satisfied installs.**
  `preflight_materialization` (`crates/wheat-client/src/materialization.rs`) drops the
  installs the workspace already satisfies, and the journal records what is left. But
  `authenticate_journal` rebuilds the full `plan_delta` and requires
  `journal.installs == expected`, so recovering such a journal after a crash would
  refuse it ("journal does not match authenticated tree delta") and leave the workspace
  stuck. Found by reading, in place since e30bef6; confirm with a crash-recovery test,
  then authenticate the journal as the full plan minus installs the workspace satisfies.
- [ ] **A scan opens every submodule checkout.** `workspace_scan` reads each tracked
  submodule's HEAD with `gix::open` on every scan, with no stat-cache entry for it. A
  repository with hundreds of submodules pays hundreds of opens per `wheat status`. Key
  a cache entry on the checkout's `.git`/`HEAD` metadata, and add a bench case.

## Found while profiling Gothab's branch resolution (2026-11-27)

- [ ] **`stored_bytes_follow_writes_reopen_and_repack` fails under load.** In a loaded
  `cargo nextest run -p wheat-store -p wheat-server` it failed once after a repack:
  `StoredBytes::content_generation` read 6069 while listing the files found 6151
  (`crates/wheat-store/tests/packed_stored_bytes.rs:106`). Alone it passes every time
  and took 0.5 s against 15.7 s in the failed run. So the generation's accounting
  and its files disagree for a moment while a repack writes them, or the
  accounting misses a write. Find which.

## Found while naming published content (2026-11-07)

- [ ] **A publish's delta bases come from the base view's tree, so there are
  hardly any.** `compute_delta_base_map` (`crates/wheat-server/src/publish.rs`) diffs
  the old and new states' `base_view` trees, but a change leaves the base view as it
  is (`RepositoryStateRecord::base_view`), so an ordinary publish finds no base and
  stores every changed file whole. The bases should come from the trees the changes
  rewrite (each changed path's previous content). Measure what deltas would save on
  a blob store before choosing. Content naming already names whatever bases the map
  gives (`crates/wheat-server/tests/naming_test.rs`).
- [ ] **A chunk equal to a stored delta is named without its base.** Naming a
  publish's content (`ContentStore::needed_to_read`) does not read chunks, since
  chunks are stored whole. But a chunk whose bytes equal a file stored earlier as a
  delta is found stored and reused as that delta, and its base is not named. Bart
  chose (2026-11-12) that Gothab's `named` follows each named row's recorded delta
  base (`record_info`), transitively. Wheat's side, the `ContentNaming::named`
  contract, is written; open until Gothab implements it.

## Found while placing long files (2026-11-05)

- [ ] **Increment validation takes a chunked blob's manifest for the blob.**
  `added_content` (`crates/wheat-store/src/increment_validation.rs`) checks added
  content with `logical_length`, a header read, so a chunked blob counts as present
  once its manifest is, whether or not its chunks are. Publish arrivals check a
  manifest's chunks before storing it, so this only misses a store that lost chunks
  afterwards; `ContentStore::confirm` would look each chunk up. Decide whether the
  increment check should pay for that.
- [ ] **Edit move can loop when no later edit wrote the path.** `place` returns the
  workspace file with nothing moved when `provenance.edits` is empty, even when
  `also_move` is not (`crates/wheat-core/src/edit_placement.rs`). An edit that applied
  before but wrote nothing (its replacement was already there) and no longer fits after
  the author's edit comes back from the replay as `NoLongerFit`, `place_path` adds it to
  `also_move`, and the same placement repeats forever. The whole-file branch had the
  same gap and now moves `also_move` too; the empty-provenance branch needs a decision
  on what moving an edit that wrote nothing means. Needs a reproducing test first.
- [ ] **`materialize_wide` smoke failed once: Git object missing on import.** In a
  full `nextest --workspace` run, `wheat import` of the case's fresh Git fixture
  (built with plain `git commit`) failed with "An object with id
  08252c1739b28a05f81491af88b914d05d6eb062 could not be found". 6 sequential and
  24 eight-way parallel reruns passed. Unexplained; watch for it again, and look at
  how the import opens the object database if it recurs.
- [ ] **`remote_large_content::more_new_files_than_one_content_request_publish_and_clone`
  failed once (2026-11-06).** In a full `nextest --workspace` run it failed after
  0.48 s (it takes ~10 s when it passes), so early, before any transfer; three
  reruns alone passed. The error text was not kept. Rerun under load and capture it
  if it recurs.

## Hosting on Gothab (2026-10-26)

Found while scoping Wheat repositories served natively from Gothab's gitd hosts
(option C of the scoping: Wheat as the stored format, not a Git projection). gitd
places each repository on one primary host with fencing, local disk for structure and
a shared object store for blobs; Gothab's server does authentication and repository
authorization in front of it and proxies to the right host. Items marked
**(format)** touch a stored record or the protocol, so they want deciding before the
formats freeze. Items already listed elsewhere that this also needs: chunked uploads reassembled in
memory, and
`wheat gc` /
server-authoritative remote maintenance.

Decided 2026-10-30 (recorded in Gothab's `docs/design/repository-backend-interface.md`):
Wheat is served inside gothab-gitd with `wheat-server` as a library; Gothab depends on
the wheat crates through a git dependency pinned to a tag of this repository; a step
of history in Gothab's pages is a change; heads live in Gothab's Postgres (a
`HeadStore`) and content in its object storage, with only structure pools on the
host's disk. gitd's endpoints, the front door, the head store, the content object
kind and publish events are Gothab work.

- `[ ]` **Forks.** Gothab forks are repositories sharing history with their parent. The
  protocol doc's two-tier storage keeps structure per fork network. Networks share
  one store handle in the registry, and `--repos-dir` keeps them as
  `wheat_store::RepositoriesDirectory` lays them out, with `fork` and one content
  store for every network. Open: Gothab's opener. Export, import, adoption and deleting a
  served repository run in the server through `wheat admin` (since 2026-10-28/29). Design and phases: `docs/design/wheat-fork-networks.md`; moving,
  adoption, deletion while served and GC: `docs/design/wheat-network-maintenance.md`
  (admin surface, export and import built, the rest decided 2026-10-27).

## Desktop client (2026-10-22)

`crates/wheat-desktop` builds the Workspace and Changes screens of the design comp
(`Wheat Client.dc.html`, see CLAUDE.md). `live.rs` reads and writes a workspace
through `crates/wheat-client`; `--fixture` shows the comp's demo data.

- [ ] Loading history is linear in the working view's changes (bench case
  `client_history`: 0.64 s, 4 reads and 11.9 KB per change at 20,000; the bytes per
  change grow because every change-map lookup re-reads its nodes, which get larger
  with the history). The Changes list doesn't page (`older_changes` is 0 live), and
  graph layout and filtering are linear per load / keystroke. Each view now keeps its
  changes by commit time (`ViewRecord.history`), which
  `RepositoryBrowser::history_by_time` pages in O(log n) reads; `wheat log` and the
  desktop's history (`wheat-client/src/history.rs`) still read and sort every change.
- [ ] Live gaps: Refresh and frontier switching say to use `wheat refresh` /
  `wheat switch` (`switch_workspace` and friends are still in wheat-cli's main.rs);
  a capture that would move edits out of later changes is refused, for want of a
  confirmation dialog; the file list's `+n −m` stat column is empty; a frontier
  choice doesn't say how many changes it has; the conflicts line counts no paths.
- [ ] Each live load takes the store's locks five times in a row (status, changes,
  history, workspaces, frontiers); one read that takes them once would also see one
  consistent head.
- [ ] Workspace screen: the "Changes…" base for a new change needs a change picker;
  Create Change is disabled on that tab until it exists.
- [ ] Changes screen: Interdiff, Push to Git… and Resolve… are drawn disabled.
- [ ] Not built: the Labels, Conflicts, Remotes, Storage and Agents screens, and
  Repository › Open / Import / Clone.
- [ ] Data the comp shows that wheat doesn't expose yet: an agent workspace's
  state and task text, and who moved the repository and when (the "Repository
  advanced" line).
- [ ] wgpu-gameui gaps: `Button` has no icon, `Checkbox` has no mixed state (the
  "All tracked" box) and its painter isn't public (file rows draw a checkbox
  through a throwaway `DrawContext`), and there is no commit-graph widget.

## Found while dogfooding (2026-10-19)

A release build imported Wheat's own history (163 commits), pushed changes to a bare
Git remote, and ran two clones against a `wheat-server` with a conflict between them.
Import, Git push (incremental, fast-forward), clone, publish, fetch, pull and
resolve worked; a fetched join with a conflict failed validation (fixed in 3485b1e).
Besides labels never moving (they move since 2026-10-26, `docs/design/wheat-label-moves.md`), plain-text
`wheat://` (TLS item below) and read-only commands paying a full validation (1.4 s
for `wheat labels` here; gone since incremental-validation step 9, 2026-10-22):

- `[ ]` **A Git push still walks the whole application chain (2026-10-21).**
  `export.rs` `reconstruct_chain` steps from the selected view down to the base, about
  11 object reads per change (136 ms at 2,000 changes), before finding the anchor. It
  could stop at the first view whose application the projected commits name for the
  remote tip. (Push's full validation, 1.8 s there, went with
  incremental-validation step 9.)
- `[ ]` **The first push after an import reads every file (2026-10-21).** With no
  projected commit in the history there is no seed to patch from, so the first
  pushed commit's tree is written from scratch (2,001 contents in
  `git_pull_incremental`). Imported commits can't seed it: import turns CRLF into LF
  and modes like 100664 into 100644, so their trees aren't what an export writes.
- `[ ]` **A rebased change the pulled commits already contain is kept as an empty
  change (2026-10-21).** Pull moves every local change above the pulled commits; one
  whose edits are already there (the same fix made in Git) is not dropped as
  `git rebase` would, so the next push projects it as an empty commit. Untested.
- `[ ]` **A conflicted file shows only one side.** The workspace holds one side of a
  conflicted file, with no markers, so the author writes the resolution with nothing
  to show what the other side did. Since 2026-11-19 `wheat resolve PATH...` reads the
  resolution from the workspace file and settles the pin as `add` does (so `status`
  shows it unchanged); what is left is writing both sides, with
  markers, into the workspace for the author to edit.
- `[ ]` **A path-filtered workspace scan reads the whole tracked tree (found
  2026-11-19).** `workspace_scan::scan_locked` walks every file of the materialized
  tree (`walk_files`) and only then applies its `TreePathFilter`, so `wheat diff
  <path>` and `wheat add <directory>` read as many tree objects as a full `status`. A
  filtered `walk_files` that skips directories no root can hold would make them cost
  what is below the paths; `tracked_paths` would then hold only those, which every
  caller would have to allow for.
- `[ ]` **`wheat log` lists changes in ChangeId order.** For imported history the
  IDs are UUIDv5, so the log is in effectively random order, and it prints every
  change with its whole message, with no limit or paging. Order by the view's
  canonical order (or time), newest first, with a count limit. `wheat log PATH`
  already does (2026-11-06): newest first in canonical order, with `--limit` and
  `--before`, through the path history index.

## Found while scoping the Scion lessons (2026-10-15)

See `docs/design/wheat-lessons-from-scion.md` for the planned work; these are gaps
between `wheat-native-protocol.md` and the code.

- `[ ]` **Protocol doc claims chunk-level resume.** `wheat-native-protocol.md`,
  "Resolved design questions", says transfers resume from the last received chunk.
  Nothing does; a partly received chunked blob is fetched again. Correct the doc or
  implement it (tracked as "Resumable — content offsets" in the Scion doc).
- `[ ]` **Delta content on the packed store bypasses the one append.** On
  `PackedObjectStore`, delta-encoded content is written as one loose envelope file per
  blob (`PackedEngine::put_raw_envelopes`, and `put_publication`), each with its own
  file and directory syncs, outside the catalog append. Each modified file of a
  publish or fetch therefore costs extra fsyncs; `publish_contention` only adds new
  files, so it does not show this. Options: store deltas as segment records, or skip
  deltas on the durable write path and leave them to repack. Measure with a case that
  modifies files first.

## Security and performance scan (2026-09-26)

Two read-only Antigravity scans of the whole repo, one for security and one for
performance. "Confirmed" means a Claude agent checked the claim in the code; the rest
are the scanner's word only and need checking before a fix.

Security, most serious first:

Performance, most serious first:

- `[ ]` **Fetch and publish benches slower than on 2026-10-26 (2026-10-30).**
  `fetch_incremental.total.wall` went from 17.3 s (2026-10-26) to 29–31 s, its
  `publish.wall` from 0.023 s to about 0.07 s, and `remote_latency.many.publish.wall`
  from 0.25 s to 0.3–0.7 s. The same tree with the fetch code from before the blocking
  change measures the same, so the change is elsewhere, or the machine was busier
  (other agents building). Re-measure on a quiet machine and bisect if it holds.
- `[ ]` **Content paths outside the protocol hold a blob whole (scanner only).**
  Since step 3 of `docs/design/wheat-large-content.md` (2026-11-01) publish and fetch
  move a blob over 16 MiB as its manifest and chunks, and hold at most 16 MiB of one
  blob. Client capture, materialization, Git import/export, verification and
  network export/import still read a blob whole: steps 4–6 of that doc.
- `[ ]` **Re-adding 20,000 files to one change takes 5.4 s (2026-10-05).** Release,
  NVMe, `wheat add` of 20,000 modified files to a change that already edits them
  all (`WHEAT_TRACE_SUMMARY=1`): `persist_edits` 1.6 s, the first
  `apply_revision`'s `content_commit` 1.2 s, `capture_path` 0.7 s with six
  `content_get`s per path, and each `apply_edits` reads every content blob again
  (60,000 `content_get`s, twice). Bench `add_scale` adds its second round to a new
  change, so it doesn't measure this. Since 2026-10-20 (01013f1) `apply_edits` no
  longer re-hashes what it resolves, but it still reads every blob; not re-measured.
- `[ ]` **Content hashed twice where hash-once didn't reach (2026-10-20).** A blob
  published to a server used to be hashed five or six times before it was durable. Now
  content is hashed once, where its bytes come in (a server upload, a client fetch, a
  local capture), and a `VerifiedContent` (`wheat-core/src/verified_content.rs`) carries
  that check through staging, validation and the store, which don't hash it again. Bytes
  read back from disk or S3 are still hashed by the reader, because nothing else checks
  them. `a_published_blob_is_hashed_once` (`wheat-server/tests/publish_test.rs`) guards
  this. These places still hash twice:
  - the packed catalog's duplicate-put check re-reads and re-hashes the record
    already stored;
  - remote_packed seal validates objects (not content) twice: at `put_if_absent` and
    again through `CheckedRecord::check` in `seal`;
  - `FileBytes::value` in `crates/wheat-client/src/edit_move.rs` hashes on every call
    during `wheat move` replay.

  Not a defect: `wheat add` hashes raw file bytes in the scan and canonical
  (newline-normalized) bytes in capture, which can differ.

## Revise/compose cost at stack depth (2026-09-25)

Found with the span tracer (`WHEAT_TRACE_SUMMARY=1`, `WHEAT_TRACE=<file.json>`) on the
deep-stack benchmark (then an ignored test, now the `deep_stack` case of
`wheat-bench quick`: 500 changes above B, 50 of them editing a 1 MB file; debug
build). `wheat add` takes about 5.1 s. Radix updates are about 2.1 s of that. The
budget passes, but by only about 0.7 s.

- `[ ]` **Measure a release build first.** All numbers above are from the debug test
  profile. Rerun the benchmark against a release binary to see which costs still
  matter (`just bench --case deep_stack`). First release numbers (2026-09-25,
  `bench/results/wheat-quick/20260925-052553-0581f94c5f96.tsv`): reapply 1.17 s,
  fitting 1.64 s, moving 1.52 s. The trace breakdown is still to do.
- `[ ]` **Batch `apply_step`'s per-change map inserts.** `compose_authoring` does two
  single-item `radix_update`s per change (revision map, application map): 1002 calls,
  about 0.64 s. Build them in one pass per composition instead.
- `[ ]` **Batch `ViewLineageMapStore::insert_edges`.** One edge per parent means 503
  separate child-set `radix_update`s, about 0.6 s, in `finish_mutation`.
- `[ ]` **Why a single small `radix_update` costs about 0.6 ms.** Look inside it once
  the release numbers are in.
- `[ ]` **Move `WHEAT_IMPORT_PROFILE` (wheat-git) onto tracing spans**, so there is one
  profiler instead of two.
- `[ ]` **`active_changes::inspect` collects the basis's whole revision map
  (2026-10-26).** `collect_revisions` reads every change's entry of the basis view to
  skip the unchanged ones, so `status` and `changes` are linear in the changes the
  label holds. A diff of the two revision maps (`RevisionMapStore::delta`, as
  `forward` uses) would read only what differs.
- `[ ]` **Whole-workspace clean checks read every directory chunk (2026-10-26).** In
  the `label_move` benchmark, before its history changes rewrote a fixed set of files,
  a `history/` directory of 500 files took `publish`, `pull` and `refresh` from no
  `DirectoryChunkNode` reads to 81 (`WHEAT_STORE_STATS`): the clean check and `status`
  compare every tracked file against the view's tree, so they are linear in the
  workspace even when nothing changed. Find whether the check can skip directories
  whose chunks match what the workspace last materialized.
- `[ ]` **`wheat-server::fetch_test a_wanted_object_too_large_for_a_batch_comes_in_chunks`
  failed once in a full workspace run (2026-10-26).** It passed alone 5 times and in 6
  loaded runs of the store and server suites; the failing run's output was not kept.
  Rerun the workspace suite a few times and keep the output if it recurs.
- `[ ]` **The core reference model and `initialize` grow faster than linearly
  (2026-10-21).** In the debug test profile, building a 32-change chain with
  `Repository::create_change_with_id` takes 0.3 s, a 256-change chain 35 s; publishing
  them with `RepositoryPublisher::initialize` takes 2 s and 22 s. Tests that need a
  long history build it with the mutator instead (`creating_on_top_reads_no_revision_below_it`).
  Find what in core recomputes the whole history per change, and what `initialize`
  does per object.
- `[ ]` **Every packed put probes every sealed segment (2026-10-21).** In
  `increment_validate` (release, after 7ac9690) a create-and-publish takes 2.3 ms at
  10,000 changes and 6.6–7.4 ms at 100,000. A profile at about 60,000 changes (75
  sealed segments of 127 MB) puts 47% of the time in `SegmentReader::lookup_entry_bounded`
  and `lookup_authority`, 96% of it from `put_records_deferred`'s existence check:
  a locator miss makes `read_keyed` (`packed/catalog.rs`) search every sealed segment
  before trusting the miss, although `read_authoritative_location`'s comment says a
  miss under a matching checkpoint is authoritative. The cost grows with the number of
  segments, so creates keep slowing as the store grows. Options for Bart: check only
  the locator on puts (a damaged locator then costs a duplicate copy, not a wrong
  answer); trust a miss everywhere once the checkpoint matches; per-segment in-memory
  filters so a probe is one memory access; fewer, larger segments through repack.
- `[ ]` **A one-file change stores about 100–150 KB (2026-10-21).** The same run had
  9.4 GB of segments at about 60,000 changes, each change adding one file two
  directories deep. Find which records make up a change's bytes (tree and radix paths,
  sets, state) and whether any of it grows with the history.
- `[ ]` **`checkpoint_stack` warm-up (2026-09-26).** A new store's revisions get
  slower over the first ~400 (single change: 1.5 → 2.6 ms, deep: 4.2 → 6.5 ms), then
  stay flat. The profile shows zstd decoding and malloc in the packed store; the cause
  is not proven.

## Loose ends found in the design-doc audit (2026-09-25)

- `[ ]` **Workspace reads keep their own libc module (2026-10-05).** wheat-cli's
  other operating-system calls now go through `sys.rs`, but `workspace_files.rs` still
  has a `#[cfg(unix)] mod platform` that calls `openat`, `fstatat` and `readlinkat`
  on raw descriptors, beside a non-Unix twin that refuses everything. Moving it onto
  `sys` (open, describe and read-link at a directory) would leave one place for
  platform code. `discovery.rs` (the device that stops discovery at a mount) and
  `store_analyze.rs` (allocated bytes) also keep small `cfg(unix)` branches, whose
  non-Unix halves guess instead of failing.
- `[ ]` **Capturing `.git` paths is not gated (2026-09-26).** Writing paths inside
  `.git` now asks or needs `--allow-dot-git`, but `wheat add .git/config` captures
  one without a word. In a workspace that is also a git checkout that could put
  git's own files into the repository by accident. Decide whether capture should
  ask the same way.
- `[ ]` **`status` lists an untracked directory and every file in it (2026-10-09).**
  A new `newdir/a` shows as `untracked newdir/` and `untracked newdir/a`, and the
  header counts both as "untracked files: 2". Options: collapse to the directory
  as git does, list only files, or keep both and count only files.
- `[ ]` **Combined revisions carry no subsumption evidence (2026-10-09).** When
  integrate combines revisions of one change, the new revision's transition has no
  `subsumed` or `resolutions` entries, even where the combined revisions recorded
  them. Check whether `later_edits` / path history need them carried over.
- `[ ]` **Fetch pushes whole objects, even when the client has the old version
  (2026-09-26).** The push sends every object the walk finds in full. Some objects
  grow with the repository and change with every view: a content-set snapshot is
  about 3.3 MB per view at 100,000 files. Measured by the `fetch_incremental`
  benchmark: one change pushes 6 KiB after 10 changes but 44 KiB after 200. Send
  such objects as deltas against their aligned old counterpart, which the client
  has. Then add a bytes budget to `fetch_incremental`.
- `[ ]` **The size limits for one file disagree (2026-09-26).** `wheat add` takes
  files up to 256 MiB, streaming those over 16 MiB into the store (2026-11-01), as
  status and materialization do; staged Git import takes what
  `StageImportLimits::max_file_bytes` allows, 1 TiB by default (2026-12-07), but the
  direct importer (`import_repository`) still holds whole files within
  `ImportLimits`; the format takes 1 TiB (Q4 of
  `docs/design/wheat-large-content.md`). Which limits the tools apply is step 7 of
  that doc.
- `[ ]` **`content_large_blob.write` took 8.4–9.1 s on 2026-12-07, against 5.5 s on
  2026-11-01.** Measured at a load average of about 4, while adding
  `ContentStore::put_reader`, which leaves that path's per-write work unchanged but
  for one length check. Several store commits landed in between, and the disk
  holding `~/Projects` was 92% full. A/B the commits between `f4fc0346e3d2` and now
  to tell a regression from the machine.

## Benchmarks (2026-09-25)

- `[ ]` **Before the next Wheat release: run the 20 history cases at full size, in release.**
  D7 changed their fixture (`Scratch::create`, `wheat-bench/src/quick/history.rs`): it now
  uses the packed content store and durable publications, as production does, where it used
  loose content with deferred syncs. Their results from before D7 are not comparable, and
  their time budgets were set with the old fixture (`client_history` load 1.0 s, for
  example). The cases: `blame`, `bootstrap_validate`, `browse_history`, `checkpoint_stack`,
  `client_history`, `conflicts`, `content_gc`, `git_export_notes`, `import_finalize`,
  `import_lfs`, `import_resume_wide`, `increment_validate`, `label_frontiers`, `mirror`,
  `path_history`, `revision_merge`, `server_restore`, `server_stage`, `snapshot_export`,
  `state_scan`. Run them on a quiet machine and commit the results file as the new
  baseline. If one misses a time budget, report the figure and its cause; don't raise the
  budget to make it pass.
- `[ ]` **Run `wheat-quick` on Gothab end to end.** `gt profile wheat-quick` needs the
  `serialexp/wheat` mirror, which still showed `mirror_status: "failed"` and 0 commits
  on 2026-09-25. Once it syncs, check that the run passes on `pt-default`, and how
  long it takes there (5 min on a Ryzen 9 9900X).
- `[ ]` **Building 505 changes takes 127 s.** `transition_validate.build.wall` in the
  first `wheat-quick` results: `Repository::create_change` plus two publishes,
  about 250 ms per change in release. Trace where the time goes; it is also 40% of
  the suite's runtime. Lead (2026-09-26): profiling a 20,000-revision in-memory build
  showed most time in `String`/`BTreeMap<String, FileValue>` and `Change` clones, so the
  in-memory `Repository` seems to copy the whole tree and change set per revision.
- `[ ]` **Tighten the quick contract rules.** The budgets came from debug builds (for
  example `deep_stack.*_overhead ≤ 1.5 s`, measured 0.35–0.47 s in release, and
  `add_scale.*.wall ≤ 30 s`, measured at most 5.5 s). Set them from a few `pt-default`
  runs instead.

## Explicit history collapse, repack, and GC

Successive `add` operations intentionally retain immutable revision/view checkpoints
for one stable logical change. The latest revision is the change's complete current
meaning, so users may explicitly collapse unpublished checkpoints without changing
canonical edit identities or the final effective result. Ordinary native publish
preserves the exact local graph; it never compacts history implicitly. The settled
semantics and safety contracts are in `docs/design/wheat-local-cli.md` and
`docs/design/wheat-storage-efficiency.md`.

- `[ ]` **`wheat gc` (destructive).** Reclaim only bytes already unreachable from
  every authority in the backend's scope. Use exact fail-closed marking, transitive
  delta-base liveness, writer fencing, backend inventory, and reader grace periods;
  never decide history retention or collapse lineage.
- `[ ]` **Server-authoritative remote maintenance.** Mark all heads in a fork network
  for structural GC and all sharing domains for global content GC, publish replacement
  segments before retirement, and never let a client sweep shared storage from one
  repository closure.

Squash only makes old objects unreachable. Physical reclamation remains a later GC
operation; repack is independently useful and may run without either squash or GC.

- `[ ]` **Content repack still stops at 250,000 content IDs.** The format cap is
  gone (2026-09-24): a content generation is now a small index of
  16,384-entry shards, each with its own manifest and pack, so the on-disk
  format has no entry limit and readers load one shard at a time. What is left
  is the planner's work bound `ContentRepackLimits::max_content_ids` (250,000;
  the Gothab repo has 208,190). The planner now uses flat per-ID tables
  (~140 bytes per ID, 2026-09-24): at 1M IDs plan takes 8.3 s / 157 MiB and
  prepare 6.7 s / 137 MiB (were 15.6 s / 545 MiB and 21.8 s / 907 MiB). Pick
  the new bound after measuring a repository larger than Gothab. Those can't
  be imported yet:
  - aws-sdk-js-v3 has 14,330 refs, and the importer allows 1,024
    (`MAX_STAGE_REFS`, `wheat-git/src/staged_import.rs`).
  - Both aws-sdk-js-v3 and TypeScript have commits over the old 4,096 edits
    per revision (`TooManyEdits`): aws has 55 of 13,760 commits on main (the
    largest touches 137,525 files), and TypeScript has 25 of 31,611 (largest
    194,543). `02b6445` (2026-09-24) made that limit per file, with a
    revision-wide default of 250,000 (`DEFAULT_MAX_REVISION_EDITS`), which
    covers both. Retry the imports, from new bare clones.
- `[ ]` **Remote packed store runs on a different catalog format than local
  stores.** The remote store (`crates/wheat-store/src/remote_packed/catalog.rs`)
  still runs on the `SegmentCatalogRecordV1` chain, while local stores now use only
  `PhysicalCatalogSnapshotV1`. Decide whether the remote store moves to snapshots
  too (one catalog format). Its `{prefix}/catalog/head` is a `RemoteCatalogHeadV1`
  record now (2026-10-26).
- `[ ]` **Network export validation costs ~2 ms a change.** `StructureExport::finish`
  runs `validate_complete` on every distinct state (about 20 s of a 27 s export at
  10,000 changes, 2026-10-28). Bart kept it for now: make it faster, or drop it once
  there is enough confidence the export is right (`network_export` bench case).
