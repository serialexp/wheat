# Current task

## 2026-12-21: ship the Wheat CLI on macOS and Windows (@hardy-tiger)

- Reported the Linux gate, native filesystem dependencies, and credential-helper/release issues to @wild-whale. Port order: macOS green first; then Windows with a documented, crash-tested journal for replacement; then release/CI/docs and the separate Pages download table. No publishing or pushing.
- macOS committed as `ad32f21`: shared POSIX descriptor-relative backend, Darwin exclusive/swap rename, name iteration from an open descriptor, directory durability and staged-leaf flushing, case-insensitive control-name refusal, CLI gate and suite enabled. The commit also contains the store/Git staged durability and publication changes.
- Native scratch directory on `ruth`: `/Users/bart/wheat-port.3rPDeLJv`; its own Cargo home, toolchain 1.99.1, nextest 0.9.154 and build targets, not the runner’s. Use the desktop SSH agent and explicit argv. Remove only this task’s scratch directory after verification. Initial clippy and 23 focused native tests passed, along with `--version`, `init` and JSON `status`. First full CLI run before the store port: 198 passed, 134 failed (mostly the still-Linux-only atomic import barrier). After store/git integration, initial combined workspace nextest surfaced a lexical-vs-canonical fixture comparison (fixed and passed on ruth), and default macOS 256-fd exhaustion with many directories in one materialization batch (fixed by capping retained handles at 64, with focused scale and bounded-handle tests passing on ruth). A large Git import also reported a missing object at the default fd limit; the same focused test passed at both 1024 and the default 256, and the worker is investigating the intermittent failure. Default-limit rerun with diagnostics is active (job a107c4e5aadc). Native workspace doctests/clippy and release build and smoke passed; the release emitted a pinned-toolchain rust-objcopy/libLLVM warning but both binaries ran. First combined nextest: 1833 passed, 3 failed, 19 skipped; all three failing tests passed in focused reruns. Full native rerun 3b1feb148462 stopped on a missing macOS-only `File` qualification in the worker’s `network_import.rs:300`; worker notified. Both focused default-limit Git reruns passed. Both release scale tests (1,000 staged files and a 1,000-directory restore fixture) passed on ruth. The worker qualified `fs::File`; the full native rerun passed 1,837 tests (19 skipped), and the scratch directory was removed. Linux focused nextest passed 44/44 and full nextest passed 1,875 (19 skipped). Local release benchmark build restarted as 34bdea97dcdb after a supervisor shutdown. Jobs use at most two build workers.
- The Pages list was committed locally as `5510fba`. All seven archive IDs and SHA256SUMS match the public v0.3.16 release; the two local markup tests and browser render passed. No Pages deployment.
- Before Windows, investigate the intermittent Git object miss. Stock gix-odb 0.84.0 discards errors in `dynamic/load_index.rs:122–195` and marks failed opens missing in `dynamic/types.rs:167–183`. Linux fd limit 24 on the full fixture failed differently (SQLite CannotOpen during finalization). Linux reproduced real packed-index EMFILE being reported as NotFound, even when retrying on the same handle after releasing descriptors. Fixed in `7e96856`: return typed retryable source I/O, preserve the failed index cursor, and serialize transient index opens per ODB. Across 48 mapped packs the regression counts zero additional retained descriptors. Linux nextest `b0006bba382d` passed 137/137, including CLI classification and the 600-commit fixture. Ruth focused run `7522e513a064` passed 76/76, including atomic import source-I/O handling and retry. The original intermittent macOS failure is still unattributed.
- Read-only review placed `ad32f21` on hold before Windows. Outstanding: native-equivalence preflight and atomic spelling-only renames, descriptor-anchored workspace inventory/root/metadata, macOS cleanup power-loss barrier, real handle bounds and propagated walk errors, locking tests and docs. Keep throwing no away lookup causes. Git-index worker owns gix vendoring/typed errors; store worker owns depth bound and awaits network lock decision; metadata worker owns metadata and macOS lock test gates. `sys::Rename::Replace` added for descriptor-relative metadata publication; workspace-root symlink regression added, failing-first build requested (3c8471fee917). Use real APFS on ruth before signing off. Second isolated scratch is `/Users/bart/wheat-review.MD8Tzmzi` with 1.99.1 and nextest installed locally; remove it when done. Review-repair changes not yet committed: anchored workspace read roots and replacement inventory, bounded cached stat and inventory depth, propagated untracked-walk I/O failures, and added journal-before-progress device barrier. Tests/builds were queued or blocked by parallel gix-odb work. Name-equivalence design is `docs/design/workspace-name-equivalence.md`; Codex/Antigravity reviews found real decision points, reported as #14729. Implement after the response, not with a speculative fallback. Bart approved store-wide shared/exclusive name-mutation gate (#14698), delegated to store worker. Alias tests are being added in workspace_name_equivalence.rs; reviewers raised atomic spelling-only no-ops and concurrent source mutation, awaiting #14729. Direct Darwin F_FULLFSYNC is now used for journal publication and cleanup ordering, and cleanup re-syncs the terminal record before removing replay evidence. Targeted Linux post-edit nextest f3a64d5f7254 and isolated APFS nextest 9ed0bad5c89a are running/queued; recopy/rebuild after subsequent edits. The fd-bound regression now counts actual descriptors. Documentation correction committed as `bd040b0`. Remaining containment work: thread the held WorkspaceLock root/control into its callers and all transaction operations; use metadata handle helpers from the metadata worker.
- Workspace review follow-up: `WorkspaceLock` now holds both root and control descriptors; live materialization reads/writes and journal/transaction/recovery operations use those handles, as does metadata publication in recovery. Added deterministic root/control pathname replacement tests. Ruth default APFS run `7522e513a064` passed 76/76 before selection-recovery publication was also anchored; current native run `7b3a309c8ccb` passed 74/74 including restore, materialization recovery, and both lock regressions. Native sys runs `c0bd69c0a482` and `fa68148c2fb3` passed 7/7 (the latter includes trailing slash and dot spellings). The walk-error repair was independently tested on Linux (`1dc00f97ff27`, `f3a64d5f7254`) and APFS and committed as `18f69e8`. Linux earlier combined targeted run `f3a64d5f7254` passed 19/19; metadata worker also reported full Linux client/CLI 498/498 on its snapshot. Sys primitives committed as `e67d100` after native verification and the preceding full Linux run; the Linux exact trailing-spelling regression job `a05c0d688fdf` is still waiting for a build slot. Metadata worker notified that the prerequisite landed. Linux targeted job `eba2dfe29e4f` passed 62/62, and the metadata prerequisite landed as `df224d6`. Linux release benchmark build `34bdea97dcdb` timed out in compilation, not a benchmark result. Failing-first APFS run `9ac295fd8832`: all six alias tests failed as expected (ASCII and Unicode preflight collisions in leaves and parents, case-only leaf and parent changes). Steering approved policy A on #14729/#14765: verified atomic leaf respelling, refuse unsupported pairs and all automatic parent respelling before intent. Windows remains gated on APFS/Linux and the store review. In-progress code: parent owns `materialization.rs` and `materialization/namespace.rs` (namespace candidate grouping, pinned-tree journal authentication, journal-first per-parent replay), native primitives worker owns `workspace_names.rs`, its registration, and `sys.rs`, CLI test worker owns `workspace_name_equivalence.rs` and harness. Ruth initial integration compiled after two type fixes; default APFS run `f059a6815ed0` passed 7/9 (atomic leaf rename, replay, all four target collision cases, journal authentication), with two diagnostic-only failures. Parent guidance now says manually; the stored untracked alias diagnostic is implemented and passed both APFS variants. Native primitives passed 4/4 each on default APFS and a 2 GiB case-sensitive APFS sparse image (`f44b9cfbcbaa`), including countable marker/scan bounds. Case-sensitive APFS integrated job `76702ef32aba` passed 13/13. After the untracked diagnostic fix, integrated nextest `988fb61b1884` passed 14/14 on each APFS variant, including both spellings in the alias diagnostic. This snapshot does not yet exercise manual parent rename followed by a retry. Implemented non-mutating adoption for canonical same-value removal/addition pairs below a user-renamed directory; exact ancestor and leaf spelling, native alias equivalence, and pinned content are rechecked on preflight, replay, and before publication. Default APFS `52f5873462d1` compiled and passed the existing 14 tests after this edit, and the final native focused run `3702291817b7` passed 15/15 on both APFS variants, including the manual retry (tracked bytes and untracked sibling preserved) on default APFS and concurrent source edit preservation where native respelling is supported. The focused Linux suite subsequently passed all 15 cases on its byte-exact test volume. Store pre-fix snapshot job `bcac791d8a8a` failed all six expected regressions; fixed build `8e83e9305dc2` reached tests and reproduced `a_bundle_with_no_repositories_is_refused`; native default APFS `1c1be982f48c` passed 43/44 with the same empty-bundle failure (`network_import.rs:531` NotFound). Store owner retained the empty-bundle fixture’s TempDir; native rerun `3ba6932b7b47` passed 44/44 and Linux rerun `3798eca65e3a` passed 46/46. Store commits `edb5890` and `061bdab` bound stage descriptors and import name locks and use anchored publication renames. Latest primitives and sys tests `604753148fec` passed 12/12 on each APFS variant. Default APFS broader run `5f24651ee8f1` passed 504/504 with the known untracked diagnostic test excluded pending the fix. Linux focused alias suite `fb8aab316994` passed 15/15. Native primitives landed separately as `ad6eb4f`; Linux casefold was not exercised on a casefold-enabled volume. The image is mounted at `/Users/bart/wheat-review.MD8Tzmzi/apfs-case-sensitive`; detach it before removing task scratch. Verify linear countable wide-directory work and both APFS modes, and confirm manual parent rename guidance and the subsequent retry. Current failing edge to verify: old pinned descendant paths can still resolve through the user-renamed parent; treating those as ordinary deletes risks deleting the now-correct target. Fix the retry by distinguishing exact stored ancestor spellings and authenticating the already-placed target, not by relaxing the deletion check. Keep the pinned-tree delta as the authority for both logical paths. Any existing target subtree entries not part of the delta (including untracked siblings) must be left untouched. Recovery must revalidate any journaled non-mutating adoption before metadata publication; merely dropping canonical installs would conflict with `authenticate_install_list` and could leave a restart unable to proceed. Suggested representation: a separate journal field for canonically paired removal/addition paths under an exact native-equivalent source/destination ancestor pair. Re-derive both values from the pinned trees and match the suffixes by bytes; only adopt an unchanged exact target leaf. The adoption must not authorize any leaf or directory rename, removal of the aliased source spelling, or changes to a descendant absent from the canonical pair. Verify on both APFS variants and Linux with the CLI regression.
- Windows design exploration started after the review gate cleared; Windows implementation has not started. Local installed x64 targets: `x86_64-pc-windows-msvc`, `x86_64-pc-windows-gnullvm`; MinGW GCC and Wine installed, but no `x86_64-pc-windows-gnu` Rust target on the pinned toolchain. No real Windows host. Pages must label already-published v0.3.16 macOS/Windows assets server-only until a published version actually ships the CLI.

## 2026-11-06: Gothab Phase 6 pieces (@calm-lynx)

Bart's order: blame (471446a, `wheat blame`), forks (nothing on Wheat's side; walrus
writes Gothab's opener), the embedder write, hidden labels, then GC. Tag all of
it together later (v0.3.5), only on Bart's go-ahead.

- Embedder label write: done (0f5775c; `ExpectedLabel::{Absent, View, Any}` in
  091359c, the request digest a `ServerWriteRequestInputV1`). Binschema pin moved to
  1141fb2 (efd5ee6; additive `encode_measuring` only). Rebuild binschema with nvm's
  node (`~/.nvm/versions/node/v24.22.0/bin`) and `node_modules/.bin/tsc`.
- Server edits and merges: done. Bart chose (2026-11-07) a two-step stage:
  `open_stage`, `ServerStage::build` (the store's mutator over the stage),
  `ServerStage::submit(write, intent)`. Retries: Wheat's digest at first, then (after
  walrus's crash-retry gap, with Codex and Antigravity consulted) the embedder's
  `intent` digest plus a `published(entry, principal, key, intent)` lookup. Documented in `wheat-native-protocol.md`, "Embedded
  in Gothab"; bench case `server_stage`.
- Receipt limits in the `HeadStore` contract: Bart chose (2026-11-07) that Gothab
  drops its copied 1024 cap and keeps receipts by age, with the limit declared
  (`HeadStore::receipt_limit`), `ReceiptLookup::Trimmed` from a capped store,
  `published` answering `Submission::Unknown`, and a conformance check
  (`heads::conformance::check_head_store`, feature `conformance`) Gothab runs.
  The local file head keeps its 1024 cap (`Some(1024)`).
- CI checkouts of one exact view (walrus's slice 4d question): Bart (2026-11-07)
  "just materialize view ID X", label commands refuse until a switch to a label.
  `wheat switch --view V`, `wheat clone URL DIR --view V`; `WorkspaceMetadataV2`
  with an optional label; status JSON schema 3; test `wheat-cli/tests/pinned_view.rs`.
  Documented in `wheat-local-cli.md`. Walrus to be told once committed.
- A workspace that holds its own store (walrus: CI job containers mount only the
  checkout): Bart (2026-11-08) "give it --store-in-workspace". `clone`/`init
  --store-in-workspace` put the store at `.wheat/store` (`StoreLocation`, `NewStore`
  guard in `workspace_lifecycle.rs`); test `wheat-cli/tests/store_in_workspace.rs`.
  Open for Bart: such a workspace only works at the path where it was made (metadata
  records the absolute store path); making it survive a move is a separate change.
  Walrus (2026-11-08): Gothab CI never moves a checkout, so it doesn't need that. It
  will use the flag once a tagged release's run completes.
- Hidden labels: done. Bart chose (2026-11-07) that they stay in the local head
  exactly as on the remote (clone, fetch and publish move them as before) and are
  only left out of `wheat labels`, which lists them with `--hidden`; glob patterns
  on the remote binding (`wheat clone --label GLOB`, `wheat remote labels
  --add/--remove GLOB`) list what they match; naming one directly always works.
  `remote.meta` is now `RemoteConfigV2` (`shown_hidden_labels`); older files no
  longer decode.
- GC: Gothab content first. Designed in `wheat-network-maintenance.md`, "Gothab's
  content (2026-11-06)"; G1–G4 decided through walrus (last-named time, stamped at
  put, references recorded at put, mark per host and sweep in Gothab's worker).
  Done: `record_info` (fdf8ded), `ContentMarks`/`sweep` with the bench case
  (a472476), and naming (847bc74 `needed_to_read`, 678df28 the `ContentNaming`
  hook with renewal at commit). Bart chose (2026-11-07) that Wheat names the whole
  closure (chunks, parts, delta bases), so Gothab's `named` only stamps rows.
  d8ac395: batched `reclaim(ids) -> reclaimed ids` (≤ `SWEEP_PAGE_IDS` per call) and
  a collection's start in the mark file (`create(path, started)`, `merge` refuses an
  earlier input); walrus told. Open, in TODO.md: a chunk reused as a stored delta
  isn't named with its base, a join after a forced publish can re-add unnamed
  content, publish delta bases come from the base view (so there are hardly any), and
  a store failure during upload drops the connection instead of answering "publish
  again" (fixed, db896bc).
- Secret-sweep API (walrus's request, Bart okayed 2026-11-07): done, 86c9e4e
  (`RepositoryBrowser::state_trees`/`state_edits`, bench case `state_scan`); walrus
  told.
- Next: nothing of Bart's order is left; waiting on Bart for the v0.3.5 tag.

## 2026-10-30/31: Wheat hardening for the Gothab integration (@calm-lynx)

Bart: I coordinate the Wheat–Gothab integration, backend move first. @wise-walrus
(~/Projects/gothab) does Phase 2c/2d and the move into gothab-gitd-client, but no
Phase 3/4 and no wheat dependency yet. Meanwhile I harden Wheat.

Done (not pushed): blocking store work off the async threads (f9c7775 fetch,
e6fff2c publish with an owned-handle stage, d61bf36 local head store), batched delta
writes and `existing_ids` without listing the bucket (a881e5b), the structural
walk's radix revisit cap (3b1b36a), the same cap in every radix diff, so the fetch
union is bounded (57da2be, Bart: "something like 1000 or 10k", 10,000), and a
packed store reading its content generation whole only once (491063f, Bart:
"validate it once and keep it unless it changes").

Large blobs (2026-11-01): Bart chose to stream everything and to store only the
changed chunks of very large blobs. `docs/design/wheat-large-content.md` has the
design and its checklist. Decided: chunk blobs over 16 MiB, FastCDC 1/2/4 MiB, a
chunk is a `ContentId`, the format takes 1 TiB, manifests stored as sent, our own
FastCDC, a two-level manifest (parts of 1,024–16,384 chunks past 4,096), at most
64 MiB of manifests per answer. Steps 1 (format), 2 (store), 3 (protocol:
`ContentManifest`, `ContentFetchEnd`, `ManifestArrivals`) and 4 (client, finished
2026-11-05: materialization through `ContentStore::reader`, long files placed whole by
edit move, conflict resolution and publish without reading, guarded targets refused
from their length) are committed; the design doc's step 4 entry lists the commits.
`wheat cat --no-limit` streams past the 8 MiB bound (JSON as lines of base64 parts).
Step 5 (Git bridge, 08297cf): export streams chunked blobs into Git; import streams
long blobs from `git cat-file` and maps them in the journal's `blob_content` table.
Step 6 (verify, bundles) is committed (6988ec3). Step 7 (2026-11-05/06) is in
progress: committed are the bench launcher (94ac059, a child's `wait4` peak counted
the case's own size), the server's content fetch read a batch at a time (69b5261,
clone of 1 GiB: 1222 → 153 MiB server peak), a symlink-read buffer fix (4d874fe) and
the `.wheat.json` file limit for add (cf3fa62, on provisional answers; see the design
doc). Uncommitted: the bench cases `large_file` and `large_file_git`
(`crates/wheat-bench/src/quick/`), waiting on Bart: at 1 GiB the Git cases' peaks
(push 1084, import 1028 MiB) are git's file-backed mappings of the object
(`pack-objects` anon 0.7 MiB, file 1080 MiB; `cat-file` drops to 70 MiB with
`core.packedGitWindowSize=32m`), not Wheat (36–72 MiB). Then: budgets from the
measurements, results under `bench/results/`, and the stat cache with sampled status
(design doc, open points unanswered). The Projects disk was full on 2026-11-01 (I deleted wheat's
`target/debug/incremental`; `gothab/` is 717 GB).

2026-11-06: path history is done on the Wheat side (5463c0c, 27f10ea, 0b93e51,
`docs/design/wheat-path-history.md`); gitd's part is @wise-walrus's in Gothab. The
stat cache with sampled status is committed (1e8478d, with fc8cdc4 and 3bc48fd found
while profiling it). Next, per the large-content doc's Outstanding list: the stat
cache on materialize and add. Not started. The catch: materialization renames a staged
file into place, which changes its ctime on ext4, so the stamp must be taken by name
after the rename, racing a writer between the rename and the stat; compare the
post-rename mtime, size and inode with the staged fd's fstat before recording. Waiting
on Bart (TODO.md, 2026-11-06): the 1 GiB status read cap (a file over 1 GiB fails
status) and the locator `quick_check` on every open. Also waiting: Bart's OK for a new
tag for Gothab (77cb287 and the path history).

Not yet measured cleanly: the fetch_incremental A/B for 57da2be ran under a load
average of 32 (counts unchanged, wall times noise); rerun when the machine is quiet.
v0.3.0 is tagged (523c343) and pinned by Gothab; v0.3.1 adds `RepositoryDeleter` (691796b) for Gothab's delete but has no release binaries (its release workflow lacked `artifacts: write`); v0.3.2 is the same code with the fixed workflow.

## 2026-10-26: V1 format blockers (@calm-lynx) — Bart: "lets work through all the blockers in order"

Done and pushed: varints, durable JSON → BinSchema, wide directories (chunking, design
doc complete), handshake capabilities (ebe6d94), and blocker 5, the frontier index:
Bart chose option 1 on 2026-10-27, a local SQLite cache (`frontiers.sqlite` in each
store), so it is no format change (`docs/design/wheat-frontier-index.md`, complete).
No format blockers are left on the list.

## 2026-10-22: desktop client (@calm-lynx) — Bart: "read the design for the wheat gui and try to build that"

Design: Claude Design project `0dfb95ac-…` (see CLAUDE.md), comp `Wheat Client.dc.html`.
Bart chose: new crate in this repo, a new `wheat-client` library both the CLI and the
GUI call, and "Workspace + Changes first", fully against real data.

Done:
- 5d1a1a6 `crates/wheat-desktop`: Workspace and Changes screens with wgpu-gameui
  (git dep on serialexp/wgpu-gameui at a pinned rev). `--render-ui PATH [--screen
  changes] [--fixture | --workspace DIR]` renders headlessly; `app_tests.rs` drives
  clicks through `App::build_ui`.
- e30bef6: wheat-cli's service modules moved into `crates/wheat-client`;
  `outcome.rs` holds `Success`/`CliFailure`/`OutputFormat`; the CLI keeps `main.rs`
  and `command_output.rs` (emission).
- f8a96ae typed reads: `workspace_status::read`, `active_changes::read`,
  `workspace_diff::compare`, `history::{read, entries, revisions}`,
  `workspace_lifecycle::entries`. 4b00e8e `authoring::{add, create_change,
  select_change, restore}` (add asks a caller callback before moving edits).
  9cf2450 `workspace_lifecycle::init`, `frontier_service::read`,
  `DotGitGate::Refuse`. The CLI arms call all of these.
- 5252603 `live.rs`: the desktop's default backend. A change carries
  `revision_count` (its generation + 1) and only its latest revision until expanded,
  when `Request::Revisions` reads the chain. Change ids show their last 8 hex digits
  (UUIDv7 prefixes are timestamps).

- Bench case `crates/wheat-bench/src/quick/client_history.rs` (Rule 20):
  `history::entries` at 1k/5k/20k changes; at 20k it reads 4.01 objects and 11.9 KB
  per change in 0.64 s (budgets 5, 16 KiB, 1 s).

Open (TODO.md "Desktop client"): refresh/switch still in wheat-cli main.rs, no
edit-move confirmation dialog, empty stat column, five lock acquisitions per load,
the diff-deadline flake and the leaked test stores.

## 2026-10-21: mutations proportional to what they touch (@lucky-raven)

Incremental validation step 6 is done (7be8dc0). Benchmarking it (new case
`crates/wheat-bench/src/quick/increment_validate.rs`, uncommitted) showed the
validator at ~1 ms for a one-change increment at 2,000 changes, but **creating** a
change linear in the history: `open_repository` reads every revision the effective
view selects and `descends` one application per change (3 ms per create at 100
changes, 73 ms at 2,000, ~450 ms at 10,000). Bart: "new changes are fast, searching
back through history is slow ... this is fine because new changes are the operation
you do often." Imported change IDs stay UUIDv5 (deterministic across imports).

Plan, Bart chose (a) for the frontier:
1. `Active` holds only the changes from the mutation's spot upward. `open` reads
   state and the effective view; each operation finds the lowest position it
   touches and loads the changes above it (walking composition parents down from
   the effective view). Create: the order index gives the spot (first position after
   the last dependency whose change ID is higher), so a v7 change on top loads
   nothing. Revise/resolve/rebase/rewrite: from the lowest touched change. Duplicate
   and dependency checks become revision-map lookups.
   **Done**: `Active` holds `placed` (change + composing application) from `from` up,
   loaded by `PersistedRepositoryMutator::load_from` along `ApplicationOrder.previous`.
   Create loads nothing when `highest_change_from(effective, above deps)` is below
   the new ID, else from above its dependencies; revise from the lowest revised
   change; rebase from above `onto`; resolve loads nothing (its revise does); squash
   loads all. `later_edits` takes the session `&mut` and loads from the change, which
   the revise in the same session reuses. Tests in `repository_mutation.rs`
   (`creating_on_top_reads_no_revision_below_it` and two more).
2. `descends` walks composition parents from the effective view down to the basis's
   weight: cost = changes since the basis.
   **Done, cheaper than planned**: the view the effective view was composed through
   at the basis's size is the target of the application at that position, found by
   `RepositoryReader::application_at` along the skip chain (O(log n)); every
   composition parent has a lineage edge (I1), so no path check. `follows_path` is
   gone. Fallback is the forward search, as before.
3. Store the dependency frontier ("tips": selected changes no other selected change
   depends on) on each view as a new radix set (format change in place, modelled on
   `ProjectedCommitSet` in 9b5794e). `apply_step`: tips' = tips - deps + {change}.
   Validated in the composition check (I1) by a set delta, full and incremental.
   `create_on_frontier` reads it instead of building the whole graph.
   **Format and validation done** (`ViewRecord.tips`, `ChangeSetNode` kind 22; tests
   in `view_order_validation.rs`, `workflow.rs`, `semantic_checks.rs`). The two
   read-count tests in `repository_integration.rs` now bound growth at a quarter
   read per added change: the new view IDs reshaped the hash-keyed radix sets
   (retained, lineage), which grow with log of history, and tipped a fixed +16 slack
   (89 → 107 reads at 24 → 192 changes, 136 at 1,536; tips themselves read 3 at
   both). `create_on_frontier` reads the tips (done).
4. Bench `increment_validate` uses `create_on_frontier` like the CLI, records create
   and validate cost at 1k/10k/100k; release run, results committed.
   **Done** (2d39460, results 02727d3 and 2048232). Validate: ~1 ms and 117/126/151
   reads at 1k/10k/100k. Building to 100k took 1,073 s; a profile showed full locator
   rebuilds, because deferred bulk packs left placeholder locator rows for
   block-compressed records. Fixed in 7ac9690: 438 s now. Mean create is still 2.3 ms
   at 10k and 6.6 ms at 100k, with spikes up to 0.7 s. What remains is every packed
   put probing every sealed segment (TODO.md, "Every packed put probes every sealed
   segment", options for Bart), and ~100–150 KB stored per one-file change (TODO.md).

Bart: the put-probe numbers are fine as they are (2026-10-22); the TODO entry stays.

Step 7 (2026-10-22): budgets done (3a518b6, see the design doc's order of work).
Forced is `validate_envelope`. Bootstrap: Bart asked to try the incremental
validator from an empty state before deciding; `validate_bootstrap` exists and is
2–2.7× faster than full validation at the same reads and memory (bench
`bootstrap_validate`). Bart: Bootstrap for clone, full validation for forced
publishes and fetches (2026-10-22).

Step 8 (2026-10-22): done. `Arrival { Extends(old), Bootstrap, Forced }` and
`validate_arrival` in wheat-store; the server publish, clone, fetch and the joined
fetch after a publish call it (details in the design doc's order of work). Release
`fetch_incremental` and `publish_contention`: results
`20261022-005122-c4387e0fcfad.tsv`. Against 20261021-054251 (ten commits earlier,
format changes in between, so not this change alone): server CPU per publish
unchanged, catch-up fetch 74 → 102 ms, revise fetch 96 → 114 ms, one-change fetches
unchanged.

Step 9 (2026-10-22): done in 314e786; the Git push part (`push`, `push_tag` in
`crates/wheat-cli/src/main.rs`) went in with @calm-lynx's f8a96ae. Release
`git_pull_incremental` (with the push hunks): late pull 2.1 → 0.27 s, late push
2.1 → 0.24 s (results `20261022-012352-d9b1799c7754.tsv`).

Step 10 (2026-10-22): done; incremental validation is complete (details in the
design doc's order of work). `increment_validate` now has logarithmic contracts
(reads per bit of history ≤ 125% growth for validate and create, bytes ≤ 150%) and
a flat-directory shape without a contract, which found "A change in a large
directory reads and writes the whole directory" (TODO.md). Next: plan 2, label
moves (`docs/design/wheat-label-moves.md`).

## 2026-10-21: Git push/pull round trip (@calm-lynx)

Bart: "start out building a test case for git based push/pull workflow so that we
know the happy path works and stays working ... It's fine if the test fails." His
choices: the command is `wheat pull <git-url>` (a Git remote recognised and imported
incrementally, then integrated); unpushed Wheat changes end up **on top of** the new
Git commits (like `git pull --rebase`), so the next push fast-forwards; and Wheat's
own pushed commits come back as the same changes (same store), not duplicates.

- **Done 2026-10-21**: `wheat pull <git-url>` is implemented and
  `crates/wheat-cli/tests/git_round_trip.rs` passes. Pieces: wheat-store
  `repository_rebase.rs` (036e0e3); wheat-git `pull.rs` and the projection's commit
  refs (`bridge.rs`); wheat-cli `git_pull.rs` and the URL dispatch; tests
  `git_pull.rs` (15) and `integrate.rs` `a_git_pull_waits_for_integrate`; bench case
  `git_pull_incremental` (results `bench/results/wheat-quick/20261021-033448-*`).
  Profiling found pull paying full validation twice; the label lookup no longer
  validates, and the remaining one (`frontier_service::list`, 2.7 of 3.2 s at 2,000
  commits) goes with incremental-validation step 9. Follow-ups are in `TODO.md`
  ("Found while dogfooding").
- B1 (push dropping changes before a reused anchor) fixed in 6d46522.
- Bart's decisions (2026-10-21): conflicts while reapplying are **durable
  conflicts**; merges are **first parent only** (one change per first-parent
  commit, edits vs first parent); commits this store pushed are found through new
  **reverse refs** written by push (commit-keyed, O(log P)); the **label stays**
  where it was imported and the workspace selects the new frontier; a rebased root's
  dependencies are **only the new tip**; rebased metadata is **like git rebase**
  (author kept, committer = puller, now); the branch is the **label's Git ref**
  (`original_git_ref`) with a `--from` override, refused for native labels without
  it; and pull **requires a single frontier** (integrate first). Mine, Bart may
  override: a rebased revision is authored at its old spot (one path, valid when it
  conflicts); a pushed commit's tree is re-hashed and compared as push does; a known
  commit off the workspace's path is refused.
- Plan (from a planning pass): wheat-store `repository_rebase.rs`
  (`append_and_reapply` via `compose_authoring`, with `PendingRevision` gaining an
  `authored: Option<(ViewId, TreeId)>`, plus `ensure_continuation_edge` so the old
  frontier stops being a leaf); wheat-git `pull.rs` (`prepare_pull`: lock, observe,
  fetch, bounded first-parent walk to a known commit, proposals built with
  `tree_diff::tree_edits`/`metadata`); wheat-cli `git_pull.rs` and URL dispatch in
  `Command::Pull`; bench case `git_pull_incremental`.
- Investigation findings (all in `TODO.md`, "Found while dogfooding"): import
  rebuilds a fresh state and is bound to a source snapshot; the Wheat→Git mapping
  is only the store's `projections/git.git` refs; imported changes depend on the
  first parent only; and push skips applications before a provenance-matched tip
  without a tree check (`export.rs:238/282`, the B1 bug), which an integrate-based
  pull would hit as soon as the native change sorts first.

## 2026-10-20: hash content once (@calm-lynx)

Bart, on the protocol follow-ups: "use publish key and batching small files is a free
win here. We should probably hash content only once if possible." Batching is done
(65bb956) and so is `publish_key` (3d15d42). For hash-once, Bart chose a **verified
type**: a `VerifiedContent` made where bytes come in (server upload, client fetch,
local capture), carried through stage, validation and store, none of which re-hash
it. Keep every hash that is the only guard (bytes read from disk or S3, delta
reconstruction, external snapshots).

Measured map (Explore agent, 2026-10-20): a server-published blob is hashed 5–6
times before it is durable, a fetched blob 4, a `wheat add` file about 7; every
packed read is hashed twice (`verify_logical`, then `catalog.rs:1423`); transition
validation (`repository_transition.rs:161`) reads and hashes each new blob only to
check it exists. `ContentItem` (`repository_store.rs:23`) already carries content
into every backend.

Plan, one commit per stage:
1. A content-hash counter and a contract that counts bytes hashed per published
   byte; record the baseline.
2. Write path: `VerifiedContent` in wheat-core; stage, `ContentItem`, packed
   `put_publication`/`content_records`/`validate_record`, loose and S3 puts take it.
3. Validation checks existence, not a full read.
4. Local capture (`edit_capture` → `ContentWriteBatch` → `put_many`).
5. Read side: the second hash on packed reads, and seal/repack re-hashing records a
   verified lookup just read.

Progress:
- Stages 1–3 are done (one commit): a published blob goes from 6× to 1× on a loose
  server. `VerifiedContent<B = Vec<u8>>` (owned or `&[u8]`); `ContentItem { content,
  base }` now lives in content_store.rs; `ContentBackend::put_many` and every
  `ContentStore` put take verified content; the packed catalog takes `CheckedRecord`
  (made by `check`, `content` or `object`); `ContentStore::contains` on a backend and
  step-5 validation use `logical_length` (metadata only). Contracts:
  `a_published_blob_is_hashed_once`, `verified_content_is_stored_without_hashing_it_again`.
- There's no end-to-end count for the client fetch: CLI tests run the client as a
  subprocess, so the in-process counter can't see it. The fetch mints one
  `VerifiedContent::check` per blob (remote.rs `stage_blob`), and the store contract
  covers the rest.
- Not benched yet. When I tried, @lucky-raven had an in-flight `structural_delta.rs`
  change (publish path), so the bench would have measured their code too. Run
  `just bench` once the tree is quiet and commit the results file.
- Stage 4 done: `CapturedEdit::content`, `ApplicationResult::generated_content` and
  `ContentIo::store_generated` carry `VerifiedContent`; capture hashes each canonical
  snapshot once (it hashed it twice, then `ContentWriteBatch::put` a third time);
  `ContentWriteBatch::put_verified` and `ContentStore::put_verified` (public now) store
  without hashing. The CLI, the Git importer (`edits_between`, `tree_diff`) and
  `repository_mutation` use them. Contracts: core `captured_content_is_hashed_once`,
  store `verified_content_is_staged_without_hashing_it_again`. Still hashed twice on
  `wheat add`, by design: the workspace scan hashes raw file bytes to compare with the
  index, and capture hashes the canonical (newline-normalized) bytes, which can differ.
- Stage 5, packed reads (Bart chose "verified envelopes"): a read hashed 3× from a
  sealed or active segment (reader, catalog again, `resolve_delta_chain`), 2× from the
  bulk tail, and staged/pending reads re-hashed verified blobs. Packed readers now return
  `VerifiedPayload` (made only by `verify_logical`/`verify_payload`); the catalog no
  longer re-verifies; `ContentBackend::get_stored` returns `StoredContent::{Verified,
  Envelope}` and `resolve_delta_chain` hashes only envelopes. Seal rebuild and metadata
  repack write the read payload as a `CheckedRecord` without re-checking it, and
  `prepare_delta_record` takes a `CheckedRecord`. Contracts:
  `a_packed_content_read_hashes_its_bytes_once`,
  `content_reads_beside_a_content_generation_hash_once`,
  `staged_content_reads_back_without_hashing`.
- Stage 5, resolve: `ContentIo::resolve` and `apply_edits`'s resolver return
  `VerifiedContent`; `apply_edits` compares ids instead of re-hashing, so it hashes only
  the content it generates. `resolve_delta_chain` returns `VerifiedContent`, exposed as
  `ContentStore::get_verified` (used by the store `ContentIo`, repository verify, the Git
  importer and `wheat move` replay). Contract: core
  `application_hashes_only_generated_content`. Still hashed per call: `FileBytes::value`
  in `edit_move.rs`.
- Benched at e0705d4 (`20261020-040238-e0705d419805.tsv`, all 16 cases, none failed).
  No full-suite run exists from before the hash-once work; the only cases shared with
  65bb956 (head_receipts, publish_contention, remote_latency) didn't regress, and
  1–2-writer server CPU per publish fell ~20%. Bart then allowed a `git init` in a
  scratch export, so 65bb956 got a full run plus repeats (results not committed: the
  scratch repo's rev stamp is fake). With 2–3 runs per tree (65bb956 / 01013f1 / HEAD):
  publish_content add 1.8–2.0 s → 1.3–1.9 s, publish 1.8–2.2 s → 1.4–1.8 s, add_scale
  add_modified 4.3 s → 3.6 s, deep_stack moving 1.03 s → 0.86 s. Clone wall and
  packed_append overlap across trees (noise). Clone server peak RSS was 64–119 MB at
  65bb956 and a steady ~64 MB since. fetch_incremental's +13% objects / +26% reads per
  change come from e0705d4 (fetch-walk fix); at 01013f1 they matched 65bb956.
- Objects (not content) are still validated twice on remote_packed seal (at
  `put_if_absent` and again via `CheckedRecord::check` in `seal`). That's out of
  scope; it's noted here.

## 2026-10-09: integration (pull) — Bart: "clean up those small items. Then pick up
integration, since nobody can use the thing without it."

### Small items: done

- 71b5f70 content fetch ends with an Error for an unreadable blob (was a hang).
- d8a0c41 websocket message limit 16 MiB on both ends (frame limit already was).
- d8b293a publish seals objects before the head moves (was after: S3 head could
  name objects never stored); seal error no longer leaks its message.
- a563fb1 a directory and a file can trade places in one revision (reader,
  edit application via `apply_final_edits`, capture settlement, lookups).
- d69d379 `wheat ignore import`.
- New TODO: `status` lists an untracked directory and each file in it.

### Integration: Bart's decisions (2026-10-09)

- Fetch with unpublished work: **union** the remote state into the local one.
- Labels on fetch: **three-way** against the last fetched manifest; a label both
  sides moved differently makes fetch refuse and list them.
- UX: **`wheat integrate`** (join the active label's frontiers, or chosen ones,
  into one view and materialize it) **and `wheat pull`** (fetch + integrate).
- Divergent revisions of one change in the joined frontiers: "Order them by date
  and see if the changes in the revisions still apply on top of one another? At
  worst we get the same changes in a new revision." Reading: earlier revision
  (by date) + the later one's net edit changes since their common predecessor
  → a new revision with the earlier as predecessor. Open: what to do when that
  merged revision does not apply cleanly (authored revisions must be clean) —
  default plan: refuse, naming the change and paths; ask Bart if it comes up.

### Facts that shape it (from research)

- State = base_view + change map + lineage map + content manifest + 4 retained
  sets, all grow-only. Labels live in the envelope, outside the state.
- Publish validation (`repository_transition.rs:45-206`): same base_view, retained
  sets only grow, old lineage edges kept, change map entries added/changed only to
  retained objects, content only grows. Labels unchecked; publish sends the local
  manifest wholesale.
- Mutations never move labels; new work shows as descendant frontiers (leaf views
  of the lineage below the label's view). Integrate = join frontiers
  (`compose_changes` in the design docs): reuse revisions, new applications/views,
  durable conflicts, continuation edges from each joined frontier.
- Retained changes must not hold two change objects for one ChangeId
  ("duplicate change identity"), so the union refuses a ChangeId whose change
  object differs between the sides.

### Step 1 notes

- `crates/wheat-store/src/repository_union.rs`: `RepositoryReader::union_states`,
  `union_envelopes(base, local, remote)`, `merge_labels`, `RepositoryUnionError`.
- `radix::union` is now paired_diff + update_batch (was: read both whole; its doc
  comment claimed otherwise). `ChangeMapStore::union` (DivergentEntries error),
  `ViewLineageMapStore::union` (child-set union per shared parent).
- `native_fetch` keeps local work (`kept_local` in JSON); `--force` takes remote.
- Tests: `crates/wheat-store/tests/repository_union.rs` (union == both histories
  recorded in one repo; read count 41 vs 55 for 16 vs 160 shared changes),
  `crates/wheat-cli/tests/remote_fetch.rs` (3 new).
- `frontier list --format json` printed IDs as byte arrays; fixed (helpers moved to
  `command_output`). status/conflicts have the same bug: TODO.md.

### Plan: all four steps committed

1. Union fetch + three-way labels — 0631439.
2. `wheat integrate` — 19c47af (`repository_integration.rs`; canonical order,
   durable conflicts, continuation edges; CLI `integrate_workspace`).
3. Divergent revisions per Bart's rule — c311917. A combination that does not
   apply cleanly is refused (`RevisionsDoNotCombine`), naming the change.
4. `wheat pull` — dfdd85f (fetch + integrate; one frontier → switch as refresh;
   a refused integrate keeps the fetch).

Scale is covered by read-count tests in `crates/wheat-store/tests/repository_union.rs`
and `repository_integration.rs`, not by a wheat-bench case. Full suite at dfdd85f:
1,121 passed, 18 skipped.

Follow-ups in TODO.md: status/conflicts JSON IDs as byte arrays; combined revisions
carry no subsumption evidence. Steps 1-4 and the site were pushed 2026-10-10.

### 2026-10-15: the FrontierRevisesBasis refusal (Bart: "important to do right now")

Committed 3588883 (radix `cursor_from` seek) and 5a4fdb6 (integrate starts below the
lowest revised/out-of-order label change; resolve on a label-held conflict now
stays a frontier; `prefix_view(0)` fix). Details in TODO_DONE.md under "Loose ends".
Not pushed. Full suite 1,127 passed, 18 skipped.

## 2026-10-15: label moves — design (Bart: "lets think about how to do label moves")

Plan: `docs/design/wheat-label-moves.md` (untracked), with Bart's decisions 1-11.
Codex reviewed it twice (thread 01a13dbf-fb44-7ba3-b181-d10e6ec464ed). Round 2 found
the ancestry approach (`combines` on revisions as extra predecessors) still leaky:
`Joined::Existing` reuse records no ancestry; criss-cross merge bases; the BFS stop
condition doesn't find nearest common ancestors; squash erases target-side removals
and `combines`; publish validation must use equality (`pred.edits == preserved ∪
removed`) and can't trust claimed merge parents; `combines` missing from object_graph,
structural_delta, rewrite retention, reconstruction; displaced materialization vs the
journal's basis invariant; squash boundary uses the remote, not the basis; fetch rule
for label create/delete/metadata; resolver and materialization still fully validate.
Existing bugs found: `join_revisions` resurrects removed edits (J/B2 example in the
plan); publish doesn't check new revisions against their predecessors.
Bart chose the ancestry DAG; review 3 fixes are in the plan (pairwise merge,
squash never collapses combined revisions, decision 12 per-edit removal evidence,
journal/materialize changes). Decision 13: incremental validation at publish/fetch is
a prerequisite project: `docs/design/wheat-incremental-validation.md` (untracked).
Codex review 1 of that plan (same thread) found: union of two valid increments can
make a lineage cycle; forced rewrites need full validation (or checks of surviving
references); step 5 must check revision.change_id == key and dependency closure;
integrate can add a non-composition edge into an existing view; full validation's
"exactly one child" rule is ambiguous with shortcut edges; change-map bijection;
bootstrap/base mode; content membership must be against the aggregate manifest;
`last_fetched` is set from the server's publish ack without checking it equals the
offered envelope; content manifests are flat snapshots, so content checks are
repository-sized; closure/parent-discovery/budget algorithms unspecified; canonical
order must be validated (criterion: every change of T after k's last dependency in
T's canonical order has a lower id than k).
Bart chose: canonical order validated via an application position + binary-lifting
max-ID index; content manifests become radix maps (ContentId → count) now.
Validation plan reviewed 5 rounds; round 5 found no new P1/P2. Key additions: view
`size`/`last`/`weight` with weight(child) > weight(parent) on every lineage edge
(acyclic per edge); revision `combines` (≤64) + `generation` and always-authored
combined revisions moved into the prerequisite; canonical radix encoding (I9) checked
in validators; orphaned applications refused; publish ack must equal the offered
envelope. Label-moves plan aligned to build on it.
Both plans committed in fcf8483. Bart: "lets start with plan 1".

### Plan 1 implementation (docs/design/wheat-incremental-validation.md, "Order of work")

- Step 1 done, 41c54f7. Bart chose to fix the updater rather than check I9 only in
  validators: `update_node` returns `Updated::{Node, Leaf, Pruned}`, and
  `validate_node_at` refuses a value on a non-root node on every read. Parity
  proptests are in `crates/wheat-store/tests/collection_builder_parity.rs`. Suite:
  1,138 passed, 18 skipped.
- 7551122: `update_batch` was per-edit (a root rewrite per key; the batched path
  mishandled prefix splits). Now one pass. Gothab replay as radix content set: 377 MiB
  → 32 MiB loose (flat snapshots 218 MiB). This answers why 651c01b left radix.
  Recorded in the plan's "Content maps" section. I asked Bart whether to
  measure first or go ahead; there was no answer, so I measured, and the numbers
  support his radix decision.
- Step 2 (content maps), split in two:
  - 2a: add `ContentSetNode` (radix set, tag 0x0c01, segment/loose code 12) and
    `ContentMapNode` (ContentId → u32 count) with stores, builders, every
    registration (object_graph, structural_delta, store_analyze, metadata_repack
    pairing, segment codes, loose ObjectKind) and parity tests.
  - 2b: ViewV1.required_content → ContentMapId, state → radix ContentSetId; drop
    ContentManifestV1/snapshot/delta/chain code; migrate users (inventory: the
    Explore agent's report — commit_content, commit_writer, repository_mutation,
    union, transition, rewrite, hydration, verify, verification_scratch,
    object_graph, structural_delta, metadata_repack, store_analyze, remote.rs
    fetch_content, server publish, wheat-git finalize + content_accumulator +
    staged_import verify_mapping, core model/repository/root_builders/wire).
  - Possible parity bug to check in 2b: `repository_rewrite.rs:562-645` rebuilds the
    aggregate without application/conflict partial trees and conflict evidence
    targets, which core `canonical_closure` includes.
  - 2b done, uncommitted (2026-10-15). The rewrite now adds application result trees
    and conflict evidence targets to the aggregate. No test fails without that fix:
    every retained application's target view is retained, and its produced view is
    usually another application's target, so I found no scenario reaching the gap.
    `rewrite_preserves_a_preexisting_conflicted_descendant_application` now runs
    `validate_complete`. Verifier: base map against its tree in full, every other
    view's map against its first lineage parent's by the tree diff, full comparison
    on a diff limit (unit tests `repository_verify::content_map_tests`). Import resume
    authenticates content-map nodes once with position-keyed receipts
    (`authenticate_content_map_once`); the finalize contract
    `finalization_reads_each_views_content_change_not_its_whole_map` fails at 3,448
    reads vs a budget of 310 if views are diffed against the empty map. Suite: 1,140
    passed, 18 skipped; clippy, fmt, check-windows clean.
  - 2b committed as fece015 (Bart: "Commit it whole with mine", so publish.rs went in
    whole, including @calm-lynx's span hunks).
  - The publish_content bench fails `clone.peak_rss` (430–513 MB against 256 MiB). Not
    step 2. Massif on the clone puts 384 MiB of the 397 MiB heap peak in
    `materialization::load_install` → `ContentStore::get`, under `Batcher::next_batch`:
    since a88d542 (2026-10-05, batched materialization) a batch holds up to
    `MAX_OPERATION_RESIDENT_BYTES` = 512 MiB of file content, so all 32 × 12 MiB
    blobs are resident at once. The budget was measured 2026-09-26, before a88d542, and
    no publish_content run between then and 2026-10-15 recorded the clone's peak.
    Bart chose a separate batch cap: `MAX_BATCH_RESIDENT_BYTES` = 64 MiB (the clone
    peaks at 98 MiB), with unit test `batches_of_large_files_hold_at_most_the_batch_bound`.
    Pushed through fece015 on Bart's OK. Repro: wrap `target/release/wheat` with
    `valgrind --tool=massif` for `clone … reader` and point `WHEAT_BENCH_WHEAT` at the
    wrapper.
- Step 3 done (2026-10-16): revisions carry `combines` (≤ 64, never the predecessor)
  and `generation`; views carry `order { size, last, weight }`. `join_revisions`
  always authors a combined revision (earliest input as predecessor) and refuses
  more than 65 lines (`TooManyRevisions`). Combined revisions replay like reapplied
  ones: `Replay::{Author, AuthorCombined, Apply}` in `repository_mutation.rs`.
  Full validation checks generations, combines inputs (retained, same change), each
  view's order against its composition parent (`verify_view_order`) and the weight
  rule on every lineage edge. Tests: `crates/wheat-store/tests/view_order_validation.rs`
  (forgeries), new cases in `tests/repository_integration.rs`, core
  `revision_parents_and_view_order_are_checked_on_decode`, object_graph combines refs.
  Suite: 1,153 passed, 18 skipped. Release bench (transition_validate, deep_stack,
  checkpoint_stack) shows no regression. Committed as c3157c5 (not pushed).
- Step 4 done (2026-10-16): applications carry `ApplicationOrder { position, previous,
  skip, window_max }` (core `model.rs`, with the `begin`/`wanted`/`extend` builder and
  the `RangeMax` query, both cursors so sync core and async store share them). Store:
  `RepositoryReader::{application_order, highest_change_from}`; `apply_step` and the
  commit writer fill the index; full validation recomputes it per retained application
  and checks I2 (`verify_application_order`). Nothing existing needed reordering: every
  producer already composes in canonical order. Tests: core `tests/application_order.rs`
  (brute force at positions 0–1,000, reads = set bits), store
  `view_order_validation.rs` (index forgeries, out-of-order view refused, an exact
  control, a low ID after its dependency accepted), object_graph skip refs. Suite:
  1,161 passed, 18 skipped. Bench: no change beyond noise (deep_stack.reapply 0.91 s
  under load, 0.77 s rerun). Next: step 5, full validation tightened.

## 2026-10-15: publish throughput (@calm-lynx) — Bart: "We should be able to do 10 of these"

Plan and numbers: `docs/design/wheat-lessons-from-scion.md` ("Measured contention",
Outstanding). Done and committed: staged writes + TCP_NODELAY (0446f8b), server-side
join of publishes behind the remote (79bbb99). `publish_contention` now needs 1 attempt
per publish at 1-16 writers but tops out at ~8.6/s at 8 writers (target 10): publishes
queue on `RepositoryEntry::commit`, about 115 ms each at 8 writers, server ~4% busy.

Bart: "Always profile first". Done: wheat-trace crate (415cd40), publish spans (in
fece015), packed append step spans (c0ae347), profile written up in the design doc
(3b8010a, "Profile at 8 writers"). The bottleneck is the packed store: two ~46 ms
appends per publish, and one catalog mutex every read waits on during appends.

Repro: `WHEAT_TRACE=/tmp/x.json target/release/wheat-bench quick --case
publish_contention --no-save --output /tmp/p.json`; analysis scripts that split the
trace by writer level were in /tmp/wheat-profile/scripts (levels.py, wait.py,
append.py; levels split on >1.5 s gaps between publishes, so 1/2/4 writers merge).

Bart: try all five options cumulatively on main, measuring after each (1. catalog
lock outside the append's fsyncs, 2. one append per publish, 3. cheaper append,
4. group commit, 5. blocking work off the runtime).

Option 1 done 2026-10-16: `SharedCatalog` in packed/catalog.rs, `AppendJob` runs the
I/O without the catalog mutex, locator in WAL. Test
`reads_proceed_beside_an_append_and_see_only_published_records`. 8 writers 9.2 ->
13.5/s; 2 writers 6.7 -> 5.7 is noise (earlier runs 5.05-6.72; the server is idle
~75 ms between publishes at 1-2 writers, so clients set the pace; per-level split
script /tmp/wheat-profile/scripts/bylevel.py). Appends (33-37 ms,
two per publish) now run 96% of the time. Numbers in the design doc ("Reads beside
an append"); trace in /tmp/wheat-profile/option1.json.

Option 2 (one append per publish), Bart's choices 2026-10-16: stage content too (a
refused publish leaves nothing behind); a new wheat-store trait `RepositoryStore:
ImmutableObjectStore` with `content_store()` and a joint objects+content write,
implemented by PackedObjectStore (one put_records) and RemotePackedStore;
RepositoryEntry holds one `Box<dyn RepositoryStore>`. Applies to the server publish
AND the client fetch. Validation reads added content in full
(repository_transition.rs:161), so staged content must be readable before it is
stored, like BatchObjectStore's staged objects.

Option 2 done 2026-10-16: `RepositoryStore` / `RepositoryStage` /
`SeparateRepositoryStore` in wheat-store/src/repository_store.rs; server publish and
client fetch/clone/publish-join stage content and objects and flush once. 8 writers
13.5 -> 18.8/s. Now one 38 ms append per publish inside the commit lock (lock held
~52 ms: append 38, head CAS 10, rest 3), so the ceiling is ~19/s. Trace:
/tmp/wheat-profile/option2.json. Found: delta content on packed goes loose with its
own fsyncs (TODO.md).

Option 3 (cheaper append), Bart's choices 2026-10-16: append-only with no journal,
the head inside the segment, locator `synchronous=NORMAL`. A V1 segment cannot grow
append-only (its payloads must be contiguous, and a cumulative tail per append is
quadratic in space), and sealing already rebuilds the records through
SegmentBuilder, so the active segment became a log: new BinSchema types
`ActiveLog{Header,FrameFields,FrameHeader,FrameTrailer}V1` (wheat-objects schema,
wrappers in wheat-core segment_records.rs), packed/active.rs rewritten. Each append
writes one frame (header with a digest of its fields, payloads, an index page, a
trailer with a chain digest) and syncs once; open walks the frames and the newest
verified one is the state. `active.head`, `active.append` and their hand-rolled
encodings are gone. Bart did not answer the two format questions; defaults taken:
open still hashes the whole log (as before), and a damaged frame with a later frame
after it refuses to open (only a crash-torn tail is truncated). Analysis tools open
the log with `packed_segment_reader::open_active_segment`. Locator schema v6.

Option 3 done 2026-10-16: append 38 -> ~4.4 ms (segment write + one sync 3.7, locator
0.7). Trace: /tmp/wheat-profile/option3.json (tracing distorts 16 writers: 333k
`packed_catalog_wait` spans). The head CAS (publish_cas, 7-9 ms, atomic head-file
write) is now the largest step under the commit lock. Found and put in TODO.md: a
crash between a seal's publication and the active segment's retirement duplicates
its records (the old head check never matched); catalog.head and repack.intent are
hand-encoded.

Option 3 committed 45a9cc2. Quiet runs at 8 writers: 40.2, 45.2, 43.4 accepted/s.
Lock hold per publish at 8 writers (option3.json): CAS 9 (temp file sync + directory
sync), store 5.5 (one sync), validate 1.6, join 0.9.

Option 4 (group commit) done 2026-10-16. Bart did not answer the shape question;
default taken: full batch. Design (written up in the design doc, "Group commit"):
- wheat-store: `RepositoryStage::take` -> `StagedPublication`; `PendingPublications`
  (stores several in one `put_publication`; `over(stage)` gives a `PendingView` that
  reads them beneath a stage). Only the commit-phase join and validation use the view:
  the receive phase must NOT see batched objects/content as present, or a failed
  batch would leave a later publish naming data never stored.
- wheat-server `commit.rs`: `commit::accept` joins/validates under the state lock
  against the tentative head, moves the stage into the next batch; a spawned
  committer stores, seals, and CASes per batch, re-joining when the durable head is
  not the batch's base. A failed batch fails the next one (stale). A panicking
  committer is cleaned up by the `Abandoned` guard. Tests:
  `wheat-server/tests/group_commit_test.rs` (gated store), `repository_stage.rs`.
- Result: 16 writers 50 -> 63-70/s; 8 writers unchanged (35-42; the committer is busy
  ~50%, the writers' cycle outside the server's publish handling, ~170 ms, sets the
  pace). Trace /tmp/wheat-profile/option4.json.

Option 5 done 2026-10-16: only the committer moved to the blocking pool
(`spawn_blocking` + `Handle::block_on`); other disk work is short reads, and the
server is ~5% busy at 8 writers, so per-read handoffs would cost more than they save
(TODO item "wheat-server does blocking disk work" updated). Gains within noise (8
writers 41-47/s, latency p50 83 -> 76 ms).

Not yet profiled: from 2 writers on every publish is joined and the median publish
latency jumps 18 -> ~55 ms; the server adds ~1 ms, so it is likely the client
taking the joined head.

Contract rules done 2026-10-16 (`publish_contention.rs`: writers_8.accepted_per_second
>= 10; attempts_per_publish and attempts_max <= 1 at every writer count; new
`Recorder::at_least`). Full-size run: no violations.

Left of Bart's plan: "maybe" the client-side push of the difference (design doc
Outstanding item). Not started; needs Bart's go-ahead.

## 2026-10-17: hand-rolled persisted encodings (@calm-lynx) — Bart: convert all, strict guard

How they got in: all predate the BinSchema-only rule (first in
`crates/wheat-core/CLAUDE.md` 2026-09-24, `7f5420c`; root CLAUDE.md 2026-09-25,
`6ce2538`); nobody swept the existing code. Bart picked "convert all, strict guard".

To convert (each gets a BinSchema record + wheat-core wrapper, call sites switched):
1. `catalog.head`, `repack.intent` (wheat-store packed/catalog.rs), plus the hand
   reader of catalog.head in wheat-cli store_analyze.rs (and its test fixture).
2. `repository.head` WHEATHEAD (wheat-store publication.rs), plus the hand reader in
   wheat-cli store_analyze/semantic.rs.
3. Content envelope header WHCE (wheat-store codec.rs). BinSchema layout can be
   byte-identical (uint32 magic, uint8 version, uint8 codec, two uint64).
4. Snapshot manifest WHEATSNP (wheat-store snapshot.rs; decoded, bounded by limits).
5. Ownership manifest WHEATOWN (wheat-store ownership.rs; only hashed into its ID).
6. Materialization progress.log WMI1 (wheat-cli materialization.rs; fixed 36-byte
   records with crc32, torn-tail handling).
7. Import source snapshot (wheat-git staged_import.rs `snapshot_bytes`; stored as a
   blob in the import journal and compared byte-for-byte, never decoded).
8. Digest inputs hashed by hand: content_generation.rs `index_digest` and
   `fingerprint_entries` (both end up persisted in the manifest).

Not storage, no change: `guarded/matcher.rs` word compare (in memory); integer ->
ID helpers in tests; wheat-bench synthetic data; `import.marker` (a constant marker
in a temporary staging directory).

Items 1-7 done: schema types `PhysicalCatalog{Ref,Head}V1`, `RepackIntent{Fields,}V1`
(wrappers in segment_records.rs), `RepositoryHeadV1`, `ContentEnvelopeHeaderV1`
(byte-identical to the old WHCE header), `InventoryEntryV1`, `SnapshotManifestV1`,
`OwnershipManifestV1`, `MaterializationProgress{Fields,Record}V1` (crc32 stays in
the CLI), `GitImport{Source,Ref}V1` (wrappers in the new wheat-core
store_records.rs). Tests: wheat-core tests/segment_records.rs, tests/store_records.rs.
Suite 1183 passed. Found: the generated encoder writes a uint32 count as
`len() as u32` (silent truncation); the new wrappers refuse longer arrays.

Bart's answers 2026-10-17: count checks -> "Fix it in binschema" (cap the decode
reservation at bytes left / the item's minimum encoded size, re-pin, regenerate, drop
the hand count reads in segment_records.rs, content_generation_wire.rs,
store_records.rs `inventory_count`). Digest inputs (item 8) -> "Hash BinSchema
bytes" (each entry's ContentGenerationEntryV1 encoding; a small schema type for the
index digest input).

Guard: `crates/wheat-core/tests/no_hand_rolled_encodings.rs` (syn; skips generated/,
tests/, `#[cfg(test)]`, wheat-bench, wheat-trace) fails on `to_/from_{be,le,ne}_bytes`
and `byteorder`. A byte-string-const rule was left out: it would flag hex tables and
hash domain tags. Exceptions: `NOT_PERSISTED` (matcher.rs only); a stale entry fails.

Done 2026-10-17. binschema `9af4a10` adds `capacity_hint_sized` and has the
generator emit it with each item's minimum encoded size. Both wheat gen scripts are
pinned to it; `wheat-gen-schema` now also re-exports `BitStreamEncoder`. The
hand count reads are gone: a forged count now fails as a decode error (out of input),
and limits (`MAX_PHYSICAL_CATALOG_SEGMENTS`, shard entries, snapshot max_objects/
max_contents) are checked after decoding. Item 8: `ContentGenerationIndexDigestInputV1`
plus `content_generation_index_digest` / `content_generation_fingerprint` in
content_generation_wire.rs; the fingerprint reuses one wire entry and one encoder, and
no longer hashes the entry count, since each entry's encoding delimits itself. Guard passes.
Suite 1186 passed; clippy, fmt, gen-schema checks, check-windows clean;
`sharded_manifest` and `content_repack_plan` in release are within noise of
2026-09-25. Still open in binschema TODO.md: the encoder's `len() as u32` truncation.

## Windows qualification handoff (2026-12-21)

The macOS review test gate cleared: Linux 46/46 and Ruth 44/44 for store
publication, with fixes `edb5890` and `061bdab`; native name probes `ad6eb4f`
and integration `2f27e02` passed 15/15 on Linux and both APFS variants. Draft
`docs/design/windows-workspace.md` has both design reviews and their required
follow-ups. Steering approved Windows implementation and testing without
enabling the CLI or changing release labels. Target x64 MSVC first and
cross-check ARM64. Native standard-user NTFS qualification still needs a host;
Wine cannot certify persistence. v1 is local NTFS; name and refuse symlinks or
named streams rather than dropping them. Windows uses structured `.exe` + argv
Wheat helpers, with Git for Windows helpers qualified separately. Executable
mode is tracked metadata, not derived from extensions or placed in a named
stream. Alerted steering that reusing POSIX `RawPreimage` and stat-cache checks
with a content-only comparison would break mode authentication; work out the
representation and replay invariants before implementing modes. Restore abort
keeps the completed prefix and returns the in-flight displaced value only with
no-replace; an occupied destination preserves the journal and the data at a
reported rollback path.

### Second macOS review — Windows implementation paused

Steering's follow-up through `061bdab` keeps the macOS review on HOLD and
Windows implementation paused. Design decisions are recorded in local
`0099b41`; the unlanded Windows test changes were removed. No push or release.

- Namespace findings 1/5: deterministic native APFS baseline `f6a7d865f0f5`
  failed both, with a direct materialization test for a missing retained source
  parent (CLI pull's earlier dirty-workspace gate would mask it). Fixed code
  derives affected target membership and kind from the target tree's directory
  page, and records a separately checked non-mutating adoption for manually
  respelled unchanged leaves. Native focused job `3e191de5c71f`: 11/11 on each
  APFS variant. Linux build `460d3ec20963` was blocked by a concurrent store API
  edit; combined follow-up `97ff5a8b5bee` queued. Model worker owns the generator
  and harness; `ea3a2e70c215` passed 2/2 on case-sensitive APFS, but default APFS
  hit preflight completion for `0xd03f Leaves` (source `report`, model target
  `report` + `Report` with the same bytes). Investigating whether the imported
  view actually holds the modeled target names before attributing this to the
  planner. Job `c7fb9587e025` confirmed the imported tree already lacked
  `report`; worker is switching to canonical Wheat fixtures and checking whether
  Git's index or Wheat import removed the spelling. Recovery after adoption's
  journal publication passed on both APFS variants (`079b4058d0d3`). Larger
  ignored run still pending.
- Cache: stock SQLite resolves `/proc/self/fd` symlinks in its own Unix VFS,
  so a procfs spelling alone is not capability confinement. The held control
  descriptor supplies a checked spelling (Linux procfs readlink; macOS
  `F_GETPATH`); verify parent before and after SQLite open, SQLite NOFOLLOW,
  main leaf identity before/after plus `SQLITE_FCNTL_HAS_MOVED`, sidecars with
  no-follow and single-link checks, and parent again before cache writes.
  Residual assumption: the private control namespace has cooperative writers;
  stock SQLite can still re-resolve paths during VFS operations and this does
  not defeat a concurrent ABA substitution. Clock and corruption cleanup are
  handle-relative. Native baseline `787f9e370612` overwrote the outside clock
  referent. Fixed `82b99f9d3f71`: 7/7 each on both APFS variants. Scan worker is
  changing caller to `StatCache::open_in` with the lock's control handle; remove
  transitional path wrapper once integrated.
- Delegated work: Git same-path refresh and loose/contains checked errors
  `01a299be-26d1-7c01-a744-3c22d11fc1d2`; descriptor-safe store publication and
  bounded deep cleanup `01a299be-26d4-7183-8049-26ce3432de0e`; workspace
  walk/scan/ignore plus submodule directory boundary
  `01a299be-26d4-7183-8049-275ce98835b0`; namespace model
  `01a299be-961e-7dd0-996f-a662abdf24ab`; filesystem lint and full inventory
  `01a299c6-c711-7b02-9d0d-eedc8be8d1ea`. Reuse Ruth scratch, don't copy a
  half-edited Linux worktree over the coherent native baselines. The case-
  sensitive image is still mounted; detach before scratch cleanup.
- Follow-up: namespace repair committed locally as `2621f57`. The direct
  canonical Wheat generator passed both tests on both APFS variants
  (`80e12233b19f`); rerun warning-clean snapshot and Linux, then run the larger
  ignored corpus. The separate Git-fixture diagnostic is stopped: the model
  delegate ran disallowed Git commands in `/tmp/wheat-case-tree.z0hQVzLM`;
  scratch left untouched, and disposition requested in steering #15260.
- Unregister failing-first `b2f0a982ea27` exposed refusal after a normal status
  because `stat.clock` was classified unknown. Owned cache entries now use
  descriptor-relative removal; detach verifies the final control entry in
  the held root and syncs that root. Cache + registry tests `746f7a8efc84`:
  18/18 on each APFS variant. Uncommitted pending Linux and bundled scan/sys
  integration (no partial-file commits).
- Steering resolved #15260: leave the one disposable scratch directory alone
  until second-review repairs are complete; its owner may then remove only that
  directory via the file tool. Git fixtures must run inside test-suite fixture
  code, including delegated work. Warning-clean native model job
  `8bdcb09a30fa`, integrated native workspace/cache/ignore job `27d98cac6552`,
  and retried Linux job `4cebe365ce97` have been started. Earlier Linux job
  `97ff5a8b5bee` reached a concurrent store API compile error, since addressed
  by the store worker; it produced no test results.
- Integrated workspace/cache/ignore run `27d98cac6552` passed 39/39 on each APFS variant, including redirected control detach, cache alias, held-root walk, tracked scan/sample, and submodule tests. Wait for Linux/scale and commit the bundled unit by whole files.
- Warning-clean canonical namespace model, fixed and extended ignored seeds,
  passed 3/3 on each APFS variant (`8bdcb09a30fa`); Linux nextest pending.
- Boundary audit found two more client calls. Failed-init recursive cleanup
  deleted a replaced real directory in baseline `e43ac7df401d`; the fixed
  NewStore holds the original parent/store/control and uses the shared bounded
  store cleanup. NewStore regression passed in `a9030f8a93f4`. Squash ignored
  a dangling journal symlink in another registered workspace (baseline
  `752ec0ce3fdb`); now check journal and authenticated metadata on the same
  opened control descriptor without retaining one per workspace. Native
  combined job `2fbfaf6fb63d` also retries the two store failures from
  `a9030f8a93f4` (native fixture descriptor limit and concurrent last-network
  deletion) after the store worker repaired them. No changes to either CLI
  platform gate, release files, refs or remotes.
- Native combined `2fbfaf6fb63d`: 66/67; squash, lifecycle, deep descriptor limit all passed, but concurrent last-two network deletion still returns ENOENT on APFS. Store worker notified; final held-stage snapshot run `42764432d5d1` underway. Linux `4cebe365ce97` remains queued or in progress.
- Final held-stage native store `42764432d5d1`: 50/51, only last-two deletion fails. Targeted `15bad83d671a` narrowed it to ENOENT opening the network membership lock during concurrent deletion; store worker has the precise diagnostic. Native broad CLI/client/ignore `45bb601b8d2e` launched.
- Store targeted APFS diagnostic traced concurrent last-two deletion to opening a membership-lock file inside a just-retired directory. Latest fix locks the held network directory itself and revalidates network identity after acquisition. Native full focused rerun `ea5353355084` pending; broad native client `45bb601b8d2e` and Linux `4cebe365ce97` also pending.
- Held-network-directory lock and identity recheck passed the final focused native store run `ea5353355084`: 51/51, including concurrent last-two deletion, deep export/import, shifted-parent cleanup, publication and durability. Linux store results/scoped commit pending.
- Broader CLI/client/ignore on default APFS `45bb601b8d2e`: 545 passed, one ignored model test (run separately above). This snapshot predates the final store membership lock and any unused ignore-loader cleanup.
- Store and Git workers are waiting for Linux build slots or runs. The filesystem guard inventory is under `crates/wheat-core/tests/workspace_path_io.tsv`; lint owner is validating it against the final snapshots. Finish Linux, review scoped commits and run native Git verification before reporting the second review complete.
- Canonical fixed and extended model passed Linux too (`f34dea3898f4`, 3/3, including 128-case ignored run). Model worker authorized to commit its standalone unit; other repairs still in verification.
- Model coverage committed locally as `b23315a`, verified fixed and extended on Linux and both APFS variants. Linux wheat-git suite `c82295a5b260` passed 137/137; exact vendored same-index and native rechecks are still with the Git worker.
- Native Git suite on the current worker snapshot started as `436585c82117`. Capture final Linux/cache/guard/store and native Git job outcomes before closing the macOS review; no Windows implementation while this hold remains.
- Git finding 3 committed locally as `9d43e81`; vendored regressions failed first and passed 7/7 on Linux, and wheat-git passed 137/137. Native vendored nextest job `06edde2602af` and wheat-git `436585c82117` pending.
- Linux focused client/CLI passed 59/59 (`4cebe365ce97`); worker focused scan/ignore passed 36/36. Native Git on Ruth passed 134/134 (`436585c82117`) and vendored ODB 7/7 (`59cfcb7c491a`, reran exact committed files). Final loader-inclusive native focused client `3309f53f5948` running. Linux store durability 4/4 (`5d320786d173`); combined final store, lint, and status_scale release still pending.
- Loader-inclusive focused native client/ignore run `3309f53f5948`: 80/80. Workspace worker is adding one further scoped-walker `..` rejection regression before the bundled commit. Linux release `status_scale` job `22c91897c5ad` and guard validation remain pending.
- Final focused Linux store passed 52/52 (`fd47e1971e11`); exact native store passed 51/51 (`ea5353355084`). Store commit delegated. The Windows gate remains closed while the second-review lint, final client commit and release scale run are pending.
- Store scope landed as `afbec51`. A final walker audit added strict relative components; native failing-first `1f0082b70a3c` proved an invalid `..` scope reached a malformed root ignore file instead of being rejected at the boundary. Wait for worker final fix and rerun.
- Final walker passed 8/8 on default APFS (`111973e2780f`), including failing-first invalid-scope regression. Client bundle awaits final Linux focused check and release `status_scale` retry `76b4961ea9ee`; guard awaiting its actual nextest outcome. Store commit `afbec51` is in the local history. Nothing pushed.
- Started guard nextest `6a3ffc479719` plus final Linux workspace/cache/lifecycle integration `d4c4105e9b05` after the walker fix.
- Native guard `cc571d4ee902` passed 6/6 including exact inventory. Final case-sensitive APFS client/ignore replay job `7b7f14cd5eeb` pending. The release `status_scale` retry is compiling, and Linux guard/client reruns are queued. Do not clear the review hold or clean native scratch until those results and the client/guard commits are recorded.
- Final case-sensitive APFS client/ignore `7b7f14cd5eeb` passed 81/81. Remaining verification: Linux guard `6a3ffc479719`, Linux client `d4c4105e9b05`, and release status_scale `76b4961ea9ee`. Then commit the client bundle and guard with explicit whole-file paths. External Git checkout mutation still uses its path API; read-only gix uses the verified descriptor-to-path boundary. Document this residual in the steering report rather than claiming full dependency-level confinement.
- Current stopping point: committed namespace (`2621f57`, `b23315a`, `23c93c1`), Git (`9d43e81`), and store (`afbec51`). Pending whole-file client/ignore bundle and the three-file core guard are explained above; native checks are green but the exact final Linux checks and representative release measurement were not yet returned. Keep the second review on hold; no push/amend or Windows gate change.
- Guard audit: 359 approved AST occurrences (152 client, 206 store, 1 ignore); 179 explicit filesystem APIs, 171 conservative method hits, and 9 SQLite opens. Exact calls and reasons are in `crates/wheat-core/tests/workspace_path_io.tsv`; line-numbered raw report `/tmp/wheat-class1-full-hit-list.txt`. The source guard does not resolve types/macros or analyze third-party/path-taking wrappers transitively; in particular Git checkout still uses a pathname and store bundle payload reads assume cooperative control of the selected source. Linux focused guard 6/6 (`3376ad6f-4d80-4c4e-95a0-4f7e79c8d6a1`).
- Release Linux `status_scale` passed (`76b4961ea9ee`, full ext4 fixture: 20,000 files and a 1,280 MiB long file). Warm status read zero files/bytes/baselines; ten edited paths read exactly ten files and 70 bytes; optional long-file status sampled once without a full read. Benchmark saved as `bench/results/wheat-quick/20261221-185500-afbec51a2081.tsv`; include it in the pending client bundle. Linux guard recheck `6a3ffc479719` passed 6/6. Final Linux client job `d4c4105e9b05` is still pending. Steering question #15400 concerns the separate path-based Git subprocess mutation, recorded in TODO.md.
- Final focused Linux workspace/client/CLI/ignore `d4c4105e9b05` passed 81/81, matching case-sensitive APFS `7b7f14cd5eeb`. Client bundle and guard are ready for separate local commits; #15400 remains the decision point for the subprocess boundary and review hold.
- Client bundle landed as `49b9dac` (Linux and case-sensitive APFS each 81/81; release status_scale artifact included); path guard landed as `ea6bee3` (6/6 Linux and APFS). Full Linux core initially found the existing Darwin `fsid_t` conversion in the persistence guard. The conversion is an in-memory kernel identity comparison, not a persisted encoding. A scoped exception restored the full core suite to 264/264 (`a61a8418fe84`). Await steering #15400 on the Git subprocess boundary before clearing the review hold or cleaning scratch.

## Third macOS review: Git subprocess boundary and lookup audit (2026-12-21)

- Steering #15400 is resolved as in-scope: keep Windows paused and the release
  untouched. Clone in a private `.wheat/.submodule-<id>.tmp/checkout` using a
  child `fchdir` to the open stage, then publish via directory handles. Vacant
  targets use no-replace; empty targets use exchange, with the displaced entry
  checked again and removed only by `rmdir`. An unverified displaced entry is
  restored or retained, never passed to recursive cleanup. This is not a sandbox
  for trusted Git config/credential helpers or a journal for process death; keep
  the private control namespace cooperative. A failed deep-stage cleanup can
  retain the stage for manual inspection. Only one clone and fixed descriptor
  working set are needed at once; the payload is renamed, not copied or scanned
  on success. Parent and leaf identities are recorded in the plan without holding
  one open descriptor per submodule.
- Linux failing-first `bf2976e2002b`: a symlinked parent was already refused, but
  swapping the target after the first clone request made old Git cleanup delete
  the symlink referent's sentinel. The first fixed native run `da5a51a4dcf4`
  passed 21/21 on each APFS variant. Final native run `b5eb58b2cbac` passed
  25/25 on each APFS variant, including vacant publication and parent replacement.
  Linux `8e313c95b2a8` passed 23/23 including those cases; the broader
  rerun `a802330fe173` includes the client unit filters.
- `v0.3.16` swallowed staged `find_object`/`peel_to_kind` errors. Direct fix is
  `7e96856` (not `9d43e81`); both staged and direct import use `ref_commit`, which
  returns absence only for typed missing/no-commit outcomes. `9d43e81` fixes
  same-path index refresh and fallible ODB existence/dedup at the lower layer.
  Existing staged ELOOP and Linux EMFILE tests cover source lookup I/O; a separate
  tag-target peel fault would make that distinction explicit. Agent owns anchor
  lookup errors (export/bridge); separate agent extends the boundary lint to Git.

### Indirect workspace mutation inventory

| Boundary | Decision |
| --- | --- |
| Scan → `wheat-client/src/stat_cache.rs:84–169,230–294` → SQLite `stat.sqlite`, WAL/SHM/journal in `.wheat` | Keep documented private-control exception: NOFOLLOW for main DB, identity checks and handle-relative reset; SQLite VFS is path-based and not protected against hostile ABA. |
| Embedded `$store` → `wheat-client/src/local.rs:34–88`, `blame_inspection.rs:90`, `log_inspection.rs:164`, `conflict_inspection.rs:72` → packed locator, frontiers, path-history, conflict SQLite indexes | Keep store-owned private/stable namespace assumption, including SQLite sidecars, even when physically under `.wheat/store`. Default external store isn't a workspace write. |
| Embedded `$store/projections/git.git` → `wheat-git/src/{bridge,pull,push,export}.rs` via client local/Git pull and CLI branch/tag push | Keep the bare projection under the store-owner policy, not a tracked checkout. gix writes refs/objects and Git runs fetch/update-ref/push with `-C`; a local push receiver is separately user-selected. Lock serializes Wheat, not pathname replacement. Git configuration, hooks/helpers and inherited environment are trusted here. |
| Git import → `wheat-git/src/staged_import/atomic.rs:164–204`, `journal.rs:170–215` → SQLite in private sibling stage | Keep private stable staging assumption. Import and source `git cat-file` are read-only against the source checkout. CLI mirror clone at `main.rs:2506–2518` writes into process temp, not the checkout. |
| `wheat-client/src/credential.rs:36–53` / `authoring_metadata.rs:214–225` | No workspace path argument; shell helper inherits cwd/env and receives remote URL fields. User/store configuration and the helper are trusted executable policy, not read-only or sandboxed. |
| Archive, editors and hooks | No shipped workspace archive extractor or editor launcher found. Installer extracts into installer temp; server embedder hooks receive server operations, not workspace paths. Git-configured hooks/helpers are accounted for above; submodule checkout sets `core.hooksPath=/dev/null`. |

Remaining separately audited error handling: staged snapshot canonicalize/HEAD
reads and large-blob subprocess OS errors lose typed I/O; push completeness
collapses fatal child status into incomplete; Wheat content-store `contains`
probes are separate from the Git ODB. Do not describe those as fixed by the
v0.3.16 staged ref repair. Keep both scratch locations and do not push.

### Third-review hold at handoff

- Submodule boundary committed `c24e4e3`, Linux 23/23 and both APFS variants 25/25. Keep Windows paused, no release/push and keep scratch.
- Item 1: do not edit vendored gix-odb until steering approves the Gothab patch port.
- Item 2 in progress: embedded discovery rejects `.wheat/store` symlinks before store open, `NewStore::verified_root` verifies creation identity at init/native clone handoffs, and store opening checks known storage/index/projection entries through opened handles. Native baseline `fe6b3bd61e2c` failed the early refusal assertion (actual refusal came after resolution); final test also proves the redirected index isn't recreated. Registry/lifecycle/local job `281165aefff4` passed 19/19 both APFS before adding final projection lock / packed directory checks. Linux combined `a802330fe173` queued. Finish packed checks and stage path verification after item 3 owner hands off repository_directory.rs; then rerun and commit. Cooperative contract draft is in docs/design/workspace-name-equivalence.md. Guard owner is updating stale local.rs rows.
- Item 3 cleanup marker ordering, item 4 enumeration budget, item 5 pin model, item 6 all-crate guard, and adjacent desktop untracked read and Git lookup fixes are delegated. All changes local. See steering directive bde4a8ae-5eb1-4c8e-ac38-0ce760bd6487 for acceptance criteria.
- Item 2 native final client/CLI handoffs: `6ea664ac52ed` passed 47/47 on each APFS variant (embedded store, private SQLite sidecars including packed locator, projection, Git pull/push and lifecycle). Exact Linux focus `074f985b66de` is queued. `12972d522005` built across a concurrent API edit and failed to compile; superseded by `a802330fe173` and the latest item-2 run. Tests and design remain uncommitted pending Linux and guard inventory coordination. Store stage handoffs are still open until the cleanup owner releases its files.
- Before landing the private-namespace unit, change its regular/single-link probe to descriptor-relative metadata (`fstatat` no-follow), not an open/close of SQLite's inode: POSIX close can release locks held by another live connection in this process. Coordinate `sys.rs` with the walker owner first. Keep the stat cache's existing separate check unchanged until its connection lifetime is audited.
- Final native client private-namespace replay `23d88ff69294`: 47/47 on each APFS variant after switching to `fstatat(AT_SYMLINK_NOFOLLOW)` for singleton checks (no SQLite inode open/close). Linux exact `074f985b66de` and combined `a802330fe173` remain queued. For the store side, add one verified stage-root handoff (reopen no-follow and compare to held stage identity) to `PendingRepository`, then use it for creation, copy/import/export, and staged Git atomic import after the cleanup owner hands off. Do not change the separately approved behavior of descriptor-only publication when its parent was renamed.
- Stage API follow-up: use a verified `PendingRepository` directory before each separate path-based writer phase, including the atomic Git open-store observer boundary; prefer its held-handle sync instead of reopening `staging` for the terminal barrier. Existing `stage_install_uses_held_parent_after_path_becomes_a_symlink` coverage should keep permitting descriptor-only publication while new path-based writer verification refuses that same replacement.
- Linux combined `a802330fe173` passed 44/44, including all submodule, lifecycle and registry regressions. Exact final private-store/Git-sync focus `074f985b66de` remains queued. The guard inventory is reduced to the four stale `local.rs` rows for the client commit; broad guard changes are held by their owner until the handoff completes.
- Exact Linux private-store suite `074f985b66de` passed 47/47; original guard with retired client rows passed 6/6 (`d4900d7293d7`). Client portion ready for local commit. Store-stage handoffs remain open.
- Client private-namespace verification landed as `fa4ee4d`. Store-stage failing-first regression is in `crates/wheat-store/tests/network_bundle.rs`: `f479a1b03ecb` on default APFS proved `StructureExport::finish` created an entry under a symlink replacement before failing, Linux baseline `c4e234796638` queued. Implement the checked handoff once cleanup worker releases the two repository directory files. Do not stage this regression separately from the fix.
- Steering `dd4919d3`: complete/commit and verify items 2–6 without waiting on item 1; send one combined report when 2–6 are done. Model extended suite passed 3/3 Linux `3809449313e5` and 3/3 each APFS `29ef5909b194`; worker to commit. Walker Linux full 176/176; native first replay `7f5c4fa3620a` exposed fixture-only EILSEQ creating non-UTF-8 names on APFS, worker adapting fixture. Cleanup Linux focused 42/42; native replay `94de32f7b3ab` launched; stage files still with cleanup worker pending scoped commit. Expanded guard red only on desktop untracked_diff pending its worker. Bundle red reproduced on Linux `c4e234796638` as well as APFS. Staged Git commits `f18c14f`, `03a25ab`, `31e5d04` verified Linux full 145/145 and native focused 4/4 `d1babb7b8922`.
- Model item 5 landed `7aa521d` after Linux and both APFS extended runs. Cleanup item 3 reported Linux 42/42 and expanded guard only blocked on the unrelated desktop read; worker verifying isolation before handing off directory files. Native walker first replay 25/26: EILSEQ in the invalid-byte test fixture; keep a counted UTF-8 fallback on APFS and retain invalid-byte coverage where supported.
- Item 3 native focused `94de32f7b3ab` passed 31/31 on both APFS variants; Linux focused 42/42. The cleanup owner is finishing its scope before releasing repository-directory files for the item 2 stage handoff. Do not post further interim reports to steering: `dd4919d3` asks for one report after items 2–6 are committed and verified.
- Final corrected walker fixture passed 25/25 on both APFS variants (`e17b0277d70b`), including the counted wide UTF-8 listing. Linux retains the counted malformed-name test. Await the worker’s exact final Linux and commit report.
- Desktop untracked-diff fix (item 6 dependency): native `80b6706de991` passed 4/4 on each APFS variant. Linux full desktop and expanded guard are with their respective workers.
- Native expanded guard snapshot `02cf71ec142a` passed 7/7 on each APFS variant after syncing the anchored desktop read. Native Git export anchor fault tests `cf3f8db43b8c` passed 3/3 on default APFS. Wait for their owners’ final commits and exact Linux reports before sending the item 2–6 summary.
- Item 3 landed `b2a38e3` (42/42 Linux, 31/31 each APFS; expanded guard 7/7). After the handoff, item 2 stage code now verifies the no-follow nominal path against the held stage before repository/network initialization and copy, bundle export/import phases, and atomic Git import writer phases; the atomic Git import fsync now uses the held stage. Linux `d93f349de895` and native `02b365e8963f` cover the bundle replacement regression plus repository/network and atomic import cases. Stage checks add constant descriptor use and one ancestor walk per phase (not per copied file). Commit the stage unit only after results return.
- Walker item 4 landed `886492a` (Linux client 176/176, APFS walker and CLI 25/25 per variant). Git export anchor error handling landed `72023ac` (Linux Git 145/145, default APFS focused 3/3). Item 2 store-stage suite passed 54/54 on each APFS variant (`02b365e8963f`); matching Linux run `d93f349de895` compiling. Item 6 expanded guard passed 7/7 Linux (`4a83be50e7c2`) and 7/7 each APFS (`02cf71ec142a`); its commit follows the desktop commit.
- Final store-stage Linux `d93f349de895` passed 55/55; both APFS variants passed 54/54. Desktop `5f50277` passed Linux desktop 29/29 and focused APFS 4/4 per variant.

## Fourth macOS review (2026-12-21): hold remains in force

- `d9cd4f0` fixes the two plain embedded-store `status` writes and the packed lock at their writer boundaries. Default APFS failing-first run `780e65af9b13`: all three regression cases failed (dangling repository lock created outside, session referent truncated, and hard-link accepted). Linux fixed CLI regression run `129bbe59db54` passed 3/3; it was queued long enough to build the fixed source, so it is not a Linux baseline. Both APFS variants passed 34/34 (`3a36fca53684`) with `cargo nextest run -j 2 -p wheat-cli -p wheat-store -p wheat-core -E 'test(workspace_registry::) | test(workspace_path_io::) | test(publication::) | test(session)'`; matching Linux job `5051f13e5f60` queued.
- The writer audit also found active segment recovery could truncate a symlink referent, demonstrated on default APFS (`c73f37976eb4`). The uncommitted follow-up anchors active creation, recovery and append to the packed directory, requires a regular single-link inode, and verifies the reopened writer is the active reader's inode before modifying it. It also makes generation check and content-generation shard/index writes descriptor-relative and exclusive. The check unlinks only its interrupted temporary name before replacing it, never opens its old referent. No per-object descriptor walks; one held directory for the active log, and one per generation kept across shard writes. Both APFS variants passed 43/43 (`12c8a06d5252`); exact Linux job `4908bd7bd92a` uses `cargo nextest run -j 2 -p wheat-store -p wheat-core -E 'test(packed::active::) | test(workspace_path_io::) | test(append) | test(content_repack::) | test(generation_check)'`. The older Linux `59119277b6b3` may build the final source but lacks the content-generation filters. Do not start another build just to check its queue; the machine-wide build slots have a backlog and `/home/bart/Projects` had 16 GiB free at the last check.
- Remaining audit: existing `O_EXCL` temporary paths in loose/blob writes, bulk segments, publication heads, and tempfile-backed catalog/segment replacement don't truncate existing leaves. Those pathname-only create/publish phases still require stable store-owned ancestors. Packed enumeration is recovery/ownership work, not a way to pick write-open targets: known temporary names are unlinked, orphan authority names are filtered and validated, and enumeration opens are read-only. SQLite needs explicit separate treatment at connection handoff (database and sidecars; use metadata, not an open/close on the SQLite inode); client checks are already in place, but verify direct packed backend call sites. No protection against hostile same-user races is promised for pathname-only backend internals. Other OS server backend behavior is not expanded by these Linux/macOS changes.
- Still open in order: complete the writer audit; post-publish submodule root/parent/leaf identity (a held parent rename cannot redirect the write but can make the checkout unreachable under the intended path); fork head initialization from the held UUID directory; bundle content read without mutating source; exclusive fresh synthetic corpus; documented bounds and walker release benchmark. Keep Windows unchanged, no push/tag/release, preserve native scratch; vendored gix-odb remains gated.
- Linux lock/session follow-up `5051f13e5f60` passed 34/34. Packed payload fix `2aa55ce`: Linux content/append suite 42/42 behavior tests passed; its guard saw an in-flight submodule edit, and the corrected guard passed 7/7 separately (`e6a04384eaa6`). Submodule `c8af649`: 21/21 Linux (`33377dad8802`) and 21/21 each APFS (`35805503bce7`) with `cargo nextest run -j 2 -p wheat-client -p wheat-cli -p wheat-core -E 'test(submodules::) | test(workspace_path_io::)'`. Fork initialization `f5825da`: 20/20 Linux (`671a89a9b546`) and each APFS (`b2300681b53f`) with `cargo nextest run -j 2 -p wheat-store -p wheat-core -E 'test(repositories_directory::) | test(unpublished_head) | test(workspace_path_io::)'`. Session cleanup `ece11d9` keeps the marker without leaking the held descriptor; Linux (`3e43bef22f34`) and each APFS (`78ffb23a0621`) passed 9/9 with the `test(unclean) | test(workspace_path_io::)` filter on store/core.
- In progress: independent read-only exploration of a scalable bundle source reader (`01a29a63-4c7e-7b83-8062-f2ab20581d16`); no bundle implementation yet. Corpus exclusive synthetic file + exact inventory update in worktree; Linux test `404ee4a6f0b6`; final limits recorded in the design doc. Release `just bench --case status_scale` already running (`88665e836046`); commit the saved output when done. No release or Windows change.
- The bundle design audit recommends keeping V1, authenticating each selected sealed segment once, indexing only metadata in private SQLite scratch, and serving bounded record reads through a small descriptor cache, with read-only loose/chunk support. No full payload copy or source recovery. Implementation worker `01a29a67-c260-7750-93e2-31501873499b` owns store production/tests; parent owns guard until corpus lands. Linux failing-first job `2e679d4b8c21` was started with a finalized-source no-write regression. `9e2b5e4` records publication and probe limits.
- Corpus fix `b6eabbd`: 8/8 Linux (`404ee4a6f0b6`), 7/7 guard on each APFS (`2a8e24d72471`); the corpus itself is Linux-only. Guard inventory handed to bundle worker.
- Walker benchmark `just bench --case status_scale` (`88665e836046`), recorded in `2db8f79`: full ext4 run, 20,000 small files plus 1,280 MiB file, warm status 130.3 ms with zero file or baseline reads; ten edits read ten files; peak 99.4 MiB; no failed cases. The report marks the working tree as dirty. Linux bundle failing-first `2e679d4b8c21` independently confirmed the previous importer created catalog.lock and catalog-locator.sqlite3 in the source. APFS verification of the bundle implementation and release network_import measurement still outstanding.
- Bundle reader APFS snapshot launched as `dacd683d3770` after the unit-test type fix. It runs the same targeted store/core filter as Linux (network import/export, packed bundle source, path-I/O guard, and codec) on both APFS variants. Worker owns the full bundle unit and will commit after Linux verification; APFS is required before reporting the review work complete.
- Bundle Linux focused run `1ff3deae815d` passed 41/42; outstanding failure `import_rejects_names_whose_lock_paths_alias` reported a repository I/O error instead of the expected alias classification. Worker is investigating the interaction with single-link lock validation. No review clearance on this snapshot.
- Default APFS `dacd683d3770` reproduced the same lock-alias classification failure (40/41); its command stopped before case-sensitive APFS. Rerun on both variants after the worker supplies the corrected snapshot.
- Read-only bundle import committed as `3d3bdeb`. Final Linux `e855fe29ec2d` passed 43/43 with `cargo nextest run -j 2 -p wheat-store -p wheat-core --no-fail-fast -E 'test(network_import::) | test(network_bundle::) | test(packed::bundle_source::) | test(workspace_path_io::) | test(codec::) | test(session)'`. Typed singleton rejection is translated to the alias result without allowing the multiply linked lock. Counted test: 25 authentications for 12,800 records, peak 512 decoded entries and eight cached handles, 50 range reads/400 bytes after indexing. Exact committed APFS replay `24e340f7281c`, Linux `just bench --case network_import` job `a6d5f81b72af`; capture results and report once both finish. No changes to vendor, Windows gate, or release.
- Exact `3d3bdeb` replay `24e340f7281c` passed 42/42 on each APFS variant, including the corrected lock-alias classification. Release `network_import` job `a6d5f81b72af` is the remaining benchmark before the consolidated report.
- Release `just bench --case network_import` (`a6d5f81b72af`) on `3d3bdeb`: 10,000 changes, 10,000 blobs, 168,890 logical bytes; import 45.193 s vs 45 s budget, peak 243 MiB. No budget changes. Exact prebuilt binary traced with `WHEAT_TRACE_SUMMARY=1 target/release/wheat-bench quick --case network_import` (`36104a8f6973`): 64.710 s import under tracing, with `add_content` 0.200 s (read-only bundle open 17.5 ms), `validate_stage` 60.511 s and `validate_complete` 57.957 s. Traced times locate the cost, not a comparable release result. Dated TSVs `20261221-213752-3d3bdeb616cc.tsv` and `20261221-214051-3d3bdeb616cc.tsv`. Avoid blind reruns or weakening validation; read-only agent `01a29a8d-264c-7801-86a2-5b141f5b0d72` is identifying countable validation work to reduce and a shorter iteration path. Review remains on hold.
- Revision-map read reduction in `crates/wheat-store/src/radix.rs`: a completed receipt keyed by node ID, incoming prefix and retained context now allows pruning before load. The root is still read and checked before any pruning; the paired walker is unchanged. The counted test revisits a child under both the receipted edge and a different edge. Targeted Linux job `fbf65c123fe3`, APFS job `22932b92f2d1`; release improvement not yet measured.
- Revision-map pruning passed 28/28 on each APFS variant (`22932b92f2d1`). Full untraced `just bench --case network_import` queued against the changed walker as `1de194a5331e`; capture its dated result before clearing the performance item. Linux focused test completion is subscribed (`fbf65c123fe3`). No change to the benchmark budget.
- Revision-map pruning Linux `fbf65c123fe3` passed 29/29. Both APFS results were 28/28. The release check `1de194a5331e` is still the performance gate for this change.
- Final untraced `just bench --case network_import` (`1de194a5331e`) on clean `dffcf94`: 10,000 changes and 10,000 blobs, import 41.978 s against the unchanged 45 s budget, peak 241.1 MiB for the full case, zero case failures. Result: `bench/results/wheat-quick/20261221-221308-dffcf94c6cb2.tsv`. Fourth-review fixes and targeted verification are ready for steering review; do not lift the macOS or Windows gates, push, release, or port vendored gix-odb without approval.

## Fifth macOS review (`c21e218..698068b`): hold, audit before repairs

- Build and verify the opt-in Linux `just private-store-trace` matrix before touching production writers. The checker lives under `crates/wheat-cli/tests/private_store_trace/`; fixture worker `01a29ab1-c663-72d3-a84f-55462453ab68` owns the integration test and submodule fixture helper. Standalone parser tests 2/2. Save the unfiltered pre-fix findings, including cleanup, before starting repairs. Use an **absolute** existing directory for `WHEAT_PRIVATE_STORE_TRACE_DIR` (Nextest tests run from the crate root).
- Source inventory mutation: withdrew exactly 24 allowances at `698068b` rows 455–456 (projection lock), 500–509 (content envelope and whole blob), 544–553 (loose object publication), and 682/687 (packed loose temporary cleanup). The live-source scanner flagged exactly 24 sites, Nextest exit 100 (`14258c02877e`). Restored the entire TSV byte-for-byte and ran `cargo nextest run -j 2 -p wheat-core -E 'test(workspace_path_io::)'`: 7/7 (`5da4073302c8`). Scope and occurrence counts work; an allowance records a raw call, not a safety guarantee.
- Named floor for the baseline: local config lock, Git projection lock, loose/generation ancestor resolution and content/object publication, loose and packed retirement/cleanup (including read-looking status), locator and SQLite sidecars. Review Git child writes, SQLite VFS, and caller-selected journal separately; no broad private-root exclusion. No production writes changed yet. No push/tag/release, no Windows changes, no vendored gix-odb changes.
- Exact `just private-store-trace` on Linux/strace 6.8: all 11 fixtures completed, exit 100, 583 flagged path operands. Unfiltered copied-to-file output: `target/private-store-trace-baseline/fifth-review-findings.log`; 11 raw per-operation logs: `target/private-store-trace-baseline/wheat-private-store-trace-uzpLew/`. The counts include Git/SQLite calls and failed attempts; do not use the total as a bug count. Parser tests now 3/3. Baseline demonstrates config lock, truncating projection lock, streamed loose publication, status/repack cleanup, and locator/sidecar writes, plus rewrite/registry locks, pins and publication heads. The guard mutation independently caught loose-object publication and both typed-loose cleanup branches. No production edits.
- Audit harness committed as `71f2eb9`; targeted Linux checker, submodule, repack, remote admin and fork passed 23/23. Local config regression `caff2231ad27` independently confirmed the original writer followed a dangling lock and accepted a multiply linked lock. The config follow-up holds the store directory across passed lock validation, config read, exclusive temporary, rename and directory sync. Both APFS variants passed 13/13 (`aee017a6245a`); exact Linux authoring and guard job `68c6d234f04e` queued. Commit local config after Linux verification. Git projection lock worker `01a29abf-bb61-7962-9900-c8e6d81165e8` owns bridge/test files; parent owns TSV. Baseline classifier `01a29abf-bb6b-7d00-82d4-bcc7d3cd6dc1` is read-only. Do not lift the fifth-review hold until remaining writes, exceptions, both APFS replays and both release benchmarks are verified.
- Both network-import `RLIMIT_NOFILE` tests already document their requirement for a dedicated Nextest process beside the limit changes (`network_import.rs:436` and `:1072`). The documented `just test` path uses Nextest; do not run these suites in a shared libtest process.
- Matching Linux authoring/path guard `68c6d234f04e` passed 13/13; fixed snapshot passed 13/13 on each APFS variant. Remaining syscall groups include packed setup/recovery/publication, loose writes and cleanup, local head publication, registry/rewrite locks and records, bundle payload staging, and in-process gix projection writes. The latter are not covered by an external Git exception. Keep only proven child-process Git and reviewed SQLite VFS operations in exception scope; Wheat-owned SQLite reset/unlink remains a regular writer.
- Local config landed `0cd2d40`. Local head publication is in progress in `crates/wheat-store/src/publication.rs`: red Linux regression `e308d39f2006` proved the old cleanup deleted a pre-existing temporary after an exclusive create failed. Draft uses the same held directory across the lock, head read, exclusive create, rename, cleanup and sync; the draft needs `PrivateDirectory::read_file` and `sync` once the projection worker hands `directory_fs.rs` back, then retire the four publication TSV rows and test Linux and both APFS variants.
  The publication draft was parked at `target/fifth-review-publication-draft.rs` (full file, including both tests), and `publication.rs` was restored to `0cd2d40` so the projection lock worker can verify and commit independently. Restore the draft only after verifying `publication.rs` still matches `0cd2d40`; then add the two helpers and retire the four publication allowances. The projection lock worker temporarily owns both the TSV and `directory_fs.rs`.
- Assigned disjoint client repairs: workspace registry `01a29ac5-2558-7211-892d-8ffdb1cd675d`, rewrite transaction `01a29ac5-5fa2-76e1-99cc-719ad81b0449`. Each owns only its source/tests; shared TSV changes must be coordinated after the projection writer and held-head repairs.
- Projection lock landed `cc7f94c` (Linux focused `3d11d020e1a8`, 6/6). Restored held-head draft after handoff, added private directory read/sync, and retired the four publication allowances. Linux held-head/guard/network job `d172b070fe34`; both APFS variants including the projection lock checks `b96969743754`. Do not commit the publication unit until those results are known.
- Ruth `b96969743754` completed: 45/45 on default APFS and 45/45 on case-sensitive APFS for the combined held-head/publication, projection lock, repository directory and path-I/O guard selection. Linux `d172b070fe34` remains the publication commit gate; no need to start a duplicate run.
- Linux held-head publication, repository directory and guard passed 40/40 (`d172b070fe34`), with matching publication and projection coverage 45/45 on each APFS variant (`b96969743754`). The baseline collision regression failed before the fix. Shared TSV is available for the rewrite worker after it reports focused results; coordinate registry next.
- Held head publication landed `a39d08f`. Packed locator handoff/reset assigned to `01a29acb-5051-74f3-b371-8be9a62c2c4d`; it owns the locator regions of catalog and may extend directory_fs for that scope. Shared guard remains serialized: rewrite then registry/locator as their focused results become available.
- Loose content regression `4b66fa59a7cd` failed first: both whole and pre-encoded envelope writers accepted an invalid shard directory. The test is in `content_store.rs`. Next: unify both via one held-directory writer, keep exclusive creation and clean up only an owned temporary, verify existing whole records from the held shard, and preserve retry sync. Batch writes need to reuse root/parent handles and avoid an ancestor walk per object; use the existing `content_large_blob` release case and count filesystem work. Locator worker owns `directory_fs.rs` until handoff; rewrite worker owns TSV for its verified 10/10 source change; registry follows.
- Rewrite `db08e5d`: red 3/3 new regressions (`1ff52440034e`), fixed Linux 10/10 (`437c06e0244a`) and isolated guard 7/7 (`3f8adb29448a`). Registry `ecd68c4`: fixed Linux 15/15 client (`91dde5f25a38`), 9/9 CLI (`72b2f64a0fbb`), shared guard 7/7 (`82ca42c2f816`). Combined exact rewrite/registry/guard on Ruth (`a4f99503765f`): 41/41 default APFS, 41/41 case-sensitive APFS. Locator worker owns the shared TSV and directory helpers until its commit; the loose content regression is the only parent-side source change pending.
- Packed SQLite locator committed `c8c1cbd`: Linux `22f20636f53f` and both APFS variants `bb758a8291d6` each passed 53/53 catalog/guard tests. Checks cover main and exact sidecars; VFS still requires cooperative control. Loose-content writer draft now shares one held root per local batch and one held shard per write; uses no-replace install, cleans only its own temporary, and verifies an existing whole record via the held shard. Linux `c45c3fb63830` and both APFS variants `af5d71e735aa` passed 44/44. Keep the unit uncommitted until the full release `just bench --case content_large_blob` (`6e0c1bf92b92`) is checked and its dated results are recorded. Bundle-stage worker `01a29ad5-9379-7562-bff5-d91866d185fd` owns bundle files/tests; replaced-structure red `231b4b18de1e` showed the old export accepted it. Parent owns `directory_fs.rs` and the shared TSV until loose-content commits or it explicitly hands them off.
- Packed whole-content batches previously called `put_many` once per item. The loose-content unit changes that caller to submit the existing batch once; the local writer shares the held root across it and retains one shard per write. Exact wider Linux `f212a402d164` and native `f155ff291fa5` cover stream, content store, repack and guard. Release `6e0c1bf92b92` began compiling before that final caller edit; confirm whether it measured the final snapshot before treating its result as the gate. If not, rerun the release case on the exact snapshot. No duplicate test launches while the jobs are active.
- Final loose-content snapshot passed the expanded 65-test selection on each APFS variant (`f155ff291fa5`). Linux `f212a402d164` and release benchmark `6e0c1bf92b92` still pending. Keep packed temporary retirement/recovery separate from this writer unit: group pending IDs by kind and two-byte hex shard so recovery scans each affected held shard at most once, not once per pending file; preserve catalog settlement and directory sync semantics.
- Latest live audit attempt `a74cdfbadc0d` stopped at a transient bundle-worker compile error (`network_bundle.rs:753`, mismatched match arms); the worker owns the fix. It produced no new trace evidence. Packed loose reconciliation worker `01a29adc-be2e-7f62-89a0-e908fe8ed1c9` owns `packed/loose_files.rs`; after loose-content lands, add `Directory::regular_file_len` using held-parent no-follow stat and hand TSV over in sequence. Do not start competing release builds while `6e0c1bf92b92` is active.
  Bundle worker confirmed the compile issue is fixed. Its exact revised behavior job is `96676cb6b135`, audit is `6796e7dca04f`, and a live guard scan observed exactly the six expected stale bundle rows. Shared build contention is delaying the outstanding Linux jobs; use the subscribed results instead of launching duplicates. The packed loose worker is waiting for the directory helper until the loose-content commit releases that file.
- Initial release `just bench --case content_large_blob` (`6e0c1bf92b92`) passed its 1 GiB contracts: 9.840 s total, 60.0 MiB peak RSS, 16 MiB writer and 4 MiB reader holding bounds, 2,745,616 bytes written for the one-byte edit. Dated result `bench/results/wheat-quick/20261221-231320-c8c1cbd47f43.tsv`. Its store compile started before the final batching call changed; retain as an intermediate measurement, not exact final-snapshot evidence. Bundle audit `6796e7dca04f` completed all fixtures and flagged 492 path operands (baseline 583); bundle export 72 vs 92 and import 29 vs 42, remaining bundle findings in packed/SQLite paths. Unfiltered output `/tmp/wheat-bundle-audit-6796e7dca04f.log`.
- Exact loose-content source/TSV guard (isolated snapshot excluding concurrent bundle and packed-loose drafts) passed 7/7 (`ff6125321dd5`). Live expanded Linux `f212a402d164` stopped only on the six stale bundle rows, with 45 passes and 19 tests not reached. Behavior-only follow-up `d19ce6261a7e` is subscribed. Bundle `96676cb6b135` exposed a 64-FD regression; the bundle owner is fixing it without raising the limit before rerunning the suite. Do not include the intermediate benchmark TSV as exact final evidence.
- Bundle low-FD diagnosis: the import copy held both full source and target ancestry at once; `strace` showed the deepest source open hitting EMFILE before either file open. The worker is bounding the source replay cursor without changing the existing 64-FD limit. Loose-content guard is green in isolation; Linux behavior-only `d19ce6261a7e` remains subscribed. Keep the release and shared-file gates intact.
- Release verification reuse: bundle worker owns in-flight release build #714. If that build picked up the final loose-content batching call, use its already-built `target/release/wheat-bench quick --case content_large_blob` for the exact final result; parent owns the result TSV. Bundle worker owns the separate bundle benchmark and the unchanged 64-FD regression. No new builds launched for either while these jobs are active.
- Release reuse build #714 (`886ee4d97263`) timed out during compilation after 15 minutes under sustained machine I/O pressure; the existing release binary is still the earlier `6e0c1bf92b92` build. Do not use it as final loose-content evidence. Keep the already queued Linux test jobs; schedule exact release verification once the storage contention clears rather than restarting the stalled loop.
- Linux loose-content behavior-only rerun `d19ce6261a7e` passed 58/58; the isolated guard had already passed 7/7 and both APFS variants 65/65. Exact release measurement is the remaining loose-content commit gate. Bundle bounded-cursor Linux `180cbb81ff93` passed 26/26, including the unchanged 64-descriptor limit and cursor work bound; both APFS variants launched as `791bfc6ebc45`. Packed-loose regression baseline `34abcb90203a` failed both new cases as intended; commit its source, directory helper and TSV together, after the loose-content file handoff. Release verification will share one `cargo build --release -j 2 -p wheat-bench --bin wheat-bench` once I/O contention has cleared.
  The bundle worker saved the Linux-green four-file patch at `/tmp/wheat-bundle-linux-green-4111b195.patch` (base `c8c1cbd47f43f49fa885184dc998503831ffe86e`, SHA-256 `1403538244b3a85c6f5af2dec91dce7b4c61d463bdf992cc1f9e2b5c5519eb21`); its test also included the in-flight loose-content changes. Bundle test snapshot and release verification are separate; the bundle worker does not yet own the shared TSV.
- Bundle replay `791bfc6ebc45` passed 25/25 on default and case-sensitive APFS, including the unchanged 64-FD limit. For packed loose reconciliation, bootstrap filters actual shard names for exact lowercase hex; indexed recovery opens canonical lowercase components without a root scan and relies on native lookup semantics on case-insensitive filesystems. It does not authenticate stored spelling; the mutation boundary remains the no-follow held shard and exact typed temporary/ID checks.
- Packed-loose recovery draft and fixtures are parked at `/tmp/wheat-packed-loose-recovery-draft.rs` pending the loose-content release gate and the held-parent `regular_file_len` helper. The live `loose_files.rs` matches HEAD. Restore the draft only after rechecking that file and coordinating the coupled helper/source/TSV commit.
- Steering #16355 deliverable reported as #16512: audit commit `71f2eb9`, documentation `docs/private-store-trace.md`, and complete unfiltered 583-operand baseline at `target/private-store-trace-baseline/fifth-review-findings.log` (all 11 fixtures reached intended behavior). The fifth review stays HOLD. The release build is still deferred: `/proc/pressure/io` remains around 97% `some` at avg60. Continue non-release work per steering; do not reuse the stale release binary.
- Reclassified the interim 492-operand trace, without exempting calls: 155 SQLite-shaped operands (113 locator, 35 frontier, 7 stat cache), 206 submodule-checkout candidates, 48 projection operands, and 83 packed/bundle operands. Counts are pathname groupings, not proof of provenance. Frontier index still uses pathname unlink on reset and only client-side handoff checks; audit documentation must not treat that reset as a VFS exception. Catalog migration mapping assigned read-only (`01a29afe-9a07-7f20-926e-e539df63f4ff`), independent of pending loose-content and bundle release verification.
- The packed catalog read-only map is in agent `01a29afe-9a07-7f20-926e-e539df63f4ff`’s report: start with three active recovery/retirement mutations, then setup and per-directory staging/cleanup. Keep the lock and existing durability barriers; focus work-count coverage on unchanged warm-open and first-write behavior.
- The three derived store indexes shared the same pathname reset pattern. Red frontier boundary test `e20b30f719e2` reproduced it. Draft `disposable_index.rs` now shares held-parent validation, exact sidecar checks, SQLite NOFOLLOW handoff, and descriptor-relative reset for frontier/path-history/conflict indexes; only corruption, not operational errors, permits reset. Expanded exact Linux index suite `f590806c6889` passed 21/21; native replay `fe1bd3aac61c` passed 21/21 on each of default and case-sensitive APFS. Core guard `2a06f51fb976` reported only the already-known six stale bundle rows. The shared TSV contains loose-content and index changes, so do not partially stage it. Release still deferred under sustained I/O pressure.
- Steering follow-up at 23:52 UTC: shared exact release build `ee2e2948778f` started via `just bench-build` at 39.89% avg60 `some`. Bundle live patch still exactly matches its Linux-green patch. Retired its six stale guard allowances; combined working-tree guard `a4cec9ba862c` passed 7/7. Book the full `content_large_blob`, `network_export`, `network_import`, and `status_scale` release cases against this build; do not edit its production sources during compilation. Land verified shared-TSV units as a whole, then resume packed active-log and loose reconciliation. Projection mapping requested read-only from `01a29b05-bed1-7c53-bdf8-794c09dea438`.
- Projection mapping (`01a29b05-bed1-7c53-bdf8-794c09dea438`): separately migrate bare initialization, in-process loose object writes, and owned prepared-source refs; keep existing Git transport, read/error contracts and vendored code unchanged. Carry the held projection identity to the actual subprocess handoff. Baseline submodule raw trace contains Wheat and Git processes touching the stage, so an exception must check process provenance as well as the authenticated stage path; do not exempt all stage operands.
- Release build `ee2e2948778f` finished in 8m50s; exact four-case run `560bfbd316c6` started with profile output `target/fifth-review-release-profile.json`. Do not launch a duplicate. Commit the combined verified unit (shared TSV, loose-content writer, bundle, SQLite caches and exact dated benchmark results) only after reviewing the contracts. Do not include the earlier stale benchmark as exact evidence.
- Exact release run `560bfbd316c6`: all four cases completed with zero contract failures. Result `bench/results/wheat-quick/20261222-000428-c8c1cbd47f43.tsv`. 1 GiB content: 11.225 s, 52.9 MiB RSS; 10k-change export finish: 24.436 s; import: 26.431 s against 45 s; status (20k files): 59.8 ms warm, zero content/baseline reads.
- Landed verified loose-content, bundle, and derived-index repairs together as `383bbee`. Exact post-commit raw audit `7021a86bff57`: all eleven fixtures reached behavior; 492 still-unfiltered operands (down from 583), saved at `target/private-store-trace-baseline/fifth-review-383bbee-findings.log`. No allowlist applied.
- Restored packed loose reconciliation against the released helpers. Linux source guard and focused selection `655147a70bfd` passed 10/10; expanded repack, sweep and pending-reopen `69d101fcdf85` passed 50/50; native `3fb37b5d2222` passed the three new tests on each APFS variant. The scale test settles 257 pending IDs and counts exactly two shard scans, 387 entries visited, no unrelated shard traversal, and no enumeration for direct length probes or the following clean reopen. Non-Linux/macOS fallback has its own exact guard rows.
- Active-log recovery and retirement now reuse the writer lock’s held catalog directory for open/create, stale-next unlink, replace and sync. Baseline regression `4e1315798673` failed because retirement removed the replacement directory’s unrelated temporary. Fixed selection passed 72/72 on Linux (`e566061e923c`) and on each APFS variant (`8a9fef36ba60`), including the path-I/O guard. Next: packed directory setup and control-file publication/cleanup, then rerun the unfiltered audit. Do not suppress SQLite or Git calls based on basename alone.
- Raw audit after active retirement `568aa3f133be`: 489 flagged operands (three fewer than `383bbee`), all fixtures completed. Full log: `target/private-store-trace-baseline/fifth-review-304f3ff-findings.log`. Packed setup red `cd5bec7ac5cd` showed writes through a redirected root before validation. Held setup passes 61/61 on Linux (`b6675b930328`) and each APFS variant (`7466bb75df6c`); it provisions children under the writer lock and preserves the existing ancestor sync barrier. Packed publication and cleanup remain next.
- Raw audit after packed setup `94d463ceec14`: 453 flagged operands, all fixtures completed, down from 489. Full log: `target/private-store-trace-baseline/fifth-review-9ee91a1-findings.log`. Interrupted packed-write cleanup now enumerates each held directory once, unlinks only recognized regular leaves, and syncs once per changed directory in Durable mode. Linux `9d1e646ea8de` and both APFS variants `5d1507524a75` passed 62/62 including the exact path-I/O guard. Next: held control-record publication, then immutable snapshot/segment publication and authenticated old-file cleanup.
- Audit after interrupted-write cleanup `af7ca4368880` reported 452 unfiltered operands (baseline 583), complete log `target/private-store-trace-baseline/fifth-review-4f3258c-findings.log`. Control-record publication now uses the locked root for exclusive temporary creation, replacement, error cleanup, and sync. Linux `b9e22e27ae8c` and both APFS variants `0b7f30224524` each passed 73/73 catalog, collection, and guard checks. Immutable snapshot/segment publication, authenticated retirement, and Git projection plus narrow dependency exceptions remain open.
- Post-control-record trace `a38d84224164`: 433 unfiltered operands (baseline 583), log `target/private-store-trace-baseline/fifth-review-e0c5d58-findings.log`. Immutable catalog snapshot publication now installs from the held root into the held catalog child without replacement and compares existing retries with bounded scratch. Exact guard, catalog, collection and import selection: Linux `4f22f2095f21` 93/93; each APFS variant `fcc82ab5ac87` 92/92. Next: sealed segment staging, authenticated retirement and Git projection.
- Post-snapshot audit `f850b31a39f1` independently counted 424 flagged operands, all 11 fixtures completed, no exceptions suppressed (433 before snapshot install, 583 pre-fix). Raw report: `target/private-store-trace-baseline/fifth-review-e68919c-findings.log`. Fifth macOS review is still HOLD; the report is not yet down to reviewed SQLite/Git handoffs.
- At `e68919c` the 424 remaining operands group as 155 SQLite-shaped, 206 submodule checkout, 48 projection, 12 repack, and 3 bundle export. These are not approved exceptions. Next repair the held segment staging and retirement; verify Git subprocess provenance and exact VFS locations separately. The earlier untracked 1 GiB benchmark is intermediate evidence; the exact four-case TSV is committed in `383bbee`.
- Deferred bulk pack creation and final rename now use the same held segments directory, with no new syncs in the deferred backend. Linux `0881171169c2` passed 91/91 catalog, bundle, import and path-I/O checks; `6c16033c8bfe` passed 90/90 on each APFS variant. Next trace should remove the three bundle-export bulk operands. Sealed segment staging and authenticated retirement remain separate units.
- Post-deferred-bulk audit `7a4f438c5489`: 421 unfiltered findings. Raw report: `target/private-store-trace-baseline/fifth-review-fd29295-findings.log`. Sealed pack staging and retirement, projection and reviewed dependency handoffs still gate the fifth review.
- Repack intent recovery reads the intent and rollback snapshot through held directories with size bounds, authenticates replacement segments before descriptor-relative retirement, and removes the intent through the same locked root. Linux `8046ae6899c3` and each APFS variant `13dd8948bda2` passed 79/79 including the source guard and linked-intent regression. The sealed pack staging and broader retirement/projection work remain open.
- Superseded catalog cleanup now unlinks and syncs through the held catalog child. The regression verifies a displaced catalog child and an unrelated replacement; focused guard/catalog selection passed 67/67 on Linux (`2306ed5b8e3a`) and each APFS variant (`39d4f68ffea0`).
- Unreachable packed publication cleanup now uses the same held child for enumeration, authentication and unlink. The new regression verifies both preserving a live snapshot and removing a retired one without touching an identical copy in a replacement directory. Source guard, catalog and structure-GC passed 78/78 on Linux (`0de84b5c4190`) and each APFS variant (`1b6a175a6006`).
- Post-publication-cleanup audit `f42eade6f930`: 419 unfiltered operands, log `target/private-store-trace-baseline/fifth-review-c9d4a47-findings.log`. Known-segment retirement now unlinks through held segments, including delayed collection cleanup after readers are released. Linux `a178598db5dc` and both APFS variants `a39b39790f05` passed 79/79. Remaining: sealed pack staging and projection, and narrow dependency handoff evidence.
- Held sealed-segment staging draft: Linux `a6cb0d3c15d8` 146/146, each APFS variant `c82510f2910d` 145/145. Audit `56f5fa898cc3` reported 409 operands: 155 SQLite-shaped, 206 submodule checkout, 48 projection. The raw report is `target/private-store-trace-baseline/fifth-review-held-segments-findings.log`. These are not approved exceptions. Exact release build `2a598cd5a8bb` is subscribed; after it finishes run `packed_append` and `structure_gc` against that binary before committing the draft.
- Sealed-segment release build `2a598cd5a8bb` finished; exact full-scale run `6d3d8bca7c32` is subscribed. `packed_append` completed in 7.0 s (27.5 MiB peak RSS); `structure_gc` was still running at handoff. Process the notification instead of polling. Do not commit the sealed draft until reviewing both contracts and saving the exact TSV.
- Exact sealed-segment release run `6d3d8bca7c32` finished with zero case failures. Saved `bench/results/wheat-quick/20261222-005950-56f09a17704a.tsv`: `packed_append` 7.009 s total; `structure_gc` 441.753 s total, including 12.402 s collection and 1.0065 written bytes per kept byte. Final audit still HOLD pending projection and exact dependency handoffs.
- Checkout provenance audit `6355244ee715`: all 11 fixtures completed; 409 raw operands retained, with exactly 206 attributed to Git in its held checkout (clone 109, HTTP helper 69, checkout 28); no Wheat stage operands. Checker tests `38580fcd6b43` passed 4/4. Raw report: `target/private-store-trace-baseline/fifth-review-git-provenance-findings.log`. Next: 48 projection operands, then exact 155 SQLite-shaped operands. Fifth review remains HOLD.
- Structure GC attribution: 429.352 s outside collection includes 349.420 s product `validate_heads`, 25.796 s single-envelope validation, 18.241 s initial analysis, and about 35.9 s not separated (including fixture setup and verification). Historical comparison does not isolate the staging patch effect.
- Projection initialization: old code accepted a symlink to an existing bare repository (`4bc8b4cfd106`, red). The fix retains the projection parent from lock acquisition, builds a minimal bare Git repository in a sibling stage, and publishes it without replacement through the held directory. Prepared push and tag retain the projection identity and verify it at publication. Linux Git/source inventory `c681ab929106` 156/156, CLI push/pull/tag `32b1792973b3` 26/26, and each APFS variant `42a543d3b119` 13/13. Raw audit `2180948acf3d` found 377 operands, down 32: 206 checkout, 155 SQLite-shaped, 16 projection (12 object writes, four prepared refs). Raw log `target/private-store-trace-baseline/fifth-review-projection-init-findings.log`; no suppression. Next: migrate the four source-ref operands, then bounded one-pass object publication, then SQLite attribution.
- Prepared source refs now publish under the held projection, using the conventional exclusive Git ref lock leaf and atomic replacement. Linux `ccf6409d7340` 40/40, each APFS variant `4a8df2236c86` 7/7. Raw audit `97ea51fab4ed`: 373 operands (206 Git checkout, 155 SQLite-shaped, 12 projection loose-object writes), no suppression. Next: held loose-object publication and SQLite provenance.
- Held loose Git object publication draft is uncommitted pending release gate. It keeps the existing Git object encoder/IDs and fallible gix lookup, uses one streaming pass for chunked blobs, reuses a zlib encoder per export, and installs immutable objects without replacing an existing leaf. Linux export/regression `e3e2d66ffd02` 23/23; each APFS variant `56d62cb7f5c7` 23/23. CLI/Git/source follow-up jobs `145786f653c5` and `e8f951fb1397` subscribed. Exact release build `4f1534834a76` is subscribed; after it exits zero, run `target/release/wheat-bench quick --case large_file_git --case git_export_notes --output target/fifth-review-git-profile.json` and save its dated TSV. Job `adc640075988` was cancelled because it was started before release finished; do not use it as evidence.
- Reconciled audit `f8713f263bc0` and final gate replay `398dd4e4fea4`: all 11 fixtures reached behavior; exact raw count 361 = 206 Git checkout + 155 SQLite VFS (113 locator, 35 frontier, 7 stat); zero unclassified and zero projection writer operands. Gate replay exited 0 and prints every reviewed operand. `target/private-store-trace-baseline/fifth-review-reviewed-findings.log` and `docs/private-store-trace.md` record attribution. `strace -k` uses a ten-frame bound; parser consumes completed syscall frames and ignores signal frames. Keep the coupled gate and loose-object repair together until both verify. Fifth review remains HOLD; nothing pushed or released.
- Final projection release run `56823b355c54` passed both cases with zero contract failures. Exact TSV `bench/results/wheat-quick/20261222-013311-8f437489a954.tsv`: 1 GiB Git round trip 107.458 s (push 38.323 s, edited push 36.657 s); notes export 34.2 ms after fixture construction. Linux CLI/guard `145786f653c5` 38/38 and trace checker `e8f951fb1397` 5/5. The independent vendor object-read portability task follows this trace report; no push or release.
- Vendor read port `1366542` preserves typed I/O, rejects incomplete inventories, fences stale offsets with a u64 mapping identity, and checks MIDX coverage on same-mtime replacement. The standalone vendor regressions `5be470db17ad` passed 3/3; expanded Linux `595f46770b84` 198/198 and focused `a96356f31014` 13/13 each on default and case-sensitive APFS. The instrumented warm delta test checked zero allocations, dynamic ODB locks and inventory checks over 100,000 hits. No new vendoring was needed. Nothing pushed or released.

## 2026-12-22: sixth macOS review (@hardy-tiger)

- HOLD. Reviewer reproduced the fifth replay: 206 Git checkout and 155 SQLite operands, zero unclassified; these cooperative handoffs are accepted. No CLI gate changes, Windows implementation, push or release.
- First widen the fixture matrix and syscall checker and save a pre-product-fix raw baseline. Fixture worker `01a29b6e-9dae-73d1-8a41-39aefe1f39b5` owns `private_store_trace/mod.rs` and `fixtures.rs`; parent owns checker and its helper modules. Checker nextest `6795f158-a6be-4a51-9aa3-edbef910f92c` passed 7/7, including descriptor provenance across dup/fork/close and syscall-order symlink replay for rename/chmod/unlink. No product edits before capturing baseline.
- Product blockers after baseline: anchor `RemoteConfig::write`, packed loose/stale generation cleanup and retired sweep lifecycle. Recognize only traced Git subprocess fetch/update-ref/maintenance inside the held projection; preserve exact SQLite VFS checks for the expanded fixture matrix. Make old-authority repack rollback crash-reentrant and test repeated interruptions at each recovery step, including other recovery paths. Reconcile the entire trace and verify on Linux and both APFS variants; run release benches for affected hot paths.
- Then #16608: profile the `structure_gc` validation phase and isolate staging patch impact; explain macOS skips and run the remainder where supported; remove only `/tmp/wheat-case-tree.z0hQVzLM` and `/Users/bart/wheat-review.MD8Tzmzi` after macOS testing; Windows host-independent design/mode-metadata only.
- Vendor-review follow-ups after these blockers: failing-first 10-byte-budget static gix-pack LRU capacity accounting test, inspect Gothab `98b442502` for a portable fix and otherwise report a direct fix back; correct stale Gothab-only test instructions in gix-odb PATCHES.md. Do not include the already-untracked intermediate benchmark TSV.
- Exact pre-repair baseline: 34 named operations, 3,394 raw operands = 2,766 SQLite VFS, 495 Git checkout, 133 unclassified (including 41 ordinary Git projection subprocess operands and 43 optional pinned-fetch operands). Use trace+fixture sidecars from `target/private-store-trace-baseline/sixth-review/wheat-private-store-trace-9PE1cf` (26 nonmaintenance operations) and `wheat-private-store-trace-gOmr0y` (8 maintenance operations); retained report `sixth-review-pre-repair-findings.log`. The full capture hit the 300s runner cap; recaptured just the remaining maintenance group with real unreachable loose objects and crash debris. Parser-only iterations use retained traces, not fresh captures. The widened audit also found `store.meta` creation and Git import lock pathname writes.
- Rollback regression red `6f05356493e8` reproduced ENOENT. Fixed code resumes with missing replacement leaves or missing rollback snapshot and durably orders segment directory before snapshot deletion before intent deletion. Repeated child exits cover every replacement unlink and each subsequent boundary. Focused Linux `aee57defc053` and APFS `f42d8615034c` each passed 3/3. Separate active-log/recovery pass remains.
- Owners: remote config/setup `01a29b87-c8bd-79d1-bab3-c6493e10750b`; packed retirement/loose recovery/directory_fs `01a29b87-c8c5-7652-9985-9927945f097c`; journal `01a29b89-bf91-7481-96bb-89305199912e`; Git provenance/audit replay `01a29b89-de91-7820-a75a-a1c7e392375e`. Parent owns catalog/recovery, docs and shared source guard TSV. macOS scratch remains mounted for final tests; nothing pushed or released.
- Active-log recovery now re-syncs the held root and log on an unclean reopen, including when an earlier recovery left a valid-looking replacement. The repeated-exit regression interrupts unwritten-log repair, torn-tail truncation, and each active-log retirement mutation and verifies exact sealed record counts. Linux `70104a2c6eac` and APFS `bc77039bc133`: 49/49 catalog tests on each. This covers process death, not a simulated device-cache loss.
- Follow-up catalog authority ordering: the macOS writer now flushes the device after the head/intent rename and directory fsync, and an unclean reopen flushes the visible head before retiring any prior authority. In the repeated-crash test the new-head branch exits immediately after the rename, then again during its intent retirement. Linux `f558cc7824be` and both APFS variants `e6a5f091187b` passed 49/49 catalog tests per filesystem. These executions check restart behavior and the native flush call, not physical power loss. Include packed append/structure GC in release verification of the integrated tree.
- Failed catalog opens now retain the unclean-session marker until a reopen finishes recovery and locator validation; an error return no longer hides the need to reestablish durability. Linux catalog `f0e2148a8d7a` 50/50; native marker plus Git journal `ed405cc2e594` 24/24 on each APFS volume. Journal Linux suite passed 164/164. Client setup/remote config tests `baf14b78af4b` 26/26 and CLI `7f96acd9f1c3` 16/16; integrated guard, final trace and release runs still pending.
- Source/test-binary guards `9ef1915e1a15` passed 8/8 after inventory changes. Client setup and remote config verified `2d1a3e9e5179` 43/43 on each APFS volume; its focused live trace `83ee0ab1a23f` passed. Git held-projection Linux behavior and checker `b5a13db43c44` 30/30; native Git/pull/push `a9bec3a17ea2` 36/36 on each APFS. Targeted projection replay observed 41 Git projection operands (32 fetch, 9 update-ref), zero unclassified for the two projection and two submodule fixtures. Packed retirement and checker agents still working. Keep shared source guard in a whole-file integrated commit with repairs; never partial-stage it.
- Integrated release build `6cf7186ebd19` started after production sources compiled and projection was frozen; if the packed worker changes production again, verify whether build consumed final sources. Run `packed_append`, `packed_open` (actually publishes content generation), `structure_gc` and `git_pull_incremental` at full scale. Capture `WHEAT_TRACE` for `structure_gc` attribution; do not treat this comparison alone as an isolated sealed staging A/B. The final Linux trace must cover all 34 operations with no fixture selection; raw counts not fixed budgets.
- Final packed retirement snapshot + source inventory passed 41/41 on each APFS variant (`e9b01fb4ae22`). Final Linux projection/checker selection passed 47/47 (`f1c92743eb10`); offline replay preserved the exact 3,394-operand baseline multiset (`operand-replay-final.log`). Full Linux trace `b06bda280afc` is in flight, retaining files under `wheat-private-store-trace-nIs4sb`. Exact release build refresh `41b2d418172c` is queued/running because the first-repack recovery change landed after the earlier release compilation. Do not repeat builds or captures while these are pending. All outstanding cross-checked product and trace files share a single whole-file TSV update. Nothing pushed or released.
- Full Linux gate `b06bda280afc` passed all 34 operations in 87.224 s; retained replay: 3,347 raw = 540 Git checkout, 41 Git projection, 2,766 SQLite, 0 unclassified. The source guard and native selected-slot retry passed (0a3f83da64ac on both APFS layouts, 3387fde20d96 on Linux). `docs/private-store-trace.md` lists the exact handoff groups and local evidence. Exact integrated release refresh `41b2d418172c` passed (11m25s Cargo build). Release run `8cff4da7e519` started all four full-scale cases from that build; do not duplicate it. The baseline and final trace are both retained. No gate changes, push or release.
- Full optimized profiling run `8cff4da7e519` exited 0 with all four contracts passing; dated result `bench/results/wheat-quick/20261222-030502-cb24b79b2f98.tsv`. Totals: packed append 6.513 s, packed open with content publication 7.488 s, incremental Git pull scenario 13.149 s, structure GC 533.151 s. GC validation was 410.353 s and 10,185,881 reads; `application_map` is the largest measured validation subspan (147.843 s inclusive). Collection was 12.318 s, with exactly 191,007 marking reads and 1.006471 written bytes per kept byte. The timeline retained 2.3 GiB of trace events and raised case peak RSS to 3,473 MiB, so its time/RSS must not be compared directly with the historical untraced run (441.753 s, 199.5 MiB). Local evidence: `release-profile.json`, `release-span-summary.log`, `structure-gc-spans.json` in the sixth-review capture directory.
- Matched-mode check `d1e3887e8437` is running only `structure_gc` with both trace options unset, using the exact same release binaries; no rebuild or duplicate trace. It measures production wall/RSS on the integrated snapshot, not an isolated sealed-staging A/B. Keep the review on HOLD pending this comparison and steering review; no gate change, push or release.
- Steering clarification: the pre-existing pool-GC cost is a separate unit and does not by itself hold the macOS review. `structure_gc.rs`, `repository_envelope.rs`, `repository_verify.rs`, and the benchmark fixture are byte-for-byte unchanged from pre-macOS `f647838` (`ad32f21^`). The previous release result (already including the sealed-stage patch) and the integrated release report identical validation and marking read counts and bytes written. The validated fixture has 10,000 common changes touching 1,000 rotating paths, 20 forks with one new change each, 21 distinct heads, 191,007 reachable and 156,847 unreachable structures. One fork alone takes 485,048 reads; the total is almost 21 times that, or 53.33 reads per kept object. Full checks re-walk the shared history per distinct envelope, approximately heads × common history × per-change validation cost, plus divergent work. At this fixture's read density, 100 heads sharing 100,000 changes imply roughly 485 million reads and 4.6 hours extrapolating the historical untraced throughput; this is illustrative, not a wall-time budget, and map growth can raise per-change cost. The proposed separate unit uses a complete trusted-base proof plus bounded authenticated semantic increments for extensions (or memoized equivalent context-sensitive proofs), not the reachability mark as a substitute for semantic validation. Initial shared-fork budget: approximately one complete check plus fork deltas, targeting at most three validation reads per kept object (573,021 here); verify that budget and fallback behavior in the benchmark before adopting it. See `TODO.md`.
- Vendored static LRU: failing-first Wheat integration test `8e1a2c4a59da` panicked at `lru.rs:139` (10-byte budget, payloads 1/2/1). Gothab `98b442502` already fixes the capacity accounting; ported only its static eviction/accounting, with Wheat's u64 mapping IDs and final-only population unchanged. `14cab420e9d1` passed all ten ODB tests, including oldest-first eviction, bounded replacement, and zero allocations/ODB locks/inventory checks on 100,000 warm delta hits. Standalone gix-pack crate unit testing needs upstream's unpublished test helpers, so the failing-first case lives in Wheat's normal integration harness. Updated the vendor test command and regression source path. No push or gate change.

## 2026-12-22: seventh macOS review (@hardy-tiger)

- HOLD on `0ae1311..6f721f2`; earlier fixes closed and reviewer independently confirmed 3,347 operands and accepted Git projection attribution. Two new blockers: normal error unwinding removes the session marker after head replacement + failed sync, and a coherent replacement root can supply authority while the held children of the original root receive retirement unlinks. Nothing pushed or released; gates unchanged. LRU is committed separately as `b587653`. Matched untraced sixth-review GC `d1e3887e8437`: 452.4 s and 199.8 MiB; no changed validation/marking counts versus prior. TSV `bench/results/wheat-quick/20261222-031253-cb24b79b2f98.tsv` belongs with review evidence, not the unrelated older untracked result.
- Root-swap red `05a24d406997` proved catalog AND segment removed from original locked store; error-unwind red `117006c8d055` proved marker dropped. Repairs in flight: lazy recovery barrier independent of session before retirement, poison/unclean tied together, held catalog head/snapshot/reader lookups and held missing-head scan. `47ccc17acabe` runs these regressions and the per-boundary initial-open/seal/repack/old+new recovery sweeps. Test facility `publication_fault` records ordered occurrences and can return one error while real destructors run; not physical power loss. Avoid rerunning across build queues; inspect the recorded failure/results first.
- Guard red captures exact new authority sites (`target/seventh-guard-red.log`); guard/generation owner `01a29bbb-ee26-78f2-bbcf-4276292e6d9f`, packed store/loose/sweep owner `01a29bbb-ee27-7120-9004-89c8c212a565`, journal/client metadata owner `01a29bbb-ee27-7120-9004-8a5a03ff0b11`. Preserve baseline findings before repair (packed sweep pre-existing reader-pin loses object during failed post-publication cleanup; store.meta pre-existing empty leaf on write failure or visible identity before file sync). Need full fault branch sweep counts, reconcile strict guard, then Linux trace and exact candidate native suite on both APFS variants. Remaining vendor-Mac skip explanation and named scratch cleanup, separately approved GC differential validation/benchmark and Windows host-independent work follow the seventh-review blockers.
- Catalog returned-error matrix (Linux `35f551fcdb46`) passed 86 injected occurrences: init 11, seal 19, repack 26, old-head rollback 15, new-head recovery 15. The exact post-head-rename regression also removes the clean hint deliberately, retries with a failed recovery authority barrier, confirms both prior publications are untouched, then reopens successfully. Held loose metadata publishes with a no-replace rename; its root-move cut matrix `2add6b205e60` passed five returned-error points with reads/writes confined to the originally held parent. Existing lint `clippy::never_loop` in untouched `radix.rs:1575` blocks normal Clippy; this is outside seventh-review edits. `just check-windows` requires the uninstalled x86_64-pc-windows-gnu target (gnullvm/MSVC are installed).
- Client/Git final handoff `c7ee8a10ec28` passed 367/367. Returned failures: remote 4 publication + 1 unique cleanup unlink; store identity 4 publication + 1 unique cleanup unlink (baseline 0-byte identity on write failure or visible unsynced 22-byte identity on file sync); journal durable/deferred/rollover 9/4/9 + checkpoint 2, plus a dedicated inherited-ancestor retry with two injected sync errors. Journal counts include four Wheat SQLite handoff checkpoints per open, not actual internal SQLite VFS fault injection. Raw baseline `target/seventh-review-git-client-baseline.log`. Read-only Mac preflight: Ruth's review scratch still mounted on both APFS layouts, default RLIMIT_NOFILE=256, about 17 GiB free on default APFS before exact build. Use existing `wheat-review.MD8Tzmzi/{cargo-home,rustup-home,nextest-target,tools}` caches; do not remove scratch before exact-SHA native checks.
- Packed baseline/fix: 43 sweep cuts exposed loss of pre-sweep reader pins at ordinals 35–38; install handoff now retains old segments in epoch before fallible cleanup. Sweep, generation staging (6), generation cleanup (12), loose recovery (3) passed `93449a08982f`. Another live-loose red `8fee056a2cb5` proved pending evidence settled after returned directory-sync failure; packed owner fixing while preserving per-shard bounded work. Full Linux store run `76937f3309cc` compiled an intermediate snapshot; use it for diagnostics, then retest final files once packed and guard handoffs settle. No review candidate commit, final trace or native seventh replay yet.
- After seventh review: steering also cleared portable gix-odb Gothab `29eca1b6f` (healthy positive despite idx-first gap, retain incomplete on misses, skip `.tmp-*`), delta only with equivalent Wheat tests in its own commit. It must not delay seventh-review candidate/suite.
- Intermediate full Linux store `76937f3309cc`: 753/757, four failures. Two were known intermediate fixture/loose-intent reds now fixed; a lost-index integration fixture used an unowned temporary name and wrong shard (updated to test owned and unowned files). The fourth is a real 64-FD bundle regression: `strace -yy` on the compiled failing test showed source `extra` occupied FD 63 and destination open returned EMFILE; two live held logical roots consumed the previous headroom. Older compiled control passed. Shrunk bounded source prefix from eight to four without changing sibling reuse or the 64-FD limit. Focused import + lost-index rebuild `a49346d22ba5` queued; exact Linux trace gate `0da12b9e700d` running, and checker/materialization/source guard `53cc74369c41` queued. Artifacts are under `target/private-store-trace-baseline/seventh-review/`; queue delays measured by shared status, not interpreted as test cost.
- Source frozen after generation identity-edge check. Full Linux audit `0da12b9e700d` passed 34/34 in 71.440 s; replay 3,345 = 538 checkout + 41 projection + 2,766 SQLite, zero unclassified. Captures `wheat-private-store-trace-X8Cnh3`, `reviewed-findings.log`. Final Linux test jobs subscribed (`1d0c44f3d883` guard/generation, `a49346d22ba5` import/lost-index, `53cc74369c41` CLI/guard, `0bfa05cb0dc9` full store). Rebuild queue is shared across projects; avoid duplicate starts. Both APFS verification started on Ruth from the frozen source (`21f6c03e862e`, manifest b88a90546689d404f30227f57ae3728a758880f7f45e9f610e28ff962395ab49); checksummed rsync returned no differences and changed-file manifest verified. It uses same prepared source and target path as the successful native build, default FD limit 256. Still need assign candidate SHA after final checks, then confirm exact SHA files against native manifest (only report edits should differ).
- Release build `41378d7061f0` succeeded but started before the final held-generation and loose changes, and built only the harness (not `wheat`). Exact optimized `just bench-build` refresh `a82b6e8110bb` is queued. Run affected full-scale cases on the exact source (`packed_append`, `packed_open`, `content_large_blob`, `network_export`, `network_import`, `git_pull_incremental`; add `structure_gc` only if its untraced fixture answers a new work-count question). Do not launch duplicate builds. Keep pre-existing clippy `radix.rs` lint separate from test outcomes.
- Exact Linux guard/generation selection `1d0c44f3d883` passed 43/43 (Cargo 61 s, actual tests 8.4 s; remaining elapsed was queue), packed final selection `6bf045236df1` passed 29/29 (actual tests 11.6 s). Ruth's initial default APFS broad run passed 318/320 (including unchanged 64-FD import and 600-commit Git test); the two red assertions looked for the Linux-specific `durability.directory-sync` event name rather than macOS `durability.fsync`. Changed only the test selectors; targeted native `5678f91e3e47` passed both tests on both APFS variants at RLIMIT_NOFILE=256. The original broad case-sensitive run continues; no need to rerun its unaffected 318 tests. Updated native file manifest for the two-test-only edit.
- Final Linux CLI, materialization/name-equivalence, checker and source guard selection `53cc74369c41` passed 62/62. Its 13m08s supervisor time included 45.70s Cargo work and 21.135s tests; the rest was shared build wait. No rerun needed for the two Darwin-only test-selector adjustments.
- Final low-FD/lost-index Linux regression selection `a49346d22ba5` green 20/20: 64-FD test 0.492s, lost-index test 0.292s. Cargo took 18.33s and suite 11.813s; the remainder of the reported 9m36s was queue delay. Both formerly failing paths now pass without adjusting either limit or classifier.
- Ruth case-sensitive APFS broad run 320/320 (`4bc5fa8b-0f19-4bbd-af7a-6990f69c7d9e`); default APFS 318 unaffected passes plus both narrowly corrected cases 2/2. The broad case-sensitive run picked up test-only selector fixes before it started. Both passed the 600-commit Git import at RLIMIT_NOFILE=256 (21.154s default; 33.154s case-sensitive), the actual 64-FD deep bundle test, ODB replay including both new LRU tests, returned post-rename/root move regressions, and guard. `native-broad.stderr`, `native-label-fix.stderr` retained.
- Final all-store Linux suite `0bfa05cb0dc9` passed 760/760 (17 filtered/ignored). Actual nextest wall 322.102s, Cargo reused artifacts (0.35s); the remainder of the 10m22s supervisor time was shared queue. Saved `linux-store-final.stderr`. No need to repeat the suite merely to time it. Exact release refresh `a82b6e8110bb` is compiling; no release run launched yet.
- Exact optimized CLI+harness refresh `a82b6e8110bb` passed (13m23s Cargo, 21m39s including shared queue). Exact full-scale run `99b4ab605313` launched from those binaries, tracing disabled: `packed_append`, `packed_open`, `content_large_blob`, `network_export`, `network_import`, `git_pull_incremental`. Keep dated TSV with repair unit and check performance contracts before final report; no duplicate build/run. Use finished native and Linux logs while this runs.
- Vendor macOS exclusions follow-up: prior 13-test job and Linux 198-test job are no longer retained in the supervisor; those different selections cannot be compared by subtracting totals. The vendor ODB module itself has no macOS or ignore gates and all ten current cases ran on both APFS variants. `wheat-git/tests/import_modes.rs` has two Linux-only packed/descriptor tests: `packed_index_lookup_distinguishes_descriptor_pressure_from_absence` (real EMFILE at the Linux pack-index open seam) and `packed_git_source_does_not_keep_descriptors_per_pack` (uses `/proc/self/fd` for its counted assertion). The portable 600-commit test ran on both APFS volumes at 256 descriptors. Keep scratch until exact seventh-review candidate SHA is bound; then remove only the two named review scratch trees.
- Exact untraced Linux release run `99b4ab605313` finished all six full-scale cases with zero case failures and all 13 contract rules met: packed append 10.8 s, packed open 5.2 s, 1 GiB content 11.0 s, network export 50.9 s (timed finish 22.14 s against 45 s), network import 78.2 s (timed import 23.74 s against 45 s), incremental Git pull 12.5 s. Retained result `bench/results/wheat-quick/20261222-040441-b587653a6327.tsv` records the dirty baseline SHA because the source was tested before the candidate commit; the 30 frozen non-report files match the native manifest. Focused syscall job `ac21f1ee3f2d` observed 2,759 fsync calls totaling 16.106 s within a 17.6 s traced append case (median 5.386 ms, p95 7.678 ms); no fdatasync or syncfs. This explains the traced run, not the earlier untraced wall-time difference. No rebuild or full benchmark rerun is needed for report/commit-only changes. Review remains HOLD pending independent disposition; gates unchanged, nothing pushed or released.

## 2026-12-22: eighth macOS review and GC pause (@hardy-tiger)

- Seventh candidate `2cb2647d6da76aaa1ae2a441059c253b4f965168`: all 30 payload hashes match native-tested bytes. Both named review scratch paths were verified absent on Ruth after detaching the case-sensitive image and deleting only the specified review tree. Matched append evidence (no builds): retained sixth and seventh release binaries both make exactly 146/534/2,079 fsync calls at 128/512/2,048 objects (2,759 total; no fdatasync or syncfs). The added call count is zero. Both have three repeated packed-directory barriers at new locator creation, after SQLite synced the directory for WAL/SHM without intervening name mutation; existing ancestor walk also re-syncs `/tmp` in later fixtures and `/` without a benchmark-owned mutation to that directory. Raw traces `target/private-store-trace-baseline/seventh-review/append-matched-*`; no barriers removed. The 34-case namespace audit cannot give fsync counts because syncs were not selected.
- Vendor `29eca1b6f` port is separate local commit `76da38a`; both new tests failed before the port with ENOENT, all 12 inventory tests passed afterwards. Source correction for queued performance investigation: ordinary *small* new add files are packed by `ContentWriteBatch` at 1,024/8 MiB. It is large/chunked or loose content, and some individually flushed/delta paths, that use per-file barriers. Do not assume one sync per small new file. On Darwin `Durability::sync_file` currently means `fsync`, not `F_FULLFSYNC`. Later measure add 10k/100k Linux and 10k Ruth, checkout 10k Ruth, with Git defaults as reference and a batching proposal only; first come the eighth-review blocker, epoch pin fix, and GC unit.
- GC baseline differential oracle committed as `5dcea10`; two focused tests passed against unchanged full validator. Uncommitted *benchmark only*: `crates/wheat-bench/src/quick/structure_gc.rs` and new `structure_gc/fixture.rs` shape shared base present, sibling-only, and 40 largely unrelated heads. `cargo check -j 2 -p wheat-bench` passed. The new contract is intentionally unsatisfied by the current full-per-head implementation; no production GC edits yet. On resumption preserve full semantic fallback and exactly one matching lineage edge per application, which arrival increment alone does not establish. The ≤3 reads per kept object rule applies to both shared shapes, without scanning for ancestor envelopes. Do not commit or include these benchmark edits in the eighth-review unit.
- Eighth-review HOLD at `2cb2647`; seventh blockers closed. New blocker is Darwin durable acknowledgement after directory fsync without a device barrier, including staged metadata (including initial `.wheat` parent and a separate-volume workspace intent before a store head) and fresh/retried loose writes and packed settlement. Close the class by auditing acknowledgement points and recording mutation → directory fsync → volume-local regular witness F_FULLFSYNC → success/settlement. Run all 34 operations plus separate-volume fixture, Linux logical ordering and real calls on Ruth, and state pre/post counts. Include returned errors at both metadata barriers, active-log set_len test seams, trace/guard coverage gaps and scope honest limitations for SQLite VFS/multiple errors. Re-run exact native candidate on both APFS layouts with prior held-root, name-equivalence, 600-commit/256-FD and deep-bundle/64-FD safeguards. No gate changes, push or release. After barrier unit, reproduce and fix the pre-existing multi-sweep pin loss as a separate unit, then resume GC.
- Steering reordered eighth-review work at 04:25 UTC: commit incoming `docs/macos-audit-checklist.md` unchanged as its own docs unit when it appears, then track stable IDs with closing commits/checks; first complete/send the acknowledgement inventory, then the primitive/recorder, then product fixes, then remaining gate classes in checklist order. Inventory v1 was sent: `target/private-store-trace-baseline/eighth-review/ack-inventory.tsv`, 52 grouped acknowledgement/evidence transitions (29 missing terminal coverage, 16 conditional/partial, 7 present). Linux syscall selector/checker tests passed 13/13 and pre-fix `195b1a8e91a4` captured 34 operations, 764 fsync + 20 fdatasync + 9 syncfs (`linux-baseline-sync-counts.tsv`). No production paths changed in that baseline. Incomplete pre-directive primitive files are uncommitted, reference an unwritten `publication_fault::BarrierTrace`, and block new builds; paused client/store changes are red test scaffolding only (behavioral red runs didn't compile yet). Guard worker's exact narrowed source detector is intentionally red, allowlist not yet reconciled. Preserve explicit paths and leave the unrelated untracked result alone.
- Ruth scratch for eighth review: `/Users/bart/wheat-eighth.SdBBYKLx` on dev 16777233; mounted `apfs-case-sensitive` on dev 16777252 (image-backed by the same physical drive). This is sufficient for two distinct volumes/real EXDEV, not two physical devices. `diskutil list physical` identifies only internal `disk0`; a writable external/independent physical device needs Bart. Native baseline staging source rsynced before incomplete barrier edits; native nextest must be provisioned again after the directed prior scratch cleanup. Pending after Darwin barrier and pin unit: Gothab `645021973` then `0cb93786f`, together as one vendor unit only after independent review explicitly clears both.
- Reviewer checklist committed unchanged as `e463c8f`; v1 native acknowledgement inventory and Linux baseline counts committed as `742ca54`. Steering cleared building the primitive and recorder while waiting for independently reviewed inventory, but not per-site product fixes. Primitive/tooling committed `d788261`: checked single-volume witness plus post-directory F_FULLFSYNC, Linux logical seam, successful native-call event and acknowledgement token, multi-error injection; Linux checker now keeps syscall target and result plus structured trace evidence. Final combined Linux `140bede703a5` passed 19/19. Ruth primitive-only overlay/CLI debug build `a252bc5e9aec` passed; direct platform suite 3/3 on each APFS layout, including real EXDEV and the explicit successful native F_FULLFSYNC record. All 13 changed primitive hashes match native staging. Native nextest install `ada5d5c9e393` complete. Pending resumed failing-first job `d3f5861a70ab`; per-site product fixes still wait for reviewed inventory. DTrace requires additional privileges on Ruth; a structured native Wheat event is emitted only after direct fcntl succeeds, not claimed as SQLite VFS evidence. Bundled SQLite 0.30.1 `sqlite3.c:42033–42047` falls back to fsync if F_FULLFSYNC fails even with PRAGMAs; keep D7 explicit fail-closed witness or validated reconstruction, and distinguish actual VFS instrumentation.
- Failing-first per-site baseline `d3f5861a70ab` reproduced all five expected reds: remote replacement, initial workspace metadata, store identity, visible head/receipt retry lack terminal barrier; materialization recovery recorded completion despite a failed required metadata rebarrier. Product migrations not started.
- Separate multi-sweep pin unit: `0a088a1a95ba` reproduced Missing after exactly two sweeps; forward epoch chain passed focused `d1b0955ffe0c` 16/16 including original pin after 100 sweeps, post-sweep pin exclusion, 43 returned-error cuts, and release of retired files on drop. Resources at 1/10/100: 1/10/107 loose files, 73/731/7964 bytes, 2/20/200 held directory FDs, no mapped retired files in the loose-only fixture. Epoch payload 120 B x86_64 including 32 B inline loose holder; packed readers additionally retain source indexes and replaced files. Fetch has no absolute deadline today. Reviewer inventory triage committed unchanged as `dd56256`; next revise v2 and start the cleared site rows.
- Final reviewer refinements preserved unchanged in `9cd15ed`. Inventory v2 (`docs/macos-publication-inventory.tsv`) reclassifies the 52 baseline entries and links to all 62 review splits: 51 missing, 28 conditional, 29 present, 3 repeatable cleanup, 2 derived, 1 disposable. These counts describe the `2cb2647` source, not native closure or syscall growth. Per-site migrations start with cleared metadata/head transitions. Keep actual SQLite VFS failure behavior and all per-volume native/retry evidence open.
- First product migration: prepared workspace, store and remote metadata retain the renamed inode through their terminal device barrier. Initial workspace metadata syncs both `.wheat` and workspace root before flushing, and either directory failure or the terminal flush failure reports published-but-unsynced. Focused Linux `965b306242b4` and matching two-file Ruth overlay `e4fa1015a109` passed 23/23 each on Linux, default APFS and case-sensitive APFS. This covers the fresh leaf and prepared replacement paths; existing-state consumers, roots above the held parents, cross-volume head ordering and final aggregate native evidence remain open.
- Materialization recovery (A21/N09) now authenticates and retains the observed journal inode and re-establishes its directory/device barrier before acting; observed target metadata is checked through its own held inode and flushed before completion or cleanup. Returned failures at both directory and terminal device barriers preserve the journal and leave completion unrecorded. Linux `dea54ad8db1c` and Ruth `d8a00916cabe` each passed 40/40 on their respective three layouts with matched file hashes. Ancestor replay and separate-volume integration are not closed by this unit.
- Logical head publication (A24/A26/N17) now flushes freshly installed durable heads after directory sync and settles only authenticated equality/receipt-key hits through the record inode under the head lock. Plain reads and receipt misses have no terminal barrier; deferred staging remains deferred. Linux `b73d7cccd6e3` and matched Ruth `2864ad7dde8b` passed 76/76 on Linux and both APFS layouts. Pending selection/rewrite recovery still needs its own explicit observed-head adoption check; fresh workspace-intent/store-head cross-volume trace remains open.
- N06/N07: selection and rewrite resolve only after syncing the authenticated expected/proposed logical head under its lock; unrelated heads remain refusals. Red `d6b2f52c8f7a` reached workspace writes before head directory/device sync; Linux `623c0e611b9d` 12/12, `3de4a88fda8b` exact rewrite regression 1/1. Separate-volume label-move fixture `c28faf9f116d` on Linux and Ruth `9ec53341ac3b` (13/13 both layouts), with final import-only change retested on Ruth `cfc8414cd8b2` (2/2 both), checks workspace intent ack → store head mutation and ack → workspace final ack, correct device IDs and native F_FULLFSYNC for all three. Separate APFS volumes share one physical drive. Remaining: rewrite intent/retirement and registry, ancestor and loose/packed/SQLite rows, full evidence/measurement and gate review.
- Registry A06–A08/N03: fresh, replaced and authenticated unchanged pins sync the registry and held store parent before a device flush; removal uses the authenticated still-open unlinked inode and refuses to treat absence as a receipt. Red `296136ab6861`; focused registry/rewrite `787ffe129ec1` and matched Ruth `0415f05f0cbc` passed 26/26 on each of the three layouts. Store-root ancestors and detached workspace ordering are separate entries.
- A10/A11 rewrite intent: red `4c6c5af0203a`, Linux `5300f7071abc` and matched Ruth `4a91351682d8` passed 11/11 per layout. Retirement first renames to a held same-directory tombstone only after all workspace metadata and pins settle. Retry reflushes a visible tombstone before admission; after durable rename its final unlink is repeatable garbage. Audit status now uses a separate candidate column, preserving original v2 counts. Source guard's broader narrowed-detector work is still red (`3c93ca2f5c59`) and remains a dedicated gate unit; the rewrite file's renamed reader updates two existing exact allowances.
- Detachment A09/N16 retains the local metadata witness through control-directory and workspace-root sync plus terminal flush before releasing the store pin. Red `2d08732ac978`; Linux `9a2621ac88f3` and Ruth `668a08e23a30` passed 9/9 in each layout. A late error may leak a conservative stale pin. Next N01/N02 enclosing links and remaining inventory rows; no gate changes.
- N01/N02 first workspace and owned store installation syncs same-volume enclosing links through held handles before metadata's terminal device flush. Red `f1f0f1facb28` (two failures), Linux `81d3ad0ffda9` plus matched Ruth `808bd1d3f35c` 26/26 in each layout (including separate-volume label move). Non-creating store reads remain inspection; checked adoption is still separately open.
- Loose leaf and packed normal-write phase (A28/N18/partial A45): red `3fa97198aab1`; Linux `0fb091112b53` and matched Ruth `5b06a86af069` 36/36 on each layout. Standalone leaf uses its held content witness; packed batches retain file/shard syncs and use one volume-local flush before forgetting pending rows, including same-boot adoption with no newly owned pending rows. No per-object terminal F_FULLFSYNC added to packed batches. Separate open rows: EEXIST race, durable delta/manifest dependency and existing shortcut, failed/removal settlement volume proof, authoritative SQLite commits.
- Standalone manifest replay (A29/N20–N23 subsets) in progress: red `2791e3207947` had zero barriers on identical buffered retry; Linux `ba84a3d4c84c` and Ruth `e0494cedea72` 49/49 on all layouts. Implementation re-settles verified chunks/parts before validating and adopting the exact canonical manifest. `content_large_blob` release case gains a standalone 1 GiB replay measurement and memory/zero-new-bytes contracts; optimized build `1e6919c00925` in flight. Do not use old `383fd2766660` for the extended benchmark. Packed/remote shortcuts and delta base closure are separate unresolved paths. Packed reconcile red-first two-volume test `705aa8fb2d1c` queued; recovery/removal shared volume validation to follow.
- Packed loose namespace replay/retirement (A46/N48/N49): APFS wrong-volume red; Linux `f486b9ce53e2` and both APFS layouts 9/9. Checked held packed root, kind, and shards before their sync; device flush precedes pending cleanup. This does not settle the D7 pre-mutation SQLite intent.
- Config A12/A13/N04: durable local/global atomic replacement, including the held same-volume enclosing links of the user-selected global path. Returned cuts retain old or new complete config according to rename position. Linux `ae73e97f2363` regression and both APFS layouts `c325548b8d2b` (7/7 each). External editor writes are outside the contract.
- Submodule install A23/N15 uses the materialization intent/lock and a held staging tree. A returned or process-exit cut, including across exchange, preserves journal and only replays the authenticated checkout before reporting current. Ordinary `Current` is pinned Git HEAD equality, not proof of worktree contents. Linux `b1fa0587bc79` 71/71, APFS `736c2e3d4d7b` 71/71 each, final narrow `80cbea320816` 14/14 each. Native fresh-write probe and calibration `ea5bd921c7d6`; withdraw clean/prewritten preliminary timings. Internal device mean 3.12 ms checked `F_FULLFSYNC` vs 12.18 µs plain `fsync` after each changed 4 KiB write. A separate real mount refusal and aggregate replay remain open.
