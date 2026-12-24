//! Bounded-memory Git tree comparison for staged imports.
//!
//! Unlike flattening both trees, this walks only directory pairs whose object IDs differ and
//! retains only the edits which are part of the commit record.

use std::{
    collections::BTreeMap,
    io::{self, Read as _, Write as _},
    process::{Command, Stdio},
};

use gix::bstr::ByteSlice;
use wheat_core::{
    ContentId, EditId, EditRecord, EditTransition, FileKind, FileValue, RevisionEdits,
    edit_capture::{
        CaptureLimits, EditCaptureError, FileSnapshot, canonical_content, capture_edit_with_limits,
        capture_whole_file,
    },
    guarded,
    text_capture::{CaptureKind, LineEndings, StreamingCapture},
};
use wheat_store::{
    CheckedReader, CommitContentSource, ContentStore, ContentStoreError, ContentWriteBatch,
    StreamExpectation,
};

use super::{
    MAX_IMPORT_FILE_BYTES, MAX_IMPORT_GUARDED_LINES, StageImportOptions, StagedImportError,
    git_error_local,
};
use crate::{
    journal::{ImportJournal, LfsDecision},
    lfs::{
        BlobResolver, BlobResolverError, LFS_POINTER_MAX_BYTES, LfsPointer, LfsRequest,
        MissingLfsObject, MissingLfsReason, ResolvedBlob, parse_lfs_pointer,
    },
};

const MAX_TREE_DEPTH: usize = 1024;

/// Blobs longer than this are streamed through `git cat-file` rather than read whole,
/// since gix reads an object only whole. A side this long is not guarded text, so
/// capture would record the one whole-file replacement this path records: canonical
/// text drops at most one byte per line (a CRLF's CR), so a side within
/// [`MAX_IMPORT_GUARDED_LINES`] lines is still past the guarded input bound.
const STREAMED_BLOB_BYTES: u64 =
    guarded::DEFAULT_MAX_INPUT_BYTES as u64 + MAX_IMPORT_GUARDED_LINES as u64;

/// Bytes read from `git cat-file` at a time.
const STREAM_SCRATCH_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Eq, PartialEq)]
enum EntryKind {
    Tree,
    /// A blob, or a gitlink as [`FileKind::GitSubmodule`] whose `oid` is the pinned
    /// commit: its content is that id, not an object of this repository.
    File(FileKind),
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Entry {
    oid: gix::ObjectId,
    kind: EntryKind,
}

/// What a commit's comparison may store, and how it treats Git LFS pointers.
pub(crate) struct ImportSettings<'a> {
    max_file_bytes: u64,
    lfs: Option<LfsSettings<'a>>,
    /// The journal holds seeded mappings, whose history may have decided Git LFS
    /// pointers otherwise than this import would: a pointer-shaped file a commit
    /// changes takes its before-side value from the parent view instead.
    inherit_pointer_values: bool,
}

struct LfsSettings<'a> {
    resolver: &'a dyn BlobResolver,
    allow_missing: bool,
    max_missing_reports: usize,
}

impl Default for ImportSettings<'_> {
    /// No bound past the format's, and every pointer kept as it is.
    fn default() -> Self {
        Self {
            max_file_bytes: wheat_core::MAX_CHUNKED_CONTENT_BYTES,
            lfs: None,
            inherit_pointer_values: false,
        }
    }
}

impl<'a> ImportSettings<'a> {
    pub(crate) fn staging(options: &StageImportOptions<'a>, seeded: bool) -> Self {
        Self {
            max_file_bytes: options.limits.max_file_bytes,
            lfs: options.blob_resolver.map(|resolver| LfsSettings {
                resolver,
                allow_missing: options.allow_missing_lfs_pointers,
                max_missing_reports: options.limits.max_missing_lfs_reports,
            }),
            inherit_pointer_values: seeded,
        }
    }
}

/// The values a commit's first-parent view holds at paths the comparison asked for,
/// `None` where it holds no file.
pub(crate) type ParentValues = BTreeMap<String, Option<FileValue>>;

/// What comparing a commit with its first parent came to.
pub(crate) enum TreeEdits {
    Edits(RevisionEdits),
    /// The before-side values of these paths come from the parent view; compare again
    /// with them.
    NeedsParentValues(Vec<String>),
}

/// One side of a file transition: the Git entry, and its bytes when the comparison
/// read them whole, which it does for a side within the guarded bound or one that
/// may be a Git LFS pointer.
struct Side {
    oid: gix::ObjectId,
    kind: FileKind,
    length: u64,
    bytes: Option<Vec<u8>>,
    /// The pointer the side is, when the import expands pointers.
    pointer: Option<LfsPointer>,
}

impl Side {
    /// The side as capture reads it; only a side read whole has one.
    fn snapshot(&self) -> FileSnapshot<'_> {
        FileSnapshot {
            kind: self.kind,
            bytes: self
                .bytes
                .as_deref()
                .expect("a side within the guarded bound is read whole"),
        }
    }
}

/// Produce the first-parent guarded edits recorded by `commit`.
///
/// Captured content is put in the content store as soon as it is derived. Equal subtree IDs are
/// skipped without opening the subtree, and only the two directories at the current recursion
/// depth are materialized at once. With a `journal`, the content a long blob was stored as is
/// recorded there, so a later commit replacing it need not read it again.
pub(crate) fn tree_edits(
    git: &gix::Repository,
    commit: &gix::Commit<'_>,
    commit_oid: &[u8],
    source: CommitContentSource<'_>,
    journal: Option<&ImportJournal>,
    settings: &ImportSettings<'_>,
    parent_values: Option<&ParentValues>,
) -> Result<TreeEdits, StagedImportError> {
    let new_tree = commit.tree_id().map_err(git_error_local)?.detach();
    let old_tree = commit
        .parent_ids()
        .next()
        .map(|id| {
            git.find_commit(id.detach())
                .map_err(git_error_local)?
                .tree_id()
                .map(|id| id.detach())
                .map_err(git_error_local)
        })
        .transpose()?;

    let content = source.store();
    let mut diff = TreeDiff {
        git,
        commit: commit.id,
        store: content,
        source,
        journal,
        settings,
        batch: ContentWriteBatch::new(content),
        edits: BTreeMap::new(),
        missing: Vec::new(),
        missing_total: 0,
        parent_values,
        needed: Vec::new(),
    };
    debug_assert_eq!(diff.commit.as_bytes(), commit_oid);
    diff.compare_directories(old_tree, Some(new_tree), "", 0)?;
    let TreeDiff {
        mut batch,
        edits,
        missing,
        missing_total,
        needed,
        ..
    } = diff;
    if !needed.is_empty() {
        // Nothing pending is committed; the comparison runs again with the values.
        return Ok(TreeEdits::NeedsParentValues(needed));
    }
    if missing_total != 0 {
        // Fail closed: nothing of this commit is written, its content included.
        return Err(StagedImportError::MissingLfsObjects {
            missing,
            total: missing_total,
        });
    }
    // Never return edits while their snapshots and guard fragments are only pending.
    batch.commit()?;
    let added = edits.keys().copied().collect();
    Ok(TreeEdits::Edits(RevisionEdits {
        edits,
        transition: EditTransition {
            added,
            ..EditTransition::default()
        },
    }))
}

/// One commit's comparison against its first parent, and what it has captured so far.
struct TreeDiff<'a> {
    git: &'a gix::Repository,
    commit: gix::ObjectId,
    store: &'a ContentStore,
    source: CommitContentSource<'a>,
    journal: Option<&'a ImportJournal>,
    settings: &'a ImportSettings<'a>,
    batch: ContentWriteBatch<'a>,
    edits: BTreeMap<EditId, EditRecord>,
    /// Pointers whose objects could not be expanded, at most the configured number.
    missing: Vec<MissingLfsObject>,
    missing_total: usize,
    /// Before-side values from the parent view, when the comparison asked for them.
    parent_values: Option<&'a ParentValues>,
    /// Paths whose before-side value must come from the parent view.
    needed: Vec<String>,
}

impl TreeDiff<'_> {
    fn compare_directories(
        &mut self,
        old: Option<gix::ObjectId>,
        new: Option<gix::ObjectId>,
        prefix: &str,
        depth: usize,
    ) -> Result<(), StagedImportError> {
        if old == new {
            return Ok(());
        }
        if depth > MAX_TREE_DEPTH {
            return Err(StagedImportError::Git(format!(
                "Git tree exceeds maximum supported depth of {MAX_TREE_DEPTH} at {prefix}"
            )));
        }

        let old_entries = directory_entries(self.git, old)?;
        let new_entries = directory_entries(self.git, new)?;
        let names = old_entries
            .keys()
            .chain(new_entries.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();

        for name in names {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            self.compare_entries(
                old_entries.get(&name).copied(),
                new_entries.get(&name).copied(),
                &path,
                depth,
            )?;
        }
        Ok(())
    }

    fn compare_entries(
        &mut self,
        old: Option<Entry>,
        new: Option<Entry>,
        path: &str,
        directory_depth: usize,
    ) -> Result<(), StagedImportError> {
        match (old, new) {
            (Some(old), Some(new)) if old == new => Ok(()),
            (
                Some(Entry {
                    oid: old,
                    kind: EntryKind::Tree,
                }),
                Some(Entry {
                    oid: new,
                    kind: EntryKind::Tree,
                }),
            ) => self.compare_directories(Some(old), Some(new), path, directory_depth + 1),
            (
                Some(Entry {
                    oid,
                    kind: EntryKind::Tree,
                }),
                new,
            ) => {
                self.compare_directories(Some(oid), None, path, directory_depth + 1)?;
                if let Some(Entry {
                    oid,
                    kind: EntryKind::File(kind),
                }) = new
                {
                    self.record_blob_edit(None, Some((oid, kind)), path)?;
                }
                Ok(())
            }
            (
                old,
                Some(Entry {
                    oid,
                    kind: EntryKind::Tree,
                }),
            ) => {
                if let Some(Entry {
                    oid,
                    kind: EntryKind::File(kind),
                }) = old
                {
                    self.record_blob_edit(Some((oid, kind)), None, path)?;
                }
                self.compare_directories(None, Some(oid), path, directory_depth + 1)
            }
            (old, new) => self.record_blob_edit(
                old.and_then(|entry| match entry.kind {
                    EntryKind::File(kind) => Some((entry.oid, kind)),
                    _ => None,
                }),
                new.and_then(|entry| match entry.kind {
                    EntryKind::File(kind) => Some((entry.oid, kind)),
                    _ => None,
                }),
                path,
            ),
        }
    }

    fn record_blob_edit(
        &mut self,
        old: Option<(gix::ObjectId, FileKind)>,
        new: Option<(gix::ObjectId, FileKind)>,
        path: &str,
    ) -> Result<(), StagedImportError> {
        if old == new {
            return Ok(());
        }
        let old_length = old
            .map(|(oid, kind)| entry_length(self.git, oid, kind))
            .transpose()?;
        let new_length = new
            .map(|(oid, kind)| entry_length(self.git, oid, kind))
            .transpose()?;
        if let Some(length) = new_length {
            self.check_file_length(path, length)?;
        }
        if let Some(((oid, kind), length)) = old.zip(old_length)
            && self.settings.inherit_pointer_values
            && let Some(inherited) = self.inherited_before(oid, kind, length, path)?
        {
            let Some(before) = inherited else {
                // Asked for; the comparison runs again once the value is known.
                return Ok(());
            };
            let after = new
                .zip(new_length)
                .map(|((oid, kind), length)| {
                    self.side(oid, kind, length, length > STREAMED_BLOB_BYTES)
                })
                .transpose()?;
            return self.record_whole_value(Some(before), after, path);
        }
        let streamed = old_length
            .max(new_length)
            .is_some_and(|length| length > STREAMED_BLOB_BYTES);
        let before = old
            .zip(old_length)
            .map(|((oid, kind), length)| self.side(oid, kind, length, streamed))
            .transpose()?;
        let after = new
            .zip(new_length)
            .map(|((oid, kind), length)| self.side(oid, kind, length, streamed))
            .transpose()?;
        let is_pointer = |side: &Option<Side>| side.as_ref().is_some_and(|s| s.pointer.is_some());
        if is_pointer(&before) || is_pointer(&after) || streamed {
            return self.record_whole_file(before, after, path);
        }

        let captured = capture_edit_with_limits(
            path,
            before.as_ref().map(Side::snapshot),
            after.as_ref().map(Side::snapshot),
            None,
            CaptureLimits {
                max_file_bytes: MAX_IMPORT_FILE_BYTES,
                max_guarded_lines: MAX_IMPORT_GUARDED_LINES,
                guarded: guarded::Limits::default(),
            },
        )
        .map_err(|source| self.capture_error(path, source))?;
        // Import captures snapshots and guarded-edit fragments into one content set.
        // Its records are durable import evidence, not a compaction output: a source
        // history can retain any of them independently of the next file snapshot.
        // Store them as complete content so each import record is independently
        // readable across staged batches and restarts. Bounded reverse-delta chains
        // remain a repack-only physical-layout optimization.
        for captured in captured.content.into_values() {
            self.batch.put_verified(captured.borrowed())?;
        }
        self.edits.extend(captured.edits);
        Ok(())
    }

    /// The before-side value a seeded journal's parent view decides for a pointer-shaped
    /// file: `None` when the file is no pointer, or when the history agrees with how
    /// this import keeps pointers literally, so it is compared as any file is;
    /// `Some(None)` when the value was asked for. The parent view's value is the one a
    /// seeded history decided, whatever this import's policy would make of the
    /// pointer; an expansion it holds is recorded for later pointers to the object.
    fn inherited_before(
        &mut self,
        oid: gix::ObjectId,
        kind: FileKind,
        length: u64,
        path: &str,
    ) -> Result<Option<Option<FileValue>>, StagedImportError> {
        if !matches!(kind, FileKind::Regular | FileKind::Executable)
            || length > LFS_POINTER_MAX_BYTES as u64
        {
            return Ok(None);
        }
        let bytes = load_entry(self.git, oid, kind)?;
        let Some(pointer) = parse_lfs_pointer(&bytes) else {
            return Ok(None);
        };
        let Some(values) = self.parent_values else {
            self.needed.push(path.to_owned());
            return Ok(Some(None));
        };
        let inherited = values.get(path).copied().flatten().ok_or_else(|| {
            StagedImportError::Git(format!(
                "the parent view of Git commit {} has no file at {path}",
                self.commit
            ))
        })?;
        let literal = canonical_content(FileSnapshot {
            kind,
            bytes: &bytes,
        })
        .id();
        let kept_literally = inherited.kind == kind && inherited.content == literal;
        if self.settings.lfs.is_none() && kept_literally {
            return Ok(None);
        }
        if !kept_literally
            && pointer.extensions.is_empty()
            && self.settings.lfs.is_some()
            && let Some(journal) = self.journal
            && self.source.is_available(inherited.content)?
            && journal.lfs_object(&pointer.oid, pointer.size)?.is_none()
        {
            journal.record_lfs_object(
                &pointer.oid,
                pointer.size,
                LfsDecision::Expanded(inherited.content),
            )?;
        }
        Ok(Some(Some(inherited)))
    }

    /// A side of a transition, read whole when the comparison needs its bytes: to
    /// capture it (when no side is `streamed`) or to tell whether it is a Git LFS
    /// pointer (when the import expands them).
    fn side(
        &self,
        oid: gix::ObjectId,
        kind: FileKind,
        length: u64,
        streamed: bool,
    ) -> Result<Side, StagedImportError> {
        let may_be_pointer = self.settings.lfs.is_some()
            && matches!(kind, FileKind::Regular | FileKind::Executable)
            && length <= LFS_POINTER_MAX_BYTES as u64;
        let bytes = (!streamed || may_be_pointer)
            .then(|| load_entry(self.git, oid, kind))
            .transpose()?;
        let pointer = if may_be_pointer {
            bytes.as_deref().and_then(parse_lfs_pointer)
        } else {
            None
        };
        Ok(Side {
            oid,
            kind,
            length,
            bytes,
            pointer,
        })
    }

    /// Records a transition with a side past [`STREAMED_BLOB_BYTES`], or with a Git
    /// LFS pointer on a side, as one whole-file replacement. A long side streams
    /// rather than being held; a pointer stands for the object it names.
    fn record_whole_file(
        &mut self,
        before: Option<Side>,
        after: Option<Side>,
        path: &str,
    ) -> Result<(), StagedImportError> {
        let before = match before {
            None => None,
            Some(side) => match self.side_value(side, true, path)? {
                Some(value) => Some(value),
                // An object that could not be expanded: reported, and the commit fails.
                None => return Ok(()),
            },
        };
        self.record_whole_value(before, after, path)
    }

    /// [`Self::record_whole_file`] once the before side's value is known.
    fn record_whole_value(
        &mut self,
        before: Option<FileValue>,
        after: Option<Side>,
        path: &str,
    ) -> Result<(), StagedImportError> {
        let after = match after {
            None => None,
            Some(side) => match self.side_value(side, false, path)? {
                Some(value) => Some(value),
                None => return Ok(()),
            },
        };
        if let Some(record) = capture_whole_file(path, before, after)
            .map_err(|source| self.capture_error(path, source))?
        {
            self.edits.insert(record.id(), record);
        }
        Ok(())
    }

    /// The stored value of one side of a whole-file replacement: the object a pointer
    /// names, the canonical content of bytes read whole, or a long blob streamed.
    /// `None` when the side is a pointer whose object could not be expanded.
    fn side_value(
        &mut self,
        side: Side,
        before: bool,
        path: &str,
    ) -> Result<Option<FileValue>, StagedImportError> {
        if let Some(pointer) = &side.pointer {
            let bytes = side.bytes.as_deref().expect("a pointer was read whole");
            return self.lfs_value(pointer, bytes, side.kind, path);
        }
        match &side.bytes {
            Some(bytes) => self.stored_value(bytes, side.kind).map(Some),
            None => self
                .streamed_value(side.oid, side.kind, side.length, before)
                .map(Some),
        }
    }

    /// `bytes`, read whole, stored as a file of `kind` is: text canonicalized, the
    /// rest byte exact.
    fn stored_value(
        &mut self,
        bytes: &[u8],
        kind: FileKind,
    ) -> Result<FileValue, StagedImportError> {
        let content = canonical_content(FileSnapshot { kind, bytes });
        self.batch.put_verified(content.borrowed())?;
        Ok(FileValue {
            content: content.id(),
            kind,
        })
    }

    fn check_file_length(&self, path: &str, length: u64) -> Result<(), StagedImportError> {
        if length > self.settings.max_file_bytes {
            return Err(StagedImportError::FileTooLarge {
                commit: self.commit,
                path: path.to_owned(),
                length,
                limit: self.settings.max_file_bytes,
            });
        }
        Ok(())
    }

    /// The value a Git LFS pointer of `kind` imports as: the object it names, as the
    /// journal recorded it or freshly expanded; or, when the object is missing and
    /// that is allowed, the pointer itself. `None` when it is missing and that is not
    /// allowed: it is reported, and the commit fails once every side is compared.
    fn lfs_value(
        &mut self,
        pointer: &LfsPointer,
        bytes: &[u8],
        kind: FileKind,
        path: &str,
    ) -> Result<Option<FileValue>, StagedImportError> {
        let lfs = self
            .settings
            .lfs
            .as_ref()
            .expect("pointers are told apart only when the import expands them");
        if !pointer.extensions.is_empty() {
            // Never expanded, whatever the store holds, so nothing is recorded: the
            // journal's decision for the object is a plain pointer's to make.
            if lfs.allow_missing {
                return self.stored_value(bytes, kind).map(Some);
            }
            self.report_missing(pointer, path, MissingLfsReason::Extensions);
            return Ok(None);
        }
        let recorded = match self.journal {
            Some(journal) => journal.lfs_object(&pointer.oid, pointer.size)?,
            None => None,
        };
        let decision = match recorded {
            Some(LfsDecision::Expanded(content)) if self.source.is_available(content)? => {
                LfsDecision::Expanded(content)
            }
            Some(LfsDecision::Missing) => LfsDecision::Missing,
            _ => {
                self.check_file_length(path, pointer.size)?;
                let decision = match self.expand(lfs.resolver, pointer, path)? {
                    Ok(content) => LfsDecision::Expanded(content),
                    Err(_) if lfs.allow_missing => LfsDecision::Missing,
                    Err(reason) => {
                        self.report_missing(pointer, path, reason);
                        return Ok(None);
                    }
                };
                if let Some(journal) = self.journal {
                    journal.record_lfs_object(&pointer.oid, pointer.size, decision)?;
                }
                decision
            }
        };
        match decision {
            LfsDecision::Expanded(content) => Ok(Some(FileValue { content, kind })),
            LfsDecision::Missing => self.stored_value(bytes, kind).map(Some),
        }
    }

    /// Counts a pointer whose object was not expanded, and lists it while the report
    /// has room.
    fn report_missing(&mut self, pointer: &LfsPointer, path: &str, reason: MissingLfsReason) {
        let max_reports = self
            .settings
            .lfs
            .as_ref()
            .map_or(0, |lfs| lfs.max_missing_reports);
        self.missing_total += 1;
        if self.missing.len() < max_reports {
            self.missing.push(MissingLfsObject {
                oid: pointer.oid,
                size: pointer.size,
                path: path.to_owned(),
                commit: self.commit,
                reason,
            });
        }
    }

    /// Streams the object `pointer` names from `resolver` into the store, checked
    /// against the pointer's size and SHA-256, and returns the content it is stored
    /// as: canonicalized as any text is, so an expanded file is the value importing
    /// its bytes from Git would give. Binary and LF text take one pass; text with CRs
    /// takes a second, canonicalizing.
    fn expand(
        &self,
        resolver: &dyn BlobResolver,
        pointer: &LfsPointer,
        path: &str,
    ) -> Result<Result<ContentId, MissingLfsReason>, StagedImportError> {
        let request = LfsRequest {
            pointer,
            path,
            commit: self.commit,
        };
        let expected = StreamExpectation {
            length: Some(pointer.size),
            sha256: Some(pointer.oid),
        };
        let ResolvedBlob::Stream(reader) = resolver
            .resolve(&request)
            .map_err(|source| self.resolver_error(pointer, path, source))?
        else {
            return Ok(Err(MissingLfsReason::NotFound));
        };
        let mut reader = TrackedReader::new(reader);
        let mut capture = StreamingCapture::new(0);
        let sealed = self
            .store
            .seal_reader(&mut reader, expected, |bytes| capture.update(bytes))
            .map_err(|error| self.stream_error(pointer, path, &reader, error))?;
        let result = capture.finish();
        let canonical = ContentId::from_digest(result.digest);
        if result.kind == CaptureKind::Binary || canonical == sealed.id() {
            return Ok(Ok(sealed.store()?));
        }
        // Text with CR line endings: stored canonicalized, read again to make it.
        drop(sealed);
        let ResolvedBlob::Stream(reader) = resolver
            .resolve(&request)
            .map_err(|source| self.resolver_error(pointer, path, source))?
        else {
            return Err(self.resolver_error(
                pointer,
                path,
                "the object went missing between two reads of it".into(),
            ));
        };
        let mut reader = TrackedReader::new(reader);
        let mut checked = CheckedReader::new(&mut reader, expected);
        let mut writer = self.store.writer_for_length(result.bytes as u64);
        let mut line_endings = LineEndings::default();
        let mut scratch = vec![0_u8; STREAM_SCRATCH_BYTES];
        loop {
            let count = match checked.read(&mut scratch) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(self.stream_error(pointer, path, &reader, store_error(error)));
                }
            };
            let mut written = Ok(());
            line_endings.update(&scratch[..count], |canonical| {
                if written.is_ok() {
                    written = writer.write_all(canonical);
                }
            });
            written.map_err(write_error)?;
        }
        let mut written = Ok(());
        line_endings.finish(|canonical| {
            if written.is_ok() {
                written = writer.write_all(canonical);
            }
        });
        written.map_err(write_error)?;
        Ok(Ok(writer.finish(Some(canonical))?))
    }

    fn resolver_error(
        &self,
        pointer: &LfsPointer,
        path: &str,
        source: BlobResolverError,
    ) -> StagedImportError {
        StagedImportError::LfsResolver {
            oid: pointer.oid_hex(),
            path: path.to_owned(),
            commit: self.commit,
            source,
        }
    }

    /// A failed stream of the object `pointer` names, by what failed: the resolver's
    /// reader, the object not being what the pointer says, or the store.
    fn stream_error(
        &self,
        pointer: &LfsPointer,
        path: &str,
        reader: &TrackedReader<'_>,
        error: ContentStoreError,
    ) -> StagedImportError {
        if let Some(failure) = &reader.failure {
            return self.resolver_error(pointer, path, failure.to_string().into());
        }
        match error {
            ContentStoreError::LongerThanExpected { .. }
            | ContentStoreError::ShorterThanExpected { .. }
            | ContentStoreError::Sha256Mismatch { .. } => StagedImportError::LfsObjectInvalid {
                oid: pointer.oid_hex(),
                path: path.to_owned(),
                commit: self.commit,
                source: Box::new(error),
            },
            error => error.into(),
        }
    }

    /// The value of the blob `oid` as a file of `kind`, stored. A `before` side, which
    /// an earlier commit already stored, is looked up in the journal first. Otherwise
    /// the blob is hashed as it streams, and streamed again into the store when the
    /// store lacks it. Text is canonicalized as it passes, as capture does; a symlink
    /// stays byte exact.
    fn streamed_value(
        &self,
        oid: gix::ObjectId,
        kind: FileKind,
        length: u64,
        before: bool,
    ) -> Result<FileValue, StagedImportError> {
        if kind == FileKind::GitSubmodule {
            // The pinned commit id is the whole content; there is no blob to stream.
            let content = self.store.put(oid.as_bytes())?;
            return Ok(FileValue { content, kind });
        }
        let symlink = kind == FileKind::Symlink;
        if before
            && let Some(journal) = self.journal
            && let Some(content) = journal.blob_content(oid.as_bytes(), symlink)?
            && self.source.is_available(content)?
        {
            return Ok(FileValue { content, kind });
        }

        let (content, text, stored_length) = if symlink {
            let mut hasher = ContentId::hasher();
            stream_blob(self.git, oid, length, &mut |bytes| {
                hasher.update(bytes);
                Ok(())
            })?;
            (
                ContentId::from_digest(*hasher.finalize().as_bytes()),
                false,
                length,
            )
        } else {
            let mut capture = StreamingCapture::new(0);
            stream_blob(self.git, oid, length, &mut |bytes| {
                capture.update(bytes);
                Ok(())
            })?;
            let result = capture.finish();
            (
                ContentId::from_digest(result.digest),
                result.kind == CaptureKind::Text,
                result.bytes as u64,
            )
        };

        if !self.source.is_available(content)? {
            // Its stored length is known, so past the threshold it is cut into chunks
            // from the first byte rather than buffered up to the threshold.
            let mut writer = self.store.writer_for_length(stored_length);
            if text {
                let mut line_endings = LineEndings::default();
                stream_blob(self.git, oid, length, &mut |bytes| {
                    let mut written = Ok(());
                    line_endings.update(bytes, |canonical| {
                        if written.is_ok() {
                            written = writer.write_all(canonical).map_err(write_error);
                        }
                    });
                    written
                })?;
                let mut written = Ok(());
                line_endings.finish(|canonical| {
                    if written.is_ok() {
                        written = writer.write_all(canonical).map_err(write_error);
                    }
                });
                written?;
            } else {
                stream_blob(self.git, oid, length, &mut |bytes| {
                    writer.write_all(bytes).map_err(write_error)
                })?;
            }
            writer.finish(Some(content))?;
        }
        if let Some(journal) = self.journal {
            journal.record_blob_content(oid.as_bytes(), symlink, content)?;
        }
        Ok(FileValue { content, kind })
    }

    fn capture_error(&self, path: &str, source: EditCaptureError) -> StagedImportError {
        StagedImportError::EditCapture {
            commit: self.commit.to_string(),
            path: path.to_owned(),
            source,
        }
    }
}

/// A resolver's reader, remembering whether it failed, so a failed stream is told
/// apart from the store failing or the object being wrong.
struct TrackedReader<'r> {
    inner: Box<dyn io::Read + 'r>,
    failure: Option<io::Error>,
}

impl<'r> TrackedReader<'r> {
    fn new(inner: Box<dyn io::Read + 'r>) -> Self {
        Self {
            inner,
            failure: None,
        }
    }
}

impl io::Read for TrackedReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.inner.read(out).inspect_err(|error| {
            if error.kind() != io::ErrorKind::Interrupted {
                self.failure = Some(io::Error::new(error.kind(), error.to_string()));
            }
        })
    }
}

/// The store error an I/O error from a [`CheckedReader`] carries.
fn store_error(error: io::Error) -> ContentStoreError {
    match error.downcast::<ContentStoreError>() {
        Ok(error) => error,
        Err(error) => ContentStoreError::Io(error),
    }
}

fn directory_entries(
    git: &gix::Repository,
    oid: Option<gix::ObjectId>,
) -> Result<BTreeMap<String, Entry>, StagedImportError> {
    let Some(oid) = oid else {
        return Ok(BTreeMap::new());
    };
    let tree = git.find_tree(oid).map_err(git_error_local)?;
    let mut entries = BTreeMap::new();
    for entry in tree.iter() {
        let entry = entry.map_err(git_error_local)?;
        let name = entry
            .filename()
            .to_str()
            .map_err(|_| StagedImportError::InvalidUtf8("tree path"))?
            .to_owned();
        let mode = entry.mode();
        let kind = if mode.is_tree() {
            EntryKind::Tree
        } else if mode.is_commit() {
            EntryKind::File(FileKind::GitSubmodule)
        } else if mode.is_link() {
            EntryKind::File(FileKind::Symlink)
        } else if mode.is_executable() {
            EntryKind::File(FileKind::Executable)
        } else {
            EntryKind::File(FileKind::Regular)
        };
        entries.insert(
            name,
            Entry {
                oid: entry.id().detach(),
                kind,
            },
        );
    }
    Ok(entries)
}

fn blob_length(git: &gix::Repository, oid: gix::ObjectId) -> Result<u64, StagedImportError> {
    Ok(git.find_header(oid).map_err(git_error_local)?.size())
}

/// The length of an entry's Wheat content: a blob's, or the pinned commit id's for a
/// gitlink, whose commit is not an object of this repository.
fn entry_length(
    git: &gix::Repository,
    oid: gix::ObjectId,
    kind: FileKind,
) -> Result<u64, StagedImportError> {
    if kind == FileKind::GitSubmodule {
        return Ok(oid.as_bytes().len() as u64);
    }
    blob_length(git, oid)
}

/// An entry's Wheat content: a blob's bytes, or the pinned commit id for a gitlink.
fn load_entry(
    git: &gix::Repository,
    oid: gix::ObjectId,
    kind: FileKind,
) -> Result<Vec<u8>, StagedImportError> {
    if kind == FileKind::GitSubmodule {
        return Ok(oid.as_bytes().to_vec());
    }
    load_blob(git, oid)
}

fn load_blob(git: &gix::Repository, oid: gix::ObjectId) -> Result<Vec<u8>, StagedImportError> {
    let blob = git
        .find_object(oid)
        .map_err(git_error_local)?
        .try_into_blob()
        .map_err(git_error_local)?;
    Ok(blob.data.clone())
}

/// A [`wheat_store::ContentWriter`] failure as the store error it carries.
fn write_error(error: io::Error) -> StagedImportError {
    match error.downcast::<ContentStoreError>() {
        Ok(error) => error.into(),
        Err(error) => ContentStoreError::from(error).into(),
    }
}

/// Passes the blob `oid`, which is `length` bytes, to `out` a piece at a time, read from
/// `git cat-file`. A blob of another length is refused once that shows, and a failure
/// of `out` stops the read.
fn stream_blob(
    git: &gix::Repository,
    oid: gix::ObjectId,
    length: u64,
    out: &mut dyn FnMut(&[u8]) -> Result<(), StagedImportError>,
) -> Result<(), StagedImportError> {
    let failed =
        |message: String| StagedImportError::Git(format!("git cat-file blob {oid}: {message}"));
    let io_failed = |operation: &str, error| {
        StagedImportError::from(crate::GitSourceIo::new(
            format!("{operation} git cat-file blob {oid}"),
            error,
        ))
    };
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git.git_dir())
        .args(["cat-file", "blob"])
        .arg(oid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| io_failed("spawn", error))?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut scratch = vec![0_u8; STREAM_SCRATCH_BYTES];
    let mut read = 0_u64;
    let streamed = loop {
        let count = match stdout.read(&mut scratch) {
            Ok(0) => break Ok(()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => break Err(io_failed("read stdout from", error)),
        };
        read = read.saturating_add(count as u64);
        if read > length {
            break Err(failed(format!("more than its {length} bytes")));
        }
        if let Err(error) = out(&scratch[..count]) {
            break Err(error);
        }
    };
    drop(stdout);
    if streamed.is_err() {
        // The reader stopped early; don't wait on a writer blocked on a full pipe.
        let _ = child.kill();
    }
    let output = child.wait_with_output();
    // Reap the child even when the stream failed, but report that first error
    // rather than a secondary failure during cleanup.
    streamed?;
    let output = output.map_err(|error| io_failed("collect output from", error))?;
    if !output.status.success() {
        return Err(failed(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if read != length {
        return Err(failed(format!("{read} bytes, not {length}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // nextest isolates the process-wide descriptor limit and temporary files.
    #[cfg(target_os = "linux")]
    #[test]
    fn cat_file_spawn_preserves_descriptor_exhaustion() {
        let root = tempfile::tempdir().unwrap();
        let git = gix::init(root.path()).unwrap();
        let oid = git.write_blob(b"blob").unwrap().detach();

        let mut original = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: the pointers refer to initialized limits in live storage.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut original) },
            0
        );
        let low = libc::rlimit {
            rlim_cur: 64.min(original.rlim_cur),
            ..original
        };
        // SAFETY: only lower the soft limit.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);
        let mut held = Vec::new();
        loop {
            match std::fs::File::open("/dev/null") {
                Ok(file) => held.push(file),
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                    break;
                }
            }
        }
        let error = stream_blob(&git, oid, 4, &mut |_| Ok(())).unwrap_err();
        drop(held);
        // SAFETY: restore the original soft limit; the hard bound is unchanged.
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &original) },
            0
        );
        assert!(
            matches!(error, StagedImportError::GitSourceIo(ref io) if io.source.raw_os_error() == Some(libc::EMFILE)),
            "{error:?}"
        );
        let mut bytes = Vec::new();
        stream_blob(&git, oid, 4, &mut |piece| {
            bytes.extend_from_slice(piece);
            Ok(())
        })
        .unwrap();
        assert_eq!(bytes, b"blob");
    }

    // With SIGCHLD ignored, Linux reaps the child without a waitable status.
    // Like the descriptor-limit test, this runs in its own nextest process.
    #[cfg(target_os = "linux")]
    #[test]
    fn cat_file_wait_preserves_lost_child_status() {
        let root = tempfile::tempdir().unwrap();
        let git = gix::init(root.path()).unwrap();
        let oid = git.write_blob(b"blob").unwrap().detach();

        // SAFETY: SIG_IGN is a valid disposition for SIGCHLD.
        let previous = unsafe { libc::signal(libc::SIGCHLD, libc::SIG_IGN) };
        assert_ne!(previous, libc::SIG_ERR);
        let error = stream_blob(&git, oid, 4, &mut |_| Ok(())).unwrap_err();
        let sink_error = stream_blob(&git, oid, 4, &mut |_| {
            Err(StagedImportError::InvalidUtf8("test sink"))
        })
        .unwrap_err();
        // SAFETY: `previous` is the valid disposition returned above.
        assert_ne!(
            unsafe { libc::signal(libc::SIGCHLD, previous) },
            libc::SIG_ERR
        );

        assert!(
            matches!(error, StagedImportError::GitSourceIo(ref io) if io.source.raw_os_error() == Some(libc::ECHILD)),
            "{error:?}"
        );
        assert!(
            matches!(sink_error, StagedImportError::InvalidUtf8("test sink")),
            "{sink_error:?}"
        );
    }

    fn whole_file_capture(text: &[u8]) -> bool {
        let captured = capture_edit_with_limits(
            "file",
            Some(FileSnapshot {
                kind: FileKind::Regular,
                bytes: b"before\n",
            }),
            Some(FileSnapshot {
                kind: FileKind::Regular,
                bytes: text,
            }),
            None,
            CaptureLimits {
                max_file_bytes: MAX_IMPORT_FILE_BYTES,
                max_guarded_lines: MAX_IMPORT_GUARDED_LINES,
                guarded: guarded::Limits::default(),
            },
        )
        .unwrap();
        captured
            .edits
            .values()
            .all(|edit| matches!(edit.operation, wheat_core::EditOperation::ExactFile { .. }))
    }

    /// `length` bytes of text: one long line, then as many CRLF lines as a guarded
    /// side may have, which is what canonicalizing shrinks the most.
    fn crlf_text(length: usize) -> Vec<u8> {
        let mut text = vec![b'x'; length - 2 * MAX_IMPORT_GUARDED_LINES];
        text.extend(b"\r\n".repeat(MAX_IMPORT_GUARDED_LINES));
        text
    }

    #[test]
    fn a_streamed_side_is_one_capture_records_whole() {
        let streamed = usize::try_from(STREAMED_BLOB_BYTES).unwrap();
        assert!(whole_file_capture(&crlf_text(streamed + 1)));
        // The bound is tight: a byte shorter and the text is guarded.
        assert!(!whole_file_capture(&crlf_text(streamed)));
    }
}
