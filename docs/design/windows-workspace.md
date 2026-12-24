# Windows workspace — Design

Status: draft, not yet implemented
Owner: bart
Last updated: 2026-12-21

## Implementation status

### Done

_(nothing yet)_

### Outstanding

- [ ] **Native workspace primitives.** Open and mutate a local NTFS workspace relative to held directory handles, reject unsupported namespaces, and validate ordinary-user directory persistence barriers.
- [ ] **Journaled replacement.** Use a portable recovery state machine, exercise it under forced journal mode on Linux and macOS, and validate it on Windows.
- [ ] **Wheat credentials.** Run native Wheat remote helpers without relying on Git Bash.
- [ ] **Git credentials.** Verify Git for Windows credential helpers end to end, independently of Wheat's bearer-token helper.
- [ ] **Executable representation.** Preserve the executable bit as Wheat metadata while keeping checkout, observation, authentication, replay and commit consistent on NTFS.
- [ ] **Platform qualification.** Cross-check x64/arm64; run Wine smoke tests and native standard-user NTFS qualification. Enable the CLI and refresh release smoke tests, installer guidance and docs only after qualification.

## Why this exists

The CLI gates Windows before dispatch. The client filesystem backend (`sys.rs`), workspace leaf reads (`workspace_files.rs`), staged store publication and the credential runner (`credential.rs`) also have platform assumptions. Simply removing the gate would allow partial commands that either fail later or lose the containment and recovery properties of Linux and macOS.

## Native filesystem boundary

Start with local NTFS and one volume for the workspace, its control directory and private transaction files. Check identity on opened handles. Use a descriptor-relative native open (`NtCreateFile` with a directory root and a single name), no-reparse behavior, and handle-based rename/disposition; never derive path strings from open handles to perform mutations. Examine reparse tags on the opened object, refusing junctions and unsupported tags rather than traversing them. For v1 refuse symlink leaves and files with named streams, naming the affected path; never follow or silently convert them. Keep case/namespace decisions separate from OS identity: enumerate actual spellings, verify directory case policy, and explicitly reject representations Wheat cannot round trip (including alternate data stream syntax and Win32-special path components). Do not change filenames or extensions to represent executable mode. NTFS does not provide the POSIX executable bit used by Wheat's `FileStamp::kind` and `RawPreimage`. Persist the logical mode in Wheat metadata, not in a named stream. Preserve a recorded executable mode for unchanged content, default newly introduced files to non-executable, and provide an explicit mode setter. Before implementing this representation, specify how mode-only changes, changed or replaced files, cache invalidation and crash recovery keep kind part of authenticated leaf equality. Content-only matching would silently equate regular and executable leaves with identical bytes.

The store may live on a different volume from the workspace; individual store publications and workspace transactions must not cross volumes. Existing symlink/no-replace conditions and native-namespace checks are part of qualification. Keep unsupported paths and commands gated until their behavior is verified.

## Replacement transaction

Do not emulate atomic exchange inside a generic rename API. Add an explicit journal-driven replacement path at materialization's apply/recovery boundary, used by Windows and by a forced test backend on Unix. Keep native exchange on Linux/macOS by default. The immutable transaction plan authenticates source and target using the pinned tree or restore consent; bind the chosen backend to the journal. Additional durable state, if needed, uses generated BinSchema records. Discover interrupted states from authenticated entries instead of appending a synchronous per-leaf state log.

Before durable batch intent, make the new private leaf durable. After intent, move the current leaf to a distinct, initially absent rollback slot using no-replace. Authenticate what actually moved before installing anything. Move the staged leaf into the now-vacant live name using no-replace. If another writer recreated it, preserve both their live entry and the displaced value, report the conflict, and retain the journal. If the moved value was not the authenticated preimage, attempt only a no-replace return to the vacant original name; if occupied, preserve both. Never overwrite or delete an unrecognized entry. This fallback can make absence visible to nonparticipating readers; it does not promise atomic exchange. Wheat commands continue to hold the existing workspace operation lock from preflight through completion. A crash before any ordinary intent changes no tracked leaves; workspace publication follows verified installation, not a successful return from a rename syscall.

| Durable intent present; observed at restart | Action |
| --- | --- |
| Live is the expected preimage, rollback absent, staged target present | Move live to rollback; authenticate moved value. |
| Live absent, rollback is the preimage, staged target present | Install staged target without replacing any entry. |
| Live is target, rollback is preimage, staged source absent | Verify and finish the batch, keeping rollback until commit. |
| Any unexpected entry, inconsistent tuple, or sharing conflict | Preserve all values and return an explicit error. |

Apply the same rules to deletion (no new leaf) and progress/completion replay. Restore abort keeps the completed prefix. Return an in-flight displaced preimage with no-replace only when its live name is vacant. If occupied, retain the journal and the displaced entry, and tell the user exactly where the preserved data is. Record exact state transitions and add interruption assertions before coding those branches. Recovery tests must distinguish an unrecognized user creation from a target installation even when their bytes match, using authenticated private state and filesystem identity where necessary. Preserve a surviving journal's completion witness until journal removal is certified durable. After a crash on Windows a file may be busy; sharing violations are retryable, never evidence that a path is absent.

## Durability and verification boundary

A plausible native barrier is `NtFlushBuffersFileEx` with flags zero on the actual opened NTFS directory. Microsoft documents file-data-only flags as unsuitable for directories, and MS-FSA §2.1.5.7 describes directory metadata persistence on NTFS, but this is not by itself a qualification of the local user-mode handle sequence. First build a focused native probe: ordinary-user opens, successful parent flushes for create/rename/unlink, repeat reopen and fault injection. Confirm the contract before relying on it. Do not silently accept a failed flush, substitute success on Wine, require admin privileges, or make unverified power-loss claims. Wine and process-kill tests can verify operation ordering and recovery logic, not physical persistence. A real Windows NTFS run is required before changing the published CLI gate.

Reuse the batch size and resident-byte budgets. Retain bounded parent handles, fsync touched parent directories per batch or bounded groups, and control how many staged/rollback names are inspected. Test both a wide working tree with a small delta and a large replacement batch; count directory scans, retained handles, and barrier work, with no elapsed-time assertions in regression tests.

## Credential command boundary

Unix keeps its existing configured shell command. On Windows `credential.helper` is a JSON object such as `{"executable":"C:\\Program Files\\Helper\\helper.exe","args":["--source","my vault"]}`. Require a fully qualified `.exe` path; do not resolve a bare command on `PATH` or accept shell wrappers as implicit launchers. `args` defaults to an empty array. Native process creation passes each configured argument literally and appends `get`; retain bounded stdin/stdout, inherited stderr, and no secrets in argv or diagnostics. Do not interpolate remote fields into commands. Treat Wheat's bearer-token helper and Git's credential-helper protocol as separate interfaces. Test spaces in helper paths, argument quoting, standard CRLF, empty responses and nonzero exit, and run a synthetic helper through the actual Git for Windows binary. No live credentials are needed for qualification.

## Decisions

Steering requested recoverable journal exchange rather than a hidden best-effort pair of renames, the same recovery path under forced Linux/macOS tests, and Windows-native credential invocation without Git Bash. The macOS review gate was cleared after the 2026-12-21 Linux and APFS verification. On 2026-12-21 steering approved local NTFS v1, the executable-mode and credential policies above, and restore abort without discarding a displaced value. Start qualification with packaged x64 MSVC; cross-check ARM64, but do not qualify it by inference. Implement and test without enabling the Windows CLI or changing release labels. A native standard-user Windows host is not yet available; use Wine only for behavior and cross-builds for compile coverage.

## References

- [Microsoft: FILE_RENAME_INFORMATION](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information)
- [Microsoft: ZwFlushBuffersFileEx](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-zwflushbuffersfileex)
- [MS-FSA §2.1.5.7: Flushing cached data](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-fsa/0de7dc40-9627-437e-a4df-c4696cdc3d02)
- [Workspace name equivalence](workspace-name-equivalence.md)

## Review

Codex and Antigravity reviewed the draft independently. Both identified that a
successful rename or a visible journal is not proof of durability. Qualify
standard-user NTFS access/share masks, both parents after a cross-directory
rename, and delete visibility after handle closure. Re-establish the journal,
last intent, rename-parent and published-metadata barriers on replay before
advancing or erasing evidence; inject warm-cache barrier failures as well as
process interruptions. A native test characterizes the API; it does not by
itself simulate power loss. Reject the suggestion that Wine can qualify the
persistence contract.

Before implementing journal mode, specify create, replacement, deletion,
structural changes, mixed batches and restore abort. Never remove a rollback
preimage while the live name is vacant. An unrecognized displaced entry that
cannot be safely returned is kept, and the error names its recovery location.
Replay must not equate identical bytes, a naked file ID, or a successful alias
lookup with proof of installation. The journal backend and any private
provenance evidence must be bound to the operation and validated at recovery.

Qualify store staging/publication as well as workspace I/O, including stat
cache, discovery and unregister. Include NTFS 8.3 aliases, named streams,
reparse points, ACL inheritance, sharing conflicts and delete-pending names in
the native matrix. Reject unverified per-directory case policy rather than
assuming subdirectories inherit it. Steering subsequently confirmed the
first-release representation and helper policy recorded above.
The release workflow starts the CLI on Linux and macOS alike; the published v0.3.16
macOS archives remain server-only. Releases have no Windows archive until a
wheat-server has created a repository, received a push to it and served a clone of
it on a real Windows machine.
