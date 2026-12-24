# Darwin Git journal D7 profile

This is a matched comparison on arm64 macOS 27.0 (build 26A425) on Ruth.
The default APFS volume and the case-sensitive APFS disk image are on the same
physical device; this does not compare two physical drives or test power cuts.

## Reproduce

- Use the deterministic packed Git source from `wheat-bench case
  import_finalize`, with `WHEAT_BENCH_IMPORT_COMMITS=600`. The existing Linux
  case produced the fixture; its `git/` directory was copied while the case was
  staging, then reused unchanged for both macOS executables. The layout has
  two refs and a side-branch/merge every 50 commits. The source tip and complete
  pack SHA-256 are in `native-build-identity.txt`.
- Build `cargo build --release -j 2 -p wheat-git --example staged_metrics` in
  separately pinned source snapshots. The baseline uses the committed SQLite
  upgrade (`c39c036`) and the old Git journal, **not** the intermediate
  uncommitted post-COMMIT fences. The candidate uses the strict Git journal and
  its checked close/adoption. The benchmark did not enroll the packed-store
  locator in the strict VFS: that has a separate D7 integration. Retain the
  two different executables as soon as they are built and verify their hashes;
  a shared Cargo target otherwise reuses the output name. The profiling snapshot
  predates test relocation and visibility/documentation-only cleanup.
- Invoke the unmodified example as `staged_metrics SOURCE NEW_OUTPUT
  refs/heads/main` with a fresh output under each APFS layout and a `TMPDIR`
  on the same layout. Run `pre:1 strict:1 strict:2 pre:2 pre:3 strict:3`.
  `native-untraced-contended.txt` is the first series, which overlapped native
  tests and a diagnostic build; retain as raw evidence, not representative time.
- For the separate diagnostic run, use a scratch copy of the candidate and
  add the workspace `tracing-subscriber` dev dependency and this subscriber
  at example entry (nothing differs in the measured executable):

  ```rust
  tracing_subscriber::fmt()
      .with_env_filter("off,wheat_git::journal=debug,wheat_store::strict_sqlite=trace")
      .with_ansi(false)
      .without_time()
      .with_writer(std::io::stderr)
      .init();
  ```

  This prints strict base and terminal sync events with target devices, witness
  inode, flags and results, and FULL checkpoint adoption's busy/log/checkpointed
  frame counts. The trace is separate from all elapsed comparisons. The example
  also re-runs read-only stage verification and asserts the same staged receipt;
  its final line records the published generation/envelope.
- After shutdown, verify there is no WAL and count the stored hints and
  completed mappings using stock SQLite with `file:.../import.sqlite?immutable=1`:

  ```sql
  SELECT 'hint_rows', count(*) FROM blob_content
  UNION ALL SELECT 'completed_rows', count(*) FROM work WHERE status=1;
  ```

## Work counted

| Fixture (per layout) | Completed commits | Streamed blob hints persisted | WAL xSync | DB xSync | Rollback-journal xSync | Delete device barriers |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Packed small-blob history | 600 | 0 | 21 | 6 | 2 | 9 |
| Streamed fixture | 2 | 4 | 7 | 2 | 2 | 5 |

The packed workload exercises normal staging, not streamed-blob hint writes.
For that separate run, the existing `long_blobs_stream_into_whole_file_edits_and_map_their_content`
Git integration fixture was exported immediately after source generation by a
scratch-only hook. It contains the same long CRLF text and binary files as the
existing test and their edits. Both layouts return the same envelope for each
fixture; stage object reads/puts and submitted bytes are unchanged between
packed baseline and candidate. All open adoption rows in these clean performance
runs are `(busy=0, log=0, checkpointed=0)`: close previously drained pending frames.
Nonempty recovery/checkpoint ordering is exercised by the journal's fault tests.

Actual hint sites are in `tree_diff::commit_edits`; its caller stages them inside
`begin_preparing..commit_preparing`. The exact work regression for hints writes
600 distinct hints in one preparation group and requires one strict WAL device
sync for the commit, not 600. The four real hints above supplement that regression
rather than substituting elapsed measurements for a durability budget.
## Untraced stage elapsed

The `native-untraced-quiet.txt` series ran without our concurrent native builds
or suites. Seconds from the example's stage phase (three fresh runs each):

| APFS layout | Stock baseline, median (range) | Strict journal, median (range) |
| --- | ---: | ---: |
| Default | 3.457 (3.430–3.746) | 3.732 (3.226–3.735) |
| Case-sensitive disk image | 10.839 (7.710–13.089) | 8.296 (8.279–9.523) |

The case-sensitive series varies materially and is not evidence that strict
SQLite speeds it up. Across all 12 runs, the packed workload completed 600
commits and produced the same envelope; it read 5,224 objects and attempted
9,318 object puts (17,290,911 submitted bytes) during staging. The countable
SQLite work and receipt equality matter more than these wall-time samples.
