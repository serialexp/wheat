# APFS checkout and add batching — Design

Status: checkout implemented, `add` not started; macOS gates HOLD
Owner: bart
Last updated: 2026-12-24

## Implementation status

### Done

- [x] **Checkout.** The pre-intent stage seal, torn-private-leaf recovery and the resync of the same progress descriptor before install replay, with the install and retirement barriers kept (`materialization.rs`, `materialization/batch.rs`, `materialization/private_leaf.rs`). A recorded slot is still never rebuilt or discarded. An aborted restore used to refuse any staged file with wrong bytes; it now discards one that was never recorded, if it has a single link and the expected owner and type.
- [x] **Checkout descriptor budget.** Cached parents, scaffolding and staging workers share one budget (`DescriptorBudget`). A wide checkout runs natively on APFS with soft limits of 64 and 256.
- [x] **Checkout evidence.** Matched 10,000-file create and replace runs, with native sync counts, on Linux and internal APFS: `bench/results/checkout-batching/`. The focused tests pass on Linux and on both APFS layouts.

### Outstanding

- [ ] **Add baseline.** Capture matched optimized Linux and APFS baselines for `add`, on top of D7. The checkout baseline is in the evidence above.
- [ ] **Add sink.** Route captured and generated content/structure through bounded dependency groups, with a canonical-whole singleton and bounded spill.
- [ ] **Loose recovery.** Replace length-only packed settlement with bounded same-inode and closure verification before catalog settlement.
- [ ] **Add descriptor budget.** Share permits across cached directories, workers and recovery, with plain directory-sync spill; verify loose/streaming add at 64 and 256 FDs.
- [ ] **Add correctness and counts.** Run fault/retry, authority and bounded-work tests on Linux and both APFS layouts; retain native order and counts tied to the candidate.
- [ ] **Add scale evidence.** Run matched 10,000-file adds before/after on Linux and internal APFS and retain release results and count contracts. This evidence is not a gate decision.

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
Linux `syncfs` (including its existing staging position), Windows behavior,
submodule install, import/network staging, rewrite, GC, or the strict SQLite
VFS design. Keep standalone durable leaf APIs and their replay contracts; the
new batched replay must not call those APIs per leaf. Respelling (including
per-parent barriers), structural transitions, and journal publication and
retirement retain their existing meanings and barriers. Report them separately,
including when a workload is dominated by them. Shared code can change grouping,
resource scheduling and replay cuts on Linux; report those changes and test
ordering there without claiming new Linux device-fence semantics. The macOS
checklist and source/enforcement guards remain in force: HOLD, no push or release.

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
ancestor links, all before the phase's seal. A
retried visible mutation can require the same syncs as a fresh mutation, even
when it changes no name this time. At each mkdir, rename/exchange or removal,
check the actual held directory or directories used by the syscall against the
held root/witness and expected identity and volume; check each opened ancestor
before using it for descent or mkdir and validate the created child before use.
This includes the parent walk and scaffolding in `materialization.rs:3430–3453`,
not a check on a spelling followed by a later unchecked reopen. Record the
identity (device and inode) of each dirtied directory from the mutation's held
fd, not `BatchSyncs`' parent spelling (`materialization.rs:2058–2073`). Dedup only
that identity in the current phase; a later mutation dirties it again. If a
name now resolves to a different identity, do not substitute it for the fd
that incurred the sync debt. Spill dirty directories only after checked plain
directory fsync on the held fd, not a device flush. A sync covers only the links
made before it, so a link made or found later owes its parent another one; that
includes a link to a directory someone else put in place of the one synced.
The syncs *within* a phase need no order among themselves, a child's before its
parent's or otherwise: nothing durable refers to these directories until the
phase seals, the seal comes after all of them, and a run interrupted earlier
walks from the root and syncs every link again. On Darwin a plain `fsync` would
not order them on the device anyway. If a required sync or check fails, the
phase has not sealed.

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

### One descriptor budget

A phase uses one permit budget shared by all its workers and helpers, not
separate allowances of 64 cached parents and 32 staging workers (two fds each
already use 64 before roots or progress). Size it against the process's soft
fd limit: subtract the held baseline (stdio, runtime/store/catalog, locks,
roots and witnesses) and reserve headroom for non-batch/transient opens. Charge
all incremental fds against the remaining permits, including held parents and
shards, directory walks, capture and verification input fds, output fds,
spill files and worker-internal reader fds. Reserve a worker's full fd demand
before dispatch or starting a walk; release permits when fds close. Keep 32
checkout workers and 64 cached parents as ceilings, not simultaneous promises.

On pressure, plain-fsync dirty held directories and drop their fds; close
leaves promptly after validation and plain fsync (retain the stable witness,
not all leaf fds). Reduce concurrency down to serial work if needed; reserve
enough permits for one worker/path walk to finish before retaining optional
handles, so no worker waits on its own phase's cached fds. Never bypass a seal
or grow the cache to handle `EMFILE`: fail closed if even the minimal working
set cannot fit or a spill sync fails. For checkout that floor is 14 free
descriptors, 6 for the serial walk and 8 of headroom. It is checked once, before
the first batch, so even a checkout of no files fails below it. An fd spill need not split a durability
group: the final device seal still follows every required plain sync.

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

**Unrecorded torn leaf.** After the private `writing-*` → `leaf-*` rename but
before the first stage seal, a crash can leave wrong bytes at the staged name.
Today `prepare_install` and aborted-restore cleanup reject those bytes
(`materialization.rs:2258–2267`, `3041–3085`). For retry or abort cleanup, first
validate the journal and progress under the workspace lock. Prove that the
exact slot belongs to the authorized next staged batch, is beyond every
complete intent, and is exclusively a plan-owned writing/staging slot in the
held private transaction directory, not a slot that could have received a
displaced preimage. Check the name without following links and prove the
expected type, single link, volume and identity at the named slot before
unlinking; keep existing live preimage/structural checks. For a symlink leaf,
check the link itself, never its referent. Only then may an authentication
mismatch (not an I/O or identity error) be treated as torn private debris:
retry can remove and exclusively restage it from the plan; abort can retire it
under the existing abort barrier. Authenticate and re-sync a valid adopted
leaf instead. A recorded or ambiguous slot keeps the existing strict
staged/tombstone/displaced checks; do not delete or restage it under this rule.
Do not extend cleanup to unrelated names or operations past the next batch.
That batch is computed afresh from the recorded prefix. After an operation that
recorded only part of a batch, it can therefore reach up to 256 slots past the
prefix, further than the interrupted run staged. This is accepted: those slots
are named by the plan, lie in the private transaction directory, and can't hold
a displaced preimage, because no intent for them exists.

**Recorded intent and terminal error.** Keep existing torn-progress-record
handling. A complete visible intent can name only an already-sealed stage, but
its own flush may not have returned or may have failed. After authenticating the
journal and parsing progress, explicitly run the checked
`sync_transaction_progress` on the **same held progress fd** for the complete
visible prefix, before any live replay mutation (or publication/cleanup that
relies on observed progress). Apply this at recovery dispatch and the replay
entry (`materialization.rs:1183–1223`, `1836–1877`), without a redundant sync
when dispatch has just obtained the receipt on that descriptor. The journal's
observed barrier and the later install seal are not this precondition. Replay
the last recorded batch from authenticated live/staged/displaced states;
repeat affected directory and volume barriers even for a rename already
visible. Do not call a singleton durable leaf API from this batched replay,
trust expected-looking names, invent a rollback, or overwrite a missing staged
leaf's destination on that basis alone.

A terminal flush error or `ENOSPC` fails the operation closed: no next phase,
no success/abort inferred from visibility, no evidence retirement. This is not
a semantic restore-invalidated error and must not enter that abort shortcut.
After live mutation the outcome is uncertain, not rolled back; keep the record
and displaced bytes for authenticated retry. Keep target metadata adoption,
completion, pin updates and journal unlink before progress retirement in their
existing order, including terminal orphan retry. A separate store volume
cannot substitute for the workspace's replay barrier.

A tempting two-flush design would write progress before the stage fence and
have its first full flush cover both. It is rejected: the complete new record
could reach storage independently of the staged prerequisites before that flush
returns, leaving a new and ambiguous post-intent missing-stage case. Steering
chose three batch fences to preserve the meaning of a recorded intent.

## Add: dependencies before publication

Keep the authoring store/workspace locks, held store session and checks against
the original file observation and expected content ID. Seal content dependencies
before admitting the structure that refers to them, and seal the proposed
head's and pin's closure before an authority can select it. Keep the existing
head/receipt, workspace intent/metadata and registry-pin protocol (including
the pre-head protection pin and expected/proposed recovery intent, not receipts
for committed state). A batch-aware caller may use an ID for local dependency
planning, never as a durability receipt. Do not delay an independently durable
caller behind another operation's batch.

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
- **Long files, chunks/parts, and deltas:** in the `add` route, feed buffered
  over-budget inputs and streaming captures to the same bounded dependency
  pipeline. Feed verified chunks to a byte/item-bounded queue rather than
  `put_whole` for each occurrence.
  Group ready leaves at the same dependency level: chunks before referencing
  manifest parts, parts before manifest, durable bases before referencing
  deltas. Flush before a dependency needs to be admitted or when a cap is
  reached; queue ready manifests/parts across inputs within the caps instead
  of syncing every callback or file tail. A full queue drains in dependency
  order; it does not grow to fit the remainder of a file. Use reusable bounded
  queues for chunks, parts, and completed manifests. A drain first seals queued
  chunks, then parts whose chunks are sealed, then manifests whose referenced
  items are sealed. A drain must not require the one active input to reach EOF.
  Preserve the protection of sealed children under the existing store admission
  protocol until the parent is admitted. A changed source or mismatched final
  ID does not admit its manifest; any already sealed chunks are merely immutable
  unreferenced objects. Keep the existing size, depth, part and canonical-format
  validation.

### Group charge, singleton and spill

Keep the 1,024-record/8 MiB logical submission caps; for the new loose/dependency
pipeline also cap combined resident batch memory at 8 MiB for ordinary groups.
Charge owned input/construction buffers in the sink, queued payload capacities
across all levels, encoded envelopes, read/write buffers, per-worker verification
and codec/delta scratch and manifest-builder state concurrently, not a fresh
8 MiB allowance for each. Account for both source and encoded copies when both
are live. Charge reusable scratch before filling the queue; drain, reduce
concurrency or spill before the next allocation would exceed the combined cap.
Track upstream capture/edit-application allocations separately in the total RSS
and allocation evidence; do not duplicate them gratuitously in the sink.

For canonical bodies **over 8 MiB through 16 MiB inclusive**, allow a
one-record whole seal group; do not convert the body into a chunk manifest to
fit the group cap. Drain other queued work first. Admit at most one such whole
at once, allow up to 16 MiB for that canonical body and at most 8 MiB **combined**
for all other sink memory (including any envelope, copy, scratch and I/O
windows); an overlapping full-size encoded copy is not an allowance. If source,
envelope or codec working state does not fit, use bounded windows over a private
operation-owned spill, including for streaming capture in that range. Likewise
spill oversized structure or intermediate encodings that cannot fit under the
ordinary charge, retaining the existing canonical record and format limits.
Above 16 MiB use the existing chunking/parts representation for whole-file
storage; no full-file resident fallback. Spill I/O is bounded by the active
record/input and existing limits, not accumulated across the command. Spill is
scratch, never a receipt; final file syncs, namespace seal and settlement are
unchanged. A singleton uses the same checked group writer and counts as a group.

### Local add sink: all paths to the closure

The sink belongs to the held `authoring::add` operation, not the default store
interface. Route the following producers and consumers through it:

| Path | Admission requirement |
| --- | --- |
| `workspace::author_from_workspace`: `read_captured`/`store_long_file`, placement and guarded/exact capture, `stage_content`/`ContentWriteBatch` | Pass the sink through the add-specific capture route. `store_long_file` must not return on `contains`; use a sealed proof or verify/rebarrier observed dependencies, or stream and check the original kind and final expected ID. Route buffered chunks, stream chunks/parts and final manifests through the same queues. Keep independently durable capture helpers unchanged outside add. |
| `PersistedRepositoryMutator::revise_changes_in` and edit application (`repository_mutation.rs:1250–1268`); delta/base hints where used | Submit generated content (including reapplied descendants) to the same sink before an application/tree can refer to it durably. Read locally staged data only for local construction, or drain before it is needed; prove base closure before producing/admitting a delta. No per-item `put_verified`, `store_generated` or `put_with_base` durability fallback in the batching route. |
| `BatchObjectStore` used by `authoring::add`; `prepare_mutation_publication`; `capture_settlement::settle` | Route generated tree/edit/application/revision/view/state/label/envelope and settlement tree writes to the batch-aware structural writer, including the oversize `put_if_absent` fallback in `batch.rs:188–193`. Prove referenced content and structural closure, including carried-forward loose references lacking a valid proof, before a head or durable selected pin can name it. Keep the packed frame boundary; keep non-authoritative workspace intent/protection ordering and the head CAS, then metadata/receipt and pin settlement. |
| Shared `RepositoryStore::put_publication` adapters | Do not use `put_separately`'s `contains` filter or structural existence shortcut (`repository_store.rs:113–128`), or packed `put_publication`'s `contains`/delta-base path (`packed/store.rs:1951–1980`), as admission for the add sink or its transitive closure. Have the add entry call the verified writer below those adapters; if sharing their core, route every add item and dependency through verified admission before any presence-based skip. `StoredWrite` accounting is not proof. Keep import/network grouping and the existing independently durable API contracts. |

### Interrupted loose groups and catalog recovery

Replace the length-only settlement used after a same-process write error
(`packed/store.rs:234–255`) **and** on reopen (`packed/loose_files.rs:109–112`,
`242–277`) with the same verified group recovery. Under the held-root and
writer-lock protocol, same-process recovery is limited to that writer's rows;
reopen works through pending rows in bounded pages. Neither a pending row nor
legacy/bootstrap/settled-by-old-code inventory proves bytes or a prior seal by
presence. Do not turn a bootstrap listing into a durability receipt. An
applicable independently established durable frame, batch or generation proof
may discharge a dependency only for the verified representation and held store
generation it covers. Otherwise verify and rebarrier the needed IDs on demand.
Reuse verified dependency proofs within the held operation across pages and
parents; if proof tracking outgrows the resident budget, spill it to bounded-
memory, keyed operation scratch. It is not crash-persistent authority. Do not
scan or reauthenticate the whole store to admit one group.

For each candidate, use the exact typed canonical slot through the held shard.
Check the actual regular private inode and its identity/volume; validate bytes
and measure length on that **same fd** and plain-fsync it before closing. Verify
structural canonical bytes and ID, or content envelope format, bounds and
reconstructed logical ID, including exact representation where required. For
manifests, verify parts, chunk lengths/order and reconstructed content; for
deltas, verify the base chain before the dependent record. Walk only referenced
closure using bounded batches, depth/format limits, reusable buffers and bounded
spill when needed; seal/sync children without proof before admitting a parent.
A supposed winner, `contains`, matching length, or an unproven legacy row does
not bypass these checks. Do not use standalone durable leaf APIs in this replay.

Only definite absence is recoverable as absence, not an add receipt. A foreign,
replaced or unexpectedly missing root/shard, read error, malformed bytes, missing
required dependency or identity ambiguity is not absence. Sync observed or
authorized absent-entry parents and enclosing links as required, then complete
the checked volume flush **before** settling verified or absent rows in the
checked D7 transaction. On any uncertainty, retain the affected pending rows and
bytes. A returned write, terminal flush or `ENOSPC` error is still a failed call
even if a separate verified recovery can later settle its rows; no publication
or success on the strength of that error path. Keep D7 intent, xSync, checkpoint
and settlement boundaries independent, including on replay.

Page pending rows by indexed key and look up canonical leaves by ID; bound page
memory by the same item/byte and descriptor budgets, and advance only after
settlement. Do not run the existing temp-name shard scan once per page. Clean
only authenticated writer temporaries: keep known temp paths where available;
for old randomized names use at most one streaming pass per affected typed
shard, before settling its pending rows, with indexed pending-ID membership
rather than collecting the shard or all pending IDs. Preserve unmatched entries.
Keep the existing one-time bootstrap inventory distinct from recovery and
normal admission. Scale contracts count candidate/closure reads, pages, shard
visits and entries examined, including many pending pages in one large shard.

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
files the **forecast, not a measurement, is 10,080 → 120** full flushes and
10,000 plain leaf fsyncs in the candidate; report directory fsyncs separately.
Expect one progress append per batch, not one per leaf. For actual mixes count
only regular staged leaves in the per-leaf term and count actual batches. Symlink-only batches still need the directory/phase fences; a no-op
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
byte cap give 313 groups by logical bytes alone: **10,313 → 313** for packed
loose payload/namespace *if* group size is unchanged. The combined charge can
split earlier; use actual group counts for candidate evidence. On a singleton
stream path `G_old` can approach the number of submitted leaves. New dependency
waves, genuinely full batches and actual singleton exceptions can raise the
count; the acceptance criterion is no avoidable leaf-wise full flush or SQL
commit inside a group. Add strict VFS transaction/WAL/checkpoint work separately
for the *same* D7 policy on both sides (count xSyncs, not rows), plus any
additional authority, metadata, rotation or recovery barriers actually made.

## Phasing and verification

1. **Baseline.** Freeze comparable release binaries and use matched fresh
   fixtures for each baseline/candidate pair, on native Linux and internal APFS.
   Keep D7 policy, toolchain, fixture shape and operation setup fixed across
   revisions on each platform. Verify syscall mapping by call site and held
   device/inode; a logical trace marker is not a successful native flush.
2. **Checkout.** Implement the checked phase fences and bounded-work counts
   without changing existing progress encoding or install/recovery state
   meanings. Add returned-error and process-exit cuts before and after each
   leaf sync, stage rename/directory sync, stage seal, intent write/sync,
   exchange/move, install seal, target publication and cleanup. Exercise a
   second error during replay, including an already-visible staged or live
   name. Seed a short or wrong-byte `leaf-*` after rename but before the first
   seal; prove same-boot/reopen restaging and aborted-restore cleanup of only
   authorized private debris. For bad bytes in a recorded slot, or a hard-linked,
   wrong-type or identity-ambiguous slot, refuse and retain displaced and
   unrelated bytes. Force a
   complete intent write with a failed flush, then fail its recovery resync:
   no live replay until the checked same-fd resync succeeds. At stage, install
   and terminal progress barriers inject full-flush errors and `ENOSPC`; assert
   no premature metadata, pin, completion or evidence retirement. Exercise
   a substituted same-spelling parent and a foreign held ancestor before
   mkdir/rename; verify the entries and syncs follow held identity.
3. **Add.** Use the existing bounded content/structure batches and store-local
   held handles. Add cuts at pending commit, file fsync, exclusive install,
   shard/ancestor sync, terminal seal, settlement and dependency admission;
   exercise partial batches, `EEXIST`, no owned rows, changed streamed input,
   visible-but-unsynced manifests/bases, short writes, quota/space/I/O failures
   and a recovery failure. Seed matching-length bad envelopes/objects, including
   legacy or bootstrap entries, and confirm they cannot be admitted or settled
   after a same-process error or reopen. Include valid staged and legacy closures
   that can be verified and resealed, missing/corrupt descendants and same-length
   identity replacement. Run a many-page crowded-shard count case. Exercise capture and
   generated closure through both backends and candidate shared writer paths;
   check 8 MiB, just over 8 MiB, 16 MiB and just over 16 MiB with incompressible
   inputs, verify canonical whole versus chunked representation, and force
   overlapping scratch/envelope spill without exceeding the combined cap.
   Assert reopened head/receipt/pin state, unchanged unrelated bytes, exact
   replay, and durable reachable dependencies before advancing. Refusal for
   missing, replaced or foreign roots/shards must not consume evidence. Verify strict-VFS failures separately,
   including automatic checkpoints, without inferring them from Wheat events.
4. **Correctness and counts.** Run both default and case-sensitive APFS and
   Linux, including symlink/regular/executable/tombstone, replacements,
   structural transitions, exact spelling/alias/collision and fail-closed
   surprises. Run real cross-mount refusal and ordered workspace/store
   fixtures on separate volumes; do not claim an image on the same drive is
   independent hardware. Re-run held-root/mount/leaf identity and source guard
   (`workspace_path_io`), the private-store trace checker/inventory, and retain
   the 256-FD native coverage and existing deep-bundle 64-FD guard. Run wide
   checkout (distinct parents, replacement and replay) and loose/streaming add
   (both store layouts and recovery) with actual `RLIMIT_NOFILE` soft limits of
   64 and 256. Force cache spill and worker throttling; check peak combined
   fd count/permits, plain directory sync before drop and the later terminal
   seal, not just successful exit. Use the existing path/syscall wrappers;
   any exact source-guard allowance requires its own held-path justification,
   not a broadened allowlist. Process exits
   and returned-error seams prove software ordering and replay, not hardware
   persistence after a power cut.
5. **Scale evidence.** Use a release `wheat-bench` checkout/add fixture with
   smoke size and count contracts; run 10,000 files before and after on Linux
   and Ruth's internal APFS. Time ordinary checkout create and replacement
   and ordinary add of distinct small files; include a 10,000-file loose-content
   add and a mixed 10,000-file add exercising long-file streaming/deltas with
   a bounded total fixture size. Run targeted chunk/part and oversized structure
   scale cases so a small-file run cannot mask residual singleton submissions. Use
   fresh equivalent fixtures rather than already-written clean leaves, and
   capture Git defaults as context, not a durability-equivalent baseline.
   For every workload pair, retain elapsed from matched **untraced** runs and
   a separate matched native count run: successful `F_FULLFSYNC` and failed
   attempts/retries by site and held device/inode, plain leaf and directory
   fsync counts separately, and D7 VFS xSync counts by WAL/database and
   transaction/checkpoint site (not inferred from Wheat events). Report peak
   held/open FDs, peak RSS, peak charged buffered bytes, allocation counts/bytes
   and actual group sizes/split causes (count, bytes, dependency, singleton,
   pressure and retry; distinguish handle spill without a group split).
   Record fixture shape, size, both SHAs, toolchain, native device/layout,
   runner and reopened output verification in `bench/results/`. The
   case-sensitive APFS image is required for correctness, not a substitute for
   internal-APFS timings. Report actual runtime and residual costs; no
   wall-clock assertions in the gating test suite.

Keep work proportional to bytes written/authenticated, affected entries and
required path components, not the whole workspace or store. In addition to the
flush contracts, count unnecessary directory rescans, reads/rewrites, distinct
held descriptors, and peak buffered bytes. Retain checkout's resident limit,
apply the combined descriptor budget and add buffer charge above, and retain
at most one stable witness per participating volume. Reuse worker scratch,
borrowed keys and flat bounded collections; no new heap allocation/descriptor
per file just to track fsync completion and no post-phase full-tree sweep. Use the existing
debug spans and structured barrier events, not per-item timing prints. Test a
wide set of distinct parents as well as clustered leaves and cap boundaries so
performance does not depend on all names fitting a single directory group.

## Decisions

Steering requested the standalone draft and measurements on internal APFS on
2026-12-22, and selected the separate checkout stage-before-intent fence rather
than changing the meaning of recorded intent. Keep SQLite D7 independent and
all gates on HOLD.

## Review

Steering disposition for `c60d3643`: **APPROVE WITH CHANGES**. This revision
incorporates the required torn-slot recovery, progress/directory checks,
combined fd budget, verified loose settlement, and bounded add sink/closure
routing, with the matched native evidence plan. Do not request a second design
review unless departing from the approved design. That disposition was of the
design, before any code or native measurement; macOS gates stay **HOLD**, with no
push or release.

## References

- [macOS audit checklist](../macos-audit-checklist.md), especially D1–D9, N1–N5 and the recorded native calibration; [publication inventory](../macos-publication-inventory.tsv), especially A16–A21, A28–A29, A36 and A44–A46.
- [Apple XNU `fcntl(2)`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/fcntl.2), [Rust Apple file sync implementation (1.99.1)](https://github.com/rust-lang/rust/blob/58cf8f9c35b355199727627d07ae34a4e2846d67/library/std/src/sys/fs/unix.rs).
- [Checkout implementation](../../crates/wheat-client/src/materialization.rs), [authoring capture](../../crates/wheat-client/src/workspace.rs), [checked publication primitive](../../crates/wheat-store/src/publication_barrier.rs), [packed loose store](../../crates/wheat-store/src/packed/store.rs), [namespace guard design](workspace-name-equivalence.md).
