# Current task

Work that was started and isn't finished, as of 2026-12-24, plus findings that are
written down nowhere else. Other open work is in `TODO.md` and in the "Outstanding" lists
of `docs/design/`. "Local only" means the files are not in this repository: they are in
the working tree or the kept copies of the machine the work was done on.

## 1. Before the next release

- **The three "Before a release" entries at the top of `TODO.md`, in that order:** two
  descriptors per cached shard, the durable-backend capability, and one opened-repository
  value. The third starts with a short design that is approved before any code.
- **The 20 history benchmark cases at full size** (`TODO.md`, "Benchmarks"). D7
  (`be7b3d2`) changed their fixture, so there is no baseline for them now.
- **The macOS audit is not closed.** `docs/macos-audit-checklist.md` says to hold the
  macOS CLI, and its statuses were assessed at `2cb2647`, before D7. `ad32f21` enabled the
  CLI in the source, so the next release would ship it. Next step: assess every gate row
  again at the current commit, and disposition the rows of
  `docs/macos-publication-inventory.tsv` that still say "not dispositioned", some of which
  D7 covers. The checklist's D7 section also still says "proposed, not implemented";
  `be7b3d2` implements it.
- **The changed release workflow has not passed as a whole** (`66a916e`). Run by hand on
  2026-12-24, it passed for glibc Linux and macOS, with the server smoke test on x86_64
  Linux and Apple silicon. Both musl builds failed: `wheat-client` used `libc` items that
  musl builds don't have. That is fixed, and CI now has `check-musl`, which type-checks
  but doesn't link or run. macOS minutes are billed at ten times the Linux rate, so read
  the logs of a failed run before starting another.

## 2. Checkout batching on APFS (uncommitted, local only)

Design: `docs/design/apfs-checkout-add-batching.md`. It says "not implemented", which is
true of what is committed.

- **Why:** a checkout flushes the device once per file. For 10,000 files the design
  forecasts 120 full flushes instead of 10,080. That is a forecast, not a measurement.
- **What exists:** the checkout part, uncommitted, in `crates/wheat-client/src/`
  (`materialization.rs`, `materialization/batch.rs`, `materialization/private_leaf.rs`,
  `sys.rs`) and `crates/wheat-cli/tests/` (`materialization_apfs_batching.rs`,
  `materialization_recovery.rs`, `workspace_restore.rs`, `harnesses/integration.rs`).
  Its focused tests passed on Linux (110) and on both APFS layouts (111 each), but on a
  tree from before D7 was finished. On top of D7 it compiles on Linux (`cargo check`);
  no test has run there.
- **Two tests fail on macOS until this lands:**
  `materialization::tests::staging_a_chunked_file_holds_one_chunk_at_a_time` and
  `batches_of_large_files_hold_at_most_the_batch_bound`. They call
  `PackedObjectStore::open` on a store that doesn't exist, which macOS refuses since D7.
  The uncommitted `materialization.rs` uses `create`.
- **Next:** run the tests again on top of D7, on Linux and both APFS layouts, and the
  source guard (`crates/wheat-core/tests/workspace_path_io.rs`), whose inventory needs the
  new calls. Then measure 10,000 files before and after on internal APFS with
  `scripts/wheat-checkout-release-bench`, both binaries built with D7. Only small smoke
  runs of that script exist. Then an independent review, and one commit of whole files.
- **Not started:** the `add` part of the design (the add sink and verified loose recovery).

## 3. Pool GC validates shared history once per head (uncommitted, local only)

`TODO.md`, "Pool GC fully validates shared history once per distinct head", has the
problem and the direction. In addition:

- **What exists:** the reference test `crates/wheat-store/tests/structure_gc_validation.rs`
  is committed (`5dcea10`). The benchmark for the fix is not:
  `crates/wheat-bench/src/quick/structure_gc.rs` and the new `structure_gc/fixture.rs`.
  They measure three shapes: a shared base with its own head, siblings only, and 40 heads
  that share almost nothing. A checksummed copy of both files is kept outside the
  repository. No GC code has changed.
- **Budget:** at most three validation reads per kept object in both shared shapes. The
  uncommitted benchmark enforces it, so it fails until GC is fixed; commit them together.
  Now it is 53 reads per kept object with 21 heads, and grows with heads × history.
- **What the fix must keep:** complete validation checks that each application has exactly
  one matching lineage edge. The arrival increment check alone doesn't establish that. Use
  a proven base plus bounded increments, fall back to complete validation, and don't scan
  the store for ancestor envelopes.

## 4. Windows

- **No Windows archive** until a server has created a repository, received a push to it and
  served a clone of it on a real Windows machine. The Windows server archives of all
  releases were withdrawn on 2026-12-24. Copies of them and of the old release notes are
  local only.
- **Never rewrite v0.3.16's `SHA256SUMS`.** It still lists the withdrawn zip on purpose:
  Gothab pins the file's digest.
- **Open decision:** 46 `wheat-x86_64-pc-windows-msvc` workflow artifacts of old release
  runs (35 on GitHub, 11 on gothab.io) remain until they expire between January and March
  2027. Delete them only when the owner says so.
- **The workspace port is paused** until the macOS audit is closed
  (`docs/design/windows-workspace.md`). No product code exists. It also needs a real
  Windows host with an ordinary user account: Wine can't show that data survives a crash.
  Settle first how the executable bit stays part of a file's authenticated state; comparing
  only content would let a mode change pass unnoticed.

## 5. Vendored gix: two Gothab fixes not ported

Gothab's `645021973` (keep readers consistent while packs are retired) and `0cb93786f`
(refuse corrupt multi-pack references at lookup) are not in `vendor/`. The plan was to
port both as one unit, with equivalent Wheat tests, once an independent review clears
them. Check first which parts apply: Wheat's copy has its own mapping identity and
inventory changes (`vendor/gix-odb-0.84.0/PATCHES.md`).

## Findings

Tests:

- **nextest stops a test after 300 s.** On a fast desktop the slowest take over half of
  that in a full run: three `wheat-server` `fetch_test` cases 162–165 s, `conflict_index`
  140 s, a rewrite publication-route test 119 s, the slowest benchmark smoke group 100 s.
  A smaller CI runner may hit the limit.
- **On a case-sensitive APFS disk image, parallel runs time out.** In the last full run 15
  tests timed out there and one failed on a timing assumption that is fixed since; all 16
  passed alone. Samples showed the time in `fcntl` full flushes, with the CPU idle. Run
  timed-out tests again one at a time before looking for a defect, and don't raise the
  limit.
- **`wheat-bench` is empty on macOS** (Linux only), so a Mac build doesn't show that it
  compiles.
- **A Git import on macOS once reported a missing object** at the default limit of 256
  descriptors. `7e96856` fixed a way for that to happen, descriptor exhaustion reported as
  a miss, but the original failure was never tied to it. Compare "`materialize_wide` smoke
  failed once" in `TODO.md`.

Measurements:

- **The cost of D7 for network export and import on macOS is not measured on the final
  code.** An earlier candidate took 16.8 → 17.7 s to export and 15.4 → 16.1 s to import
  10,000 changes (medians, internal APFS). `scripts/wheat-network-transfer-release-bench`
  repeats it.
- **Tracing changes what it measures.** `structure_gc` at full size with `WHEAT_TRACE`
  kept 2.3 GiB of events and took 533 s, against 452 s without. Use a trace to find where
  time goes, never its totals as a result.
- **Creating a packed store synced its directory three times too many.** At `2cb2647`,
  opening a new locator repeated three directory syncs with no name changed in between.
  They were left in place. Count again after D7 before removing any.
- **Taking a file's stamp right after materializing it is a race.** For "The stat cache on
  materialize and add" (`docs/design/wheat-large-content.md`): the rename into place
  changes the ctime on ext4, so the stamp has to be read by name afterwards, and a writer
  can get in between. Compare size, mtime and inode with the staged file's before
  recording it.
