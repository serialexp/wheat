//! Linux syscall evidence for the private-store writer audit. This is a fixture
//! regression guard, not a sandbox or a proof about unexercised paths.

use std::{
    collections::HashMap,
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::{Component, Path, PathBuf},
};

#[path = "sqlite.rs"]
mod sqlite;
#[path = "submodule.rs"]
mod submodule;
pub(crate) use submodule::Tools as GitTools;

pub(crate) struct Report {
    pub(crate) findings: Vec<String>,
    pub(crate) checkout_handoffs: Vec<String>,
    pub(crate) sqlite_handoffs: Vec<String>,
}

#[cfg(test)]
fn audit(
    trace: &str,
    roots: &[&Path],
    operation: &str,
    initial_cwd: &Path,
) -> Result<Vec<String>, String> {
    Ok(audit_with_checkout(trace, roots, operation, initial_cwd, None)?.findings)
}

pub(crate) fn audit_with_checkout(
    trace: &str,
    roots: &[&Path],
    operation: &str,
    initial_cwd: &Path,
    checkout: Option<(&Path, &Path, &GitTools)>,
) -> Result<Report, String> {
    let mut checkout =
        checkout.map(|(wheat, control, tools)| submodule::Checkout::new(wheat, control, tools));
    let mut checkout_handoffs = Vec::new();
    let mut sqlite_handoffs = Vec::new();
    let mut unfinished = HashMap::new();
    let mut directories: HashMap<String, PathBuf> = HashMap::new();
    let mut findings = Vec::new();
    let mut lines = trace.lines().peekable();
    while let Some(line) = lines.next() {
        // Signals can also carry an unwind; those frames are not syscall evidence.
        if line.starts_with(" > ") {
            continue;
        }
        let Some((pid, text)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if pid.parse::<u32>().is_err() {
            return Err(format!("missing strace task id: {line}"));
        }
        let text = text.trim_start();
        if text.starts_with("+++ ") {
            directories.remove(pid);
            if let Some(checkout) = &mut checkout {
                checkout.exit(pid);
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
            .rsplit_once(") ")
            .ok_or_else(|| format!("missing result: {text}"))?;
        let result = result
            .trim_start()
            .strip_prefix("= ")
            .ok_or_else(|| text.to_owned())?;
        // strace prints the completed syscall's frames immediately underneath it,
        // without a task ID. Never carry frames forward to the next syscall.
        let frames = std::iter::from_fn(|| lines.next_if(|line| line.starts_with(" > ")));
        let vfs = sqlite::provenance(call, frames);
        let cwd = directories.get(pid).map_or(initial_cwd, PathBuf::as_path);
        if let Some(checkout) = &mut checkout {
            checkout.observe(pid, call, arguments, result)?;
        }
        if matches!(call, "clone" | "clone3" | "fork" | "vfork") {
            let child = result.split_whitespace().next().unwrap_or_default();
            if child.parse::<u32>().is_ok_and(|id| id > 0) {
                let inherited = cwd.to_owned();
                directories.entry(child.to_owned()).or_insert(inherited);
            }
            continue;
        }
        if result.starts_with("0") && matches!(call, "chdir" | "fchdir") {
            let next = if call == "chdir" {
                normalize(&cwd.join(quoted_path(arguments)?))
            } else {
                descriptor_path(arguments)?
                    .ok_or_else(|| format!("missing cwd annotation: {text}"))?
            };
            directories.insert(pid.to_owned(), next);
            continue;
        }
        let Some(layout) = mutation(call) else {
            continue;
        };
        let args = split_args(arguments)?;
        let flags = if let Some(index) = layout.open_flags {
            let flags = args.get(index).ok_or_else(|| text.to_owned())?;
            if !["O_WRONLY", "O_RDWR", "O_CREAT", "O_TRUNC", "O_TMPFILE"]
                .iter()
                .any(|flag| flags.contains(flag))
            {
                continue;
            }
            Some(*flags)
        } else {
            None
        };
        let stage = checkout
            .as_ref()
            .and_then(|checkout| checkout.writer_stage(pid));
        let mut within_stage = stage.is_some();
        let mut mutations = [None, None];
        for (operand, &(path_arg, dir_arg)) in layout.paths.iter().enumerate() {
            let raw_path = args.get(path_arg).ok_or_else(|| text.to_owned())?;
            if call == "utimensat" && *raw_path == "NULL" {
                // Linux's futimens uses a null path to mutate an already-open file.
                continue;
            }
            let spelling = quoted_path(raw_path)?;
            let descriptor = dir_arg.and_then(|i| args.get(i)).copied();
            let dir_path = descriptor.map(descriptor_path).transpose()?.flatten();
            let base = dir_path.as_deref().unwrap_or(cwd);
            let resolved = normalize(&base.join(&spelling));
            let private = |path: &Path| {
                roots.iter().any(|root| path.starts_with(root))
                    || path
                        .components()
                        .any(|component| component.as_os_str() == ".wheat")
            };
            // In addition to the lookup spelling, check a successful open's
            // actual kernel-reported destination (e.g. through a symlink).
            let actual = if flags.is_some() || call == "creat" {
                descriptor_path(result)?
            } else {
                None
            };
            within_stage &= stage.is_some_and(|stage| {
                let beneath = |path: &Path| path != stage && path.starts_with(stage);
                !spelling
                    .components()
                    .any(|part| part == Component::ParentDir)
                    && beneath(&resolved)
                    && actual.as_deref().is_none_or(beneath)
            });
            if !private(&resolved) && !actual.as_deref().is_some_and(private) {
                continue;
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
            if !(leaf && anchored && no_follow) {
                let reviewed = vfs.is_some_and(|vfs| {
                    sqlite::reviewed(operation, initial_cwd, &resolved, vfs)
                        && actual.as_deref().is_none_or(|path| path == resolved)
                        && (call != "openat"
                            || (actual.is_some()
                                && flags.is_some_and(|f| f.contains("O_NOFOLLOW"))))
                });
                mutations[operand] = Some((
                    actual.filter(|path| private(path)).unwrap_or(resolved),
                    reviewed,
                ));
            }
        }
        for (path, reviewed) in mutations.into_iter().flatten() {
            let finding = format!("{operation}: {call} {}: [pid {pid}] {text}", path.display());
            if within_stage {
                checkout_handoffs.push(finding);
            } else if reviewed {
                sqlite_handoffs.push(finding);
            } else {
                findings.push(finding);
            }
        }
    }
    if !unfinished.is_empty() {
        return Err("trace ended with unfinished syscalls".into());
    }
    Ok(Report {
        findings,
        checkout_handoffs,
        sqlite_handoffs,
    })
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
    let Some((fd, path)) = arg.split_once('<') else {
        return Ok(None);
    };
    if fd != "AT_FDCWD" && fd.parse::<u32>().is_err() {
        return Ok(None);
    }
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
            if b == b'>' {
                descriptor = false;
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
1 utimensat(4</store/blob>, NULL, NULL, 0) = 0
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
    assert_eq!(findings.len(), 2, "{findings:?}");
    assert!(findings[0].contains("/store/old"));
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
    let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
    let git = executable.display();
    let wheat = Path::new("/bin/wheat-test");
    let control = Path::new("/work/.wheat");
    let leaf = ".submodule-01a29b33-7a7b-7511-85b6-7458260cfdd8.tmp";
    let parent = format!("{}/{leaf}", control.display());
    let stage = format!("{parent}/checkout");
    let trace = format!(
        r#"1 execve("/bin/wheat-test", ["wheat-test"], NULL) = 0
1 mkdirat(3</work/.wheat>, "{leaf}", 0700) = 0
1 mkdirat(4<{parent}>, "checkout", 0755) = 0
1 clone(child_stack=NULL, flags=SIGCHLD) = 2
2 fchdir(5<{stage}>) = 0
2 execve("{git}", ["git", "clone", "--", "url", "."], NULL) = 0
2 unlink(".git/inside") = 0
1 unlink("{stage}/wheat-owned") = 0
2 rename(".git/inside", "/outside/leak") = 0
2 openat(AT_FDCWD, "leaf", O_RDWR) = 9</outside/alias>
2 openat(AT_FDCWD, "leaf", O_RDWR) = 9</work/.wheat/config.lock>
1 clone(child_stack=NULL, flags=SIGCHLD) = 3
3 chdir("{stage}") = 0
3 execve("{git}", ["git", "clone", "--", "url", "."], NULL) = 0
3 unlink(".git/no-fd") = 0
1 renameat2(4<{parent}>, "checkout", 8</work>, "published", RENAME_NOREPLACE) = 0
2 unlink(".git/after-publication") = 0"#
    );
    let tools = GitTools {
        launcher: executable,
        installed: None,
        dispatcher: None,
        http: None,
    };
    let report = audit_with_checkout(
        &trace,
        &[],
        "submodule-checkout",
        Path::new("/work"),
        Some((wheat, control, &tools)),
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
    let report = audit_with_checkout(trace, &[], "status", Path::new("/fixture"), None).unwrap();
    assert_eq!(report.sqlite_handoffs.len(), 1);
    assert_eq!(report.findings.len(), 4);
}
