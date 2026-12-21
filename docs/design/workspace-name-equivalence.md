# Workspace name equivalence — Design

Status: implemented on Linux and macOS; Linux casefold integration and Windows verification outstanding
Owner: bart
Last updated: 2026-12-21

## Implementation status

### Done

- [x] **Namespace preflight.** Verify affected parent namespaces before publishing a journal.
- [x] **Spelling-only operation.** Journal, apply, authenticate, and recover a native single-entry rename; verify manual parent renames without moving any entries.
- [x] **Verification.** Exercise ASCII case and Unicode normalization on both APFS variants and byte-exact Linux.
- [x] **Retained siblings and manual leaves.** Include retained ancestors in collision checks even when their only delta is a removal; authenticate manual unchanged-leaf respelling on restart.
- [x] **Cleanup ordering.** Verify process interruption and terminal-orphan restart after the journal-unlink barrier on APFS.

- [x] **Differential coverage.** Fixed and extended seeded namespace transitions verified on Linux and both APFS variants. The model includes retained ancestors and mixed case/normalization boundaries. Native refusal checks that neither workspace metadata nor the durable registry pin advances; success checks that the registry pin advances and clears pending roots.

- [x] **Private namespace verification.** Check the control and store identities and known entries at the path-only handoffs listed below. Publication and stage durability use held directory handles.

### Outstanding

- [ ] **Linux casefold and Windows.** Exercise the supported native policies on a casefold-enabled Linux volume and validate the Windows backend before enabling it.

## Why this exists

Wheat tree paths are byte-distinct UTF-8. The materializing filesystem may treat two such names as the same lookup. That does not make two tree entries representable, or make reading the target spelling evidence that a rename already happened. Content and inode identity alone are not sufficient; different names may also be hard links.

## Namespace preflight

Walk affected directories under the selected workspace root descriptor. Build a per-parent set of proposed target children, including directory components, so validation detects aliased leaves and aliased file/directory or directory/directory components. Use the delta to identify affected parents, but take target membership and kind from the target directory itself. A retained ancestor may appear in the delta only because a descendant is removed. Include untouched siblings in affected parents, not the entire unchanged tree. Initial materialization necessarily validates the entire proposed tree. Explicit restore, submodule directories, and protected control names participate in the same rules.

Ask the filesystem about equivalence: use exclusive marker creates in a private descriptor-relative probe directory, not host OS checks, ASCII folding, or a Unicode library's version of normalization. A collision resolves to the prior marker and reports both spellings. A probe must model the specific parent, including per-directory settings on Linux and Windows. Verify that the backend can create a probe with matching semantics, or reject the operation; a sibling on the same device is not by itself sufficient. For yet-uncreated parents, probe the semantics that Wheat will actually inherit when creating them. Do not follow a link or cross into a different mounted filesystem to compare names. Remove scratch entries on ordinary failures; no tracked files, install journal, or pin is changed on a preflight refusal.

A directory lookup authenticates existence or content, while a directory enumeration authenticates the **stored spelling**. Exact spelling checks are needed when alias candidates occur, both for preflight and for recovery. Existing untracked entries are not implicit rename sources. Validate protected names against the same namespace, including `.wheat`, projection names, and `.git` handling. Keep existing conservative ASCII control-name rules on byte-exact filesystems.

## Spelling-only publication and recovery

When an old directory entry and target path are distinct spellings of one namespace slot, pair them before satisfaction filtering. A source that still has the old spelling must never be dropped as satisfied merely because a lookup by the target spelling reads it. Only a target whose *stored spelling* and authenticated bytes match is already installed. Colliding simultaneous target entries always fail, even if contents are identical.

Journal the old and new spelling, operation type, and authenticated old/target values. Derive the rename from the pinned trees in recovery; reject altered, unrelated, or ambiguous journal paths. For an unchanged value use a single native atomic rename in the same directory; no delete/create or temporary visible spelling. Verify the source before the rename, then verify the exact spelling and value afterward. When a leaf's value also changes, handle the rename and replacement as separate authenticated states under the same intent; neither step can silently overwrite a third value. A directory spelling change must authenticate its own namespace entry and not rename untracked contents without consent. If the native filesystem cannot change the spelling atomically, fail with an explicit error rather than using a non-atomic fallback.

A crash before durable intent changes no workspace names. A crash after intent sees either the original spelling and original value, target spelling and original value if content replacement is still pending, or target spelling and target value. Recovery validates that state and performs only the remaining work. An unrecognized name, changed value, or competing directory entry is a collision/error, not permission to overwrite it. Keep the workspace lock for the operation; no claim is made that it fences unrelated processes. Use native no-replace semantics when another distinct entry could be overwritten and treat a raced/ambiguous postcondition as an error.

## Cleanup ordering on APFS

Recovering a surviving materialization journal requires the transaction and its terminal progress record. Therefore the journal unlink is ordered before removal of that progress record or transaction directory. After the unlink, fsync the control directory and use the still-open regular progress file on the same filesystem as a device-flush witness (`F_FULLFSYNC` on Darwin). If that barrier fails, leave progress/transaction in place. If another process sees a terminal orphan, repeat the barrier before deleting progress; disappearance of the journal from a directory listing does not prove its unlink durable. A journal that survives a power cut still has the transaction it requires, and a transaction that survives after a durable journal unlink can be cleaned as a terminal orphan. Linux keeps its existing directory fsync barrier. Crash-injection tests exercise restart at these software boundaries; they do not simulate storage-cache loss or prove the filesystem/device persistence guarantee.

## Performance

On a normal switch the namespace work is proportional to affected parent directories, their immediate entries that must be authenticated, and the affected path components. It must not read unrelated tree subtrees or copy file data into the probe. Reuse handles and scratch, bound per-directory and per-batch resource use, and instrument directory entries read and marker operations. Test a small edit in a large unrelated tree and a wide directory with one changed entry. If the filesystem cannot expose trustworthy equivalence cheaply enough for the normal path, measure that before broadening preflight or committing to a backend.

## Decisions

Bart approved actual-parent semantics, exact directory-entry spelling, an authenticated journaled rename, and incremental directory-scoped probing on 2026-12-21.

Steering approved policy A (#14729/#14765): probe the exact pair and entry
kind on the actual parent namespace before intent. Reject pairs that cannot
be respelled atomically; no two-visible-rename fallback. Leaf renames assume
a cooperative workspace writer, as Git does, and verify spelling and content
after the syscall. If a noncooperative writer races the rename, preserve the
bytes found at the destination and report the mismatch. Refuse automatic
parent respelling before intent, with explicit manual-rename guidance. If
automatic directories become necessary, policy C (authenticate the whole
directory under the cooperative-writer assumption) is the path forward.
Equivalent simultaneous target names are rejected with both spellings. This
supersedes the earlier proposals to rename a whole directory or to combine an
automatic respelling with a content replacement: only an unchanged leaf is
automatically respelled. The immutable journal is the durable intent for this
phase. The executor checks the exact source or destination spelling in one scan
per affected parent, authenticates the bytes, and verifies the resulting names
in a second scan before ordinary batched installs begin. Nothing is staged or
exchanged for a spelling-only operation. If the user has already respelled an unchanged leaf, the journal records a non-mutating adoption: the old spelling must be an alias and must not exist as an exact entry, and the new spelling and content must match the pinned values. Recovery repeats these checks before advancing the pin.

## Cooperative private namespace

`.wheat` is Wheat-owned control state, not tracked input. Only Wheat and trusted
maintenance tools may write there; maintenance must quiesce Wheat first. The
same contract applies to an explicitly selected external store and to a
Wheat-owned private store stage. Tracked files, history, ignore rules, and URLs
do not grant write authority in these namespaces. A checkout supplied by someone
else is not permission to use their prebuilt `.wheat` or store configuration.
The caller must choose a trusted store and control area; in particular this is
not a sandbox against another process with the same user's write permissions.

At a path-only handoff, open the selected directory without following links in
Wheat-owned components; compare its identity with an already held handle when
one exists. Verify known input and output entries before invoking the writer.
Run relative to a held directory where the API supports it. Keep the selected
path stable throughout a path-only backend's use: the initial checks cannot rule
out ABA substitution, later descendant replacement, or Git-configured helpers.
Wheat locks coordinate Wheat writers, not unrelated OS processes.

- **Workspace cache:** open through the held `.wheat` handle, check the main
  database and existing sidecars, use SQLite NOFOLLOW and check database and
  directory identity. SQLite still needs a pathname while it opens WAL/SHM.
- **New embedded store and normal store opens:** check the new store against the
  creation handle, and resolve discovered `.wheat/store` from the opened control
  directory. Verify the store layout and SQLite index entries before handing
  paths to the packed store, publication and index backends. Internals of an
  initialized store remain trusted private state; do not recursively scan the
  store at open. Repository and catalog locks, session markers, and writable
  active logs use no-follow opens relative to held directories on Linux and
  macOS. SQLite still resolves sidecars by pathname and requires cooperative
  writers for the entire connection lifetime.
- **Git projection:** check the private projection directory components before
  handing the path to Git. The bare repo's contents/configuration and the local
  Git environment remain trusted; this is not a tracked-workspace write API.
  Submodule checkout instead runs with the open private stage as the child's
  working directory and publishes with handle-relative rename. The checkout
  is confirmed at the selected workspace path before reporting it. A rename
  can succeed into a moved parent; Wheat reports that mismatch without trying
  to undo the rename. Cross-filesystem publication fails with `EXDEV`; there
  is no copy fallback. Empty-directory exchange has no process-death journal.
  A displaced entry can remain in the private stage after interruption, and
  cleanup can retain an overdeep stage for manual inspection.
- **Store stages:** publication and cleanup use the held directory; APIs that
  take a pathname must check that it still names the held private stage before
  writing. Repository creation and copy, network import/export, and atomic Git
  import verify the nominal stage path against its held handle before each
  path-based phase. A stage whose pathname was replaced is not handed to a
  path-based writer. Handle-relative publication and cleanup still verify the
  entry in the held parent; they do not reopen its nominal pathname.
- **Other child processes:** mirror clone writes to process scratch; source Git
  reads are read-only. Credential helpers are explicitly configured executables
  with inherited cwd/environment, not sandboxed delegated filesystem APIs.
  Wheat does not currently launch an editor, checkout archive extractor, or
  workspace hook.

## Verification boundary

Each model fixture samples one native `Equivalence` policy per run. The
workspace walker charges physical entries before classification and uses
up to eight no-follow `.git` marker stats per directory. Git pathname probes
check the held directory before and after the handoff, not against hostile
concurrent substitution.

Native tests on APFS case-sensitive and case-insensitive variants settle which spellings are preserved by the native rename, including composed/decomposed Unicode. Native tests on NTFS and Linux casefold are required when those backends are enabled. Unsupported filesystem behavior must not be disguised as a successful materialization.

## Review

Codex and Antigravity independently reviewed the draft. Both identified that a
successful rename syscall need not change the stored spelling for an equivalent
name. Probe the exact pair and kind with the intended primitive, verify the
result by enumeration, and refuse unsupported pairs before recording intent.
Do not assume either a plain or an exclusive rename works everywhere. A probe
under `.wheat` must be tied to a verified policy and have bounded orphan cleanup;
close each marker immediately. Detection must also check actual live entries and
verify spellings in the ancestor chain, not just simulate the target tree.

Use stable operation IDs for replay, preserve the distinction between a complete
operation and target bytes seen by alias lookup, and review already-satisfied
operations against the current journal authentication contract. Switch rename
candidates come from the two trees; restore's source spelling instead comes from
the consented observation. The untracked-child and concurrent-source guarantees
for automatic directory moves are a product decision (#14729), not something to
infer from a successful probe. A postcheck cannot prevent a source-name race.

The performance review requires no repeated directory pages or repeated live
scans per sibling, with a countable wide-directory contract before shipping.
The durability review also identified the cached terminal-record case: re-sync a
read terminal record before deleting any replay evidence. The control directory
sync and direct Darwin device flush must both succeed before deleting progress.
Check the publication/intent barriers in addition to the two cleanup paths.
