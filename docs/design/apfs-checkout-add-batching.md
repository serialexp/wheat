# APFS checkout and add batching — Design

Status: draft for steering review, not implemented; macOS gates HOLD
Owner: bart
Last updated: 2026-12-22

## Implementation status

### Done

_(nothing implemented under this design)_

### Outstanding

- [ ] **Review and baseline.** Review the phase boundaries and failure invariants before implementation; capture an optimized native baseline after the independent D7 work.
- [ ] **Checkout.** Replace per-staged-leaf device flushes with plain file syncs and a separate pre-intent batch seal; retain install, replay and retirement barriers.
- [ ] **Add.** Seal bounded groups of loose content and oversized structure; batch streaming dependencies without weakening content admission or SQLite intent ordering.
- [ ] **Correctness and counts.** Run fault/retry, authority and bounded-work tests on Linux and both APFS layouts; retain native order and counts tied to the candidate.
- [ ] **Scale evidence.** Run matched 10,000-file checkout and add before/after on Ruth's internal APFS and retain release results and count contracts. This evidence is not a gate decision.

## Why this exists

Ordinary checkout already groups installs and ordinary small `add` already groups
packed records. Some writes inside those groups still flush the device per leaf;
some content paths submit one object per group. Neither is required if the
caller can finish syncing the whole group *before* the next durable boundary. In
the audit's changed-write calibration on Ruth's internal APFS, plain `fsync`
averaged 12.18 µs and checked `F_FULLFSYNC` 3.12 ms; the fresh 4,096-file
submodule probe took 0.206 s batched vs 14.725 s with an extra full flush per
file. Those are motivation, not checkout/add results or a throughput forecast.

## Goals and limits

Preserve every existing authority, intent and retirement boundary while replacing
amortizable device flushes in main workspace materialization and local `add`.
Use the existing Linux behavior and fault seam as a control, not as native
Darwin evidence. Count file syncs, directory syncs and native device flushes
separately. No new persisted format or recovery log is needed.

Do not change user-visible atomicity, command admission, supported filesystems,
Linux `syncfs`, Windows behavior, submodule install, import/network staging,
rewrite, GC, or the strict SQLite VFS design. Do not make independently durable
single-object APIs deferred. Per-parent spelling-only barriers and structural
transition syncs remain as-is in this pass. Report them separately, including
when a workload is dominated by them. The macOS checklist and source/enforcement
guards remain in force; this draft does not authorize a gate change, push or
release.

## The batch barrier

A batch is bounded work within one existing phase, not a whole command. On
Darwin, finish writes (including versioned mode), check errors and quiesce the
writers; explicitly `fsync` each changed regular leaf on its held descriptor.
Do not use Rust `File::sync_all` or `sync_data` for the cheap part: the checked
Rust Apple backend maps both to `fcntl(F_FULLFSYNC)`. In particular, the
historical audit description of `Durability::sync_file` as plain Darwin `fsync`
is incorrect for this toolchain. Use a specifically named plain-sync primitive
through `wheat-client/src/sys.rs` or the store's durability layer. Do not change
the shared durability method globally. Symlinks are checked by link value and
synced through the parent directory, never by following the link.

Sync the held directories whose entries have changed, including both parents
of a cross-directory rename and the containing directories of newly created
ancestor links. Sync children before the enclosing links they rely on. A
retried visible mutation can require the same syncs as a fresh mutation, even
when it changes no name this time. Directory batching may deduplicate by held
identity within the phase; an intervening mutation makes a prior sync stale.
Keep the current bounded directory-handle spill: spilling performs checked
ordinary directory syncs, not a device flush. If a required sync or check fails,
the phase has not sealed.

Use the checked `PublicationBarrier` with a retained regular witness **on each
affected volume**, after all required file and directory syncs on that volume.
Use the existing progress inode for checkout and the held packed lock inode for
packed loose settlement; standalone loose batches can retain one authenticated
regular inode from the group, not one per leaf. Check held roots, parents,
leaves and the witness against the volume before the mutation that relies on
them; do not re-open a pathname to choose a witness. A missed mount check or a
wrong-volume/unsupported barrier is an error, not an excuse to choose another
file. The workspace and an external store can be on separate volumes, but
neither an individual workspace install nor the packed loose namespace permits
cross-volume rename. Each volume must seal at its own point in the dependency
order, even if two APFS volumes share a physical drive. A successful barrier on
one volume cannot make a different volume eligible for publication.

Apple documents that `F_FULLFSYNC` drains data *already fsynced* on the same
device; it does not send dirty host buffers for other files to storage. Require
a successful native `F_FULLFSYNC` per affected volume per phase. Do not treat
`F_BARRIERFSYNC`, an ordinary `fsync` fallback, file close, or a returned
successful rename as equivalent. Publication here means admitting the next
dependent phase, retiring evidence, or acknowledging durable state. A private
staged name or an intent-protected installed name can be visible before its
barrier without being a durability receipt.

## Checkout: stage, intent, install

Keep the immutable materialization journal, workspace lock, and existing
`Batcher` rules (up to 256 installs/64 MiB resident data; no ancestor dependency
within a batch, and the empty-directory restore stays isolated). In each
ordinary batch:

1. Prepare/authenticate the allowed prefix. Stream targets, executables and
   regular tombstones under their private writing names; plain-fsync each
   resulting regular file on Darwin. Authenticate and plain-fsync an adopted
   regular staged leaf through the **same** opened inode; merely observing a
   `leaf-*` name does not prove an earlier seal. Keep exclusive staged-name
   renames. Sync the transaction directory after staged renames/debris changes
   and the held parents of any required scaffolding/ancestor links, including
   links adopted from interrupted preparation. Preserve existing structural
   preconditions and separately ordered directory operations. After these
   syncs, seal the stage with one checked device flush on the workspace volume.
2. Only after the stage seal succeeds, append and independently sync the
   existing batch intent/progress record; *then* authorize live leaf installs.
   Keep the existing plan-owned scaffolding under the immutable journal, and
   do not make new pre-intent live leaf mutations. Keep the current prepared
   prefix behavior if a later precondition refuses, but a failed stage seal
   never authorizes even that prefix.
3. Apply the batch using the same no-replace/exchange, preimage, destination,
   and displaced-entry checks. Sync every affected destination parent and the
   transaction directory (both sides of the move), plus the affected enclosing
   links. Keep the tombstone exchange/move and their intermediate ordinary
   directory syncs; do not merge them across a dependency. Seal the batch
   using the progress witness before the next batch, metadata publication or
   completion. Keep the existing attempt to seal an already-installed prefix
   on a later apply error; a compound error must not advance authority or
   consume evidence.

**Interrupted batch.** Before a successful stage seal there is no new batch
record and no newly authorized live install. Authenticate or recreate only
unrecorded private staged leaves under the existing plan on restart, and
re-establish their phase barrier before appending intent. Keep existing
handling of a torn record; a record that *is* complete on disk can refer only
to an already-sealed stage, even if its own flush had not returned. After a
recorded intent, a mixed old/new batch is expected. Revalidate the journal
and re-establish the observed progress intent's durability before further
live mutation on retry. Replay the last recorded batch under the lock using
the actual authenticated live/staged/displaced states, repeat the affected
directory and volume barriers, and do not treat
expected-looking names or a missing staged leaf as permission to overwrite or
invent a rollback. Unrecognized or ambiguous states fail closed and preserve
bytes and evidence. A full flush error after live mutation is an uncertain
publication, not rollback and not success. Keep target metadata adoption,
completion, pin updates and journal unlink before progress retirement in their
existing order, including terminal orphan retry. A separate store volume
cannot substitute for the workspace's replay barrier.

A tempting two-flush design would write progress before the stage fence and
have its first full flush cover both. It is rejected: the complete new record
could reach storage independently of the staged prerequisites before that flush
returns, leaving a new and ambiguous post-intent missing-stage case. Steering
chose three batch fences to preserve the meaning of a recorded intent.

## Add: dependencies before publication

Keep the authoring store/workspace locks, held store session, checks against
the original file observation and expected content ID, and publication ordering:
seal content dependencies, seal structure that refers to them, then use the
existing head/receipt, workspace intent/metadata and registry-pin protocol.
Never allow a buffered ID to escape as a durable value. Do not delay an
independently durable caller behind another operation's batch.

- **Small packed content:** retain `ContentWriteBatch` and the existing active
  frame durable-write boundary. The normal `add` produces groups of at most
  1,024 records/8 MiB; a real append frame is independently durable before its
  derived locator update. No extra terminal device flush per record. In
  particular this is not a reason to weaken `ActiveWritten::sync`, catalog
  rotation, or tail rollback.
- **Packed loose content and oversized structure:** for a bounded group,
  persist pending IDs through the checked D7 intent transaction before doing
  the namespace mutations it authorizes. Write and plain-fsync each fresh
  regular envelope before exclusive install; a losing writer must authenticate
  and re-sync the winner's inode, not its own temp. Sync affected shards and
  their enclosing links from held handles, then use the existing packed loose
  **group** terminal seal (extend it to oversized structure). Only then settle
  owned pending rows or admit successfully authenticated duplicates; a
  same-boot adoption may need a seal even when it owns no pending rows. D7
  transactions and checkpoints still have their own fences; a later file
  group flush does not repair or replace a failed SQLite boundary.
- **Standalone loose content/structure used by these batch paths:** the
  explicit bounded operation uses plain file sync and one volume seal per
  nonempty group rather than calling the standalone durable leaf API in a
  loop. The latter keeps its independent success contract. An interrupted
  group can leave unpublished immutable payloads: no head, receipt, manifest
  or pin can select them without verified adoption and a new barrier. No new
  deletion or ownership protocol for those objects; retain existing temp and
  orphan handling.
- **Long files, chunks/parts, and deltas:** keep `ContentWriteBatch`'s count and
  byte caps. In the `add` route, offer buffered over-budget inputs and long
  streaming captures to the same bounded dependency batching path; never hold
  the whole input just to avoid an over-budget singleton. Feed verified chunks
  to a byte/item-bounded queue rather than `put_whole` for each occurrence.
  Group ready leaves at the same dependency level: chunks before referencing
  manifest parts, parts before manifest, durable bases before referencing
  deltas. Flush before a dependency needs to be admitted or when a cap is
  reached; queue ready manifests/parts across inputs within the caps instead
  of syncing every callback or file tail. A full queue drains in dependency
  order; it does not grow to fit the remainder of a file. Use reusable bounded
  queues for chunks, parts, and completed manifests, charging all queued
  payload against the same budget. A drain first seals queued chunks, then
  parts whose chunks are sealed, then manifests whose referenced items are
  sealed. Keep one active input stream and bounded manifest-builder scratch;
  a drain must not require that input to reach EOF. Preserve the protection
  of sealed children under the existing store admission protocol until the
  parent is admitted. A changed source or mismatched final ID does not admit
  its manifest; any already sealed chunks are merely
  immutable unreferenced objects. Keep the existing size, depth, part and
  canonical-format validation. If a true singleton cannot be grouped within
  the data/dependency limits, count it as a group, not as an exception to
  durability.

**Interrupted loose group.** A checked pending commit without any installs is
recoverable as absence, not an add receipt. Midway through a group, neither
presence by ID nor matching envelope length proves durable contents. Under the
existing held-root and lock protocol, reconcile only authenticated and
owned/authorized names; distinguish definite absence from I/O or mount errors.
An observed winner, manifest or delta must validate the actual inode, exact
representation where required, and durable dependency closure. Existing
`contains`/length-only shortcuts (`store_long_file`, packed `content_records`,
stream chunk callbacks, and delta fast paths) cannot admit unsealed state. A
previously established durable batch or generation proof can be reused;
otherwise verify and rebarrier as an observed group. Validate every referenced
chunk/part or base that lacks such proof before admitting the parent. Use the
existing pending rows, retained across an uncertain or failed seal; on replay
repeat file syncs where needed, sync observed/missing-entry parents and ancestor
links, then complete the checked flush before settling or retiring evidence.
An error that makes that reconciliation uncertain leaves the evidence, not an
empty or successful receipt. Retain D7-witness and checkpoint ordering even
when the error occurs on the recovery attempt.

## Audited paths and expected counts

Counts here are source-derived expectations for clean success, not measured
native totals. Count completed native full flushes; record unsuccessful attempts
and retries separately. Name- and leaf-related ordinary fsyncs still do real
work and are reported separately.

| Path audited | Existing Darwin work | Proposed replacement or retained boundary |
| --- | --- | --- |
| `materialization.rs`: `create_leaf_at`, `write_staged_leaves`, `stage_batch`, `roll_forward`; `sys.rs`: `sync_transaction_progress` (A16–A18) | One full flush per freshly staged regular/executable/tombstone plus intent and install flushes per batch | Plain fsync per fresh or adopted staged regular leaf; one stage seal, one intent flush, one install seal in each ordinary batch |
| `materialization/namespace.rs`: `apply_respellings`; materialization structural/replay paths (A17–A21) | Per affected respelling parent device flush; separate directory syncs, recovery and operation-level barriers | Retain, including exact-spelling and collision checks, directory dependencies, retry and journal/progress cleanup |
| `content_batch.rs`: `put_verified`/`commit`; `packed/active.rs`: `ActiveWritten::sync` (A36) | Bounded submissions to packed frames for small files, with full flush per acknowledged frame, not per small file | Retain frame boundary and batching; do not add per-file flushes |
| `content_store.rs`: `write_loose`/`finish_loose_namespace`; `packed/store.rs`: `writing_loose`/`settle_loose`; `packed/loose_index.rs`: `flush_loose_content_batch` (A28, A44–A46) | Packed fresh loose envelope uses a pre-install full flush per leaf via `Durability::sync_file`, plus one post-directory full flush per group; existing/adopted group can still need a seal. Standalone fresh leaf uses two full flushes and observed leaf one | Bounded explicit group: plain per-leaf fsyncs and one terminal group full flush after directory syncs; D7 intent/checkpoint boundaries separate. Standalone per-leaf public API unchanged |
| `loose.rs`: `put_if_absent` called by `put_batch`; `packed/store.rs`: `object_records` (A45/N60) | Oversized loose structure full-syncs before install and again after its shard sync per object, even when the caller offers a batch | Plain per-leaf fsync plus shared terminal seal before settling group, with verified winner on `EEXIST` |
| `workspace.rs`: `store_long_file`; `content_batch.rs`: over-cap singleton and `put_with_base`; `content_store.rs`: buffered chunking; `content_stream.rs`: `store_absent`/`store_chunk`/`SealedContent::publish`; `packed/store.rs`: `content_records` and `put_loose_envelopes` (A28–A29, A44–A45) | Flush-before-delta or singleton calls, per-blob buffered submission and per-chunk/part streaming callbacks can degenerate into per-item leaf, namespace and intent fences | Submit bounded ready groups by dependency level in the `add` route; deltas only after bases are sealed, manifests only after dependencies are sealed. No change to independently durable singleton/delta callers |

For **N** ordinary same-volume regular checkout installs fitting the count
rather than the resident/dependency cap, let **B = ceil(N/256)**. Excluding
operation-level, respelling and retry fences, expect **N + 2B → 3B** full
flushes, plus **N** explicit plain leaf fsyncs after the change. At 10,000
files this is **10,080 → 120** and 10,000 leaf fsyncs; report directory fsyncs
separately. Expect one progress append per batch, not one per leaf. For actual
mixes count only regular staged leaves in the per-leaf term and count actual
batches. Symlink-only batches still need the directory/phase fences; a no-op
with no batch should not add a new batch seal.

For **N** distinct small blobs up to 4 KiB, one new blob per file, and no byte
split or frame split, expect **ceil(N/1,024)** packed append full flushes on
both sides (10 at 10,000 files); measure actual frames and any seal/rotation.
Count structure/authority separately. The 128 KiB default packed loose threshold
is distinct from the 8 MiB batch cap and the 16 MiB chunking threshold. For
**L** fresh packed loose leaves, the
payload/namespace term goes from **L + G_old → G_new** (plus **L** plain leaf
fsyncs), where **G** counts nonempty loose-content groups by volume and
dependency phase. Oversized standalone/packed loose structure and standalone
loose content go from **2L → G_new** inside the explicitly batched route; with
**R** observed standalone content leaves the old term is **2L + R**. For
example, 10,000 independent fresh 256 KiB loose envelopes under an 8 MiB logical
byte cap are 313 groups if none splits for other reasons: **10,313 → 313** for
packed loose payload/namespace without changing group size. On a singleton
stream path `G_old` can approach the number of submitted leaves. New dependency
waves, genuinely full batches and actual singleton exceptions can raise the
count; the acceptance criterion is no avoidable leaf-wise full flush or SQL
commit inside a group. Add strict VFS transaction/WAL/checkpoint work separately
for the *same* D7 policy on both sides (count xSyncs, not rows), plus any
additional authority, metadata, rotation or recovery barriers actually made.

## Phasing and verification

1. **Review and baseline.** Review phase ownership first and freeze comparable
   source/optimized binaries. Keep SQLite policy, toolchain, file sizes,
   device and operation setup the same across revisions. Recheck native
   syscall mapping and successful barriers by site and held device/inode;
   distinguish documented `F_FULLFSYNC` success from a logical trace marker.
2. **Checkout.** Implement the checked phase fences and bounded-work counts
   without changing existing progress encoding or install/recovery state
   meanings. Add returned-error and process-exit cuts before and after each
   leaf sync, stage rename/directory sync, stage seal, intent write/sync,
   exchange/move, install seal, target publication and cleanup. Exercise a
   second error during replay, including an already-visible staged or live
   name; assert last-intent recovery, retained displaced data and no premature
   metadata, pin or completion advance. Include same-boot retry and reopen.
3. **Add.** Use the existing bounded content/structure batches and store-local
   held handles. Add cuts at pending commit, file fsync, exclusive install,
   shard/ancestor sync, terminal seal, settlement and dependency admission;
   exercise partial batches, `EEXIST`, no owned rows, changed streamed input,
   visible-but-unsynced manifests/bases, short writes, quota/space/I/O failures
   and a recovery failure. Assert reopened head/receipt/pin state, unchanged
   unrelated bytes, exact replay, and durable reachable dependencies before
   advancing. If repository roots or shards are missing/replaced/foreign,
   refusal must not consume evidence. Verify strict-VFS failures separately,
   including automatic checkpoints, without inferring them from Wheat events.
4. **Correctness and counts.** Run both default and case-sensitive APFS and
   Linux, including symlink/regular/executable/tombstone, replacements,
   structural transitions, exact spelling/alias/collision and fail-closed
   surprises. Run real cross-mount refusal and ordered workspace/store
   fixtures on separate volumes; do not claim an image on the same drive is
   independent hardware. Re-run held-root/mount/leaf identity and source guard
   (`workspace_path_io`), the private-store trace checker/inventory, and retain
   the 256-FD native coverage and existing deep-bundle 64-FD guard. Use the
   existing path/syscall wrappers; any exact source-guard allowance requires
   its own held-path justification, not a broadened allowlist. Process exits
   and returned-error seams prove software ordering and replay, not hardware
   persistence after a power cut.
5. **Scale evidence.** Use a release `wheat-bench` checkout/add fixture with
   smoke size and count contracts; run 10,000 files before and after on Ruth's
   internal APFS. Time ordinary checkout create and replacement and ordinary
   add of distinct small files; include a 10,000-file loose-content add and a
   mixed 10,000-file add exercising long-file streaming/deltas with a bounded
   total fixture size. Run targeted chunk/part and oversized structure scale
   cases so a small-file run cannot mask residual singleton submissions. Use
   fresh equivalent fixtures rather than already-written clean leaves, and
   capture Git defaults as context, not a durability-equivalent baseline.
   Keep counts and wall-time (untraced timing, matched instrumented count run)
   with fixture shape, size, candidate SHA, native device/layout, runner,
   resource peaks and persisted output verification in `bench/results/`. The
   case-sensitive APFS image is required for correctness, not a substitute for
   internal-APFS timings. Report actual runtime and residual costs; no
   wall-clock assertions in the gating test suite.

Keep work proportional to bytes written/authenticated, affected entries and
required path components, not the whole workspace or store. In addition to the
flush contracts, count unnecessary directory rescans, reads/rewrites, distinct
held descriptors, and peak buffered bytes. Keep existing checkout worker,
64-parent-handle and resident limits and bounded add buffers, with at most a
stable witness per participating volume. Reuse worker scratch, borrowed keys
and flat bounded collections; no new heap allocation/descriptor per file just
to track fsync completion and no post-phase full-tree sweep. Use the existing
debug spans and structured barrier events, not per-item timing prints. Test a
wide set of distinct parents as well as clustered leaves and cap boundaries so
performance does not depend on all names fitting a single directory group.

## Decisions

Steering requested the standalone draft and measurements on internal APFS on
2026-12-22, and selected the separate checkout stage-before-intent fence rather
than changing the meaning of recorded intent. Keep SQLite D7 independent and
all gates on HOLD.

## Review

This is for steering review only. Independent Codex and Antigravity review
has not been run in this drafting pass; obtain both before acting on the design.

## References

- [macOS audit checklist](../macos-audit-checklist.md), especially D1–D9, N1–N5 and the recorded native calibration; [publication inventory](../macos-publication-inventory.tsv), especially A16–A21, A28–A29, A36 and A44–A46.
- [Apple XNU `fcntl(2)`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/fcntl.2), [Rust Apple file sync implementation (1.99.1)](https://github.com/rust-lang/rust/blob/58cf8f9c35b355199727627d07ae34a4e2846d67/library/std/src/sys/fs/unix.rs).
- [Checkout implementation](../../crates/wheat-client/src/materialization.rs), [authoring capture](../../crates/wheat-client/src/workspace.rs), [checked publication primitive](../../crates/wheat-store/src/publication_barrier.rs), [packed loose store](../../crates/wheat-store/src/packed/store.rs), [namespace guard design](workspace-name-equivalence.md).
