# Packed publication validation on Ruth

Release example `packed_publication_validate`, macOS Apple Silicon, Rust 1.99.1,
default and case-sensitive APFS. Checked complete validation of a warm packed
store, one distinct ordinary 8-byte record per base-view file. Store creation,
fixture generation, trace inspection, and close are outside the reported wall time.
Peak RSS is the entire native example invocation; full sizes share the same
invocation and therefore report its same peak.

Source layers: D7 V7-final + `rereview-green-v8-d`, `v8-git-lifetime`, `v8-bench`.
Executable SHA-256: `891cd009e4937f2f43f6435fb4fbf7327be19dedf675a85ea0499b7fc5433ba1`.
Run `cargo build --release --locked -j 2 -p wheat-bench --example packed_publication_validate`,
then `TMPDIR=<target-volume> /usr/bin/time -l target/release/examples/packed_publication_validate --scale smoke`
and repeat with `--scale full`.

Every size reads exactly one payload per retained root, and there are no locator
recounts. The catalog reads also include structural data. The store regression
separately counts admissions: 4,097 roots must fit in 129 windows of at most 32.

## V9 pack-only prototype

`ruth-apfs-v9-pack-a.tsv` records the V9 pack-only prototype, not the integrated
structural publication candidate. It adds `--scale large-root`: one 256 MiB
root backed by 256 distinct 1 MiB loose chunks, with the checked admission loop
measured after setup. The longest observed exclusive hold was 40.875 μs on the
default volume and 47.625 μs on case-sensitive APFS; these are measurements, not
test thresholds. The deterministic contract is one payload fetch per root or
chunk and no locator recounts. The reported payload bytes are encoded bytes;
this highly compressible fixture exercises 256 MiB of logical decoding/hashing,
not 256 MiB of storage reads. The large root performs one bounded selection per
physical record here.

Source on Ruth: V8-f + `rereview-green-v9-pack-a` and `v9-bench-overlay`.
Executable SHA-256: `119160881bd780ce083c298e0c069ad7cbf80c2260aed8f5ee396653b8fe5937`.
## V9 integrated e

`ruth-apfs-v9-e.tsv` repeats the workload with admitted structural reads and
cold sealed authentication support. Each volume read 257 records to validate the
256 MiB root; no locator recounts. Longest observed exclusive holds were
43.791 μs and 55.209 μs on default and case-sensitive APFS respectively. This
large-root workload uses loose chunks, so the separate deterministic test—not
this timing—covers cold sealed pack authentication outside the writer.

Source: `rereview-green-v9-integrated-e.tar`, SHA-256
`ca234723454e051b4ead540962f3fc85672fb4832ec0a5cb92b436433df0b149`.
Executable SHA-256: `d7a26d529b64cd54dec46aec8e09870525d98c44b42617ed9ab6f5c295f50aed`.
