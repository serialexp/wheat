# Wheat task runner. `just --list` shows every recipe.

default:
    @just --list

# Type-check every crate and target.
check:
    cargo check --workspace --all-targets

# Type-check every crate and target for Windows, where workspace file operations
# refuse to run but everything must still build. Needs `rustup target add
# x86_64-pc-windows-gnu` and a MinGW C compiler (`gcc-mingw-w64-x86-64`).
check-windows:
    RUSTFLAGS="-D warnings" cargo check --workspace --all-targets --target x86_64-pc-windows-gnu

# Type-check the released binaries for the static Linux builds, whose C library (musl)
# declares less in the libc crate than glibc does. Needs `rustup target add` for both
# targets, zig and cargo-zigbuild; zig compiles the C dependencies.
check-musl:
    RUSTFLAGS="-D warnings" cargo-zigbuild check -p wheat-cli -p wheat-server --target x86_64-unknown-linux-musl --target aarch64-unknown-linux-musl

# Lint every crate and target; warnings fail. Then wheat-server as an embedder
# builds it, without default features, which the workspace build always turns on.
clippy:
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy -p wheat-server --lib --no-default-features -- -D warnings

# Build the API docs; warnings (such as a public item linking a private one) fail.
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Verify formatting.
fmt-check:
    cargo fmt --all -- --check

# Run the whole suite (nextest runs each test in its own process), plus doctests,
# which nextest does not run.
test *ARGS:
    cargo nextest run --workspace --all-targets {{ARGS}}
    cargo test --workspace --doc

# Opt-in Linux private-store syscall audit. Requires strace with -yy support.
private-store-trace:
    cargo nextest run -p wheat-cli --run-ignored only --no-capture -E 'test(=private_store_trace::audits_private_store_cli_paths)'

# Regenerate or verify Wheat's committed canonical-object wire types.
gen-schema:
    ./scripts/wheat-gen-schema

gen-schema-check:
    ./scripts/wheat-gen-schema --check

# Regenerate or verify Wheat's committed native-protocol wire types.
protocol-gen-schema:
    ./scripts/wheat-protocol-gen-schema

protocol-gen-schema-check:
    ./scripts/wheat-protocol-gen-schema --check

# Build the release binaries the benchmarks measure.
bench-build:
    cargo build --release -p wheat-cli -p wheat-bench --bin wheat --bin wheat-bench

# Run the `wheat-quick` profile and save a results file under bench/results/.
# Extra arguments go to `wheat-bench quick`, e.g. `just bench --case deep_stack`.
bench *ARGS: bench-build
    target/release/wheat-bench quick {{ARGS}}

# Run the `wheat-gothab-workflow` profile against a full Git clone (about 55 minutes
# on the Gothab repository).
bench-corpus CORPUS *ARGS: bench-build
    target/release/wheat-bench corpus {{CORPUS}} {{ARGS}}

# Compare two results files, e.g. `just bench-compare bench/results/wheat-quick/{A,B}.tsv`.
bench-compare OLD NEW: bench-build
    target/release/wheat-bench compare {{OLD}} {{NEW}}

# Install the wheat CLI to ~/.cargo/bin/.
install:
    cargo install --path crates/wheat-cli --bin wheat --locked --force
