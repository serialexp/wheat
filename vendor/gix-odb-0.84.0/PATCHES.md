# Local patch provenance

- Package: `gix-odb 0.84.0`
- Source: https://crates.io/crates/gix-odb/0.84.0
- Crate SHA-256: `cf45d195b71cb6363886e7b466821bf4dffd7aba1b6b814ff75488e0061d72a7`
- Upstream repository: https://github.com/GitoxideLabs/gitoxide
- Published VCS commit: `0c541c7308aee674110dc4dbd2ccda6dceaf41e6`
- License: MIT OR Apache-2.0; both upstream license files are retained here.

## Wheat port

Reviewed Gothab vendor sequence: `7e2297f16`, `158574d3d`, `bb0810e3a`,
`6b06b63c7`, `267f23c6d`, `d6cb685a1`, companion pack change `871fb0ce4`,
and `4b1a790de`. This replaces Wheat's overlapping lazy-load changes in
`7e96856` and `9d43e81`, preserving the original typed I/O failure and
Wheat's fallible full-prefix diagnostics. Unlike the superseded implementation,
a known pack with a missing index cannot certify absence under `Never`.
The regression sources are Gothab `c3535026b` and `4d0c0e48a`.

## Local modification

### A loose object that vanishes between lookup and open

`src/store_impls/dynamic/find.rs` (`try_find_cached_inner`) and
`src/store_impls/dynamic/header.rs` (`try_header_inner`) look for a loose
object in two steps: `contains(id)`, then `try_find(id)` / `try_header(id)`,
which opens the file. Upstream returns the second call's answer as it is, so a
file removed between the two steps reads as "this object does not exist", even
though the object is in a pack the handle has not loaded yet or in another
loose database (an alternate).

gitd removes loose files while readers run without any lock: structural
packing retires loose commits and trees once a verified pack holds them
(`gothab-git/src/structural_pack.rs`), and the blob sweep moves loose blobs to
the shared store that the repository reads through `objects/info/alternates`.
A fetch or a browse request that lost that race failed with a missing object.

The patch treats the miss as a miss of that one database only: the loop goes
on to the remaining loose databases and then to `load_one_index()`, which
loads the next index or re-reads the pack directory, exactly as for an object
that was in no loose database to begin with. An object that is really gone
still ends as `Ok(None)` once nothing is left to load. No public API changes.

### A reader that finds no index left to load while another thread holds the last one

`src/store_impls/dynamic/load_index.rs`. Handles of one store load pack
indexes lazily and share the work: `load_next_index()` hands each index to one
thread (`next_index_to_load.fetch_update`), and a thread that finds none left
waits while `num_indices_currently_being_loaded` is not zero. Upstream counts a
thread as loading only after it has taken its index, and bridges the gap with
one `yield_now()` (its comment calls this a timing-based fix). A thread
descheduled between taking the index and being counted is invisible: the
other thread sees nothing in flight and an unchanged state, re-reads the pack
directory, finds it unchanged too and reports its object as missing. The
parallel walk of a fetch on a repository just opened hit this about once in
300 runs on a busy machine (`object … is missing`).

Two changes:

- `load_next_index()` counts the thread before it takes an index and gives the
  count back before it waits, so a thread holding an index is always counted.
- `load_one_index()`, when `load_next_index()` had nothing to load, compares
  the caller's marker with the store's state once more before it re-reads the
  disk. An index another thread finished loading between the first comparison
  and `load_next_index()` reading its own baseline would otherwise go
  unnoticed in the same way.

`gothab_seam::after_index_slot_taken()` runs a hook on the thread that has
taken an index and not loaded it;
`a_reader_waits_for_the_thread_that_took_the_last_pack_index` in gothab-git's
`tests/structural_pack_tests.rs` uses it and gets "missing" from a second
reader with the upstream order.

### Incomplete inventories cannot certify absence

Upstream consumes the lazy cursor even on open, mmap or decode failure.
`dynamic/load_index.rs` now publishes an incomplete flag before releasing the
loader count and returns the original error. A follower must either obtain a
fresh inventory (with an independent cursor) or fail. This also applies to
`RefreshMode::Never`: it disables routine scans, not recovery. No retries on
resource or decode failures within the failing call. ENOENT at discovery or
lazy open gets one re-scan for concurrent repacks. A matched but vanished pack
likewise forces a fresh search; an index with no companion is not a clean miss.
Discovery propagates entry, stat and MIDX errors instead of filtering them out.
Gothab `29eca1b6f` skips `.tmp-` staging files before classifying inventory.
An index whose pack has not appeared yet makes the inventory incomplete, just
like a pack without an index: healthy pairs still prove hits, but a miss
requires a complete listing. The Wheat inventory regression module exercises
both publication orders and staging files.

Use the inherent `try_contains` and `try_location_by_oid` methods where a
negative matters. Upstream's boolean and Option-only traits still cannot
represent failures. Keep the shared-handle, replacement, MIDX and metadata
regressions in `structural_pack_tests.rs` when upgrading.

### Test seam

`src/gothab_seam.rs` (`#[doc(hidden)] pub mod gothab_seam`) lets a test
install a per-thread hook that runs between the two steps, to remove the file
at exactly that moment. Without a hook it costs one thread-local read beside a
file open. gothab-git's `tests/structural_pack_tests.rs` uses it
(`a_loose_object_retired_under_a_reader_is_read_from_the_pack`,
`a_loose_blob_moved_under_a_reader_is_read_from_the_alternate`); both fail
with `NotFound` against the upstream lookup.

### Deprecation

`load_next_index()` in `src/store_impls/dynamic/load_index.rs` carries
`#[allow(deprecated)]` for `AtomicUsize::fetch_update`, which the workspace's
toolchain deprecates. A vendored path dependency shows its warnings on every
build; the call itself is unchanged.

### Upgrade and Wheat port checklist

Verify the replacement archive checksum. Review the vendor hunks in order:
`7e2297f16`, `158574d3d`, `bb0810e3a`, `6b06b63c7`, `267f23c6d`, `d6cb685a1`,
then `871fb0ce4` (gix-pack mapping identity) and this MIDX patch. Port
the test seams separately from production feature wiring. Check every invariant
above, including registration before claiming a slot, incomplete-inventory
propagation, retry bounds, alternates, loose retirement and generation fences;
do not assume upstream's loose retry alone subsumes these patches.

A request can outlive both its handle-cache entry and the inventory that
assigned a pack's location token. The slot and MIDX sub-index are reusable;
never key decoded bytes by that token. Port the companion `gix-pack` change
(`data/file/init.rs`, `data/mod.rs`, `data/file/decode/entry.rs`, `cache/`):
use a non-reused mapping ID, including in caller-owned caches. Resetting only
the handle's cache misses refreshes through headers or presence and caches
retained by a caller. The location API still needs the original slot token.

MIDX discovery omits covered individual indexes. Reuse a mapped MIDX only
when its trailer checksum matches the one that supplied coverage as well as
its timestamp. This identifies immutable Git replacements, not corruption
verification. In Wheat, run
`cargo nextest run -j 2 -p wheat-git --test integration -E 'test(odb_inventory_faults)'`.

### Load failure reporting

`gothab_errors` is an optional startup observer, called on actual failures
at discovery, lazy index, pack and loose file boundaries. Keep reports at the
source so raw errno survives wrapping and followers do not multiply a single
failed open. Gitd maps these to bounded labels (see `docs/ops/gitd-odb-errors.md`).
### Fault sweeps and suppressed reads

`gothab-test-faults` is enabled by test dependencies only, excluded from
Hakari feature unification. Without it `fault::check` is an inlined no-op
and plan registration is unavailable. A plan targets one absolute fixture
subtree across workers; Nth-event errno, ENOENT and one-shot pause hooks
exercise discovery, open, mapping/read and metadata boundaries, not individual
page faults. `sweep_odb_reads_across_worker_threads_and_retry_without_cached_misses`
in `structural_pack_tests.rs` exercises packed and loose reads and recovery.

`Store::read_failures` counts failed top-level object, header, presence and
location lookups (not successful misses) on an isolated store, including
workers. `gothab_errors::thread_read_failures` covers synchronous external
walkers that open their own handles; it must not span thread changes or awaits.
These checks catch suppressed errors in third-party code; they cannot identify
which operation failed on a shared store. See `suppressed_boolean_read_failure_is_visible_to_an_isolated_caller`.
Index parsing checks layout, not full index integrity or object hashes.
### Inventory completeness and slot reuse

`dynamic/load_index.rs` matches pack names against individual indexes and
MIDX coverage on discovery. A sizing-only scan does not set inventory state.
A snapshot with uncovered packs may serve hits, but exhaustion triggers a
rescan even under `Never`; unresolved gaps return `UnindexedPack`, including
for iteration and prefix lookup. This lets a publisher finish installing an
index without an unrelated orphan blocking reads of known objects.

Reusing a slot must publish a new generation even when its number did not
change. Advance the generation on removal too: a slot may be emptied and
refilled in two separate refreshes while a reader is paused. Do not retire the replacement or reuse occupied stable slots.
`dynamic/load_one.rs` rechecks generation under the cold pack lock for both
single and multi-index packs before applying offsets. Loose iteration rejects
non-files at object paths and propagates traversal failures; only a missing
prefix root is empty. Verification retries on traversal errors.

Regression module: `crates/wheat-git/tests/odb_inventory_faults.rs` (cold and
warm missing index, both refresh modes, same-handle recovery, single-slot
repack during a paused load, loose entry ENOENT and object-shaped directory).
