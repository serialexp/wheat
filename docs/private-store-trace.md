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
