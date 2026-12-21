//! Git submodules (gitlinks) through import, and `.gitmodules` validation.

use std::path::Path;

use wheat_core::{FileKind, FileValue};
#[cfg(unix)]
use wheat_git::submodule::{SubmoduleCheckoutError, checkout_submodule};
use wheat_git::{
    StageImportOptions, import_repository, stage_import,
    submodule::{
        CheckoutHead, GitmodulesError, ResolveUrlError, checkout_head, parse_gitmodules,
        resolve_submodule_url, validate_submodule_path, validate_submodule_url,
    },
};
use wheat_store::{ContentStore, LooseObjectStore, RepositoryReader};

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";
const ORPHAN: &str = "3333333333333333333333333333333333333333";

fn oid_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
        .collect()
}

fn gitlink(root: &Path, oid: &str, path: &str) {
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{oid},{path}"),
        ],
    );
}

/// A history whose `lib` is added as a gitlink, moves to another commit, becomes a
/// regular file, becomes a gitlink again beside an orphan one (no `.gitmodules` entry),
/// and is deleted. Each step has a branch named after it. The pinned commits are not
/// in the repository, as a submodule's commits never are.
fn gitlink_history() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    git(r, &["init", "-b", "main"]);
    std::fs::write(
        r.join(".gitmodules"),
        "[submodule \"lib\"]\n\tpath = lib\n\turl = https://example.com/lib.git\n",
    )
    .unwrap();
    git(r, &["add", ".gitmodules"]);
    gitlink(r, FIRST, "lib");
    git(r, &["commit", "-m", "add lib"]);
    git(r, &["branch", "added"]);

    gitlink(r, SECOND, "lib");
    git(r, &["commit", "-m", "move lib"]);
    git(r, &["branch", "moved"]);

    git(r, &["rm", "--cached", "-q", "lib"]);
    std::fs::write(r.join("lib"), "lib is a file\n").unwrap();
    git(r, &["add", "lib"]);
    git(r, &["commit", "-m", "lib becomes a file"]);
    git(r, &["branch", "file"]);

    git(r, &["rm", "--cached", "-q", "lib"]);
    std::fs::remove_file(r.join("lib")).unwrap();
    gitlink(r, FIRST, "lib");
    gitlink(r, ORPHAN, "vendor/orphan");
    git(
        r,
        &["commit", "-m", "lib is a submodule again, with an orphan"],
    );
    git(r, &["branch", "again"]);

    git(r, &["rm", "--cached", "-q", "lib"]);
    git(r, &["commit", "-m", "remove lib"]);
    root
}

#[tokio::test]
async fn gitlinks_import_as_pinned_submodule_entries_through_every_transition() {
    let history = gitlink_history();
    let directory = tempfile::tempdir().unwrap();
    let content = ContentStore::new(directory.path().join("content"));
    let imported = import_repository(history.path(), &content).unwrap();
    let tree = |branch: &str| {
        let view = imported.branches[&format!("refs/heads/{branch}")]
            .tip
            .resulting_view;
        imported.repository.view(view).unwrap().tree.clone()
    };
    let submodule = |hex: &str| FileValue {
        content: wheat_core::VerifiedContent::new(oid_bytes(hex)).id(),
        kind: FileKind::GitSubmodule,
    };

    assert_eq!(tree("added").get("lib"), Some(&submodule(FIRST)));
    assert_eq!(tree("moved").get("lib"), Some(&submodule(SECOND)));
    let file = tree("file")["lib"];
    assert_eq!(file.kind, FileKind::Regular);
    assert_eq!(content.get(file.content).unwrap(), b"lib is a file\n");
    let again = tree("again");
    assert_eq!(again.get("lib"), Some(&submodule(FIRST)));
    assert_eq!(again.get("vendor/orphan"), Some(&submodule(ORPHAN)));
    let main = tree("main");
    assert_eq!(main.get("lib"), None);
    assert_eq!(main.get("vendor/orphan"), Some(&submodule(ORPHAN)));
    // `.gitmodules` stays an ordinary file.
    assert_eq!(main[".gitmodules"].kind, FileKind::Regular);
    // The pinned id is the whole content, retained like any other.
    assert_eq!(
        content.get(submodule(SECOND).content).unwrap(),
        oid_bytes(SECOND)
    );
}

/// Staged import captures each commit against its parent, so it records the
/// transitions themselves; it must reach the same commit identities as the direct
/// importer, which compares whole trees.
#[tokio::test]
async fn staged_import_of_gitlinks_matches_the_direct_import() {
    let history = gitlink_history();
    let directory = tempfile::tempdir().unwrap();
    let objects = LooseObjectStore::new(directory.path().join("objects"));
    let content = ContentStore::new(directory.path().join("content"));
    let journal = directory.path().join("import.sqlite");
    let reference = import_repository(history.path(), &content).unwrap();
    loop {
        let progress = stage_import(
            history.path(),
            &journal,
            &objects,
            &content,
            Some(1),
            &StageImportOptions::default(),
        )
        .await
        .unwrap();
        if progress.complete {
            break;
        }
    }
    let reader = RepositoryReader::new(&objects, &content);
    assert_eq!(reference.commits.len(), 5);
    for expected in reference.commits.values() {
        let revision = reader.revision(expected.revision_id).await.unwrap();
        assert_eq!(revision.change_id, expected.change_id);
        let view = reader.view(expected.resulting_view).await.unwrap();
        assert_eq!(view.id(), expected.resulting_view);
    }
}

/// A file past the guarded bound is streamed rather than captured, and the gitlink on
/// the other side of the transition has no blob to stream.
#[tokio::test]
async fn a_streamed_file_turning_into_a_gitlink_and_back_imports_like_the_direct_import() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();
    git(r, &["init", "-b", "main"]);
    let mut large = vec![0_u8; 17 * 1024 * 1024];
    for (index, byte) in large.iter_mut().enumerate() {
        *byte = (index.wrapping_mul(31) >> 9) as u8;
    }
    std::fs::write(r.join("lib"), &large).unwrap();
    git(r, &["add", "lib"]);
    git(r, &["commit", "-q", "-m", "large file"]);
    git(r, &["branch", "large"]);
    let first_large = wheat_core::VerifiedContent::new(large.clone()).id();
    git(r, &["rm", "--cached", "-q", "lib"]);
    std::fs::remove_file(r.join("lib")).unwrap();
    gitlink(r, FIRST, "lib");
    git(r, &["commit", "-q", "-m", "lib becomes a submodule"]);
    git(r, &["branch", "submodule"]);
    git(r, &["rm", "--cached", "-q", "lib"]);
    large[0] ^= 1;
    std::fs::write(r.join("lib"), &large).unwrap();
    git(r, &["add", "lib"]);
    git(r, &["commit", "-q", "-m", "lib becomes a large file again"]);
    let second_large = wheat_core::VerifiedContent::new(large).id();

    // The direct importer holds whole files and refuses this one, so read the views
    // the staged import published.
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("repository");
    let head = wheat_git::atomic_import(r, &destination, "refs/heads/main")
        .await
        .unwrap();
    let objects = wheat_store::PackedObjectStore::open(destination.join("storage")).unwrap();
    let content = objects.content_store();
    let reader = RepositoryReader::new(&objects, &content);
    let envelope = reader.envelope(head.envelope).await.unwrap();
    reader.validate_complete(envelope.state).await.unwrap();
    let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
    let repository = reader.hydrate(envelope.state).await.unwrap();
    let lib = |label: &str| repository.view(labels.labels[label].view).unwrap().tree["lib"];
    assert_eq!(
        lib("large"),
        FileValue {
            content: first_large,
            kind: FileKind::Regular
        }
    );
    assert_eq!(
        lib("submodule"),
        FileValue {
            content: wheat_core::VerifiedContent::new(oid_bytes(FIRST)).id(),
            kind: FileKind::GitSubmodule
        }
    );
    assert_eq!(
        lib("main"),
        FileValue {
            content: second_large,
            kind: FileKind::Regular
        }
    );
}

/// The URL validator keeps local repositories out of `.gitmodules`; checkout refuses
/// them again on its own, through Git's protocol configuration, should a caller pass
/// one anyway. The directory it was given is left empty.
#[cfg(unix)]
#[test]
fn checkout_refuses_local_transports_even_when_asked_directly() {
    let root = tempfile::tempdir().unwrap();
    let library = root.path().join("lib");
    std::fs::create_dir(&library).unwrap();
    git(&library, &["init", "-q", "-b", "main"]);
    std::fs::write(library.join("file"), "file\n").unwrap();
    git(&library, &["add", "file"]);
    git(&library, &["commit", "-q", "-m", "one"]);
    let head = gix::ObjectId::from_hex(git(&library, &["rev-parse", "HEAD"]).as_bytes()).unwrap();

    for url in [
        library.to_str().unwrap().to_owned(),
        format!("file://{}", library.display()),
    ] {
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let stage = std::fs::File::open(&target).unwrap();
        let error = checkout_submodule(&url, &stage, head).unwrap_err();
        assert!(
            matches!(&error, SubmoduleCheckoutError::GitFailed { operation: "clone", stderr, .. }
                if stderr.contains("not allowed")),
            "{url}: {error}"
        );
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0, "{url}");
        std::fs::remove_dir(&target).unwrap();
    }
}

#[test]
fn checkout_head_tells_an_uninitialized_directory_from_a_checkout() {
    let root = tempfile::tempdir().unwrap();
    let empty = root.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_eq!(checkout_head(&empty).unwrap(), CheckoutHead::NotACheckout);

    let unborn = root.path().join("unborn");
    std::fs::create_dir(&unborn).unwrap();
    git(&unborn, &["init", "-q", "-b", "main"]);
    assert_eq!(checkout_head(&unborn).unwrap(), CheckoutHead::Unborn);

    std::fs::write(unborn.join("file"), "file\n").unwrap();
    git(&unborn, &["add", "file"]);
    git(&unborn, &["commit", "-q", "-m", "one"]);
    let head = git(&unborn, &["rev-parse", "HEAD"]);
    assert_eq!(
        checkout_head(&unborn).unwrap(),
        CheckoutHead::Commit(gix::ObjectId::from_hex(head.as_bytes()).unwrap())
    );

    // A worktree has a `.git` file, as a submodule checkout does.
    let worktree = root.path().join("worktree");
    git(
        &unborn,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            worktree.to_str().unwrap(),
        ],
    );
    assert!(worktree.join(".git").is_file());
    assert_eq!(
        checkout_head(&worktree).unwrap(),
        CheckoutHead::Commit(gix::ObjectId::from_hex(head.as_bytes()).unwrap())
    );
}

#[test]
fn gitmodules_entries_parse_with_their_path_url_and_branch() {
    let entries = parse_gitmodules(
        b"[submodule \"lib\"]\n\tpath = third_party/lib\n\turl = https://example.com/lib.git\n\tbranch = main\n\
          [submodule \"tools\"]\n\tpath = tools\n\turl = ../tools.git\n\
          [submodule \"ssh\"]\n\tpath = ssh\n\turl = ssh://git@example.com:2222/org/ssh.git\n",
    )
    .unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].name, "lib");
    assert_eq!(entries[0].path, "third_party/lib");
    assert_eq!(entries[0].url, "https://example.com/lib.git");
    assert_eq!(entries[0].branch.as_deref(), Some("main"));
    assert_eq!(entries[1].url, "../tools.git");
    assert_eq!(entries[1].branch, None);
    assert_eq!(entries[2].url, "ssh://git@example.com:2222/org/ssh.git");
}

#[test]
fn gitmodules_refuses_unsafe_urls() {
    for url in [
        "file:///etc/passwd",
        "file://localhost/repo",
        "ext::sh -c touch% /tmp/pwned",
        "ext::ssh -oProxyCommand=evil host",
        "-u./payload",
        "--upload-pack=touch /tmp/pwned",
        "ssh://-oProxyCommand=evil/repo",
        "ssh://user@-host/repo",
        "ssh://-user@host/repo",
        "git://example.com/repo.git",
        "ftp://example.com/repo.git",
        "git@example.com:org/repo.git",
        "example.com:repo",
        "/srv/git/repo.git",
        "repo.git",
        "https://",
        "https://example.com/repo%0a.git",
        "https://example.com/re po.git",
        "https://example.com:port/repo",
        "../",
        "../-flag",
        "../a/../../b",
        "./a//b",
    ] {
        assert!(
            validate_submodule_url(url).is_err(),
            "{url:?} should be refused"
        );
        let file = format!("[submodule \"x\"]\n\tpath = x\n\turl = {url}\n");
        assert!(
            matches!(
                parse_gitmodules(file.as_bytes()),
                Err(GitmodulesError::Invalid { .. } | GitmodulesError::Syntax(_))
            ),
            "{url:?} should make .gitmodules invalid"
        );
    }
    for url in [
        "https://example.com/repo.git",
        "http://example.com/repo",
        "ssh://git@example.com/org/repo.git",
        "ssh://[::1]:22/repo",
        "./repo.git",
        "../../org/repo.git",
    ] {
        validate_submodule_url(url).unwrap();
    }
}

#[test]
fn gitmodules_refuses_unsafe_paths_names_and_branches() {
    for path in [
        "",
        "/abs",
        "../escape",
        "a/../../escape",
        "a/./b",
        "a//b",
        ".git",
        "a/.GIT/hooks",
        "a/.git ./hooks",
        "-flag",
        "a/-flag",
        "a\\b",
        "a\u{1}b",
    ] {
        assert!(
            validate_submodule_path(path).is_err(),
            "{path:?} should be refused"
        );
    }
    validate_submodule_path("third_party/lib.git-mirror").unwrap();

    let refused = |file: &str| {
        assert!(
            matches!(
                parse_gitmodules(file.as_bytes()),
                Err(GitmodulesError::Invalid { .. })
            ),
            "{file:?} should be refused"
        );
    };
    refused("[submodule \"../../hooks\"]\n\tpath = x\n\turl = https://example.com/x\n");
    refused("[submodule \"-x\"]\n\tpath = x\n\turl = https://example.com/x\n");
    refused("[submodule \"x\"]\n\tpath = x\n\turl = https://example.com/x\n\tbranch = -evil\n");
    refused("[submodule \"x\"]\n\tpath = x\n\turl = https://example.com/x\n\tbranch = a..b\n");
    refused("[submodule \"x\"]\n\tpath = x\n\turl = https://example.com/x\n\tupdate = !rm -rf /\n");
    refused("[submodule \"x\"]\n\turl = https://example.com/x\n");
    refused("[submodule \"x\"]\n\tpath = x\n");
    refused("[submodule \"x\"]\n\tpath = ../x\n\turl = https://example.com/x\n");
}

#[test]
fn gitmodules_refuses_shared_and_nested_paths() {
    assert!(matches!(
        parse_gitmodules(
            b"[submodule \"a\"]\n\tpath = lib\n\turl = https://example.com/a\n\
              [submodule \"b\"]\n\tpath = lib\n\turl = https://example.com/b\n"
        ),
        Err(GitmodulesError::DuplicatePath { .. })
    ));
    assert!(matches!(
        parse_gitmodules(
            b"[submodule \"a\"]\n\tpath = lib\n\turl = https://example.com/a\n\
              [submodule \"c\"]\n\tpath = lib-c\n\turl = https://example.com/c\n\
              [submodule \"b\"]\n\tpath = lib/inner\n\turl = https://example.com/b\n"
        ),
        Err(GitmodulesError::NestedPath { .. })
    ));
}

#[test]
fn relative_urls_resolve_within_the_superproject_origin() {
    let base = Some("https://example.com/org/super.git");
    assert_eq!(
        resolve_submodule_url("../lib.git", base).unwrap(),
        "https://example.com/org/lib.git"
    );
    assert_eq!(
        resolve_submodule_url("./lib.git", base).unwrap(),
        "https://example.com/org/super.git/lib.git"
    );
    assert_eq!(
        resolve_submodule_url("../../other/lib.git", base).unwrap(),
        "https://example.com/other/lib.git"
    );
    assert_eq!(
        resolve_submodule_url("../lib", Some("ssh://git@example.com:2222/org/super/")).unwrap(),
        "ssh://git@example.com:2222/org/lib"
    );
    assert!(matches!(
        resolve_submodule_url("../../../escape.git", base),
        Err(ResolveUrlError::LeavesOrigin { .. })
    ));
    assert!(matches!(
        resolve_submodule_url("../lib.git", None),
        Err(ResolveUrlError::NoBase { .. })
    ));
    assert!(matches!(
        resolve_submodule_url("../lib.git", Some("file:///srv/super.git")),
        Err(ResolveUrlError::InvalidBase { .. })
    ));
    // An absolute URL needs no base and is kept as written.
    assert_eq!(
        resolve_submodule_url("https://example.com/x.git", None).unwrap(),
        "https://example.com/x.git"
    );
}
