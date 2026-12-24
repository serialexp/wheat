#![cfg(any(target_os = "linux", target_os = "macos"))]

//! `wheat clone` gets a whole history from the server's push, and `wheat fetch`
//! afterwards gets only what changed since the last fetch.

use crate::remote_support;

use std::fs;
use std::path::{Path, PathBuf};

use remote_support::{fails, git, ok, ok_json, serve, serve_store, workspace_store, write_config};

const COMMITS: usize = 80;

/// Commits `COMMITS` changes to a Git repository under `root`, one file each, and
/// returns it.
fn git_history(root: &Path) -> PathBuf {
    let git_work = root.join("git-work");
    fs::create_dir_all(&git_work).unwrap();
    git(&git_work, &["init", "-q", "-b", "main"]);
    for commit in 0..COMMITS {
        let path = git_work.join(format!("d{}/f{commit}.txt", commit % 5));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("commit {commit}\n")).unwrap();
        git(&git_work, &["add", "-A"]);
        git(
            &git_work,
            &["commit", "-q", "-m", &format!("commit {commit}")],
        );
    }
    git_work
}

#[test]
fn a_clone_needs_no_wants_and_a_fetch_brings_only_the_change() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);

    // A writer imports a Git history and publishes it.
    let git_work = git_history(root);
    let writer_stores = root.join("writer-stores");
    let writer = root.join("writer");
    ok(
        root,
        &writer_stores,
        &config,
        &[
            "import",
            git_work.to_str().unwrap(),
            writer.to_str().unwrap(),
        ],
    );
    // The imported history is unrelated to the server's, hence --force.
    ok(
        &writer,
        &writer_stores,
        &config,
        &["publish", "--remote", &server.url, "--force"],
    );

    // A reader clones it: everything comes in the push.
    let reader_stores = root.join("reader-stores");
    let reader = root.join("reader");
    let cloned = ok_json(
        root,
        &reader_stores,
        &config,
        &["clone", &server.url, reader.to_str().unwrap()],
    );
    assert_eq!(cloned["pulled"], 0, "{cloned}");
    assert_eq!(cloned["wants"], 0, "{cloned}");
    let clone_objects = cloned["objects"].as_u64().unwrap();
    assert!(clone_objects > 3 * 256, "{cloned}");
    ok(&reader, &reader_stores, &config, &["validate"]);

    // The writer adds one change; the reader fetches just that.
    ok(
        &writer,
        &writer_stores,
        &config,
        &[
            "change",
            "new",
            "--path",
            "late.txt",
            "--value",
            "late",
            "--message",
            "one more",
        ],
    );
    ok(&writer, &writer_stores, &config, &["publish"]);
    let fetched = ok_json(&reader, &reader_stores, &config, &["fetch"]);
    assert_eq!(fetched["up_to_date"], false, "{fetched}");
    assert_eq!(fetched["incremental"], true, "{fetched}");
    assert_eq!(fetched["pulled"], 0, "{fetched}");
    assert_eq!(fetched["content"], 1, "{fetched}");
    // Only the content the last fetch lacked is looked up, not all 61 files.
    assert_eq!(fetched["content_checked"], 1, "{fetched}");
    let fetch_objects = fetched["objects"].as_u64().unwrap();
    assert!(
        fetch_objects * 10 < clone_objects,
        "one change should bring a small part of the history: {fetched}"
    );
    ok(&reader, &reader_stores, &config, &["validate"]);

    // Nothing new: nothing moves.
    let again = ok_json(&reader, &reader_stores, &config, &["fetch"]);
    assert_eq!(again["up_to_date"], true, "{again}");
}

/// Adds a change in `workspace` that writes `name` to `<name>.txt`.
fn add_change(workspace: &Path, stores: &Path, config: &Path, name: &str) {
    ok(
        workspace,
        stores,
        config,
        &[
            "change",
            "new",
            "--path",
            &format!("{name}.txt"),
            "--value",
            name,
            "--message",
            name,
        ],
    );
}

/// The local head and the remote count their own generations, so a fetch may
/// cover several remote generations, and publishing several local changes at
/// once leaves nothing unpublished.
#[test]
fn a_fetch_catches_up_on_several_publishes_and_knows_its_own() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let clone = |name: &str| {
        let stores = root.join(format!("{name}-stores"));
        let workspace = root.join(name);
        ok(
            root,
            &stores,
            &config,
            &["clone", &server.url, workspace.to_str().unwrap()],
        );
        (workspace, stores)
    };
    let (writer, writer_stores) = clone("writer");
    let (reader, reader_stores) = clone("reader");

    // Two local changes in one publish: afterwards the writer is up to date.
    add_change(&writer, &writer_stores, &config, "a");
    add_change(&writer, &writer_stores, &config, "b");
    ok(&writer, &writer_stores, &config, &["publish"]);
    let own = ok_json(&writer, &writer_stores, &config, &["fetch"]);
    assert_eq!(own["up_to_date"], true, "{own}");

    // The reader catches up on both publishes in one fetch.
    add_change(&writer, &writer_stores, &config, "c");
    ok(&writer, &writer_stores, &config, &["publish"]);
    let fetched = ok_json(&reader, &reader_stores, &config, &["fetch"]);
    assert_eq!(fetched["up_to_date"], false, "{fetched}");
    assert_eq!(fetched["incremental"], true, "{fetched}");
    assert_eq!(fetched["content"], 3, "{fetched}");
    assert_eq!(fetched["content_checked"], 3, "{fetched}");
    ok(&reader, &reader_stores, &config, &["validate"]);
}

fn frontiers(workspace: &Path, stores: &Path, config: &Path) -> Vec<String> {
    let listed = ok_json(workspace, stores, config, &["frontier", "list"]);
    let mut frontiers: Vec<String> = listed["frontiers"]
        .as_array()
        .unwrap_or_else(|| panic!("{listed}"))
        .iter()
        .map(|view| {
            view.as_str()
                .unwrap_or_else(|| panic!("{listed}"))
                .to_owned()
        })
        .collect();
    frontiers.sort();
    frontiers
}

/// Work on both sides: a fetch keeps the local change beside the remote's, the result
/// publishes as a successor of the remote, and the other side fetches it back.
#[test]
fn a_fetch_keeps_local_work_beside_the_remotes() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let clone = |name: &str| {
        let stores = root.join(format!("{name}-stores"));
        let workspace = root.join(name);
        ok(
            root,
            &stores,
            &config,
            &["clone", &server.url, workspace.to_str().unwrap()],
        );
        (workspace, stores)
    };
    let (writer, writer_stores) = clone("writer");
    let (reader, reader_stores) = clone("reader");

    // Published without moving the label, the two changes stay frontiers of it.
    add_change(&writer, &writer_stores, &config, "remote");
    ok(
        &writer,
        &writer_stores,
        &config,
        &["publish", "--keep-label"],
    );
    add_change(&reader, &reader_stores, &config, "local");
    let local_only = frontiers(&reader, &reader_stores, &config);
    assert_eq!(local_only.len(), 1, "{local_only:?}");

    let fetched = ok_json(&reader, &reader_stores, &config, &["fetch"]);
    assert_eq!(fetched["up_to_date"], false, "{fetched}");
    assert_eq!(fetched["kept_local"], true, "{fetched}");
    ok(&reader, &reader_stores, &config, &["validate"]);
    let joined = frontiers(&reader, &reader_stores, &config);
    assert_eq!(joined.len(), 2, "{joined:?}");
    assert!(joined.contains(&local_only[0]), "{joined:?}");

    // Fetching again changes nothing, and the joined history publishes.
    let again = ok_json(&reader, &reader_stores, &config, &["fetch"]);
    assert_eq!(again["up_to_date"], true, "{again}");
    ok(
        &reader,
        &reader_stores,
        &config,
        &["publish", "--keep-label"],
    );

    let back = ok_json(&writer, &writer_stores, &config, &["fetch"]);
    assert_eq!(back["kept_local"], false, "{back}");
    ok(&writer, &writer_stores, &config, &["validate"]);
    assert_eq!(frontiers(&writer, &writer_stores, &config), joined);
}

/// Each durable append costs several fsyncs, so a fetch stores what it receives and
/// what its merge with local work makes together, not once per message or update:
/// one append for the fetched content and the objects.
#[test]
fn a_fetch_that_keeps_local_work_stores_it_in_one_append() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let clone = |name: &str| {
        let stores = root.join(format!("{name}-stores"));
        let workspace = root.join(name);
        ok(
            root,
            &stores,
            &config,
            &["clone", &server.url, workspace.to_str().unwrap()],
        );
        (workspace, stores)
    };
    let (writer, writer_stores) = clone("writer");
    let (reader, reader_stores) = clone("reader");
    for name in ["a/b/one", "c/two", "three"] {
        add_change(&writer, &writer_stores, &config, name);
    }
    ok(&writer, &writer_stores, &config, &["publish"]);
    add_change(&reader, &reader_stores, &config, "d/local");

    let trace = root.join("fetch-trace.json");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_wheat"))
        .current_dir(&reader)
        .args(["--format", "json", "fetch"])
        .env("WHEAT_STORE_HOME", &reader_stores)
        .env("XDG_CONFIG_HOME", &config)
        .env("WHEAT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fetched: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(fetched["result"]["kept_local"], true, "{fetched}");

    let document: serde_json::Value = serde_json::from_slice(&fs::read(&trace).unwrap()).unwrap();
    let appends = document["traceEvents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["name"] == "packed_append")
        .count();
    assert_eq!(appends, 1);
    ok(&reader, &reader_stores, &config, &["validate"]);
}

/// A server holding a published file too large to be packed, and a reader cloned before
/// it was published.
struct LargeFilePublished {
    server: remote_support::Server,
    config: PathBuf,
    reader: PathBuf,
    reader_stores: PathBuf,
    directory: tempfile::TempDir,
}

impl LargeFilePublished {
    /// The writer publishes with the arguments `publish`.
    fn new(publish: &[&str]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let config = root.join("config");
        write_config(&config);
        let server = serve(root, &config);
        let clone = |name: &str| {
            let workspace = root.join(name);
            let stores = root.join(format!("{name}-stores"));
            let clone = ["clone", &server.url, workspace.to_str().unwrap()];
            ok(root, &stores, &config, &clone);
            (workspace, stores)
        };
        let (writer, writer_stores) = clone("writer");
        let (reader, reader_stores) = clone("reader");

        // Incompressible.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let large: Vec<u8> = (0..512 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect();
        fs::write(writer.join("large.bin"), &large).unwrap();
        for args in [
            &["change", "new", "-m", "large"][..],
            &["add", "large.bin"],
            publish,
        ] {
            ok(&writer, &writer_stores, &config, args);
        }
        Self {
            server,
            config,
            reader,
            reader_stores,
            directory,
        }
    }

    /// Runs `wheat` with the flush of its large files failing, and requires that to be
    /// what stops it.
    fn fails_to_flush(&self, cwd: &Path, stores: &Path, args: &[&str]) {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_wheat"))
            .current_dir(cwd)
            .args(args)
            .env("WHEAT_STORE_HOME", stores)
            .env("XDG_CONFIG_HOME", &self.config)
            .env(
                "WHEAT_PUBLICATION_TEST_FAIL_BARRIER",
                "store.packed-loose-content.batch",
            )
            .env("WHEAT_PUBLICATION_TEST_FAIL_ERRNO", libc::EIO.to_string())
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {printed}");
        let error = std::io::Error::from_raw_os_error(libc::EIO).to_string();
        assert!(printed.contains(&error), "{args:?}: {printed}");
    }

    fn head(&self) -> Vec<u8> {
        fs::read(workspace_store(&self.reader).join("repository.head")).unwrap()
    }

    fn reader_frontiers(&self) -> Vec<String> {
        frontiers(&self.reader, &self.reader_stores, &self.config)
    }

    /// Runs the fetch `args` in the reader, first with a failing flush, which must leave
    /// its head and frontiers alone, then again without. Returns what the second printed.
    fn fetch_after_a_failed_flush(&self, args: &[&str]) -> serde_json::Value {
        let (reader, stores) = (&self.reader, &self.reader_stores);
        let before = self.head();
        let frontiers = self.reader_frontiers();
        self.fails_to_flush(reader, stores, args);
        assert_eq!(self.head(), before, "{args:?} moved the head");
        assert_eq!(self.reader_frontiers(), frontiers);

        let fetched = ok_json(reader, stores, &self.config, args);
        assert_eq!(fetched["up_to_date"], false, "{fetched}");
        assert_ne!(self.head(), before);
        ok(reader, stores, &self.config, &["validate"]);
        fetched
    }
}

/// The transfer arrives whole, but the flush that would make its large file durable
/// fails. A fetch then leaves the head it had, and a clone leaves no store; both
/// succeed when run again.
#[test]
fn a_clone_or_fetch_that_cannot_flush_its_content_moves_no_head() {
    let published = LargeFilePublished::new(&["publish"]);
    published.fetch_after_a_failed_flush(&["fetch"]);

    let root = published.directory.path();
    let (late, late_stores) = (root.join("late"), root.join("late-stores"));
    let clone = ["clone", &published.server.url, late.to_str().unwrap()];
    published.fails_to_flush(root, &late_stores, &clone);
    let left: Vec<_> = walk_files(&late_stores);
    assert!(
        !left.iter().any(|path| path.ends_with("repository.head")),
        "{left:?}"
    );
    ok(root, &late_stores, &published.config, &clone);
    ok(&late, &late_stores, &published.config, &["validate"]);
}

/// A forced fetch drops local work only once what replaces it is durable.
#[test]
fn a_forced_fetch_that_cannot_flush_its_content_keeps_the_head_and_local_work() {
    let published = LargeFilePublished::new(&["publish", "--keep-label"]);
    let (reader, stores) = (&published.reader, &published.reader_stores);
    add_change(reader, stores, &published.config, "local");
    let local = published.reader_frontiers();
    assert_eq!(local.len(), 1, "{local:?}");

    published.fetch_after_a_failed_flush(&["fetch", "--force"]);
    let forced = published.reader_frontiers();
    assert_eq!(forced.len(), 1, "{forced:?}");
    assert_ne!(forced, local);
}

/// A fetch that joins local work with the remote's moves the head to the join only once
/// both the transfer and the join are durable.
#[test]
fn a_fetch_joining_local_work_that_cannot_flush_its_content_moves_no_head() {
    let published = LargeFilePublished::new(&["publish", "--keep-label"]);
    let (reader, stores) = (&published.reader, &published.reader_stores);
    add_change(reader, stores, &published.config, "local");
    let local = published.reader_frontiers();
    assert_eq!(local.len(), 1, "{local:?}");

    let fetched = published.fetch_after_a_failed_flush(&["fetch"]);
    assert_eq!(fetched["kept_local"], true, "{fetched}");
    let joined = published.reader_frontiers();
    assert_eq!(joined.len(), 2, "{joined:?}");
    assert!(joined.contains(&local[0]), "{joined:?}");
}

/// Every file under `directory`, which need not exist.
fn walk_files(directory: &Path) -> Vec<PathBuf> {
    let mut pending = vec![directory.to_owned()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files
}

/// `--force` validates the remote head before replacing local work, even when the
/// remote has not moved since the clone.
#[test]
fn a_forced_fetch_validates_the_unchanged_remote_before_dropping_local_work() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let stores = root.join("stores");
    let workspace = root.join("workspace");
    ok(
        root,
        &stores,
        &config,
        &["clone", &server.url, workspace.to_str().unwrap()],
    );
    let published = frontiers(&workspace, &stores, &config);

    add_change(&workspace, &stores, &config, "dropped");
    assert_ne!(frontiers(&workspace, &stores, &config), published);
    let forced = span_names(&workspace, &stores, &config, &["fetch", "--force"]);
    // The full verifier records this span once; incremental validation does not.
    assert_eq!(count(&forced, "verify_lineage_semantics"), 1, "{forced:?}");
    assert_eq!(frontiers(&workspace, &stores, &config), published);
}

/// A label moved differently on each side stops the fetch and names it.
#[test]
fn a_label_moved_on_both_sides_stops_the_fetch() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let clone = |name: &str| {
        let stores = root.join(format!("{name}-stores"));
        let workspace = root.join(name);
        ok(
            root,
            &stores,
            &config,
            &["clone", &server.url, workspace.to_str().unwrap()],
        );
        (workspace, stores)
    };
    let (writer, writer_stores) = clone("writer");
    let (reader, reader_stores) = clone("reader");
    let label_tip = |workspace: &Path, stores: &Path, name: &str| {
        add_change(workspace, stores, &config, name);
        let tip = frontiers(workspace, stores, &config).pop().unwrap();
        ok(
            workspace,
            stores,
            &config,
            &["label", "create", "shared", "--view", &tip],
        );
    };
    label_tip(&writer, &writer_stores, "remote");
    ok(&writer, &writer_stores, &config, &["publish"]);
    label_tip(&reader, &reader_stores, "local");

    let refused = fails(&reader, &reader_stores, &config, &["fetch"]);
    assert!(
        refused.contains("labels were moved differently"),
        "{refused}"
    );
    assert!(refused.contains("shared"), "{refused}");
}

/// Points the head of `store` at a forged state: its own, except that the retained
/// changes leave out the changes its change map names.
fn forge_unretained_changes(store: &Path) {
    use wheat_core::RepositoryEnvelopeRecord;
    use wheat_store::{
        ImmutableObjectStore, LocalPublicationStore, PackedObjectStore, PublicationStore,
        RepositoryReader, RetainedSetStore,
    };

    let heads = LocalPublicationStore::new(store.join("repository.head"));
    let objects = PackedObjectStore::open(store.join("storage")).unwrap();
    let content = objects.content_store();
    let reader = RepositoryReader::new(&objects, &content);
    let head = heads.read().unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let forged = runtime.block_on(async {
        let envelope = reader.envelope(head.envelope).await.unwrap();
        let mut state = reader.state(envelope.state).await.unwrap();
        state.retained_changes = RetainedSetStore::new(&objects).empty_root().await.unwrap();
        objects
            .put_if_absent(state.id().into(), &state.canonical_bytes())
            .await
            .unwrap();
        let forged = RepositoryEnvelopeRecord {
            state: state.id(),
            labels: envelope.labels,
        };
        objects
            .put_if_absent(forged.id().into(), &forged.canonical_bytes())
            .await
            .unwrap();
        forged.id()
    });
    heads
        .compare_and_advance(head, head.next(forged).unwrap())
        .unwrap();
}

/// Nothing a clone receives is trusted, so it checks the whole head before keeping it.
#[test]
fn a_clone_refuses_a_forged_head() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server_stores = root.join("server-stores");
    let source = root.join("source");
    ok(
        root,
        &server_stores,
        &config,
        &["init", source.to_str().unwrap()],
    );
    add_change(&source, &server_stores, &config, "forged");
    let store = workspace_store(&source);
    forge_unretained_changes(&store);
    let server = serve_store(&store);

    let reader = root.join("reader");
    let refused = fails(
        root,
        &root.join("reader-stores"),
        &config,
        &["clone", &server.url, reader.to_str().unwrap()],
    );
    assert!(
        refused.contains("the remote's head failed validation"),
        "{refused}"
    );
}

/// A forced publish can drop history a reader already fetched. A fetch checks only
/// what the remote added to its last fetch, so it refuses the rewritten head and says
/// how to take it; `--force` checks the whole head and takes it.
#[test]
fn a_fetch_refuses_a_rewritten_remote_unless_forced() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let clone = |name: &str| {
        let stores = root.join(format!("{name}-stores"));
        let workspace = root.join(name);
        ok(
            root,
            &stores,
            &config,
            &["clone", &server.url, workspace.to_str().unwrap()],
        );
        (workspace, stores)
    };
    let (writer, writer_stores) = clone("writer");
    let (reader, reader_stores) = clone("reader");
    add_change(&writer, &writer_stores, &config, "dropped");
    ok(&writer, &writer_stores, &config, &["publish"]);
    ok(&reader, &reader_stores, &config, &["fetch"]);

    // An unrelated history, which lacks the reader's fetched change, replaces it.
    let other_stores = root.join("other-stores");
    let other = root.join("other");
    ok(
        root,
        &other_stores,
        &config,
        &["init", other.to_str().unwrap()],
    );
    add_change(&other, &other_stores, &config, "kept");
    // Its `main` lacks the change the remote's holds: replacing that needs
    // `--force-label` as well.
    let refused = fails(
        &other,
        &other_stores,
        &config,
        &["publish", "--remote", &server.url, "--force"],
    );
    assert!(refused.contains("label main would move"), "{refused}");
    ok(
        &other,
        &other_stores,
        &config,
        &[
            "publish",
            "--remote",
            &server.url,
            "--force",
            "--force-label",
        ],
    );

    let refused = fails(&reader, &reader_stores, &config, &["fetch"]);
    assert!(
        refused.contains("the remote's head failed validation"),
        "{refused}"
    );
    assert!(refused.contains("wheat fetch --force"), "{refused}");
    let forced = ok_json(&reader, &reader_stores, &config, &["fetch", "--force"]);
    assert_eq!(forced["up_to_date"], false, "{forced}");
    ok(&reader, &reader_stores, &config, &["validate"]);
}

/// Runs `wheat` with a trace and returns the names of the spans it recorded.
fn span_names(cwd: &Path, stores: &Path, config: &Path, args: &[&str]) -> Vec<String> {
    let trace = cwd.parent().unwrap().join("spans.json");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_wheat"))
        .current_dir(cwd)
        .args(args)
        .env("WHEAT_STORE_HOME", stores)
        .env("XDG_CONFIG_HOME", config)
        .env("WHEAT_TRACE", &trace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "wheat {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: serde_json::Value = serde_json::from_slice(&fs::read(&trace).unwrap()).unwrap();
    fs::remove_file(&trace).unwrap();
    document["traceEvents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["ph"] != "E")
        .filter_map(|event| event["name"].as_str().map(str::to_owned))
        .collect()
}

fn count(names: &[String], name: &str) -> usize {
    names.iter().filter(|recorded| *recorded == name).count()
}

/// A clone checks the history it receives once, and the local commands after it trust
/// the store instead of checking all of its history again.
#[test]
fn a_clone_validates_once_and_local_commands_trust_the_store() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let (writer, writer_stores) = (root.join("writer"), root.join("writer-stores"));
    ok(
        root,
        &writer_stores,
        &config,
        &["clone", &server.url, writer.to_str().unwrap()],
    );
    add_change(&writer, &writer_stores, &config, "one");
    ok(&writer, &writer_stores, &config, &["publish"]);

    let (reader, stores) = (root.join("reader"), root.join("reader-stores"));
    let clone = ["clone", &server.url, reader.to_str().unwrap()];
    let cloned = span_names(root, &stores, &config, &clone);
    assert_eq!(count(&cloned, "validate_bootstrap"), 1);
    assert_eq!(count(&cloned, "validate_complete"), 0);
    for args in [
        &["frontier", "list"][..],
        &["labels"],
        &["label", "create", "kept"],
        &["switch", "kept"],
    ] {
        let names = span_names(&reader, &stores, &config, args);
        assert_eq!(count(&names, "validate_complete"), 0, "wheat {args:?}");
    }
    // The span is recorded where full validation does run.
    let validated = span_names(&reader, &stores, &config, &["validate"]);
    assert_eq!(count(&validated, "validate_complete"), 1);
}

/// A store no clone or publish tied to a remote has none to fetch from: fetch and pull
/// say so as bad input, with advice that works, and following it does.
#[test]
fn fetching_into_a_store_that_tracks_no_remote_says_how_to_start() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let config = root.join("config");
    write_config(&config);
    let server = serve(root, &config);
    let stores = root.join("local-stores");
    let local = root.join("local");
    ok(root, &stores, &config, &["init", local.to_str().unwrap()]);

    for args in [
        vec!["fetch"],
        vec!["fetch", "--remote", &server.url],
        vec!["pull"],
        vec!["pull", &server.url],
    ] {
        let refused = remote_support::fails_json(&local, &stores, &config, &args);
        assert_eq!(
            refused["error"]["code"], "invalid_input",
            "{args:?}: {refused}"
        );
        assert!(
            refused["error"]["message"]
                .as_str()
                .unwrap()
                .contains("wheat publish --remote"),
            "{args:?}: {refused}"
        );
    }

    // The local history is unrelated to the server's, hence --force.
    ok(
        &local,
        &stores,
        &config,
        &["publish", "--remote", &server.url, "--force"],
    );
    ok(&local, &stores, &config, &["fetch"]);
}
