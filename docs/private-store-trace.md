# Linux private-store write audit

Run `just private-store-trace` on Linux with `strace` installed and ptrace
permitted. To keep the raw traces, set `WHEAT_PRIVATE_STORE_TRACE_DIR` to an
existing **absolute** directory. The test prints the path to its unique run
subdirectory. With no override the trace files are temporary. Keep the raw
files local: they include process arguments and absolute paths.

The audit uses disposable fixtures. It traces status, large-file add,
`change new`, forced repack, local config, fork, network bundle export and import,
submodule checkout, Git projection, and restore. Bundle traces include the
server as well as the admin client. The test reports unexpected calls and fixture
failures separately; an operation that never reaches its expected behavior does
not count as an audited pass.

The rule for Wheat-owned writes is a held directory descriptor and exactly one
leaf per path operand, with no leaf symlink following. Exclusive creation
(`O_CREAT|O_EXCL`) also prevents following an existing leaf. For existing mutable
files, descriptor-based regular-file and single-link validation before mutation
is a separate source and behavior check; the syscall shape alone does not prove
it. The checker examines both operands of publication calls and Linux's reported
open destination when available. It does not infer that every directory FD was
opened securely, prove that all code paths ran, or replace native APFS tests. The
source inventory (`crates/wheat-core/tests/workspace_path_io.tsv`) records exact
calls and counts, including branches the fixtures don't exercise.

Wheat requires cooperative control of its private state. Treat only reviewed
SQLite VFS calls (named databases and exact sidecars) and Git subprocess calls
(verified projection or private checkout stage) as pathname handoffs. Neither
permits Wheat-owned lock, staging or cleanup calls to bypass the rule. The
explicitly caller-selected Git import journal and its adjacent SQLite sidecars
are a distinct trusted pathname contract, not an exemption for arbitrary derived
private-store paths. The selected directories must remain stable for the entire
handoff. These boundaries do not sandbox a process with the same user's write
permissions.
## Fifth-review baseline

On Linux with strace 6.8, before production repairs (`698068b`), all eleven
fixture operations completed. The unfiltered audit exited 100, as expected:

| Operation | Flagged path operands |
| --- | ---: |
| Status | 26 |
| 192 KiB add | 37 |
| Commit (`change new`) | 31 |
| Forced repack | 47 |
| Local config set | 7 |
| Fork | 0 |
| Network bundle export | 92 |
| Network bundle import | 42 |
| Submodule checkout | 224 |
| Git projection | 69 |
| Restore | 18 |
| **Total** | **583** |

These are observations, not unique bugs. Both operands of a rename may be
reported, unsuccessful lookups count, and the baseline does not suppress any
third-party calls. It includes the pathname `config.lock` open, truncating
`projections/git.git.lock` open, loose-content shard creation/temporary/rename,
packed interrupted-temporary cleanup during both `status` and `repack`, and
pathname opens and cleanup of the SQLite locator and sidecars. The source audit
with 24 exact allowances removed independently identified all 24 calls, including
loose-object creation/publication and both packed loose temporary cleanup sites.
## Submodule checkout handoff

The checkout fixture attributes pathname operands to Git only after Wheat has
created the checkout beneath a private stage with `mkdirat`, and the Git child
has entered that checkout with `fchdir` before `execve`. The classifier tracks
successful execs and the fixture's known Git and HTTP helper executables. Both
operands of a move or link must stay in the live checkout, as must the kernel's
reported destination of a successful open. Publication retires the stage from
classification. Wheat-owned operations and unattributed child operations still
use the ordinary rule. This is evidence for the HTTP fixture, not a sandbox or
an exemption for arbitrary external commands, and the raw report retains every
operand.

On the fifth-review replay, Git's clone, HTTP helper and detached checkout
accounted for all 206 checkout-stage operands (109, 69 and 28 respectively).
Wheat's stage creation, exchange and cleanup generated no flagged stage
operands. The total remained 409 before projection and SQLite review.
## Fifth-review replay

All eleven fixtures completed. The 361 raw operands matched these reviewed
handoffs; there were no remaining projection writes or unclassified operands.
The audit prints every reviewed operand and fails on anything unclassified or
on a fixture error. The observed counts are evidence, not fixed budgets.

| Handoff | Operands | Reason |
| --- | ---: | --- |
| Git clone, HTTP helper and detached checkout | 206 | Git owns its files beneath the live held checkout, as above. |
| `catalog-locator.sqlite3` and exact sidecars | 113 | SQLite maintains the derived locator and its transactions in packed structure/content directories, including the authenticated bundle stages. Wheat's recovery mutations use held directories. |
| `frontiers.sqlite` and exact sidecars | 35 | SQLite maintains the derived frontier index. Wheat validates the main file and exact sidecars before handoff and resets corrupt caches using the held directory. |
| `.wheat/stat.sqlite` and exact sidecars | 7 | SQLite manages the workspace cache's transactions and shared memory; Wheat's own main-file setup and reset are descriptor-relative. |

For the SQLite rows, `strace -k` must show the corresponding VFS function on
that syscall (not just a SQLite-looking pathname). The checker distinguishes
main/journal/WAL opens, shared-memory opens and deletes, and journal/WAL deletes.
Opens must use `O_NOFOLLOW` and the kernel-reported destination must match the
reviewed fixture path. Run with a debug build and stack-unwinding support in
strace; missing VFS frames leave the call unclassified. These exceptions depend
on a cooperative private namespace for the lifetime of the connection.

## Sixth-review pre-repair baseline

The widened matrix recorded 34 operations. These are the names in the
retained trace files:

| Fixture group | Traced operations |
| --- | --- |
| Original eleven | `status`, `add`, `commit`, `repack`, `local-config-set`, `fork`, `bundle-export`, `bundle-import`, `submodule-checkout`, `projection`, `restore` |
| Native remotes | `native-clone`, `native-publish`, `native-fetch`, `native-update`, `remote-labels-add`, `remote-labels-remove` |
| Git | `submodule-pinned-fetch`, `git-import`, `git-pull-projection-fetch`, `git-projection-update-ref` |
| Setup, indexes and content | `init-embedded`, `materialize-setup`, `derived-path-history`, `derived-conflicts`, `chunked-add` |
| Embedded maintenance | `repack-content-embedded`, `recover-content-embedded`, `gc-embedded`, `recover-retired-embedded` |
| Separate maintenance | `repack-content-separate`, `recover-content-separate`, `gc-separate`, `recover-retired-separate` |

The fixtures check resulting state, not just command exit. `chunked-add`
exceeds the 16 MiB chunking threshold. GC has a real unreachable loose object
to retire, and the recovery fixture reopens with an actual retired tree still
present.

| Classification before product fixes | Operands |
| --- | ---: |
| SQLite VFS | 2,766 |
| Git checkout | 495 |
| Unclassified | 133 |
| **Total** | **3,394** |

The 133 include 41 Git projection and 43 pinned-fetch subprocess operands
that were not yet classified. The remaining findings include Wheat-owned
remote bindings, store initialization and import locks, loose content
retirement, and the retired-tree lifecycle. The new count is not comparable
with the fifth review's 361: it counts unanchored descriptor writes, size
changes and shared mappings in addition to pathname mutations and covers many
more paths. The checker resolves parent and followed leaf aliases in syscall
order using its pre-command fixture snapshot; it does not use the state left
by the completed command to infer where a removed leaf used to point.

The combined capture hit the runner timeout after the 26 nonmaintenance
operations. Those traces were preserved and the eight final maintenance
operations captured separately, rather than rerunning the whole matrix.
Local evidence: `target/private-store-trace-baseline/sixth-review/`, with raw
captures `wheat-private-store-trace-9PE1cf/` (nonmaintenance) and
`wheat-private-store-trace-gOmr0y/` (maintenance), and the combined
`sixth-review-pre-repair-findings.log`. Retained sidecars record the initial
namespace and audit roots for parser replay. The baseline does not exempt
previously unseen operations solely because their paths look familiar.

For a parser-only check, replay a saved `.strace` file and its adjacent
`.fixture.json`, or a directory of pairs:

```sh
WHEAT_PRIVATE_STORE_TRACE_REPLAY=/absolute/path/to/capture \
  cargo nextest run -j 2 -p wheat-cli --run-ignored only --no-capture \
  -E 'test(replays_retained_private_store_traces)'
```

Replay does not rerun or verify the fixture itself. A live run is needed after
product or fixture changes. For targeted live investigation, set
`WHEAT_PRIVATE_STORE_TRACE_FIXTURES` to a comma-separated list of fixture names;
leave it unset for a complete audit.
### Wheat-owned repairs

Store setup and remote metadata publication now use the original held store
root. Git import takes the journal lock through its held parent and hands only
the checked database and sidecars to SQLite. Packed cleanup uses held shard
and retirement directories; recovery makes a removal durable before discarding
the record that establishes ownership. Repack rollback can resume after a
replacement segment or its rollback snapshot has already been removed. Failed
opens keep the unclean marker; on macOS an unclean reopen flushes the selected
catalog head before retiring earlier authority.

### Git projection handoff

On Linux and macOS the projection subprocess enters the verified, still-held
bare repository with `fchdir` before exec, instead of resolving its pathname a
second time. The projection lock and directory handle remain live across the
handoff. This does not sandbox Git's subsequent operations or allow arbitrary
pathname writes by Wheat. The pull fixture separately exercises a fetch of a
missing observed object and `update-ref` for one already present. Attribution
requires the expected Git executable and arguments, the successful directory
handoff, and mutation targets confined to the expected projection. The fetch
case also observes Git's unpack and maintenance children; remote-source and
Wheat-owned mutations do not get projection credit. The optional pinned
submodule fetch follows the same checkout-stage lifetime as clone and detached
checkout. Its fetch, HTTP helper, unpack, and maintenance writes must remain
inside that stage. A release or retirement of the stage ends its attribution.
### Sixth-review replay after repairs

The full Linux gate completed all 34 operations. Offline replay of those raw
captures reproduced **3,347 operands, all on the reviewed list**:

| Handoff | Operands | Why it remains |
| --- | ---: | --- |
| Git checkout, including pinned fetch | 540 | Git owns the mutation inside the live, held checkout stage. |
| Git projection | 41 | The held projection is Git's working directory; 32 operands came from fetch and its children, and nine from update-ref. |
| `catalog-locator.sqlite3` | 1,645 | The packed store's derived SQLite locator and transaction files. |
| `frontiers.sqlite` | 737 | The derived frontier index and transaction files. |
| `stat.sqlite` | 114 | The workspace stat cache and transaction files. |
| `paths.sqlite` | 56 | The derived path-history index and transaction files. |
| `conflicts.sqlite` | 44 | The derived conflict index and transaction files. |
| `import.sqlite` | 170 | The import journal and transaction files inside the fixture's exact private stage; Wheat opens its sibling lock through the held directory. |

SQLite attribution still requires the syscall's VFS stack and the exact
fixture database or sidecar. Both opens and writes, truncates, shared mappings
and deletes stay visible in the report. No Wheat-owned operands were left
unclassified. The full raw captures are in `wheat-private-store-trace-nIs4sb/`
and the replay is `sixth-review-reviewed-findings.log`, both under
`target/private-store-trace-baseline/sixth-review/`.
The Linux live audit took 87.224 s, and retained replay took 0.34 s. Native
verification on default and case-sensitive APFS separately covered catalog
recovery, Git journal and projection, client setup, the packed retirement
regressions, and the source inventory. The repeated interruption tests exit
without cleanup and verify the next open; they do not simulate physical power
loss or prove durability of a device's write cache.
The optimized Linux build passed the `packed_append`, `packed_open`,
`git_pull_incremental`, and `structure_gc` performance contracts. The GC
profile attributed 410.353 s to head validation and 12.318 s to collection.
The collection marked 191,007 objects and wrote 1.006471 bytes per kept byte.
The profile retained a full span timeline; its case wall time and RSS are
not an uninstrumented performance comparison.
### Audit limits

The Linux parser does not cover `sendfile`, `splice`, `copy_file_range`, or
`io_uring`. It cannot see namespace changes by external processes that are
not under strace. The origin and open flags of traced leaf descriptors do not
by themselves prove how every ancestor was opened. Source checks and the
root-move regressions cover the specific authority paths separately. Both
process-exit and returned-error sweeps exercise software recovery; neither
proves behavior after a physical power cut.
## Seventh-review returned-error and authority checks

The syscall replay alone did not catch normal error unwinding after a head
rename or a coherent replacement root supplying a different catalog. In the
red tests, the sync error erased the session hint, and the root move caused
both the catalog and sealed segment in the locked original to be retired.
The recovery barrier now runs before destructive authority use, even without
the hint; reads, probes, and retirement share the originally held directories.

The extended source guard audits by-name access and gives exact allowances for
separate boundaries (file descriptors, standalone inspection, SQLite VFS,
private scratch, and platform fallback). The frozen pre-repair inventory is
`target/seventh-review-pre-repair-path-io.md`. It found these packed authority
or maintenance accesses:

| Module | Former pathname access |
| --- | --- |
| `packed/catalog.rs` | Locator-backed sealed source lookup, sealed reader loading, active retirement proof, head and selected snapshot reads, missing-head enumeration/read/segment stat, ancestor sync |
| `packed/store.rs` | Loose content root and shard listing; selected index and shard stamps; generation-check cache read and publication parent; manifest lookup and pack validation; storage-size queries |
| `content_generation.rs`, `packed/generation_reader.rs` | Generation index and shard manifests, cold shard pack opens |
| `loose.rs`, `content_store.rs` | Loose metadata listing/open/provision, temporary publication and cleanup, content presence/length/envelope reads and the loose content write parent |

The lowest-descriptor deep bundle fixture also exposed import reaching 64
open descriptors before opening the destination file. The source cursor
now keeps a smaller shallow prefix plus the active parent; deep sibling
copies still reuse the same open parent. The 64-descriptor limit is unchanged.
Linux returned-error sweeps count executed occurrences, not unique source
lines. Catalog: 11 init, 19 seal, 26 repack, 15 old-head rollback, 15 new-head
recovery. Packed maintenance: 43 sweep, six content staging, 12 generation
cleanup, three loose reconciliation, four retired-tree cleanup, and two
repacked-loose retirement. Loose metadata publication: five. Remote and store
metadata each exercise four publication cuts and one distinct cleanup unlink.
Git journal: nine durable-open, four deferred-open, nine rollover-open and
two checkpoint cuts, plus the two-failure ancestor-retry regression. Journal
cuts at SQLite handoffs do not inject faults into the VFS itself.

The packed sweep originally lost old-reader access at occurrences 35–38
(post-publication catalog and intent retirement), and loose install discarded
pending evidence after the failed shard barrier. Store identity originally
left either an empty file after a write error or a visible, unsynced identity
after file sync failed. The repair retains old reader pins before fallible
retirement, settles failed loose writes only after shard durability is
re-established, and stages store identity before no-replace publication.
The seventh-review Linux live run completed all 34 operations in 71.440 s.
Retained replay counted 3,345 operands: 538 Git checkout, 41 Git projection,
2,766 SQLite VFS, and zero unclassified. Raw captures and `reviewed-findings.log`
are under `target/private-store-trace-baseline/seventh-review/`. Observed totals
are not fixed budgets; the reviewed provenance rules are unchanged.
The native selection comprised 320 tests on each APFS layout. Case-sensitive
APFS passed 320/320. Default APFS passed 318 unchanged tests, and both tests
that initially expected Linux's sync-event label passed after correcting that
assertion to recognize Darwin's `fsync` event. Both layouts also passed the
600-commit Git import at the native 256-descriptor soft limit and the deep
bundle test at its unchanged 64-descriptor limit.
The final-source Linux release run completed all six full-scale cases (packed
append, packed open, large blob, network export/import, incremental Git pull)
with zero case failures and all 13 contract limits met. The measured export
finish and import steps were 22.14 s and 23.74 s respectively against their
45 s limits; whole-case times include setup. The retained result is
`bench/results/wheat-quick/20261222-040441-b587653a6327.tsv`. Its revision is
marked dirty because the frozen payload was measured before it was committed.
