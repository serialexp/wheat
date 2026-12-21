//! Git submodules as Wheat sees them: the commit a nested checkout holds, and the
//! `.gitmodules` file that says where each submodule comes from.
//!
//! Wheat records a gitlink as a [`wheat_core::FileKind::GitSubmodule`] entry whose
//! content is the pinned commit id. It never descends into the checkout at that path.
//! Cloning one is opt-in, and only for an entry `.gitmodules` describes with a URL and
//! path [`parse_gitmodules`] accepts: a `.gitmodules` file comes from whoever wrote the
//! repository, so everything in it is untrusted input to `git`.

use std::{fs::File, path::Path, process::Command};

use gix::bstr::{BStr, ByteSlice};
use thiserror::Error;

/// Configuration every `git` command a submodule checkout runs gets on its command
/// line. Only HTTPS, HTTP and SSH transports are allowed: never `file://`, a local path
/// or `ext::`, which would let `.gitmodules` read the machine or run a command. Nested
/// submodules are not followed: each is opt-in, as this one was.
const SAFE_GIT_CONFIG: [&str; 8] = [
    "protocol.allow=never",
    "protocol.https.allow=always",
    "protocol.http.allow=always",
    "protocol.ssh.allow=always",
    "protocol.file.allow=never",
    "protocol.ext.allow=never",
    "submodule.recurse=false",
    "core.hooksPath=/dev/null",
];

/// Environment variables that would point `git` at another repository or inject
/// configuration; they are removed from every submodule command's environment.
const UNSAFE_GIT_ENVIRONMENT: [&str; 10] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_PROTOCOL_FROM_USER",
];

#[derive(Debug, Error)]
pub enum SubmoduleCheckoutError {
    #[error("git {operation} failed with {status}: {stderr}")]
    GitFailed {
        operation: &'static str,
        status: String,
        stderr: String,
    },
    #[error("cannot run git {operation}: {source}")]
    Spawn {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("the checkout at {path} holds {found} after checking out {expected}")]
    Mismatch {
        path: String,
        expected: gix::ObjectId,
        found: String,
    },
}

/// Clones into a caller-owned empty private stage, then checks out `commit`.
/// The caller is responsible for disposal of the whole stage on failure. Git
/// starts in the open stage directory, never in a workspace checkout.
pub fn checkout_submodule(
    url: &str,
    stage: &File,
    commit: gix::ObjectId,
) -> Result<(), SubmoduleCheckoutError> {
    let hex = commit.to_hex().to_string();
    run_git("clone", stage, None, |command| {
        command.args([
            "clone",
            "--quiet",
            "--no-checkout",
            "--no-recurse-submodules",
            "--",
            url,
            ".",
        ]);
    })?;
    // The batch protocol distinguishes a missing commit (successful process)
    // from a failed lookup. Do not fetch in response to an operational error.
    let query = format!("{hex}\n");
    let output = run_git("cat-file", stage, Some(query.as_bytes()), |command| {
        command.args(["cat-file", "--batch-check=%(objecttype)"]);
    })?;
    let found = String::from_utf8_lossy(&output.stdout);
    if found.trim().strip_suffix(" missing") == Some(hex.as_str()) && output.stderr.is_empty() {
        run_git("fetch", stage, None, |command| {
            command.args([
                "fetch",
                "--quiet",
                "--no-recurse-submodules",
                "--",
                "origin",
                &hex,
            ]);
        })?;
    } else if found.trim() != "commit" {
        return Err(SubmoduleCheckoutError::Mismatch {
            path: "private stage".into(),
            expected: commit,
            found: found.trim().into(),
        });
    }
    run_git("checkout", stage, None, |command| {
        command.args(["checkout", "--quiet", "--detach", &hex, "--"]);
    })?;
    let output = run_git("rev-parse", stage, None, |command| {
        command.args(["rev-parse", "--verify", "HEAD"]);
    })?;
    let found = String::from_utf8_lossy(&output.stdout);
    if found.trim() != hex {
        return Err(SubmoduleCheckoutError::Mismatch {
            path: "private stage".into(),
            expected: commit,
            found: found.trim().into(),
        });
    }
    Ok(())
}

/// Runs Git in the opened stage rather than reopening a workspace pathname.
fn run_git(
    operation: &'static str,
    directory: &File,
    input: Option<&[u8]>,
    arguments: impl FnOnce(&mut Command),
) -> Result<std::process::Output, SubmoduleCheckoutError> {
    let mut command = Command::new("git");
    set_git_directory(&mut command, directory)
        .map_err(|source| SubmoduleCheckoutError::Spawn { operation, source })?;
    for variable in UNSAFE_GIT_ENVIRONMENT {
        command.env_remove(variable);
    }
    command.env("GIT_ALLOW_PROTOCOL", "https:http:ssh");
    use std::{io::Write as _, process::Stdio};
    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    for setting in SAFE_GIT_CONFIG {
        command.args(["-c", setting]);
    }
    arguments(&mut command);
    let io_error = |source| SubmoduleCheckoutError::Spawn { operation, source };
    let output = if let Some(input) = input {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(io_error)?;
        let written = child.stdin.take().expect("piped stdin").write_all(input);
        let output = child.wait_with_output().map_err(io_error)?;
        if output.status.success() {
            written.map_err(io_error)?;
        }
        output
    } else {
        command.output().map_err(io_error)?
    };
    if output.status.success() {
        return Ok(output);
    }
    Err(SubmoduleCheckoutError::GitFailed {
        operation,
        status: output.status.to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

#[cfg(unix)]
fn set_git_directory(command: &mut Command, directory: &File) -> std::io::Result<()> {
    use std::{os::fd::AsRawFd as _, os::unix::process::CommandExt as _};
    let directory = directory.try_clone()?;
    // The clone's descriptor lives until exec, where CLOEXEC closes it. The
    // child hook uses only the async-signal-safe fchdir syscall.
    unsafe {
        command.pre_exec(move || {
            if libc::fchdir(directory.as_raw_fd()) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_git_directory(_: &mut Command, _: &File) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// What is checked out in a directory a submodule entry names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckoutHead {
    /// The directory has no `.git` directory or file: the submodule is not initialized.
    NotACheckout,
    /// A Git repository whose `HEAD` names no commit yet.
    Unborn,
    /// A Git repository whose `HEAD` is this commit.
    Commit(gix::ObjectId),
}

#[derive(Debug, Error)]
pub enum CheckoutHeadError {
    #[error("cannot inspect {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot read the Git checkout at {path}: {message}")]
    Git { path: String, message: String },
}

/// Whether `directory` holds a nested Git checkout: a `.git` directory, or the `.git`
/// file a submodule or worktree has instead. The entry itself is not followed, so a
/// `.git` symlink counts too, as it does for Git.
pub fn has_git_control(directory: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(directory.join(".git")) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(false),
        Err(error) => Err(error),
    }
}

/// The commit checked out in `directory`. The repository is opened isolated: none of
/// the user's or the system's Git configuration, nor the environment, is read, so what
/// it reports depends on the checkout alone.
pub fn checkout_head(directory: &Path) -> Result<CheckoutHead, CheckoutHeadError> {
    let display = || directory.display().to_string();
    if !has_git_control(directory).map_err(|source| CheckoutHeadError::Io {
        path: display(),
        source,
    })? {
        return Ok(CheckoutHead::NotACheckout);
    }
    let git = |message: String| CheckoutHeadError::Git {
        path: display(),
        message,
    };
    let repository = gix::open_opts(directory, gix::open::Options::isolated())
        .map_err(|error| git(error.to_string()))?;
    match repository.head_id() {
        Ok(id) => Ok(CheckoutHead::Commit(id.detach())),
        Err(_) if repository.head().is_ok_and(|head| head.is_unborn()) => Ok(CheckoutHead::Unborn),
        Err(error) => Err(git(error.to_string())),
    }
}

/// One `.gitmodules` entry that passed validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitmoduleEntry {
    /// The submodule's name, as in `[submodule "name"]`.
    pub name: String,
    /// Where the checkout lives, a `/`-separated path relative to the superproject root.
    pub path: String,
    /// The URL as written: absolute (`https://`, `http://`, `ssh://`) or relative to the
    /// superproject's own URL (`./`, `../`). See [`resolve_submodule_url`].
    pub url: String,
    /// The branch `.gitmodules` names, if any. Checkout uses the pinned commit, not this.
    pub branch: Option<String>,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum GitmodulesError {
    #[error(".gitmodules is not a valid Git configuration file: {0}")]
    Syntax(String),
    #[error("submodule {name:?}: {reason}")]
    Invalid { name: String, reason: String },
    #[error("submodules {first:?} and {second:?} both use path {path:?}")]
    DuplicatePath {
        path: String,
        first: String,
        second: String,
    },
    #[error(
        "submodule {inner:?} at {inner_path:?} is inside submodule {outer:?} at {outer_path:?}"
    )]
    NestedPath {
        outer: String,
        outer_path: String,
        inner: String,
        inner_path: String,
    },
}

/// The most `.gitmodules` entries accepted, and its largest size: each entry is a
/// directory the superproject reserves and a possible clone, so a file past these is
/// not one a person wrote.
pub const MAX_GITMODULES_ENTRIES: usize = 4_096;
pub const MAX_GITMODULES_BYTES: usize = 1024 * 1024;

/// Parses `.gitmodules` and validates every entry in it, refusing the whole file when
/// any entry is unsafe: a caller then never acts on part of a file someone crafted.
///
/// Each entry needs a `path` and a `url`. A path must be relative, `/`-separated, free
/// of `.`, `..` and empty components, of any `.git` component, of NUL, backslashes and
/// control characters, and must not start with `-`. A URL must be `https://`,
/// `http://` or `ssh://` with a host, or relative (`./`, `../`); `file://`, `ext::`,
/// scp-style `host:path`, other schemes, and anything starting with `-` are refused. A
/// name or branch starting with `-` is refused too, as is an `update = !command`.
pub fn parse_gitmodules(bytes: &[u8]) -> Result<Vec<GitmoduleEntry>, GitmodulesError> {
    if bytes.len() > MAX_GITMODULES_BYTES {
        return Err(GitmodulesError::Syntax(format!(
            "it is longer than {MAX_GITMODULES_BYTES} bytes"
        )));
    }
    let file = gix::submodule::File::from_bytes(bytes, None, &gix::config::File::default())
        .map_err(|error| GitmodulesError::Syntax(error.to_string()))?;
    let mut entries = Vec::new();
    for name in file.names() {
        if entries.len() == MAX_GITMODULES_ENTRIES {
            return Err(GitmodulesError::Syntax(format!(
                "it has more than {MAX_GITMODULES_ENTRIES} submodules"
            )));
        }
        entries.push(validate_entry(&file, name)?);
    }
    let mut by_path = entries.iter().collect::<Vec<_>>();
    by_path.sort_by(|left, right| left.path.cmp(&right.path));
    for pair in by_path.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        if first.path == second.path {
            return Err(GitmodulesError::DuplicatePath {
                path: first.path.clone(),
                first: first.name.clone(),
                second: second.name.clone(),
            });
        }
    }
    // Sorted by path, a submodule nested in another follows it, though not always
    // directly ("a", "a-b", "a/c"), so compare each with every earlier ancestor.
    for (index, inner) in by_path.iter().enumerate() {
        for outer in &by_path[..index] {
            if inner
                .path
                .strip_prefix(outer.path.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
            {
                return Err(GitmodulesError::NestedPath {
                    outer: outer.name.clone(),
                    outer_path: outer.path.clone(),
                    inner: inner.name.clone(),
                    inner_path: inner.path.clone(),
                });
            }
        }
    }
    Ok(entries)
}

fn validate_entry(
    file: &gix::submodule::File,
    name: &BStr,
) -> Result<GitmoduleEntry, GitmodulesError> {
    let display_name = name.to_str_lossy().into_owned();
    let invalid = |reason: String| GitmodulesError::Invalid {
        name: display_name.clone(),
        reason,
    };
    let name = name
        .to_str()
        .map_err(|_| invalid("its name is not UTF-8".to_owned()))?;
    validate_name(name).map_err(invalid)?;
    let value = |key: &str| -> Result<Option<String>, GitmodulesError> {
        file.config()
            .string(format!("submodule.{name}.{key}").as_str())
            .map(|value| {
                value
                    .to_str()
                    .map(str::to_owned)
                    .map_err(|_| invalid(format!("its {key} is not UTF-8")))
            })
            .transpose()
    };
    let path = value("path")?.ok_or_else(|| invalid("it has no path".to_owned()))?;
    validate_submodule_path(&path).map_err(|reason| invalid(format!("path {path:?} {reason}")))?;
    let url = value("url")?.ok_or_else(|| invalid("it has no url".to_owned()))?;
    validate_submodule_url(&url).map_err(|reason| invalid(format!("url {url:?} {reason}")))?;
    let branch = value("branch")?;
    if let Some(branch) = &branch {
        validate_branch(branch).map_err(|reason| invalid(format!("branch {branch:?} {reason}")))?;
    }
    if let Some(update) = value("update")?
        && update.starts_with('!')
    {
        return Err(invalid(format!(
            "update {update:?} runs a command, which .gitmodules may not configure"
        )));
    }
    Ok(GitmoduleEntry {
        name: name.to_owned(),
        path,
        url,
        branch,
    })
}

/// Characters no name, path, URL or branch from `.gitmodules` may hold: NUL and other
/// control characters (a newline would end a configuration value), and backslashes,
/// which are path separators on Windows.
fn has_forbidden_characters(value: &str) -> bool {
    value.chars().any(|c| c.is_control() || c == '\\')
}

fn validate_name(name: &str) -> Result<(), String> {
    // Git keeps a submodule's repository under `.git/modules/<name>`, so a name is a
    // path too (CVE-2018-11235).
    if name.is_empty() {
        return Err("its name is empty".to_owned());
    }
    if name.starts_with('-') {
        return Err("its name starts with '-'".to_owned());
    }
    if has_forbidden_characters(name) {
        return Err("its name holds a control character or backslash".to_owned());
    }
    if name.starts_with('/') || name.split('/').any(|part| part == "..") {
        return Err("its name leaves the modules directory".to_owned());
    }
    Ok(())
}

/// Checks a submodule path from `.gitmodules`; the error says why it is refused.
pub fn validate_submodule_path(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("is empty".to_owned());
    }
    if path.starts_with('-') {
        return Err("starts with '-'".to_owned());
    }
    if path.starts_with('/') {
        return Err("is absolute".to_owned());
    }
    if has_forbidden_characters(path) {
        return Err("holds a control character or backslash".to_owned());
    }
    for part in path.split('/') {
        match part {
            "" => return Err("has an empty component".to_owned()),
            "." | ".." => return Err(format!("has a {part:?} component")),
            _ if is_git_directory_name(part) => {
                return Err("has a .git component".to_owned());
            }
            _ if part.starts_with('-') => {
                return Err("has a component starting with '-'".to_owned());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Whether `part` names a `.git` directory on some filesystem: in any letter case, and
/// with the trailing dots and spaces Windows drops.
fn is_git_directory_name(part: &str) -> bool {
    part.trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case(".git")
}

const ALLOWED_SCHEMES: [&str; 3] = ["https", "http", "ssh"];

/// Checks a submodule URL from `.gitmodules`; the error says why it is refused.
pub fn validate_submodule_url(url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Err("is empty".to_owned());
    }
    if url.starts_with('-') {
        return Err("starts with '-'".to_owned());
    }
    if has_forbidden_characters(url) || url.contains(' ') || encodes_control_character(url) {
        return Err("holds whitespace, a control character or a backslash".to_owned());
    }
    if let Some(relative) = relative_url_rest(url) {
        return validate_relative_rest(relative);
    }
    AbsoluteUrl::parse(url).map(|_| ())
}

/// Whether `url` percent-encodes a control character, which Git decodes before it
/// hands parts of a URL to credential helpers (CVE-2020-5260).
fn encodes_control_character(url: &str) -> bool {
    let bytes = url.as_bytes();
    bytes.windows(3).any(|window| {
        window[0] == b'%'
            && std::str::from_utf8(&window[1..])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .is_some_and(|byte| byte < 0x20 || byte == 0x7f)
    })
}

/// The part of a relative URL after its leading `./` and `../` components, or `None`
/// when `url` is not relative.
fn relative_url_rest(url: &str) -> Option<&str> {
    if !(url.starts_with("./") || url.starts_with("../")) {
        return None;
    }
    let mut rest = url;
    loop {
        if let Some(next) = rest.strip_prefix("./") {
            rest = next;
        } else if let Some(next) = rest.strip_prefix("../") {
            rest = next;
        } else {
            return Some(rest);
        }
    }
}

fn validate_relative_rest(rest: &str) -> Result<(), String> {
    if rest.is_empty() {
        return Err("names no repository".to_owned());
    }
    if rest.starts_with('-') {
        return Err("names a repository starting with '-'".to_owned());
    }
    if rest
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("has an empty, '.' or '..' component after its leading ones".to_owned());
    }
    Ok(())
}

/// An `https://`, `http://` or `ssh://` URL, split at its origin.
#[derive(Debug)]
struct AbsoluteUrl<'a> {
    /// `scheme://[user@]host[:port]`, everything before the path.
    origin: &'a str,
    /// The path, empty or starting with `/`.
    path: &'a str,
}

impl<'a> AbsoluteUrl<'a> {
    fn parse(url: &'a str) -> Result<Self, String> {
        let Some((scheme, rest)) = url.split_once("://") else {
            return Err(
                "is neither an https://, http:// or ssh:// URL nor relative (./, ../)".to_owned(),
            );
        };
        if !ALLOWED_SCHEMES.contains(&scheme) {
            return Err(format!(
                "uses scheme {scheme:?}; only https, http and ssh are allowed"
            ));
        }
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let (authority, path) = rest.split_at(authority_end);
        if authority.contains(['?', '#']) || path.contains(['?', '#']) {
            return Err("has a query or fragment".to_owned());
        }
        let host_port = match authority.rsplit_once('@') {
            Some((user, host_port)) => {
                if user.is_empty() || user.starts_with('-') {
                    return Err("has an empty user or one starting with '-'".to_owned());
                }
                host_port
            }
            None => authority,
        };
        let host = match host_port.strip_prefix('[') {
            // An IPv6 literal, `[::1]` or `[::1]:22`.
            Some(literal) => {
                let (address, after) = literal
                    .split_once(']')
                    .ok_or_else(|| "has an unterminated IPv6 address".to_owned())?;
                if !after.is_empty() {
                    validate_port(after)?;
                }
                address
            }
            None => match host_port.split_once(':') {
                Some((host, port)) => {
                    validate_port(&format!(":{port}"))?;
                    host
                }
                None => host_port,
            },
        };
        if host.is_empty() {
            return Err("has no host".to_owned());
        }
        if host.starts_with('-') {
            return Err("has a host starting with '-'".to_owned());
        }
        Ok(Self {
            origin: &url[..scheme.len() + 3 + authority.len()],
            path,
        })
    }
}

fn validate_port(port: &str) -> Result<(), String> {
    match port.strip_prefix(':') {
        Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => Ok(()),
        _ => Err("has an invalid port".to_owned()),
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum ResolveUrlError {
    #[error("submodule url {url:?} is relative, and no superproject URL was given to resolve it")]
    NoBase { url: String },
    #[error("superproject URL {base:?} is not usable: {reason}")]
    InvalidBase { base: String, reason: String },
    #[error("submodule url {url:?} is invalid: {reason}")]
    Invalid { url: String, reason: String },
    #[error("submodule url {url:?} climbs above the root of {base:?}")]
    LeavesOrigin { url: String, base: String },
}

/// The absolute URL to clone a submodule from. An absolute `url` is used as it is. A
/// relative one is resolved against `base`, the superproject's URL, as Git does: each
/// `../` drops one path component of `base`. It must stay below `base`'s host: one
/// that climbs above the root of the path is refused rather than reinterpreted.
pub fn resolve_submodule_url(url: &str, base: Option<&str>) -> Result<String, ResolveUrlError> {
    validate_submodule_url(url).map_err(|reason| ResolveUrlError::Invalid {
        url: url.to_owned(),
        reason,
    })?;
    if relative_url_rest(url).is_none() {
        return Ok(url.to_owned());
    }
    let base = base.ok_or_else(|| ResolveUrlError::NoBase {
        url: url.to_owned(),
    })?;
    let invalid_base = |reason: String| ResolveUrlError::InvalidBase {
        base: base.to_owned(),
        reason,
    };
    if base.starts_with('-') || has_forbidden_characters(base) || base.contains(' ') {
        return Err(invalid_base(
            "it starts with '-' or holds whitespace, a control character or a backslash".to_owned(),
        ));
    }
    let parsed = AbsoluteUrl::parse(base).map_err(invalid_base)?;
    let mut components = parsed
        .path
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let mut rest = url;
    loop {
        if let Some(next) = rest.strip_prefix("./") {
            rest = next;
        } else if let Some(next) = rest.strip_prefix("../") {
            if components.pop().is_none() {
                return Err(ResolveUrlError::LeavesOrigin {
                    url: url.to_owned(),
                    base: base.to_owned(),
                });
            }
            rest = next;
        } else {
            break;
        }
    }
    let mut resolved = parsed.origin.to_owned();
    for component in components.iter().copied().chain(rest.split('/')) {
        resolved.push('/');
        resolved.push_str(component);
    }
    Ok(resolved)
}

/// Checks a branch name from `.gitmodules`. `.` (the superproject's branch) is allowed.
fn validate_branch(branch: &str) -> Result<(), String> {
    if branch == "." {
        return Ok(());
    }
    if branch.is_empty() {
        return Err("is empty".to_owned());
    }
    if branch.starts_with('-') {
        return Err("starts with '-'".to_owned());
    }
    gix::validate::reference::name_partial(branch.as_bytes().as_bstr())
        .map(|_| ())
        .map_err(|error| error.to_string())
}
