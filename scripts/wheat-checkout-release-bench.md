# Release checkout benchmark

This runner measures real `wheat switch` on Linux and internal APFS. It does not
measure `wheat add`; `add` is fixture preparation only. Do not run the 10,000-file
pair until D7 is integrated and steering clears the comparison. This runner does
not change release gates or certify the full design audit.

## Smoke (one executable, eight files)

Requires Python 3.9+, `cc`, an existing prebuilt Wheat CLI, and a writable scratch
parent on the volume under test. Linux also needs `strace` with permission to
trace its own child and `findmnt`. macOS needs the command-line developer tools
and a locally built Wheat binary that allows dyld interposition (no SIP or
signing-policy changes, no sudo). The runner does not build Wheat.

```sh
scripts/wheat-checkout-release-bench-smoke \
  "$PWD/target/release/wheat" "$PWD/target" "$PWD/target/checkout-smoke"
```

On Ruth, use the same command with the **prebuilt release binary on Ruth** and
an explicit scratch parent on internal APFS. Transfer these four files together:

- `scripts/wheat-checkout-release-bench`
- `scripts/wheat-checkout-release-bench-native.c`
- `scripts/wheat-checkout-release-bench-smoke`
- `scripts/wheat-checkout-release-bench.md`

The output parent must already exist and the output directory must not exist.
The smoke checks the four create/replacement × timing/native samples, reopened
bytes/view/pin and untouched sentinel, separate measurement artifacts, and native
held descriptor identity with a calibration file and directory. The calibration
also exercises an `EBADF` failure; on macOS it checks native `F_FULLFSYNC` and
plain `fsync`, with representative non-flush `fcntl` calls passed through. There
is no timing assertion. `--smoke` cannot be combined with a candidate binary.

## Later: matched 10,000-file measurements

Use two immutable source snapshots containing the **same** platform-specific D7
implementation and configuration, differing only in the intended checkout work
and its dependencies. Record exactly what was frozen (including relevant VFS,
SQLite source version, PRAGMA/close/checkpoint policy, and build flags). Use the
same `rustc -vV` identity, target, features and release profile on both sides.
Build `cargo build --release -j 2 -p wheat-cli` independently, in each snapshot
with its own release output path; retain the real, unstripped native executables
and record their full source SHAs and binary SHA-256 digests. If the freeze uses
synthetic snapshots, use their immutable commit SHAs and retain the refs or an
archive to reproduce them. The script checks binary hashes before and after the
run and refuses policy/toolchain mismatches; **the manifest is an operator
attestation, not proof of an executable's compile-time policy**.

Supply this shape as `provenance.json` (substitute real SHA-1/SHA-256 hex values):

```json
{
  "platform": "linux",
  "d7_policy": "Describe the exact common policy and source/build evidence",
  "toolchain": "Full toolchain and target identity common to both builds",
  "baseline": {
    "revision": "BASELINE_FULL_GIT_SHA",
    "sha256": "BASELINE_WHEAT_SHA256",
    "profile": "release",
    "d7_policy": "Describe the exact common policy and source/build evidence",
    "toolchain": "Full toolchain and target identity common to both builds"
  },
  "candidate": {
    "revision": "CANDIDATE_FULL_GIT_SHA",
    "sha256": "CANDIDATE_WHEAT_SHA256",
    "profile": "release",
    "d7_policy": "Describe the exact common policy and source/build evidence",
    "toolchain": "Full toolchain and target identity common to both builds"
  }
}
```

Use `"darwin"` for macOS with a separate manifest. Once cleared, in a quiet host
window with no overlapping builds/tests, run:

```sh
scripts/wheat-checkout-release-bench \
  --baseline /async-output-before/release/wheat \
  --candidate /async-output-after/release/wheat \
  --provenance /path/to/provenance.json \
  --scratch-parent /path/on/tested/volume \
  --output bench/results/checkout-release-YYYYMMDD-PLATFORM
```

No Git commands are required in fixture setup. Git defaults are not measured.
Each sample independently seeds a private native Wheat store and workspace
on the same volume with deterministic files, timestamps and label/workflow.
Native IDs need not be identical between independently seeded stores; each
sample verifies against the exact target view recorded in its own store. One
129-byte file is changed in each of 10,000 distinct parent directories. In
create, the preimage has no target leaves or parents; in replace, the preimage
has different bytes at the same tracked names. Both have one tracked sentinel.
No test hooks or existing materialization state are reused across samples.
Preparation, status/pin verification and cleanup are outside the timing.
Page cache is not dropped: these are matched, freshly prepared (not cold-cache)
workloads. A case-sensitive APFS disk image can run smoke but is not timing
evidence for physical internal APFS, or independent hardware. The runner checks
all backing stores and their whole disks. When Apple Fabric does not report a
physical class, it requires an internal fixed SSD on a hardware device-tree
path; a disk image or an unclassified device without that evidence is refused.
Run `scripts/wheat-checkout-release-bench-smoke --volume-guard-only` to exercise
that admission without a CLI binary. On Darwin, append paths on the internal
APFS volume and an APFS disk image respectively to check real `diskutil` data.

Timing is three fresh pairs per workload, alternating pair order, with monotonic
wall elapsed and child peak RSS (`wait4`, normalized to bytes). Count mode makes
one more fresh pair per workload, after all timing, and publishes no traced
elapsed or RSS. Each measured command writes the same small JSON outcome and
stderr to files. The report is marked incomplete until all checks pass; the
fixtures are temporary but command outputs and count artifacts are retained.

## Counts and audit scope

- `native.tsv`: interposer initialization and a row per real native attempt.
  `held-counts.tsv` labels the columns. The descriptor is `fstat`ed immediately
  before the real call, including after rename/unlink; this is not pathname
  correlation. Result and errno are from the native call. Retry attempts remain
  distinct rows; `site-counts.tsv` summarizes by operation, fd type, result
  errno, and first eight Wheat image-relative PCs. The full rows retain the
  device/inode for per-identity and retry review. Regular-file fsync includes
  metadata and SQLite files as well as leaf work; do not label all regular
  fsyncs as checkout payload work without reviewing the stack.
- On Linux, `strace` independently counts the same completed kernel calls.
  The runner rejects disagreement on TID, operation, fd, return and errno.
  On APFS the collector interposes the imported libc `fsync` and `fcntl`
  (`F_FULLFSYNC` only), then calls the real libSystem entrypoint. The calibration
  detects unavailable interposition; it does not prove coverage of direct
  syscalls or alternate entrypoints. Check target binary coverage at the call
  sites before using those counts as an audit. No Wheat trace event is counted
  as a completed native flush.
- Retain the executable for symbolication. On Linux use `addr2line -f -C -i
  -e /path/to/wheat` with the image-relative return PC **minus one** (for the
  normal PIE release build). On Darwin use `atos -o /path/to/wheat -l 0xBASE`
  with the runtime address `BASE + OFFSET` from the row (subtract one for the
  calling instruction); retain dSYM if built. Inlining/tail calls or absent
  symbols limit attribution. Review per-build, not by comparing raw offsets.
- This counts native flush calls, not exact SQLite xSync entries or transaction
  vs checkpoint sites. `report.json` flags the telemetry still needed for the
  complete design audit: site-aware D7 xSync counts, peak open/held descriptors,
  charged buffers, allocations and batch group/split counters. Collect those in
  separate diagnostic runs with their own provenance. The runner does not infer
  them from native sync counts, elapsed, or logical events. It does not replace
  the low-FD, replay, case-sensitive, and cross-mount correctness suites.
