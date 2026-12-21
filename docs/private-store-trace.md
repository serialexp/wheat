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
