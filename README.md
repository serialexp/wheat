# Wheat

A Git-independent source-control prototype. Changes have stable IDs and are stacks
of immutable revisions made of guarded edits. Views are composed deterministically,
and conflicts are stored as data instead of blocking work. Git stays reachable
through import and push.

## Crates

| crate | what it is |
|---|---|
| `wheat-core` | Git-independent primitives: changes, revisions, guarded edits, views, applications, conflicts. The reference model. |
| `wheat-store` | Local content-addressed, copy-on-write storage and the persisted mutator. |
| `wheat-client` | The local services behind the `wheat` command: workspaces, capture, materialization, inspection, remotes. Shared with the desktop client. |
| `wheat-cli` | The `wheat` command: argument parsing and output for `add`, `change`, `stack`, `diff`, `materialize`, `repack`, ... |
| `wheat-git` | Git import and push. |
| `wheat-ignore` | `.gitignore`-compatible ignore rules for workspaces. |
| `wheat-protocol` | Native wire protocol messages and framing. |
| `wheat-remote` | The protocol's client side: connecting to a server, fetch, publish and admin operations. Used by `wheat-client`, and by `wheat-server` to mirror a remote. |
| `wheat-server` | Standalone native protocol server. |
| `wheat-desktop` | The desktop client, drawn with wgpu-gameui. Its Workspace and Changes screens run against the design's demo data (`--fixture`) so far. |
| `wheat-bench` | Benchmark profiles, uploaded to Gothab. |
| `wheat-trace` | Opt-in span timing (`WHEAT_TRACE`, `WHEAT_TRACE_SUMMARY`) for the binaries. |

Storage records are BinSchema-generated binary only. The schemas live in
`crates/wheat-core/schemas/`; the generated code is committed under each crate's
`generated/` directory (`just gen-schema`, `just protocol-gen-schema`).

## Install

Release builds for Linux (x86_64 and aarch64) install `wheat` and `wheat-server` into
`~/.local/bin`:

```sh
curl -fsSL https://raw.githubusercontent.com/serialexp/wheat/main/install.sh | sh
```

On glibc 2.39 or newer (Ubuntu 24.04 and later) it installs the glibc build; on an
older glibc or a musl system such as Alpine, a static musl build. `WHEAT_LIBC=gnu` or
`musl` picks one, `WHEAT_VERSION=v0.3.16` a release, `WHEAT_INSTALL_DIR` another
directory. In the published v0.3.16 archives the CLI runs only on Linux; the macOS
archives are server-only, and that server can't create repositories. The source on
`main` also builds a macOS CLI, but that port is not part of v0.3.16.

Releases come from `.github/workflows/release.yml`: push a tag `v<version>` matching
the workspace version in `Cargo.toml`, and it builds Linux and macOS
archives and publishes them with `SHA256SUMS`. On gothab, `.gothab/workflows/release.yml`
does the same for a tag pushed there: it runs the GitHub workflow through
`gothab/github-dispatch` (push main to GitHub first) and publishes the gothab release.
`ci.yml` (in both directories) lints, tests and type-checks for Windows on every push.

## Serve a repositories directory

On macOS, initialize shared content before creating repositories or starting
`wheat-server --repos-dir`. Use an existing, new repositories directory:

```sh
mkdir ./repos
wheat-server init-content --repos-dir ./repos
wheat-server --repos-dir ./repos
```

`init-content` is not in v0.3.16; it needs a build from `main`. It is available on
macOS and Linux. It creates only the shared `content/` store and exits. It refuses to replace an existing store or initialize
a directory with existing repository state; it is not a repair command. On Linux,
ordinary `--repos-dir` startup still creates the content store automatically when
missing.

## Build and test

```sh
just check
just test          # cargo nextest (each test in its own process) + doctests
just clippy
just install       # installs `wheat` into ~/.cargo/bin
```

Tests never see your personal git config: `.cargo/config.toml` points git at an
empty global config, and `tests_see_no_git_config` in wheat-git fails if that is
bypassed.

## Where the time goes

Any `wheat` command can report its own timing:

- `WHEAT_TRACE_SUMMARY=1 wheat ...` prints a tree of spans (total ms, own ms, count)
  to stderr when the command ends.
- `WHEAT_TRACE=trace.json wheat ...` writes a Chrome trace event timeline. Open it in
  [Perfetto](https://ui.perfetto.dev) or `chrome://tracing`.
- `WHEAT_STORE_STATS=stats.json wheat ...` writes how many objects and content blobs
  the command read from its store, and their bytes. Benchmark cases use it to count a
  command's work (`label_move`).

`wheat-server` honours the same variables and reports when stopped with Ctrl-C. Under
`wheat-bench quick`, each case process records its own spans, which covers the
in-process server of the remote cases; the `wheat` commands a case runs record none.
Use it with one `--case`, since every case writes the same `WHEAT_TRACE` file.

## Benchmarks

`wheat-bench` runs two profiles against release binaries:

- `wheat-quick` (`just bench`): focused scale cases, such as `add` over 20,000
  files, placing an edit under a 500-change stack, and content repack planning.
  It takes a few minutes. `just bench --case deep_stack` runs one case.
- `wheat-gothab-workflow` (`just bench-corpus ~/Projects/gothab`): the whole CLI
  workflow against a full Git clone. It takes about 55 minutes on the Gothab
  repository.

Each run writes `profile.json` (a Gothab profile report) and saves
`bench/results/<profile>/<stamp>-<rev>.tsv`. Commit that file. To see what changed,
run `just bench-compare OLD.tsv NEW.tsv`. Only compare runs from the same machine;
the command warns when the CPU, the case sizes or the scratch filesystem differ.

Cases write under `WHEAT_BENCH_SCRATCH_ROOT`, or the system temporary directory, and
each report records that filesystem as `scratch_fs`. The cases that build a history
one publication at a time (such as `path_history`, `blame` and `checkpoint_stack`)
sync at every one, which a disk makes slow: run those with the variable naming a
directory on `tmpfs`, such as `/dev/shm`. Run the cases that copy, publish or import
on a real disk. Never compare a time measured on `tmpfs` with one from a disk, or
with a budget set on one.

For the `wheat-quick` cases that write, don't compare times from before `be7b3d2`
(2026-12-24) with later ones. Production has always synced its packed stores, but until
then these cases deferred those syncs, so their older times are too low.

On Gothab, `gt profile wheat-quick` (or `wheat-gothab-workflow`) runs the profile on
a pinned runner and uploads it. Results show under the repository's performance page.
`.gothab/profiles.yml` names the workflows.

## Design docs

`docs/design/server-native-source-control-store.md` is the overall design. The
`docs/design/wheat-*.md` files cover the local CLI, local tooling, agent workspaces,
the native protocol, and storage efficiency. They were written while Wheat lived in
the gothab repository, so they still refer to gothab's forge.
