# D7 historical network-transfer comparison

Use this runner only after steering approves the exact D7 freeze and a quiet host
window. It does not build product code, release anything, or change a gate. This
is a **historical end-to-end comparison** of the old locator-free transfer with
D7 private-stage reconstruction. It is not a matched SQLite policy comparison
on Darwin and does not isolate the cost of reconstruction from other D7 changes.

## Freeze and build (after clearance)

Baseline product: `1635356936fb64a6bc334efd789e7c384d95b01d`. The ordinary
packed opens during validation could implicitly regenerate a missing locator;
export and import then stripped skipped files (`network_bundle.rs::validate` /
`StructureExport::finish`, `network_import.rs::place`, `packed/files.rs::classify`
in that snapshot). “Old locator-free” describes the copied/wire payload and
pre-D7 transfer algorithm, not an assertion that old validation did zero locator
work. In particular, a strict pre-reconstruction snapshot that cannot complete
this APFS transfer is a red correctness control, not a performance baseline.
Linux's historical and candidate implementations use stock SQLite; this still
does not make the entire algorithm or transaction schedule the same.

Candidate product: the steering-approved immutable D7 snapshot with final held
private-stage reconstruction and checked Darwin SQLite, without checkout/add
batching or unrelated in-flight changes. Record its full product revision hash
(or a reproducible immutable source snapshot with a full Git SHA). Retain both
source snapshots. Overlay the **same three files** in both builds and record a
SHA-256 of that overlay archive:

- `crates/wheat-bench/examples/network_transfer.rs`
- `crates/wheat-bench/src/network_transfer_fixture.rs`
- `crates/wheat-bench/src/quick/network_export.rs`

Run in each frozen snapshot with distinct `CARGO_TARGET_DIR`s, the same exact
`rustc -vV`, target, features and release flags:

```sh
cargo build --locked --release -j 2 -p wheat-bench --example network_transfer
```

Supply the binaries from `release/examples/network_transfer` and a provenance
JSON file (replace placeholders):

```json
{
  "platform": "darwin",
  "comparison": "historical-end-to-end",
  "overlay_sha256": "64-hex SHA-256",
  "toolchain": "shared rustc -vV, target, features, and release/link flags",
  "volume": "identify the tested internal physical APFS volume",
  "baseline": {
    "product_revision": "1635356936fb64a6bc334efd789e7c384d95b01d",
    "binary_sha256": "64-hex SHA-256",
    "profile": "release",
    "sqlite_policy": "describe the old bundled SQLite/VFS and locator policy"
  },
  "candidate": {
    "product_revision": "40-hex candidate full SHA",
    "binary_sha256": "64-hex SHA-256",
    "profile": "release",
    "sqlite_policy": "describe the candidate bundled SQLite/VFS and locator policy"
  }
}
```

Use `linux` on Linux and write separate provenance for each platform. This is
operator attestation, not inspection of compile-time flags. Once cleared, and
only with no overlapping builds/tests, run:

```sh
scripts/wheat-network-transfer-release-bench \
  --baseline /frozen-baseline/release/examples/network_transfer \
  --candidate /frozen-candidate/release/examples/network_transfer \
  --provenance /path/to/provenance.json \
  --scratch-parent /path/on/tested/native/volume \
  --output bench/results/network-transfer-d7-YYYYMMDD-PLATFORM
```

The output parent must exist; the output directory must not. Retain the complete
report, native counts, stderr and filesystem identity with evidence. The runner
uses Linux `/proc` or Darwin libproc, not a Linux VM on the Mac. Full Darwin
runs require internal APFS; don't change SIP, signing, sync policy, or use a RAM
disk or a case-sensitive disk image for the canonical measurements. No sudo.

## Matched workload and interpretation

- This reuses the existing `network_export`/`network_import` spread-history
  generator: 10,000 changes adding 10,000 distinct blobs (168,890 logical bytes)
  to a repository plus its fork. It is not a 10,000 packed-record fixture, nor
  a transport/server benchmark. Budgets and Linux quick smoke registration are
  unchanged. Keep the normal optimized Linux quick cases for the existing 45 s
  thresholds; this runner does not turn diagnostic or elapsed values into tests.
- The historical executable seeds one source directory and exports one locator-free
  bundle. Each export starts from a fresh copy of that closed source; each import
  receives a fresh copy of the **same** historical bundle and a new destination.
  The prep manifest digest, counts and file count are retained. Copies warm the
  inputs; caches are not dropped. The operation checks export manifest equality
  and locator-free structure, or fresh import, names and presence of all content.
- Timing runs first: three alternating fresh pairs for export and import.
  Export records copy and total (`export_network` + `finish`); import records
  `import_network`. Source/target open, seeding, final verification and cleanup
  are excluded from elapsed. `getrusage` records process high-water RSS as of the
  operation return, in bytes; includes startup/open, excludes seeding and final
  verification. Retain all pairs rather than a best-of run. Report medians and
  per-pair spread when summarizing. The runner has no product builds or tracing
  in this phase.
- Diagnostic runs are separate fresh pairs; their elapsed and RSS are discarded.
  Peak descriptors are **sampled** every nominal 5 ms (one observer output fd
  subtracted); directory scans may delay the next sample. Space is sampled with
  at least 100 ms between walks. Both are sampling estimates, not upper bounds
  or a substitute for the existing low-FD tests. “Stage” is the hidden owned
  private subtree before promotion; “work” includes it and the destination
  tree (including installed objects and destination content) but excludes the
  input and report. Both logical regular-file bytes and `st_blocks * 512` are
  reported. Concurrent create/rename can make a scan incomplete; allocated
  bytes aren't exclusive physical blocks in the presence of APFS sharing.
- Native interposition counts actual positive `read`/`pread` and `write`/`pwrite`
  returns (including Linux large-file symbols) during the same operation interval.
  `stage.payload_bytes` is logical bytes read back from packed segment/catalog and
  loose structure files after they were copied, including repeated validation
  reads. `input` is reported separately; fresh output bundle blobs are not part of
  this metric. WAL metrics count locator sidecar write calls, transferred bytes
  (including rewrites), and the greatest length observed immediately after a
  write to any one sidecar in the scope. Do not confuse that with simultaneous
  aggregate WAL bytes. After the measured child exits, the diagnostic lists
  retained destination locator files and their logical and allocated bytes.
  SQLite temp paths are directed to
  the tested volume; the native `sqlite_temp_*` fields cover recognizable
  `etilqs_` file writes and single-file extent while a descriptor path remains
  recoverable. Directory samples need not include an already unlinked spill.
  Native counters do not infer
  disk/cache misses, per-phase reconstruction attribution, SQLite xSync, mmap,
  direct syscalls, or calls via unhooked symbols. Check symbol coverage on each
  frozen binary before treating the counts as a complete census.

## Independent smoke

Requires Python 3.9+ and a native C compiler. The smoke runs a synthetic fixture
that proves read gating, reread attribution, exact WAL bytes/extent, nested
import and export stage sizes, descriptor observation and timing separation:

```sh
scripts/wheat-network-transfer-release-bench-smoke /path/on/tested/volume
```

An optional second argument is an already-built native Wheat example, which
exercises the actual 30-change fixture. For build verification without touching
moving product, use a separate immutable snapshot and a dev build at `-j 2`.
Neither smoke mode is a 10,000-change run or comparable release evidence.
