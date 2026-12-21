//! Versioned, bounded terminal outcomes for human and automated callers.

use std::{
    fmt,
    io::{Read, Write as _},
    process::ExitCode,
};

use anyhow::Error;
use serde::Serialize;
use serde_json::{Value, json};
use wheat_core::RepositoryError;
use wheat_git::{
    AtomicImportError, FinalizeImportError, ImportError, StagedImportError, bridge::BridgeError,
    export::ExportError, pull::PullError, push::PushError,
};
use wheat_store::{
    ContentStoreError, ObjectStoreError, PublicationError, RepositoryMutationError,
    RepositoryPublicationError, RepositoryRewriteError,
};

use wheat_client::outcome::{CliFailure, MAX_OUTPUT_BYTES, OutputFormat, Success};
use wheat_client::workspace_files::WorkspaceFileError;

const MAX_ERROR_MESSAGE_BYTES: usize = 64 * 1024;
const FORMAT: &str = "wheat-command-result";
const VERSION: u32 = 1;

#[derive(Clone, Copy)]
struct Classification {
    category: &'static str,
    code: &'static str,
    retryable: bool,
    exit: u8,
}

#[derive(Serialize)]
struct SuccessEnvelope<'a> {
    format: &'static str,
    version: u32,
    ok: bool,
    command: &'a str,
    result: &'a Value,
}

#[derive(Serialize)]
struct ErrorEnvelope<'a> {
    format: &'static str,
    version: u32,
    ok: bool,
    command: &'a str,
    error: ErrorBody<'a>,
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    category: &'static str,
    code: &'static str,
    retryable: bool,
    message: &'a str,
}

pub(crate) fn emit_success(format: OutputFormat, success: Success) -> ExitCode {
    if let Some(stream) = success.stream {
        return match format {
            OutputFormat::Human => stream_human(success.command, stream),
            OutputFormat::Json => stream_json(success.command, &success.result, stream),
        };
    }
    if format == OutputFormat::Human {
        if success.human.len() > MAX_OUTPUT_BYTES {
            return emit_error(
                format,
                success.command,
                &CliFailure::LimitExceeded("command output exceeds the output limit".into()).into(),
            );
        }
        return commit_stdout(format, &success.human);
    }
    let envelope = SuccessEnvelope {
        format: FORMAT,
        version: VERSION,
        ok: true,
        command: success.command,
        result: &success.result,
    };
    match render_json(&envelope) {
        Ok(bytes) => commit_stdout(format, &bytes),
        Err(error) => emit_error(OutputFormat::Json, success.command, &error),
    }
}

pub(crate) fn emit_error(format: OutputFormat, command: &str, error: &Error) -> ExitCode {
    let classification = classify(error);
    let message = bounded_message(error);
    if format == OutputFormat::Human {
        write_stderr(format_args!("error: {message}\n"));
    } else {
        let envelope = ErrorEnvelope {
            format: FORMAT,
            version: VERSION,
            ok: false,
            command,
            error: ErrorBody {
                category: classification.category,
                code: classification.code,
                retryable: classification.retryable,
                message: &message,
            },
        };
        return match render_json(&envelope) {
            Ok(bytes) => commit_error_json(&bytes, classification.exit),
            Err(render_error) => {
                write_stderr(format_args!(
                    "error: cannot render structured Wheat error: {render_error}\n"
                ));
                ExitCode::from(1)
            }
        };
    }
    ExitCode::from(classification.exit)
}

pub(crate) fn require_supported_platform() -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(CliFailure::UnsupportedPlatform.into())
    }
}

pub(crate) fn requested_format(args: &[std::ffi::OsString]) -> OutputFormat {
    let mut requested = OutputFormat::Human;
    let mut index = 1;
    while index < args.len() {
        let value = &args[index];
        if value == "--" {
            break;
        }
        if value == "--format=json" {
            requested = OutputFormat::Json;
        } else if value == "--format=human" {
            requested = OutputFormat::Human;
        } else if value == "--format"
            && let Some(next) = args.get(index + 1).and_then(|value| value.to_str())
        {
            match next {
                "json" => requested = OutputFormat::Json,
                "human" => requested = OutputFormat::Human,
                value if !value.starts_with('-') => {}
                _ => {
                    index += 1;
                    continue;
                }
            }
            index += 1;
        }
        index += 1;
    }
    requested
}

pub(crate) fn clap_error(format: OutputFormat, error: clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    if error.kind() == ErrorKind::DisplayVersion && format == OutputFormat::Json {
        let success = Success::new(
            "version",
            json!({ "version": env!("CARGO_PKG_VERSION") }),
            Vec::new(),
        )
        .expect("version is JSON serializable");
        return emit_success(format, success);
    }
    if matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        if format == OutputFormat::Human {
            return commit_stdout(format, error.to_string().as_bytes());
        }
        let success = Success::new("help", json!({ "text": error.to_string() }), Vec::new())
            .expect("help text is JSON serializable");
        return emit_success(format, success);
    }
    let message = bounded_text(error.to_string());
    if format == OutputFormat::Human {
        write_stderr(format_args!("{message}"));
        return ExitCode::from(2);
    }
    let envelope = ErrorEnvelope {
        format: FORMAT,
        version: VERSION,
        ok: false,
        command: "parse",
        error: ErrorBody {
            category: "usage",
            code: "invalid_arguments",
            retryable: false,
            message: &message,
        },
    };
    match render_json(&envelope) {
        Ok(bytes) => commit_error_json(&bytes, 2),
        Err(render_error) => {
            write_stderr(format_args!(
                "error: cannot render structured Wheat error: {render_error}\n"
            ));
            ExitCode::from(1)
        }
    }
}

fn render_json(value: &impl Serialize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    if bytes.len() >= MAX_OUTPUT_BYTES {
        return Err(CliFailure::limit(
            "structured output exceeds the output limit",
        ));
    }
    bytes.push(b'\n');
    Ok(bytes)
}

/// Exit status when the reader closes stdout early (`wheat … | head`): the status of
/// a process killed by SIGPIPE (128 + 13). Rust ignores SIGPIPE, so the write fails
/// with `BrokenPipe` instead, and Wheat exits the same way, without a message.
const BROKEN_PIPE_EXIT: u8 = 141;

/// Writes `bytes` to stdout and flushes, so a closed reader is seen here, not at exit.
fn write_stdout(bytes: &[u8]) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()
}

/// Writes a diagnostic to stderr. A failure is ignored: stderr is where it would be
/// reported, and a closed stderr must not panic the way `eprintln!` does.
pub(crate) fn write_stderr(text: fmt::Arguments<'_>) {
    let _ = std::io::stderr().lock().write_fmt(text);
}

/// Writes a JSON error envelope and returns `exit`, or [`BROKEN_PIPE_EXIT`] when the
/// reader is gone. Any other write failure has nowhere to be reported.
fn commit_error_json(bytes: &[u8], exit: u8) -> ExitCode {
    match write_stdout(bytes) {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            ExitCode::from(BROKEN_PIPE_EXIT)
        }
        _ => ExitCode::from(exit),
    }
}

fn commit_stdout(format: OutputFormat, bytes: &[u8]) -> ExitCode {
    written(format, write_stdout(bytes))
}

/// The bytes read through stdout's buffer at a time while streaming.
const STREAM_SCRATCH_BYTES: usize = 64 * 1024;

/// The content bytes one part of a streamed JSON result carries: 4 MiB as base64, so
/// a part line stays under the output limit.
const STREAM_PART_BYTES: usize = 3 * 1024 * 1024;

/// The first line of a streamed JSON result.
const STREAM_FORMAT: &str = "wheat-command-stream";
const STREAM_VERSION: u32 = 1;

#[derive(Serialize)]
struct StreamHeader<'a> {
    format: &'static str,
    version: u32,
    command: &'a str,
    result: &'a Value,
}

#[derive(Serialize)]
struct StreamPart<'a> {
    part: u64,
    base64: &'a str,
}

#[derive(Serialize)]
struct StreamEnd {
    ok: bool,
    parts: u64,
}

enum StreamFailure {
    Read(std::io::Error),
    Write(std::io::Error),
}

/// Copies everything `stream` reads to `out`.
fn copy_stream(stream: &mut dyn Read, out: &mut impl std::io::Write) -> Result<(), StreamFailure> {
    let mut scratch = vec![0_u8; STREAM_SCRATCH_BYTES];
    loop {
        let read = match stream.read(&mut scratch) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(StreamFailure::Read(error)),
        };
        out.write_all(&scratch[..read])
            .map_err(StreamFailure::Write)?;
    }
}

/// Copies `stream` to stdout. A read failure after some output is reported on stderr
/// like any failure; what was written stays written.
fn stream_human(command: &str, mut stream: Box<dyn Read>) -> ExitCode {
    let format = OutputFormat::Human;
    let mut stdout = std::io::stdout().lock();
    match copy_stream(&mut stream, &mut stdout) {
        Ok(()) => written(format, stdout.flush()),
        Err(StreamFailure::Read(error)) => {
            let _ = stdout.flush();
            emit_error(format, command, &read_failure(error))
        }
        Err(StreamFailure::Write(error)) => written(format, Err(error)),
    }
}

/// Writes a streamed JSON result: see [`write_parts`]. A read failure ends it with
/// the error envelope [`emit_error`] writes, as its own line.
fn stream_json(command: &str, result: &Value, mut stream: Box<dyn Read>) -> ExitCode {
    let format = OutputFormat::Json;
    let mut stdout = std::io::stdout().lock();
    match write_parts(command, result, &mut stream, &mut stdout) {
        Ok(()) => written(format, stdout.flush()),
        Err(StreamFailure::Read(error)) => {
            let _ = stdout.flush();
            drop(stdout);
            emit_error(format, command, &read_failure(error))
        }
        Err(StreamFailure::Write(error)) => written(format, Err(error)),
    }
}

/// Writes JSON lines to `out`: a [`StreamHeader`] with `result`, a [`StreamPart`] per
/// [`STREAM_PART_BYTES`] of what `stream` reads, as base64, and a [`StreamEnd`] once
/// it is all read. A part is read whole before its line is written, so a read
/// failure leaves only complete lines behind it.
fn write_parts(
    command: &str,
    result: &Value,
    stream: &mut dyn Read,
    out: &mut impl std::io::Write,
) -> Result<(), StreamFailure> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let header = StreamHeader {
        format: STREAM_FORMAT,
        version: STREAM_VERSION,
        command,
        result,
    };
    write_line(out, &header)?;
    let mut content = vec![0_u8; STREAM_PART_BYTES];
    let mut encoded = String::with_capacity(STREAM_PART_BYTES / 3 * 4);
    let mut parts = 0;
    loop {
        let filled = fill(stream, &mut content).map_err(StreamFailure::Read)?;
        if filled == 0 {
            break;
        }
        encoded.clear();
        STANDARD.encode_string(&content[..filled], &mut encoded);
        let part = StreamPart {
            part: parts,
            base64: &encoded,
        };
        write_line(out, &part)?;
        parts += 1;
        if filled < content.len() {
            break;
        }
    }
    write_line(out, &StreamEnd { ok: true, parts })
}

fn write_line(out: &mut impl std::io::Write, line: &impl Serialize) -> Result<(), StreamFailure> {
    serde_json::to_writer(&mut *out, line).map_err(|error| StreamFailure::Write(error.into()))?;
    out.write_all(b"\n").map_err(StreamFailure::Write)
}

/// Reads into `buffer` until it is full or `stream` ends, and returns how much it read.
fn fill(stream: &mut dyn Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match stream.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// A stream's read failure as the error it carries, so a content store failure
/// classifies as one rather than as I/O.
fn read_failure(error: std::io::Error) -> Error {
    match error.downcast::<ContentStoreError>() {
        Ok(content) => content.into(),
        Err(error) => error.into(),
    }
}

/// The exit status for writing command output with `result`.
fn written(format: OutputFormat, result: std::io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            ExitCode::from(BROKEN_PIPE_EXIT)
        }
        Err(error) => {
            if format == OutputFormat::Human {
                write_stderr(format_args!(
                    "error: cannot write command output: {error}\n"
                ));
            }
            ExitCode::from(1)
        }
    }
}

fn bounded_message(error: &Error) -> String {
    bounded_text(redact_urls(&format!("{error:#}")))
}

fn redact_urls(message: &str) -> String {
    let mut redacted = String::with_capacity(message.len());
    let mut remaining = message;
    while let Some(offset) = remaining
        .find("https://")
        .or_else(|| remaining.find("http://"))
    {
        redacted.push_str(&remaining[..offset]);
        let tail = &remaining[offset..];
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let (url, rest) = tail.split_at(end);
        let scheme_end = url.find("://").expect("matched URL scheme") + 3;
        redacted.push_str(&url[..scheme_end]);
        let authority_end = url[scheme_end..]
            .find(['/', '?', '#'])
            .map_or(url.len(), |index| scheme_end + index);
        let authority = &url[scheme_end..authority_end];
        if authority.contains('@') {
            redacted.push_str("[redacted]@");
            redacted.push_str(authority.rsplit_once('@').expect("contains @").1);
        } else {
            redacted.push_str(authority);
        }
        let suffix = &url[authority_end..];
        let sensitive_end = suffix.find('#').unwrap_or(suffix.len());
        if let Some(query) = suffix[..sensitive_end].find('?') {
            redacted.push_str(&suffix[..query]);
            redacted.push_str("?[redacted]");
            redacted.push_str(&suffix[sensitive_end..]);
        } else {
            redacted.push_str(suffix);
        }
        remaining = rest;
    }
    redacted.push_str(remaining);
    redacted
}

fn bounded_text(message: String) -> String {
    if message.len() <= MAX_ERROR_MESSAGE_BYTES {
        return message;
    }
    let mut end = MAX_ERROR_MESSAGE_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = message[..end].to_owned();
    bounded.push_str(" [diagnostic truncated]");
    bounded
}

/// The error a transparent [`RepositoryMutationError`] wraps, or `cause` itself.
///
/// A transparent variant forwards `source()` to its inner error's source, so the
/// inner error never appears in an [`Error::chain`] on its own.
fn unwrap_mutation<'a>(
    cause: &'a (dyn std::error::Error + 'static),
) -> &'a (dyn std::error::Error + 'static) {
    let Some(mutation) = cause.downcast_ref::<RepositoryMutationError>() else {
        return cause;
    };
    match mutation {
        RepositoryMutationError::Publication(inner) => inner,
        RepositoryMutationError::Model(inner) => inner,
        RepositoryMutationError::Revisions(inner) => inner,
        RepositoryMutationError::Changes(inner) => inner,
        RepositoryMutationError::Applications(inner) => inner,
        RepositoryMutationError::Collections(inner) => inner,
        RepositoryMutationError::ContentMap(inner) => inner,
        RepositoryMutationError::History(inner) => inner,
        RepositoryMutationError::ViewLineage(inner) => inner,
        RepositoryMutationError::Trees(inner) => inner,
        RepositoryMutationError::Objects(inner) => inner,
        RepositoryMutationError::Commit(inner) => inner,
        RepositoryMutationError::Stale { .. }
        | RepositoryMutationError::FrontierDependencies
        | RepositoryMutationError::NoFrontiers
        | RepositoryMutationError::RevisionsDoNotCombine { .. }
        | RepositoryMutationError::TooManyRevisions { .. }
        | RepositoryMutationError::NothingToAppend
        | RepositoryMutationError::AppendedChain(_)
        | RepositoryMutationError::LabelMoved { .. } => cause,
    }
}

/// The [`RepositoryError`] behind `error`, including one a mutation wraps.
pub(crate) fn repository_error(error: &Error) -> Option<&RepositoryError> {
    error
        .chain()
        .find_map(|cause| unwrap_mutation(cause).downcast_ref::<RepositoryError>())
}

fn classify(error: &Error) -> Classification {
    for cause in error.chain() {
        let cause = unwrap_mutation(cause);
        if let Some(failure) = cause.downcast_ref::<CliFailure>() {
            return match failure {
                CliFailure::UnsupportedPlatform => {
                    class("platform", "unsupported_platform", false, 7)
                }
                CliFailure::InvalidInput(_) => class("input", "invalid_input", false, 2),
                CliFailure::StaleState(_) => class("state", "stale_state", true, 3),
                CliFailure::Conflict(_) => class("conflict", "unresolved_conflict", false, 4),
                CliFailure::LimitExceeded(_) => class("limit", "limit_exceeded", false, 5),
                CliFailure::CorruptState(_) => class("integrity", "corrupt_state", false, 6),
                CliFailure::TransportFailure(_) => class("transport", "transport_failure", true, 8),
                CliFailure::RemoteUnavailable(_) => {
                    class("transport", "remote_unavailable", true, 8)
                }
                CliFailure::EditsWouldMove(_) => class("input", "edits_would_move", false, 2),
                CliFailure::DotGitPaths(_) => class("input", "dot_git_paths", false, 2),
                CliFailure::LabelMoveRefused(_) => class("input", "label_move_refused", false, 2),
            };
        }
        if let Some(import) = cause.downcast_ref::<ImportError>() {
            return match import {
                ImportError::LimitExceeded { .. } => class("limit", "limit_exceeded", false, 5),
                ImportError::InvalidUtf8(_) => class("input", "invalid_git_import", false, 2),
                ImportError::CommitCycle => class("integrity", "corrupt_git_history", false, 6),
                ImportError::Git(_) => class("input", "invalid_git_repository", false, 2),
                ImportError::GitSourceIo(_) => class("io", "git_source_io", true, 8),
                ImportError::Content(_) | ImportError::EditCapture(_) | ImportError::Wheat(_) => {
                    continue;
                }
            };
        }
        if let Some(import) = cause.downcast_ref::<AtomicImportError>() {
            return match import {
                AtomicImportError::MissingParent => {
                    class("input", "invalid_import_destination", false, 2)
                }
                AtomicImportError::DestinationExists(_) => {
                    class("input", "import_destination_exists", false, 2)
                }
                AtomicImportError::AlreadyLocked(_) => class("state", "import_locked", true, 3),
                AtomicImportError::Validation(_) => {
                    class("integrity", "corrupt_repository", false, 6)
                }
                AtomicImportError::Io(_)
                | AtomicImportError::Stage(_)
                | AtomicImportError::Finalize(_)
                | AtomicImportError::Store(_) => continue,
            };
        }
        if let Some(import) = cause.downcast_ref::<StagedImportError>() {
            return match import {
                StagedImportError::InvalidMapping(_, _) => {
                    class("integrity", "corrupt_import_mapping", false, 6)
                }
                StagedImportError::InvalidUtf8(_) => class("input", "invalid_git_import", false, 2),
                StagedImportError::Git(_) => class("input", "invalid_git_repository", false, 2),
                StagedImportError::GitSourceIo(_) => class("io", "git_source_io", true, 8),
                StagedImportError::TooManyRefs { .. } | StagedImportError::FileTooLarge { .. } => {
                    class("limit", "limit_exceeded", false, 5)
                }
                StagedImportError::MissingLfsObjects { .. } => {
                    class("input", "missing_lfs_objects", false, 2)
                }
                StagedImportError::LfsResolver { .. } => {
                    class("transport", "lfs_resolver_failure", true, 8)
                }
                StagedImportError::LfsObjectInvalid { .. } => {
                    class("integrity", "corrupt_lfs_object", false, 6)
                }
                StagedImportError::UnfinishedSeed { .. } => {
                    class("state", "unfinished_import_seed", false, 3)
                }
                // Transparent: the store's error is not in the cause chain.
                StagedImportError::Object(object) => classify_object(object),
                StagedImportError::Journal(_)
                | StagedImportError::Content(_)
                | StagedImportError::EditCapture { .. }
                | StagedImportError::Writer(_) => continue,
            };
        }
        if let Some(FinalizeImportError::GitSourceIo(_)) =
            cause.downcast_ref::<FinalizeImportError>()
        {
            return class("io", "git_source_io", true, 8);
        }
        if let Some(export) = cause.downcast_ref::<ExportError>() {
            return match export {
                ExportError::ConflictedView(_) => {
                    class("conflict", "unresolved_conflict", false, 4)
                }
                ExportError::LimitExceeded { .. } => class("limit", "limit_exceeded", false, 5),
                ExportError::MissingAnchor(_) | ExportError::UnmatchedAnchor(_) => {
                    class("state", "git_anchor_mismatch", true, 3)
                }
                ExportError::Disconnected { .. } => {
                    class("input", "disconnected_history", false, 2)
                }
                ExportError::Cycle(_)
                | ExportError::InconsistentApplication { .. }
                | ExportError::UnknownChange(_) => {
                    class("integrity", "corrupt_repository", false, 6)
                }
                ExportError::Git(_) => class("io", "git_projection_io", true, 8),
                ExportError::InvalidSubmodule { .. } => {
                    class("input", "invalid_submodule_entry", false, 2)
                }
                ExportError::Repository(_)
                | ExportError::ApplicationMap(_)
                | ExportError::ChangeMap(_)
                | ExportError::ConflictSet(_)
                | ExportError::ProjectedCommits(_)
                | ExportError::Tree(_)
                | ExportError::Content(_) => continue,
            };
        }
        if let Some(bridge) = cause.downcast_ref::<BridgeError>() {
            return match bridge {
                // Retrying changes nothing: the remote holds commits this repository
                // lacks until a pull brings them in.
                BridgeError::UnknownRemoteTip { .. } => {
                    class("state", "git_remote_diverged", false, 3)
                }
                BridgeError::Rejected(_) => class("state", "git_projection_rejected", true, 3),
                BridgeError::TagCommitNotOnRemoteBranch { .. } => {
                    class("state", "tag_commit_not_on_remote_branch", false, 3)
                }
                BridgeError::TagExists { .. } => class("state", "tag_exists", false, 3),
                BridgeError::EmptyProjection => class("input", "empty_projection", false, 2),
                BridgeError::Initialize { .. } | BridgeError::Lock { .. } => {
                    class("io", "git_projection_io", true, 8)
                }
                BridgeError::Export(_) | BridgeError::Push(_) => continue,
            };
        }
        if let Some(pull) = cause.downcast_ref::<PullError>() {
            return match pull {
                PullError::RemoteBranchAbsent { .. } => {
                    class("input", "remote_branch_absent", false, 2)
                }
                PullError::NoCommonCommit { .. } => {
                    class("input", "disconnected_history", false, 2)
                }
                PullError::TooManyCommits { .. } => class("limit", "limit_exceeded", false, 5),
                PullError::KnownCommitOffPath { .. } => {
                    class("state", "git_history_off_path", false, 3)
                }
                PullError::Git { .. } => class("io", "git_projection_io", true, 8),
                PullError::Bridge(_)
                | PullError::Transport(_)
                | PullError::Import(_)
                | PullError::ProjectedCommits(_)
                | PullError::Repository(_)
                | PullError::RevisionMap(_)
                | PullError::ApplicationMap(_) => continue,
            };
        }
        if let Some(push) = cause.downcast_ref::<PushError>() {
            return match push {
                PushError::InvalidDestination(_)
                | PushError::InvalidTag(_)
                | PushError::InvalidSource(_)
                | PushError::InvalidProjection(_) => {
                    class("input", "invalid_git_projection", false, 2)
                }
                PushError::TooManyRemoteBranches { .. } => {
                    class("limit", "too_many_remote_branches", false, 5)
                }
                PushError::Spawn { .. } | PushError::Capture { .. } => {
                    class("transport", "git_transport_failure", true, 8)
                }
                PushError::GitFailed { .. } => class("state", "git_rejected", true, 3),
                PushError::InvalidRemoteOutput(_) => {
                    class("transport", "invalid_git_response", false, 8)
                }
            };
        }
        if let Some(publication) = cause.downcast_ref::<PublicationError>() {
            return match publication {
                PublicationError::Stale { .. } => {
                    class("state", "repository_head_changed", true, 3)
                }
                PublicationError::Missing
                | PublicationError::CorruptHead
                | PublicationError::Encode(_)
                | PublicationError::InvalidGeneration => {
                    class("integrity", "corrupt_repository", false, 6)
                }
                PublicationError::Io(_) => class("io", "io_failure", true, 8),
            };
        }
        match cause.downcast_ref::<RepositoryMutationError>() {
            Some(RepositoryMutationError::Stale { .. }) => {
                return class("state", "repository_head_changed", true, 3);
            }
            Some(RepositoryMutationError::LabelMoved { .. }) => {
                return class("state", "label_moved", true, 3);
            }
            _ => {}
        }
        if let Some(rewrite) = cause.downcast_ref::<RepositoryRewriteError>() {
            return match rewrite {
                RepositoryRewriteError::StaleSelection => {
                    class("state", "stale_rewrite_selection", true, 3)
                }
                RepositoryRewriteError::MovesAnnotatedLabel(_) => {
                    class("input", "moves_annotated_label", false, 2)
                }
                RepositoryRewriteError::InvalidBoundary
                | RepositoryRewriteError::MissingMetadata
                | RepositoryRewriteError::SemanticDrift
                | RepositoryRewriteError::MissingProducedView
                | RepositoryRewriteError::UnknownAuthorityRoot => {
                    class("integrity", "invalid_repository_rewrite", false, 6)
                }
                _ => continue,
            };
        }
        if let Some(repository) = cause.downcast_ref::<RepositoryError>() {
            return match repository {
                RepositoryError::StaleRevision(_) => class("state", "stale_revision", true, 3),
                RepositoryError::NotConflicted(_)
                | RepositoryError::InvalidConflictResolution
                | RepositoryError::UnresolvedConflictPaths(_) => {
                    class("input", "invalid_conflict_resolution", false, 2)
                }
                RepositoryError::InvalidRepositoryState(_) => {
                    class("integrity", "corrupt_repository", false, 6)
                }
                RepositoryError::InvalidEdits(_) => class("input", "edits_do_not_apply", false, 2),
                _ => class("input", "invalid_repository_operation", false, 2),
            };
        }
        if let Some(content) = cause.downcast_ref::<ContentStoreError>() {
            return match content {
                ContentStoreError::TooLarge { .. } => class("limit", "content_too_large", false, 5),
                ContentStoreError::Missing(_) => class("integrity", "missing_content", false, 6),
                ContentStoreError::Changed { .. } => class("state", "content_changed", true, 3),
                ContentStoreError::Corrupt { .. }
                | ContentStoreError::InvalidFormat { .. }
                | ContentStoreError::DeltaResolution { .. }
                | ContentStoreError::LongerThanExpected { .. }
                | ContentStoreError::ShorterThanExpected { .. }
                | ContentStoreError::Sha256Mismatch { .. } => {
                    class("integrity", "corrupt_content", false, 6)
                }
                ContentStoreError::DeltaChainTooDeep { .. } => {
                    class("integrity", "delta_chain_too_deep", false, 6)
                }
                ContentStoreError::Io(_) => class("io", "io_failure", true, 8),
            };
        }
        if let Some(object) = cause.downcast_ref::<ObjectStoreError>() {
            return classify_object(object);
        }
        if let Some(workspace) = cause.downcast_ref::<WorkspaceFileError>() {
            return match workspace {
                WorkspaceFileError::InvalidPath
                | WorkspaceFileError::IntermediateSymlink
                | WorkspaceFileError::AncestorNotDirectory
                | WorkspaceFileError::LeafIsDirectory
                | WorkspaceFileError::UnsupportedFileType => {
                    class("input", "invalid_workspace_path", false, 2)
                }
                WorkspaceFileError::TooLarge { .. } => {
                    class("limit", "workspace_file_too_large", false, 5)
                }
                WorkspaceFileError::Io(_) => class("io", "io_failure", true, 8),
            };
        }
        if let Some(publication) = cause.downcast_ref::<RepositoryPublicationError>() {
            return match publication {
                RepositoryPublicationError::MissingContent(_) => {
                    class("integrity", "missing_content", false, 6)
                }
                RepositoryPublicationError::MissingObject(_) => {
                    class("integrity", "missing_object", false, 6)
                }
                RepositoryPublicationError::InvalidReferences(_) => {
                    class("integrity", "corrupt_repository", false, 6)
                }
                RepositoryPublicationError::OverBudget { .. } => {
                    class("limit", "validation_budget_exceeded", false, 5)
                }
                _ => continue,
            };
        }
        if cause.downcast_ref::<std::io::Error>().is_some() {
            return class("io", "io_failure", true, 8);
        }
    }
    class("internal", "unexpected_failure", false, 1)
}

const fn classify_object(object: &ObjectStoreError) -> Classification {
    match object {
        ObjectStoreError::Missing(_) => class("integrity", "missing_object", false, 6),
        ObjectStoreError::Changed { .. } => class("state", "object_changed", true, 3),
        ObjectStoreError::WrongKind { .. }
        | ObjectStoreError::Corrupt { .. }
        | ObjectStoreError::InvalidFormat(_)
        | ObjectStoreError::InvalidEnvelope { .. }
        | ObjectStoreError::Integrity(_) => class("integrity", "corrupt_object", false, 6),
        ObjectStoreError::Backend(_) => class("transport", "storage_backend_failure", true, 8),
        ObjectStoreError::Io(_) => class("io", "io_failure", true, 8),
    }
}

const fn class(
    category: &'static str,
    code: &'static str,
    retryable: bool,
    exit: u8,
) -> Classification {
    Classification {
        category,
        code,
        retryable,
        exit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_hint_recognizes_global_json_in_either_spelling() {
        let separate = ["wheat", "status", "--format", "json"].map(std::ffi::OsString::from);
        let joined = ["wheat", "--format=json", "status"].map(std::ffi::OsString::from);
        assert_eq!(requested_format(&separate), OutputFormat::Json);
        assert_eq!(requested_format(&joined), OutputFormat::Json);
    }

    #[test]
    fn typed_failures_have_stable_classes() {
        let error = CliFailure::StaleState("changed".into()).into();
        let classified = classify(&error);
        assert_eq!(classified.category, "state");
        assert_eq!(classified.code, "stale_state");
        assert!(classified.retryable);
        assert_eq!(classified.exit, 3);
    }

    #[cfg(unix)]
    #[test]
    fn git_descriptor_pressure_classifies_as_retryable_io() {
        let pressure = || {
            wheat_git::GitSourceIo::new(
                "loading pack index".to_owned(),
                std::io::Error::from_raw_os_error(libc::EMFILE),
            )
        };
        for error in [
            Error::from(ImportError::from(pressure())),
            Error::from(AtomicImportError::Stage(pressure().into())),
            Error::from(AtomicImportError::Finalize(pressure().into())),
        ] {
            let classified = classify(&error);
            assert_eq!(
                (classified.category, classified.code, classified.exit),
                ("io", "git_source_io", 8)
            );
            assert!(classified.retryable);
        }
    }

    /// A mutation wraps model errors transparently, which hides them from the error
    /// chain; they still classify by the model error.
    #[test]
    fn model_errors_inside_a_mutation_keep_their_class() {
        let stale: Error = RepositoryMutationError::Model(RepositoryError::StaleRevision(
            wheat_core::ChangeId::new(),
        ))
        .into();
        let classified = classify(&stale);
        assert_eq!((classified.code, classified.exit), ("stale_revision", 3));

        let rejected: Error =
            RepositoryMutationError::Model(RepositoryError::InvalidEdits(Vec::new())).into();
        let classified = classify(&rejected.context("hint"));
        assert_eq!(
            (classified.code, classified.exit),
            ("edits_do_not_apply", 2)
        );

        let missing: Error = RepositoryMutationError::Objects(ObjectStoreError::Missing(
            wheat_core::ObjectId::of_canonical_bytes(b"x"),
        ))
        .into();
        assert_eq!(classify(&missing).code, "missing_object");
    }

    /// A label that no longer names the view a move was checked from is stale state:
    /// reading the label again and retrying may succeed.
    #[test]
    fn a_label_that_moved_classifies_as_stale_state() {
        let view = wheat_core::ViewId::from_digest([1; 32]);
        let moved: Error = RepositoryMutationError::LabelMoved {
            name: "main".to_owned(),
            expected: view,
            actual: None,
        }
        .into();
        let classified = classify(&moved);
        assert_eq!(
            (classified.code, classified.retryable, classified.exit),
            ("label_moved", true, 3)
        );
    }

    /// A fork's import that waits for a seeded parent is in an unfinished state, and
    /// an object the import needs that the store lacks is a missing object.
    #[test]
    fn staged_import_failures_classify_by_their_cause() {
        let unfinished: Error =
            wheat_git::StagedImportError::UnfinishedSeed { unfinished: 1 }.into();
        let classified = classify(&unfinished);
        assert_eq!(
            (classified.code, classified.retryable, classified.exit),
            ("unfinished_import_seed", false, 3)
        );
        let missing: Error = wheat_git::StagedImportError::Object(ObjectStoreError::Missing(
            wheat_core::ObjectId::of_canonical_bytes(b"x"),
        ))
        .into();
        assert_eq!(classify(&missing).code, "missing_object");
    }

    /// A content store failure inside a stream's read keeps its class.
    #[test]
    fn a_stream_read_failure_classifies_by_the_error_it_carries() {
        let missing =
            std::io::Error::other(ContentStoreError::Missing(wheat_core::ContentId::of(b"x")));
        assert_eq!(classify(&read_failure(missing)).code, "missing_content");
        let io = std::io::Error::other("disk");
        assert_eq!(classify(&read_failure(io)).code, "io_failure");
    }

    fn stream_lines(output: &[u8]) -> Vec<Value> {
        output
            .split(|&byte| byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    fn decoded(part: &Value) -> Vec<u8> {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        STANDARD.decode(part["base64"].as_str().unwrap()).unwrap()
    }

    /// A streamed result is a header, the content in parts of at most
    /// `STREAM_PART_BYTES`, and an end line counting them.
    #[test]
    fn a_streamed_json_result_is_a_header_parts_and_an_end() {
        let content = (0..STREAM_PART_BYTES * 2 + 5)
            .map(|index| (index % 251) as u8)
            .collect::<Vec<_>>();
        let result = json!({ "content_id": "id", "length": content.len() });
        let mut out = Vec::new();
        assert!(write_parts("cat", &result, &mut content.as_slice(), &mut out).is_ok());

        let lines = stream_lines(&out);
        assert_eq!(lines.len(), 5);
        assert_eq!(
            lines[0],
            json!({ "format": STREAM_FORMAT, "version": STREAM_VERSION, "command": "cat",
                    "result": result })
        );
        let mut joined = Vec::new();
        for (index, part) in lines[1..4].iter().enumerate() {
            assert_eq!(part["part"], index);
            joined.extend(decoded(part));
        }
        assert!(joined == content, "parts join to the content");
        assert_eq!(lines[4], json!({ "ok": true, "parts": 3 }));

        let mut empty = Vec::new();
        assert!(write_parts("cat", &result, &mut [].as_slice(), &mut empty).is_ok());
        assert_eq!(stream_lines(&empty)[1], json!({ "ok": true, "parts": 0 }));
    }

    /// Reads `good` bytes, then fails as a missing chunk would.
    struct FailingAfter {
        good: usize,
    }

    impl Read for FailingAfter {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.good == 0 {
                return Err(std::io::Error::other(ContentStoreError::Missing(
                    wheat_core::ContentId::of(b"chunk"),
                )));
            }
            let read = self.good.min(out.len());
            out[..read].fill(7);
            self.good -= read;
            Ok(read)
        }
    }

    /// A read failure partway through a part leaves the parts before it, whole, and
    /// no end line; the failure is the content store's.
    #[test]
    fn a_read_failure_leaves_only_whole_parts() {
        let mut stream = FailingAfter {
            good: STREAM_PART_BYTES + 10,
        };
        let mut out = Vec::new();
        let result = json!({ "content_id": "id" });
        let Err(StreamFailure::Read(error)) = write_parts("cat", &result, &mut stream, &mut out)
        else {
            panic!("the stream's failure is a read failure");
        };
        assert_eq!(classify(&read_failure(error)).code, "missing_content");
        let lines = stream_lines(&out);
        assert_eq!(lines.len(), 2);
        assert_eq!(decoded(&lines[1]).len(), STREAM_PART_BYTES);
    }

    #[test]
    fn diagnostics_are_truncated_on_utf8_boundaries() {
        let message = "ø".repeat(MAX_ERROR_MESSAGE_BYTES);
        let bounded = bounded_text(message);
        assert!(bounded.is_char_boundary(bounded.len()));
        assert!(bounded.len() <= MAX_ERROR_MESSAGE_BYTES + 32);
        assert!(bounded.ends_with("[diagnostic truncated]"));
    }

    #[test]
    fn format_hint_stops_at_double_dash_and_handles_missing_values() {
        let positional = ["wheat", "add", "--", "--format=json"].map(std::ffi::OsString::from);
        let missing =
            ["wheat", "--format", "--format=json", "status"].map(std::ffi::OsString::from);
        assert_eq!(requested_format(&positional), OutputFormat::Human);
        assert_eq!(requested_format(&missing), OutputFormat::Json);
    }

    #[test]
    fn diagnostics_redact_url_credentials_and_queries() {
        let message = redact_urls(
            "git failed for https://user:token@example.invalid/repo?access_token=secret#fragment",
        );
        assert_eq!(
            message,
            "git failed for https://[redacted]@example.invalid/repo?[redacted]#fragment"
        );
        assert!(!message.contains("token"));
        assert!(!message.contains("secret"));
    }
}
