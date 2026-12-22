//! Linux syscall evidence for the private-store writer audit. This is a fixture
//! regression guard, not a sandbox or a proof about unexercised paths.

use std::{
    collections::HashMap,
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::{Component, Path, PathBuf},
};

#[path = "descriptors.rs"]
mod descriptors;
#[path = "namespace.rs"]
mod namespace;
#[path = "sqlite.rs"]
mod sqlite;
pub(crate) use namespace::Namespace;
#[path = "git.rs"]
pub(super) mod git;
use git::Handoff;
#[path = "syncs.rs"]
mod syncs;
pub(crate) use syncs::SyncCall;

pub(crate) struct Report {
    pub(crate) findings: Vec<String>,
    pub(crate) checkout_handoffs: Vec<String>,
    pub(crate) projection_handoffs: Vec<String>,
    pub(crate) sqlite_handoffs: Vec<String>,
    pub(crate) syncs: Vec<SyncCall>,
}

#[cfg(test)]
fn audit(
    trace: &str,
    roots: &[&Path],
    operation: &str,
    initial_cwd: &Path,
) -> Result<Vec<String>, String> {
    Ok(audit_with_git(trace, roots, operation, initial_cwd, None)?.findings)
}

#[cfg(test)]
fn audit_with_git(
    trace: &str,
    roots: &[&Path],
    operation: &str,
    initial_cwd: &Path,
    handoff: Option<&Handoff>,
) -> Result<Report, String> {
    audit_with_namespace(
        trace,
        roots,
        operation,
        initial_cwd,
        handoff,
        Namespace::default(),
    )
}

pub(crate) fn audit_with_namespace(
    trace: &str,
    roots: &[&Path],
    operation: &str,
    initial_cwd: &Path,
    handoff: Option<&Handoff>,
    mut namespace: Namespace,
) -> Result<Report, String> {
    let mut git = handoff.map(git::Git::new);
    let mut checkout_handoffs = Vec::new();
    let mut projection_handoffs = Vec::new();
    let mut sqlite_handoffs = Vec::new();
    let mut syncs = Vec::new();
    let mut unfinished = HashMap::new();
    let mut directories: HashMap<String, PathBuf> = HashMap::new();
    let mut findings = Vec::new();
    let mut descriptors = descriptors::Descriptors::default();
    let private = |path: &Path| {
        roots.iter().any(|root| path.starts_with(root))
            || path.components().any(|part| part.as_os_str() == ".wheat")
    };
    let mut lines = trace.lines().peekable();
    while let Some(line) = lines.next() {
        // Signals can also carry an unwind; those frames are not syscall evidence.
        if line.starts_with(" > ") {
            continue;
        }
        let Some((pid, text)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let task = pid
            .parse::<u32>()
            .map_err(|_| format!("missing strace task id: {line}"))?;
        let text = text.trim_start();
        if text.starts_with("+++ ") {
            directories.remove(pid);
            descriptors.remove(task);
            if let Some(git) = &mut git {
                git.exit(task);
            }
            continue;
        }
        if text.starts_with("--- ") {
            continue;
        }
        if let Some(start) = text.strip_suffix("<unfinished ...>") {
            if unfinished.insert(pid, start).is_some() {
                return Err(format!("duplicate unfinished call: {line}"));
            }
            continue;
        }
        let joined;
        let text = if let Some(resumed) = text.strip_prefix("<... ") {
            let (name, tail) = resumed
                .split_once(" resumed>")
                .ok_or_else(|| line.to_owned())?;
            let start = unfinished
                .remove(pid)
                .ok_or_else(|| format!("unmatched resumed call: {line}"))?;
            if start.split_once('(').map(|v| v.0) != Some(name) {
                return Err(format!("mismatched resumed call: {line}"));
            }
            joined = format!("{start}{tail}");
            &joined
        } else {
            text
        };
        let (call, rest) = text
            .split_once('(')
            .ok_or_else(|| format!("invalid call: {text}"))?;
        let (arguments, result) = rest
            .rmatch_indices(") ")
            .find_map(|(i, _)| {
                let (args, tail) = rest.split_at(i);
                Some((args, tail[2..].trim_start().strip_prefix("= ")?))
            })
            .ok_or_else(|| format!("missing result: {text}"))?;
        // strace prints the completed syscall's frames immediately underneath it,
        // without a task ID. Never carry frames forward to the next syscall.
        let frames = std::iter::from_fn(|| lines.next_if(|line| line.starts_with(" > ")));
        let vfs = sqlite::provenance(call, frames);
        let cwd = directories.get(pid).map_or(initial_cwd, PathBuf::as_path);
        if let Some(git) = &mut git {
            git.observe(task, call, arguments, result, &descriptors)?;
        }
        if matches!(call, "clone" | "clone3" | "fork" | "vfork") {
            let child = result.split_whitespace().next().unwrap_or_default();
            if let Ok(child_id) = child.parse::<u32>()
                && child_id > 0
            {
                descriptors.fork(task, child_id, arguments.contains("CLONE_FILES"));
                let inherited = cwd.to_owned();
                directories.entry(child.to_owned()).or_insert(inherited);
            }
            continue;
        }
        if result.starts_with("0") && matches!(call, "chdir" | "fchdir") {
            let next = if call == "chdir" {
                namespace
                    .resolve(cwd, &quoted_path(arguments)?, true)
                    .ok_or_else(|| format!("could not resolve cwd: {text}"))?
            } else {
                descriptor_path(arguments)?
                    .ok_or_else(|| format!("missing cwd annotation: {text}"))?
            };
            directories.insert(pid.to_owned(), next);
            continue;
        }
        if let Some(sync) = syncs::parse(task, call, arguments, result)? {
            syncs.push(sync);
        }
        descriptors.observe(task, call, arguments, result)?;
        let writer = git.as_ref().and_then(|git| git.writer(task, cwd));
        if let Some(fd) = descriptors.unanchored(task, call, arguments)?
            && let Some(path) = descriptor_path(fd)?
            && private(&path)
        {
            let finding = format!("{operation}: {call} {}: [pid {pid}] {text}", path.display());
            if let Some(writer) = writer.filter(|writer| writer.permits(&path)) {
                if writer.checkout() {
                    checkout_handoffs.push(finding);
                } else {
                    projection_handoffs.push(finding);
                }
            } else if vfs.is_some_and(|vfs| sqlite::reviewed(operation, initial_cwd, &path, vfs)) {
                sqlite_handoffs.push(finding);
            } else {
                findings.push(finding);
            }
            continue;
        }
        let Some(layout) = mutation(call) else {
            continue;
        };
        let args = split_args(arguments)?;
        let flags = if let Some(index) = layout.open_flags {
            let flags = args.get(index).ok_or_else(|| text.to_owned())?;
            Some(*flags)
        } else {
            None
        };
        let mut permitted = writer.is_some();
        let mut replaced = [None, None];
        let mut mutations = [None, None];
        for (operand, &(path_arg, dir_arg)) in layout.paths.iter().enumerate() {
            let raw_path = args.get(path_arg).ok_or_else(|| text.to_owned())?;
            if call == "utimensat" && *raw_path == "NULL" {
                // Linux's futimens uses a null path to mutate an already-open file.
                if let Some(fd) = args
                    .first()
                    .and_then(|fd| descriptors.unanchored_fd(task, fd))
                    && let Some(path) = descriptor_path(fd)?
                    && private(&path)
                {
                    mutations[operand] = Some((path, false));
                    permitted = false;
                }
                continue;
            }
            let spelling = quoted_path(raw_path)?;
            let descriptor = dir_arg.and_then(|i| args.get(i)).copied();
            let dir_path = descriptor.map(descriptor_path).transpose()?.flatten();
            let base = dir_path.as_deref().unwrap_or(cwd);
            let resolved = normalize(&base.join(&spelling));
            // In addition to the lookup spelling, check a successful open's
            // actual kernel-reported destination (e.g. through a symlink).
            let actual = if flags.is_some() || call == "creat" {
                descriptor_path(result)?
            } else {
                None
            };
            let kernel_lookup =
                namespace.resolve(base, &spelling, follows_leaf(call, path_arg, &args, flags));
            let destination = actual.as_deref().or(kernel_lookup.as_deref());
            permitted &= writer.as_ref().is_some_and(|writer| {
                !spelling
                    .components()
                    .any(|part| part == Component::ParentDir)
                    && writer.permits(&resolved)
                    && destination == Some(resolved.as_path())
            });
            if git.is_some()
                && result == "0"
                && matches!(
                    call,
                    "rename" | "renameat" | "renameat2" | "unlink" | "unlinkat" | "rmdir"
                )
            {
                replaced[operand] = kernel_lookup.clone();
            }
            let leaf = !spelling.is_absolute()
                && spelling.components().count() == 1
                && matches!(spelling.components().next(), Some(Component::Normal(_)))
                && spelling
                    .as_os_str()
                    .as_encoded_bytes()
                    .iter()
                    .all(|b| *b != b'/');
            let anchored = descriptor.is_some_and(|fd| !fd.starts_with("AT_FDCWD"))
                && dir_path.as_deref().is_some_and(Path::is_absolute);
            let no_follow = if let Some(flags) = flags {
                flags.contains("O_NOFOLLOW")
                    || (flags.contains("O_CREAT") && flags.contains("O_EXCL"))
            } else if matches!(call, "fchmodat2" | "fchownat" | "utimensat") {
                args.last()
                    .is_some_and(|flags| flags.contains("AT_SYMLINK_NOFOLLOW"))
            } else if call == "linkat" && path_arg == 1 {
                !args
                    .last()
                    .is_some_and(|flags| flags.contains("AT_SYMLINK_FOLLOW"))
            } else {
                call != "fchmodat"
            };
            if let Some(flags) = flags.or((call == "creat").then_some("O_WRONLY|O_CREAT|O_TRUNC")) {
                descriptors.open(task, result, flags, leaf && anchored && no_follow);
                if !["O_WRONLY", "O_RDWR", "O_CREAT", "O_TRUNC", "O_TMPFILE"]
                    .iter()
                    .any(|flag| flags.contains(flag))
                {
                    continue;
                }
            }
            if !private(&resolved) && !destination.is_some_and(private) {
                continue;
            }
            if !(leaf && anchored && no_follow) {
                let reviewed = vfs.is_some_and(|vfs| {
                    sqlite::reviewed(operation, initial_cwd, &resolved, vfs)
                        && destination.is_some_and(|path| path == resolved)
                        && (call != "openat"
                            || (actual.is_some()
                                && flags.is_some_and(|f| f.contains("O_NOFOLLOW"))))
                });
                mutations[operand] = Some((
                    destination
                        .filter(|path| private(path))
                        .map_or(resolved, Path::to_owned),
                    reviewed,
                ));
            }
        }
        namespace.observe(cwd, call, &args, result)?;
        for (path, reviewed) in mutations.into_iter().flatten() {
            let finding = format!("{operation}: {call} {}: [pid {pid}] {text}", path.display());
            if permitted {
                if writer.as_ref().is_some_and(|writer| writer.checkout()) {
                    checkout_handoffs.push(finding);
                } else {
                    projection_handoffs.push(finding);
                }
            } else if reviewed {
                sqlite_handoffs.push(finding);
            } else {
                findings.push(finding);
            }
        }
        if let Some(git) = &mut git {
            for path in replaced.into_iter().flatten() {
                git.invalidate(&path);
            }
        }
    }
    if !unfinished.is_empty() {
        return Err("trace ended with unfinished syscalls".into());
    }
    Ok(Report {
        findings,
        checkout_handoffs,
        projection_handoffs,
        sqlite_handoffs,
        syncs,
    })
}

fn follows_leaf(call: &str, operand: usize, args: &[&str], flags: Option<&str>) -> bool {
    if let Some(flags) = flags {
        return !(flags.contains("O_NOFOLLOW")
            || (flags.contains("O_EXCL") && flags.contains("O_CREAT")));
    }
    match call {
        "creat" | "truncate" | "truncate64" | "chmod" | "chown" | "utime" | "utimes"
        | "setxattr" | "removexattr" | "fchmodat" => true,
        "linkat" if operand == 1 => args[4].contains("AT_SYMLINK_FOLLOW"),
        "fchmodat2" | "fchownat" | "utimensat" => !args
            .last()
            .is_some_and(|flags| flags.contains("AT_SYMLINK_NOFOLLOW")),
        _ => false,
    }
}

struct Mutation {
    paths: &'static [(usize, Option<usize>)],
    open_flags: Option<usize>,
}

fn mutation(call: &str) -> Option<Mutation> {
    let (paths, open_flags): (&[_], _) = match call {
        "open" => (&[(0, None)], Some(1)),
        "openat" | "openat2" => (&[(1, Some(0))], Some(2)),
        "creat" | "truncate" | "truncate64" | "unlink" | "rmdir" | "mkdir" | "mknod" | "chmod"
        | "chown" | "lchown" | "utime" | "utimes" | "setxattr" | "lsetxattr" | "removexattr"
        | "lremovexattr" => (&[(0, None)], None),
        "unlinkat" | "mkdirat" | "mknodat" => (&[(1, Some(0))], None),
        "fchmodat" | "fchmodat2" | "fchownat" | "utimensat" => (&[(1, Some(0))], None),
        "rename" | "link" => (&[(0, None), (1, None)], None),
        "renameat" | "renameat2" | "linkat" => (&[(1, Some(0)), (3, Some(2))], None),
        "symlink" => (&[(1, None)], None),
        "symlinkat" => (&[(2, Some(1))], None),
        _ => return None,
    };
    Some(Mutation { paths, open_flags })
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part.as_os_str()),
        }
    }
    out
}

fn descriptor_path(arg: &str) -> Result<Option<PathBuf>, String> {
    let Some((fd, path)) = arg.trim().split_once('<') else {
        return Ok(None);
    };
    if fd != "AT_FDCWD" && fd.parse::<u32>().is_err() {
        return Ok(None);
    }
    let path = path.strip_suffix("(deleted)").unwrap_or(path);
    let path = path
        .strip_suffix('>')
        .ok_or_else(|| format!("invalid descriptor annotation: {arg}"))?;
    let path = PathBuf::from(OsString::from_vec(unescape(path)?));
    Ok(path.is_absolute().then_some(path))
}

fn quoted_path(arg: &str) -> Result<PathBuf, String> {
    let bytes = arg
        .strip_prefix('"')
        .and_then(|arg| arg.strip_suffix('"'))
        .ok_or_else(|| format!("missing or truncated strace pathname: {arg}"))?;
    Ok(PathBuf::from(OsString::from_vec(unescape(bytes)?)))
}

fn unescape(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len());
    let mut bytes = text.bytes().peekable();
    while let Some(b) = bytes.next() {
        out.push(if b != b'\\' {
            b
        } else {
            match bytes
                .next()
                .ok_or_else(|| format!("truncated escape: {text}"))?
            {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'a' => 0x07,
                b'b' => 0x08,
                b'v' => 0x0b,
                b'f' => 0x0c,
                b'\\' => b'\\',
                b'"' => b'"',
                first @ b'0'..=b'7' => {
                    let mut n = first - b'0';
                    for _ in 0..2 {
                        let Some(b'0'..=b'7') = bytes.peek() else {
                            break;
                        };
                        n = n.wrapping_mul(8).wrapping_add(bytes.next().unwrap() - b'0');
                    }
                    n
                }
                other => return Err(format!("unsupported escape {other}: {text}")),
            }
        });
    }
    Ok(out)
}

fn split_args(text: &str) -> Result<Vec<&str>, String> {
    let mut args = Vec::new();
    let (mut quote, mut escape, mut descriptor, mut depth, mut start) = (false, false, false, 0, 0);
    for (i, b) in text.bytes().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if quote {
            match b {
                b'\\' => escape = true,
                b'"' => quote = false,
                _ => {}
            }
        } else if descriptor {
            // -yy annotations can contain a socket peer arrow (`->`) or a
            // character-device suffix (`<char 1:3>`). Only the final `>`
            // before an argument separator (or the end) closes the field.
            if b == b'>' {
                let tail = text[i + 1..]
                    .strip_prefix("(deleted)")
                    .unwrap_or(&text[i + 1..])
                    .trim_start();
                if tail.is_empty() || tail.starts_with(',') {
                    descriptor = false;
                }
            }
        } else {
            match b {
                b'"' => quote = true,
                b'<' => descriptor = true,
                b'[' | b'{' | b'(' => depth += 1,
                b']' | b'}' | b')' => depth -= 1,
                b',' if depth == 0 => {
                    args.push(text[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
    }
    if quote || escape || descriptor || depth != 0 {
        return Err(format!("invalid arguments: {text}"));
    }
    args.push(text[start..].trim());
    Ok(args)
}

#[test]
fn private_store_trace_checks_both_operands_and_never_trusts_absolute_paths() {
    let trace = r#"1 openat(AT_FDCWD</work>, ".wheat/config.lock", O_RDWR|O_CREAT, 0600) = 3</work/.wheat/config.lock>
1 openat(4</store>, "blob", O_RDWR|O_CREAT|O_NOFOLLOW, 0600) = 3</store/blob>
1 renameat2(4</store>, "blob", 5</dest>, "/store/data", RENAME_NOREPLACE) = 0
1 openat(4</store>, "shard/blob", O_WRONLY|O_NOFOLLOW) = -1 ENOENT (No such file or directory)
1 openat(4</store>, "data", O_RDONLY) = 3</store/data>
1 mkdirat(4</store>, "fresh", 0700) = 0
1 fchmodat2(4</store>, "blob", 0600, AT_SYMLINK_NOFOLLOW) = 0
1 fchmodat(4</store>, "blob", 0600) = 0
1 openat(4</store>, "blob", O_RDONLY|O_NOFOLLOW) = 6</store/blob>
1 utimensat(6</store/blob>, NULL, NULL, 0) = 0
1 linkat(4</store>, "old", 4</store>, "new", AT_SYMLINK_FOLLOW) = 0
1 symlinkat("outside", 4</store>, "new") = 0
1 unrecognized(0) = 0"#;
    let findings = audit(trace, &[Path::new("/store")], "status", Path::new("/work")).unwrap();
    assert_eq!(findings.len(), 5, "{findings:?}");
    assert!(findings[3].contains("fchmodat("));
    assert!(findings[4].contains("linkat("));
    assert!(findings[0].contains("/work/.wheat/config.lock"));
    assert!(findings[1].contains("/store/data"));
    assert!(findings[2].contains("/store/shard/blob"));
}

#[test]
fn private_store_trace_reads_resumed_calls_and_resolves_cwd_and_aliases() {
    let trace = r#"1 chdir("/store") = 0
1 clone(child_stack=NULL, flags=SIGCHLD) = 2
2 unlink("old") = 0
1 openat(AT_FDCWD</work>, "alias", O_RDWR <unfinished ...>
2 openat(4</store>, "with,comma", O_CREAT|O_EXCL|O_WRONLY, 0600) = 3</store/with,comma>
1 <... openat resumed>) = 3</store/referent>
1 ftruncate(3</store/referent>, 0) = 0"#;
    let findings = audit(trace, &[Path::new("/store")], "read", Path::new("/work")).unwrap();
    assert_eq!(findings.len(), 3, "{findings:?}");
    assert!(findings[0].contains("/store/old"));
    assert!(findings[2].contains("ftruncate"));
    assert!(findings[1].contains("/store/referent"));
    assert!(
        audit(
            "1 openat(AT_FDCWD, \"truncated\"..., O_WRONLY) = 0",
            &[],
            "x",
            Path::new("/")
        )
        .is_err()
    );
}
#[test]
fn private_store_trace_requires_a_real_base_and_checks_openat2() {
    let trace = r#"1 openat2(4</store>, "good", {flags=O_RDWR|O_NOFOLLOW, resolve=RESOLVE_BENEATH}, 24) = 3</store/good>
1 openat2(4</store>, "bad", {flags=O_RDWR, resolve=RESOLVE_BENEATH}, 24) = 3</store/bad>
1 openat(4<relative>, "bad", O_RDWR|O_NOFOLLOW) = -1 ENOTDIR (Not a directory)
1 openat(4</store>, "not\vutf-8\377", O_RDWR) = -1 ENOENT (No such file or directory)"#;
    let findings = audit(trace, &[Path::new("/store")], "open", Path::new("/store")).unwrap();
    assert_eq!(findings.len(), 3, "{findings:?}");
    assert!(findings[0].contains("/store/bad"));
    assert!(findings[1].contains("4<relative>"));
    assert!(findings[2].contains(r#""not\vutf-8\377""#));
}
#[test]
fn private_store_trace_attributes_only_git_writers_inside_the_live_held_stage() {
    let git = "/bin/git-test";
    let wheat = Path::new("/bin/wheat-test");
    let control = Path::new("/work/.wheat");
    let leaf = ".submodule-01a29b33-7a7b-7511-85b6-7458260cfdd8.tmp";
    let parent = format!("{}/{leaf}", control.display());
    let stage = format!("{parent}/checkout");
    let config = git::SUBMODULE_CONFIG
        .iter()
        .map(|arg| format!("{arg:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let trace = format!(
        r#"1 execve("/bin/wheat-test", ["wheat-test"], NULL) = 0
1 mkdirat(3</work/.wheat>, "{leaf}", 0700) = 0
1 mkdirat(4<{parent}>, "checkout", 0755) = 0
1 openat(4<{parent}>, "checkout", O_RDONLY|O_NOFOLLOW|O_DIRECTORY|O_CLOEXEC) = 5<{parent}/checkout>
1 clone(child_stack=NULL, flags=SIGCHLD) = 2
2 fchdir(5<{stage}>) = 0
2 execve("{git}", ["git", {config}, "clone", "--quiet", "--no-checkout", "--no-recurse-submodules", "--", "url", "."], NULL) = 0
2 unlink(".git/inside") = 0
1 unlink("{stage}/wheat-owned") = 0
2 rename(".git/inside", "/outside/leak") = 0
2 openat(AT_FDCWD, "leaf", O_RDWR) = 9</outside/alias>
2 openat(AT_FDCWD, "leaf", O_RDWR) = 9</work/.wheat/config.lock>
1 clone(child_stack=NULL, flags=SIGCHLD) = 3
3 chdir("{stage}") = 0
3 execve("{git}", ["git", {config}, "clone", "--quiet", "--no-checkout", "--no-recurse-submodules", "--", "url", "."], NULL) = 0
3 unlink(".git/no-fd") = 0
1 renameat2(4<{parent}>, "checkout", 8</work>, "published", RENAME_NOREPLACE) = 0
2 unlink(".git/after-publication") = 0"#
    );
    let handoff = Handoff {
        wheat: wheat.into(),
        tools: test_git_tools(),
        target: git::Target::Checkout {
            control: control.into(),
            url: "url".into(),
            pin: "unused".into(),
            may_fetch_pin: false,
        },
    };
    let report = audit_with_git(
        &trace,
        &[],
        "submodule-checkout",
        Path::new("/work"),
        Some(&handoff),
    )
    .unwrap();
    assert_eq!(
        report.checkout_handoffs.len(),
        1,
        "{:?}",
        report.checkout_handoffs
    );
    assert!(report.checkout_handoffs[0].contains("[pid 2]"));
    assert_eq!(report.findings.len(), 6, "{:?}", report.findings);
}
#[test]
fn private_store_trace_requires_vfs_provenance_and_exact_database_operands() {
    let trace = r#"1 unlink("/fixture/workspace/.wheat/stat.sqlite-wal") = 0
 > /bin/wheat(unixDelete+0x1) [0x12]
1 --- SIGCHLD {} ---
 > /bin/wheat(unixDelete+0x1) [0x12]
1 unlink("/fixture/workspace/.wheat/stat.sqlite-wal") = 0
1 unlink("/fixture/workspace/.wheat/stat.sqlite") = 0
 > /bin/wheat(unixDelete+0x1) [0x12]
1 unlink("/fixture/other/.wheat/stat.sqlite-wal") = 0
 > /bin/wheat(unixDelete+0x1) [0x12]
1 openat(AT_FDCWD, "/fixture/workspace/.wheat/stat.sqlite", O_RDWR|O_NOFOLLOW) = 9</other/alias>
 > /bin/wheat(unixOpen+0x1) [0x12]"#;
    let report = audit_with_git(trace, &[], "status", Path::new("/fixture"), None).unwrap();
    assert_eq!(report.sqlite_handoffs.len(), 1);
    assert_eq!(report.findings.len(), 4);
}

#[test]
fn private_store_trace_checks_size_writes_and_mappings_by_descriptor_origin() {
    let trace = r#"1 openat(AT_FDCWD</work>, "/store/bad", O_RDWR|O_CLOEXEC) = 3</store/bad>
1 fcntl(24<UNIX-STREAM:[1688653426->1688653427]>, F_DUPFD_CLOEXEC, 6) = 6<UNIX-STREAM:[1688653426->1688653427]>
1 dup2(7</dev/null<char 1:3>>, 8</dev/null<char 1:3>> ) = 8</dev/null<char 1:3>>
1 fcntl(12</store/unlinked>(deleted), F_GETFD) = 0x1 (flags FD_CLOEXEC)
1 openat(4</store>, "good", O_RDWR|O_NOFOLLOW) = 5</store/good>
1 clone(child_stack=NULL, flags=CLONE_FILES|SIGCHLD) = 2
2 dup2(5</store/good>, 4</store>) = 4</store/good>
1 fallocate(4</store/good>, 0, 0, 4096) = 0
1 pwrite64(4</store/good>, "x", 1, 0) = 1
2 mmap(NULL, 4096, PROT_READ, MAP_SHARED, 3</store/bad>, 0) = 0x1234
2 mmap(NULL, 4096, PROT_READ|PROT_WRITE, MAP_PRIVATE, 3</store/bad>, 0) = 0x2234
2 ftruncate(3</store/bad>, 0) = 0
1 close(4</store/good>) = 0
2 openat(AT_FDCWD</work>, "/store/again", O_RDONLY) = 4</store/again>
2 fallocate(4</store/again>, 0, 0, 4096) = -1 EBADF (Bad file descriptor)
2 dup2(3</store/bad>, 4</store/again>) = 4</store/bad>
1 write(4</store/bad, moved>(deleted), "x", 1) = 1
2 execve("/bin/helper", ["helper"], NULL) = 0
2 mmap(NULL, 4096, PROT_READ|PROT_WRITE, MAP_SHARED, 4</store/bad>, 0) = 0x3234"#;
    let findings = audit(trace, &[Path::new("/store")], "fd", Path::new("/work")).unwrap();
    let calls: Vec<_> = findings
        .iter()
        .map(|s| s.split_whitespace().nth(1).unwrap())
        .collect();
    assert_eq!(
        calls,
        ["openat", "mmap", "ftruncate", "fallocate", "write", "mmap"],
        "{findings:?}"
    );
}

#[test]
fn private_store_trace_replays_aliases_for_non_open_mutations() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let store = root.join("private");
    symlink("private", root.join("alias")).unwrap();
    let trace = r#"1 rename("alias", "renamed") = 0
1 symlink("renamed/inside", "leaf") = 0
1 chmod("leaf", 0600) = 0
1 unlink("leaf") = 0
1 rmdir("renamed/inside") = 0
1 rename("public", "renamed/published") = 0
1 unlink("renamed") = 0
1 mkdir("renamed", 0700) = 0
1 mkdir("renamed/inside", 0700) = 0"#;
    let report = audit_with_namespace(
        trace,
        &[&store],
        "path",
        &root,
        None,
        Namespace::snapshot(&root).unwrap(),
    )
    .unwrap();
    assert_eq!(report.findings.len(), 3, "{:?}", report.findings);
    assert!(report.findings[0].contains(&format!("chmod {}", store.join("inside").display())));
    assert!(report.findings[1].contains(&format!("rmdir {}", store.join("inside").display())));
    assert!(report.findings[2].contains(&format!("rename {}", store.join("published").display())));
}
#[test]
fn private_store_trace_requires_per_call_vfs_for_descriptor_mutations() {
    let trace = r#"1 openat(AT_FDCWD, "/fixture/workspace/.wheat/stat.sqlite-shm", O_RDWR|O_NOFOLLOW) = 3</fixture/workspace/.wheat/stat.sqlite-shm>
 > /bin/wheat(unixOpenSharedMemory+0x1) [0x12]
1 ftruncate(3</fixture/workspace/.wheat/stat.sqlite-shm>, 0) = 0
 > /bin/wheat(unixLockSharedMemory+0x1) [0x12]
1 mmap(NULL, 4096, PROT_READ|PROT_WRITE, MAP_SHARED, 3</fixture/workspace/.wheat/stat.sqlite-shm>, 0) = 0x12340000
 > /bin/wheat(unixShmMap+0x1) [0x12]
1 pwrite64(3</fixture/workspace/.wheat/stat.sqlite-shm>, "x", 1, 0) = 1"#;
    let report = audit_with_git(trace, &[], "status", Path::new("/fixture"), None).unwrap();
    assert_eq!(report.sqlite_handoffs.len(), 3);
    assert_eq!(report.findings.len(), 1);
    assert!(report.findings[0].contains("pwrite64"));
}

#[cfg(test)]
fn test_git_tools() -> git::Tools {
    git::Tools {
        path_entry: "/bin/git-test".into(),
        launcher: "/bin/git-test".into(),
        installed: None,
        dispatcher: Some("/bin/git-dispatch".into()),
        http: Some("/bin/http".into()),
        http_alias: "/bin/http".into(),
    }
}

#[test]
fn private_store_trace_projection_requires_exact_child_exec_and_held_cwd() {
    let root = Path::new("/work/.wheat/projections/git.git");
    let handoff = Handoff {
        wheat: "/bin/wheat-test".into(),
        tools: test_git_tools(),
        target: git::Target::Projection {
            path: root.into(),
            source: "/work/source".into(),
            reference: "refs/wheat/remote-cache/heads/main".into(),
            oid: "0123".into(),
            fetch: true,
        },
    };
    let trace = r#"1 execve("/bin/wheat-test", ["wheat-test"], NULL) = 0
1 openat(6</work/.wheat/projections>, "git.git", O_RDONLY|O_NOFOLLOW|O_DIRECTORY|O_CLOEXEC) = 7</work/.wheat/projections/git.git>
1 clone(child_stack=NULL, flags=SIGCHLD <unfinished ...>
2 fchdir(7</work/.wheat/projections/git.git> <unfinished ...>
1 <... clone resumed>) = 2
2 <... fchdir resumed>) = 0
2 execve("/bin/git-test", ["git", "--git-dir=.", "fetch", "--no-tags", "--no-write-fetch-head", "--", "/work/source", "+0123:refs/wheat/remote-cache/heads/main"], NULL) = 0
2 rename("refs/wheat/remote-cache/heads/main.lock", "refs/wheat/remote-cache/heads/main") = 0
2 rename("refs/wheat/remote-cache/heads/main", "refs/wheat/push") = 0
2 symlink("/outside", "refs/wheat/remote-cache/heads/main") = 0
2 openat(AT_FDCWD, "refs/wheat/remote-cache/heads/main", O_RDWR) = 4</outside>
2 openat(AT_FDCWD, "refs/wheat/remote-cache/heads/main.lock", O_RDWR) = 5</work/.wheat/projections/git.git/refs/wheat/remote-cache/heads/main.lock>
2 write(5</work/.wheat/projections/git.git/refs/wheat/remote-cache/heads/main.lock>, "bytes", 5) = 5
2 clone(child_stack=NULL, flags=SIGCHLD) = 3
3 execve("/bin/git-dispatch", ["git", "unpack-objects", "-q", "--pack_header=2,3"], NULL) = 0
3 mkdir("objects/01", 0777) = 0
3 mkdir("objects/info", 0777) = 0
2 clone(child_stack=NULL, flags=SIGCHLD) = 4
4 execve("/bin/git-dispatch", ["git", "maintenance", "run", "--auto", "--no-quiet", "--detach"], NULL) = 0
4 openat(AT_FDCWD, "objects/maintenance.lock", O_RDWR|O_CREAT|O_EXCL, 0666) = 6</work/.wheat/projections/git.git/objects/maintenance.lock>
4 clone(child_stack=NULL, flags=SIGCHLD) = 5
4 +++ exited with 0 +++
5 unlink("objects/maintenance.lock") = 0
5 execve("/bin/not-git", ["not-git"], NULL) = 0
5 unlink("objects/maintenance.lock") = -1 ENOENT (No such file or directory)
2 clone(child_stack=NULL, flags=SIGCHLD) = 6
6 unlink("refs/wheat/remote-cache/heads/main.lock") = 0
1 unlink("/work/.wheat/projections/git.git/refs/wheat/remote-cache/heads/main.lock") = 0
1 clone(child_stack=NULL, flags=SIGCHLD) = 7
7 chdir("/work/.wheat/projections/git.git") = 0
7 execve("/bin/git-test", ["git", "--git-dir=.", "fetch", "--no-tags", "--no-write-fetch-head", "--", "/work/source", "+0123:refs/wheat/remote-cache/heads/main"], NULL) = 0
7 unlink("refs/wheat/remote-cache/heads/main.lock") = 0
1 clone(child_stack=NULL, flags=SIGCHLD) = 8
8 fchdir(7</work/.wheat/projections/git.git>) = 0
8 execve("/bin/git-test", ["git", "--git-dir=.", "fetch", "--no-tags", "--no-write-fetch-head", "--", "/work/source", "+ffff:refs/wheat/remote-cache/heads/main"], NULL) = 0
8 unlink("refs/wheat/remote-cache/heads/main.lock") = 0
1 clone(child_stack=NULL, flags=SIGCHLD) = 9
9 openat(AT_FDCWD, "/work/.wheat/projections/git.git", O_RDONLY|O_DIRECTORY) = 7</work/.wheat/projections/git.git>
9 fchdir(7</work/.wheat/projections/git.git>) = 0
9 execve("/bin/git-test", ["git", "--git-dir=.", "fetch", "--no-tags", "--no-write-fetch-head", "--", "/work/source", "+0123:refs/wheat/remote-cache/heads/main"], NULL) = 0
9 unlink("refs/wheat/remote-cache/heads/main.lock") = 0
1 rename("/work/.wheat/projections/git.git", "/work/old") = 0
2 unlink("refs/wheat/remote-cache/heads/main.lock") = 0"#;
    let report = audit_with_git(
        trace,
        &[root],
        "git-pull-projection-fetch",
        Path::new("/work"),
        Some(&handoff),
    )
    .unwrap();
    assert_eq!(
        report.projection_handoffs.len(),
        8,
        "{:?}",
        report.projection_handoffs
    );
    assert_eq!(report.findings.len(), 12, "{:?}", report.findings);
    assert!(report.checkout_handoffs.is_empty());
}

#[test]
fn private_store_trace_only_attributes_the_optional_exact_pin_and_its_http_helper() {
    let control = Path::new("/work/.wheat");
    let leaf = ".submodule-01a29b33-7a7b-7511-85b6-7458260cfdd8.tmp";
    let parent = control.join(leaf);
    let parent = parent.display();
    let config = git::SUBMODULE_CONFIG
        .iter()
        .map(|arg| format!("{arg:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let trace = format!(
        r#"1 execve("/bin/wheat-test", ["wheat-test"], NULL) = 0
1 mkdirat(3</work/.wheat>, "{leaf}", 0700) = 0
1 mkdirat(4<{parent}>, "checkout", 0755) = 0
1 openat(4<{parent}>, "checkout", O_RDONLY|O_NOFOLLOW|O_DIRECTORY|O_CLOEXEC) = 5<{parent}/checkout>
1 clone(child_stack=NULL, flags=SIGCHLD) = 2
2 fchdir(5<{parent}/checkout>) = 0
2 execve("/bin/git-test", ["git", {config}, "fetch", "--quiet", "--no-recurse-submodules", "--", "origin", "0123"], NULL) = 0
2 openat(AT_FDCWD, ".git/FETCH_HEAD", O_WRONLY|O_CREAT, 0666) = 8<{parent}/checkout/.git/FETCH_HEAD>
2 unlink(".git/config") = 0
2 clone(child_stack=NULL, flags=SIGCHLD) = 3
3 execve("/bin/git-dispatch", ["git", "remote-http", "origin", "http://example/lib.git"], NULL) = 0
3 unlink(".git/objects/01/a") = 0
3 clone(child_stack=NULL, flags=SIGCHLD) = 4
4 execve("/bin/http", ["git-remote-http", "origin", "http://example/lib.git"], NULL) = 0
4 unlink(".git/objects/01/a") = 0
4 unlink(".git/config") = 0"#
    );
    for may_fetch_pin in [false, true] {
        let handoff = Handoff {
            wheat: "/bin/wheat-test".into(),
            tools: test_git_tools(),
            target: git::Target::Checkout {
                control: control.into(),
                url: "http://example/lib.git".into(),
                pin: "0123".into(),
                may_fetch_pin,
            },
        };
        let report = audit_with_git(
            &trace,
            &[],
            "submodule-pinned-fetch",
            Path::new("/work"),
            Some(&handoff),
        )
        .unwrap();
        assert_eq!(
            report.checkout_handoffs.len(),
            if may_fetch_pin { 2 } else { 0 },
            "{:?}",
            report.checkout_handoffs
        );
        assert_eq!(
            report.findings.len(),
            if may_fetch_pin { 3 } else { 5 },
            "{:?}",
            report.findings
        );
    }
}
