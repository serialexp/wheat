//! Sixth-review fixtures. Setup is untraced unless it is the operation under audit.

use super::*;
use crate::remote_support::{Server, serve};
use wheat_client::remote_config::RemoteConfig;
use wheat_store::{
    CollectableStructure, ImmutableObjectStore, PackedObjectStore, PublicationStore,
    SnapshotLimits, collect_structure, validate_heads,
};

pub(super) const MATRIX: &[(&str, Fixture)] = &[
    ("native-clone", native_clone),
    ("native-publish", native_publish),
    ("native-fetch", native_fetch),
    ("remote-labels", remote_labels),
    ("native-update", native_update),
    ("submodule-pinned-fetch", submodule_pinned_fetch),
    ("git-import", git_import),
    ("git-pull-projection-fetch", git_pull),
    ("init-materialize", init_materialize),
    ("derived-indexes", derived_indexes),
    ("chunked-add", chunked_add),
    ("maintenance-embedded", maintenance_embedded),
    ("maintenance-separate", maintenance_separate),
];

fn workspace_run(fixture: &Sandbox, workspace: &Path, args: &[&str]) -> Result<Output> {
    let mut command = fixture.command(&["--workspace", utf8(workspace)]);
    let output = command.current_dir(&fixture.root).args(args).output()?;
    successful(&command, output)
}

fn change(fixture: &Sandbox, workspace: &Path, path: &str, value: &str) -> Result<()> {
    workspace_run(
        fixture,
        workspace,
        &[
            "change", "new", "-m", path, "--path", path, "--value", value,
        ],
    )?;
    Ok(())
}

fn clone_setup(fixture: &Sandbox, server: &Server, name: &str) -> Result<PathBuf> {
    let workspace = fixture.root.join(name);
    // Don't share a local store between the two clients of the same remote.
    fixture.run(&[
        "clone",
        &server.url,
        utf8(&workspace),
        "--store-in-workspace",
    ])?;
    Ok(workspace)
}

fn remote_config(workspace: &Path) -> Result<RemoteConfig> {
    RemoteConfig::read(&workspace_store(workspace))?.context("missing native remote binding")
}

fn native_clone(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let server = serve(&fixture.root, &fixture.config);
    let writer = clone_setup(&fixture, &server, "writer")?;
    change(&fixture, &writer, "seed.txt", "published seed")?;
    workspace_run(&fixture, &writer, &["publish"])?;

    let workspace = fixture.root.join("reader");
    audit.run(
        "native-clone",
        &fixture.root,
        &[&fixture.stores, &workspace.join(".wheat")],
        &fixture.command(&["clone", &server.url, utf8(&workspace)]),
    )?;
    ensure!(
        fs::read(workspace.join("seed.txt"))? == b"published seed",
        "clone did not materialize published content"
    );
    ensure!(
        remote_config(&workspace)? == remote_config(&writer)?,
        "clone did not record the published head"
    );
    Ok(())
}

fn native_publish(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let repos = fixture.root.join("source");
    create_repository(&repos)?;
    let writer = fixture.workspace()?;
    change(&fixture, &writer, "sent.txt", "actual publish")?;
    ensure!(
        RemoteConfig::read(&workspace_store(&writer))?.is_none(),
        "publish fixture already has a remote"
    );
    // Start the receiver inside strace as well, to see the server's private writes.
    audit.run(
        "native-publish",
        &fixture.root,
        &[&repos, &fixture.stores, &writer.join(".wheat")],
        &child_command("native-publish")?,
    )?;
    let published = remote_config(&writer)?.last_fetched_head()?;
    let server = serve_repos_dir_configured(&repos, ServerConfig::new());
    let reader = clone_setup(&fixture, &server, "reader")?;
    ensure!(
        remote_config(&reader)?.last_fetched_head()? == published,
        "publish did not record the installed remote head"
    );
    ensure!(
        fs::read(reader.join("sent.txt"))? == b"actual publish",
        "server did not retain published content"
    );
    Ok(())
}

pub(super) fn publish_to_server(root: &Path) -> Result<()> {
    let server = serve_repos_dir_configured(&root.join("source"), ServerConfig::new());
    let writer = root.join("workspace");
    let mut command = wheat(
        &root.join("stores"),
        &root.join("config"),
        &[
            "--workspace",
            utf8(&writer),
            "publish",
            "--remote",
            &server.url,
            "--force",
        ],
    );
    let output = command.output()?;
    successful(&command, output)?;
    Ok(())
}

fn native_fetch(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let server = serve(&fixture.root, &fixture.config);
    let writer = clone_setup(&fixture, &server, "writer")?;
    let reader = clone_setup(&fixture, &server, "reader")?;
    let before = remote_config(&reader)?;
    change(&fixture, &writer, "first.txt", "first update")?;
    workspace_run(&fixture, &writer, &["publish"])?;

    fixture.workspace_trace(audit, "native-fetch", &reader, &["fetch"])?;
    let fetched = remote_config(&reader)?;
    ensure!(
        fetched != before && fetched == remote_config(&writer)?,
        "fetch did not advance its remote binding"
    );
    ensure!(
        !reader.join("first.txt").try_exists()?,
        "fetch unexpectedly materialized content"
    );
    workspace_run(&fixture, &reader, &["refresh"])?;
    ensure!(
        fs::read(reader.join("first.txt"))? == b"first update",
        "fetched objects could not be materialized"
    );
    Ok(())
}

fn remote_labels(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let server = serve(&fixture.root, &fixture.config);
    let workspace = clone_setup(&fixture, &server, "reader")?;
    let pattern = ".review/**";
    fixture.workspace_trace(
        audit,
        "remote-labels-add",
        &workspace,
        &["remote", "labels", "--add", pattern],
    )?;
    ensure!(
        remote_config(&workspace)?.shown_hidden_labels == [pattern],
        "remote label glob was not written"
    );
    fixture.workspace_trace(
        audit,
        "remote-labels-remove",
        &workspace,
        &["remote", "labels", "--remove", pattern],
    )?;
    ensure!(
        remote_config(&workspace)?.shown_hidden_labels.is_empty(),
        "remote label glob was not removed"
    );
    Ok(())
}

fn native_update(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let server = serve(&fixture.root, &fixture.config);
    let writer = clone_setup(&fixture, &server, "writer")?;
    let reader = clone_setup(&fixture, &server, "reader")?;
    change(&fixture, &writer, "incoming.txt", "incoming native bytes")?;
    workspace_run(&fixture, &writer, &["publish"])?;
    workspace_run(&fixture, &reader, &["fetch"])?;
    ensure!(
        !reader.join("incoming.txt").try_exists()?,
        "native workspace was not stale"
    );
    fixture.workspace_trace(audit, "native-update", &reader, &["refresh"])?;
    ensure!(
        fs::read(reader.join("incoming.txt"))? == b"incoming native bytes",
        "refresh did not update the workspace"
    );
    Ok(())
}

fn git_source(fixture: &Sandbox) -> Result<PathBuf> {
    let source = fixture.root.join("git-source");
    fs::create_dir(&source)?;
    git(&source, &["init", "-b", "main"]);
    git_commit(&source, "seed.txt", b"git seed\n", "initial Git commit")?;
    Ok(source)
}

fn git_commit(source: &Path, path: &str, contents: &[u8], message: &str) -> Result<()> {
    fs::write(source.join(path), contents)?;
    git(source, &["add", "--", path]);
    git(source, &["commit", "-m", message]);
    Ok(())
}

fn import_args<'a>(source: &'a Path, workspace: &'a Path) -> [&'a str; 5] {
    [
        "import",
        utf8(source),
        utf8(workspace),
        "--branch",
        "refs/heads/main",
    ]
}

fn git_import(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let source = git_source(&fixture)?;
    let workspace = fixture.root.join("workspace");
    audit.run(
        "git-import",
        &fixture.root,
        &[&fixture.stores, &workspace.join(".wheat")],
        &fixture.command(&import_args(&source, &workspace)),
    )?;
    ensure!(
        fs::read(workspace.join("seed.txt"))? == b"git seed\n",
        "Git import did not materialize the commit"
    );
    Ok(())
}

fn git_value(cwd: &Path, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    let output = command.current_dir(cwd).args(args).output()?;
    Ok(String::from_utf8(successful(&command, output)?.stdout)?
        .trim()
        .to_owned())
}

fn git_pull(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let source = git_source(&fixture)?;
    let workspace = fixture.root.join("workspace");
    fixture.run(&import_args(&source, &workspace))?;
    // Initialize the bare projection, but don't put the incoming commit in it.
    let receiver = fixture.root.join("receiver.git");
    git(&fixture.root, &["init", "--bare", utf8(&receiver)]);
    workspace_run(
        &fixture,
        &workspace,
        &["push", utf8(&receiver), "--to", "refs/heads/main"],
    )?;
    let store = workspace_store(&workspace);
    let projection = store.join("projections/git.git");
    git_commit(
        &source,
        "incoming.txt",
        b"incoming Git bytes\n",
        "incoming Git commit",
    )?;
    let tip = git_value(&source, &["rev-parse", "HEAD"])?;
    ensure!(
        !Command::new("git")
            .current_dir(&projection)
            .args(["cat-file", "-e", &tip])
            .output()?
            .status
            .success(),
        "projection already has the incoming Git commit"
    );
    ensure!(
        !workspace.join("incoming.txt").try_exists()?,
        "Git workspace was not stale"
    );
    let command = fixture.command(&["--workspace", utf8(&workspace), "pull", utf8(&source)]);
    let cache = "refs/wheat/remote-cache/heads/main";
    let handoff = |fetch| -> Result<_> {
        Ok(Handoff {
            wheat: WHEAT.into(),
            tools: git_tools()?,
            target: Target::Projection {
                path: projection.canonicalize()?,
                source: source.clone(),
                reference: cache.into(),
                oid: tip.clone(),
                fetch,
            },
        })
    };
    let roots = [&*fixture.stores, &*store];
    audit.run_with_handoff(
        "git-pull-projection-fetch",
        &fixture.root,
        &roots,
        &command,
        Some(&handoff(true)?),
    )?;
    ensure!(
        git_value(&projection, &["rev-parse", cache])? == tip,
        "Git pull did not fetch the incoming commit into the projection"
    );
    ensure!(
        fs::read(workspace.join("incoming.txt"))? == b"incoming Git bytes\n",
        "Git pull did not apply incoming content"
    );

    // Drop only the private ref; the object remains, so the second pull must
    // recreate the ref via update-ref, not re-fetch or rewrite workspace content.
    git(&projection, &["update-ref", "-d", cache]);
    audit.run_with_handoff(
        "git-projection-update-ref",
        &fixture.root,
        &roots,
        &command,
        Some(&handoff(false)?),
    )?;
    ensure!(
        git_value(&projection, &["rev-parse", cache])? == tip,
        "Git pull did not restore the cache ref for the existing object"
    );
    Ok(())
}
fn submodule_pinned_fetch(audit: &mut Audit) -> Result<()> {
    let (directory, workspace, base) = crate::submodules::private_store_trace_fixture();
    let root = directory.path().canonicalize()?;
    let source = root.join("lib");
    let served = root.join("served/lib.git");
    let pin = git_value(&source, &["rev-parse", "HEAD^"])?;
    // Clone over dumb HTTP sees only this new, unrelated advertised history.
    // The old pin remains a loose object on the server, available by exact ID.
    git(&source, &["checkout", "--orphan", "advertised"]);
    git_commit(&source, "lib.txt", b"unrelated\n", "unrelated history")?;
    git(
        &source,
        &["push", "--force", utf8(&served), "HEAD:refs/heads/main"],
    );
    git(&served, &["update-server-info"]);
    ensure!(
        served
            .join("objects")
            .join(&pin[..2])
            .join(&pin[2..])
            .is_file(),
        "expected pin to remain a loose HTTP object"
    );
    let stores = root.join("stores");
    let store = workspace_store(&workspace).canonicalize()?;
    let control = workspace.join(".wheat");
    let command = wheat(
        &stores,
        &root.join("config"),
        &[
            "--workspace",
            utf8(&workspace),
            "submodule",
            "update",
            "--base-url",
            &base,
        ],
    );
    let handoff = checkout_handoff(&workspace, &base, pin.clone(), true)?;
    audit.run_with_handoff(
        "submodule-pinned-fetch",
        &root,
        &[&stores, &store, &control],
        &command,
        Some(&handoff),
    )?;
    let checkout = workspace.join("vendor/lib");
    ensure!(
        git_value(&checkout, &["rev-parse", "HEAD"])? == pin,
        "checkout did not reach the pin"
    );
    ensure!(
        git_value(&checkout, &["rev-parse", "FETCH_HEAD"])? == pin,
        "Git never explicitly fetched the pin"
    );
    Ok(())
}

fn init_materialize(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.root.join("workspace");
    let control = workspace.join(".wheat");
    audit.run(
        "init-embedded",
        &fixture.root,
        &[&fixture.stores, &control],
        &fixture.command(&["init", utf8(&workspace), "--store-in-workspace"]),
    )?;
    ensure!(
        workspace_store(&workspace) == control.join("store"),
        "init did not create an embedded store"
    );
    change(&fixture, &workspace, "output.txt", "materialized bytes")?;
    ensure!(
        !workspace.join("output.txt").try_exists()?,
        "fixture already materialized the change"
    );
    fixture.workspace_trace(audit, "materialize-setup", &workspace, &["materialize"])?;
    ensure!(
        fs::read(workspace.join("output.txt"))? == b"materialized bytes",
        "materialize did not write the retained file"
    );
    Ok(())
}

fn derived_indexes(audit: &mut Audit) -> Result<()> {
    let fixture = Sandbox::new()?;
    let server = serve(&fixture.root, &fixture.config);
    let writer = clone_setup(&fixture, &server, "writer")?;
    let reader = clone_setup(&fixture, &server, "reader")?;
    change(&fixture, &writer, "same.txt", "remote version")?;
    workspace_run(&fixture, &writer, &["publish", "--keep-label"])?;
    change(&fixture, &reader, "same.txt", "local version")?;
    workspace_run(&fixture, &reader, &["fetch"])?;
    let joined = result(&workspace_run(
        &fixture,
        &reader,
        &["--format=json", "integrate"],
    )?)?;
    ensure!(
        joined["conflicted"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1),
        "fixture did not create a conflict: {joined}"
    );
    let store = workspace_store(&reader);
    ensure!(
        !store.join("paths.sqlite").try_exists()?
            && !store.join("conflicts.sqlite").try_exists()?,
        "fixture already populated the indexes"
    );
    let history = result(&fixture.workspace_trace(
        audit,
        "derived-path-history",
        &reader,
        &["--format=json", "log", "same.txt"],
    )?)?;
    ensure!(
        history["entries"]
            .as_array()
            .is_some_and(|entries| !entries.is_empty())
            && store.join("paths.sqlite").is_file(),
        "path history was not indexed: {history}"
    );
    let conflicts = result(&fixture.workspace_trace(
        audit,
        "derived-conflicts",
        &reader,
        &["--format=json", "conflicts"],
    )?)?;
    ensure!(
        conflicts["conflicts"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1)
            && store.join("conflicts.sqlite").is_file(),
        "conflict was not indexed: {conflicts}"
    );
    Ok(())
}

fn chunked_add(audit: &mut Audit) -> Result<()> {
    use wheat_core::{CHUNKED_CONTENT_THRESHOLD, ContentId};
    use wheat_store::RecordReferences;

    let fixture = Sandbox::new()?;
    let workspace = fixture.populated_workspace()?;
    let file = workspace.join("chunked.bin");
    let bytes = vec![0xa7; usize::try_from(CHUNKED_CONTENT_THRESHOLD)? + 1];
    fs::write(file, &bytes)?;
    let added = result(&fixture.workspace_trace(
        audit,
        "chunked-add",
        &workspace,
        &[
            "--format=json",
            "add",
            "chunked.bin",
            "-m",
            "chunked stream",
        ],
    )?)?;
    ensure!(
        added["paths"] == 1 && added["revision"].is_string(),
        "chunked file was not added: {added}"
    );
    let content = wheat_client::local::content_store(&workspace_store(&workspace))?;
    let records = content.record_references(&[ContentId::of(&bytes)])?;
    ensure!(
        matches!(records.as_slice(), [RecordReferences::Chunks(chunks)] if !chunks.is_empty()),
        "add did not create a chunk manifest: {records:?}"
    );
    Ok(())
}

fn maintenance_embedded(audit: &mut Audit) -> Result<()> {
    maintenance(audit, "embedded", true)
}

fn maintenance_separate(audit: &mut Audit) -> Result<()> {
    maintenance(audit, "separate", false)
}

fn maintenance(audit: &mut Audit, layout: &str, embedded: bool) -> Result<()> {
    let fixture = Sandbox::new()?;
    let workspace = fixture.root.join("workspace");
    if embedded {
        fixture.run(&["init", utf8(&workspace), "--store-in-workspace"])?;
    } else {
        let source = git_source(&fixture)?;
        fixture.run(&import_args(&source, &workspace))?;
    }
    workspace_run(
        &fixture,
        &workspace,
        &["change", "new", "-m", "maintenance seed"],
    )?;
    let store = workspace_store(&workspace);
    let control = workspace.join(".wheat");
    ensure!(
        store.starts_with(&control) == embedded,
        "wrong {layout} store location: {}",
        store.display()
    );
    // Superseded publications from the import and edits give GC real unreachable objects.
    // This file is above the loose-content cutoff but below the chunk threshold.
    let bytes = vec![0xbb; LARGE];
    fs::write(workspace.join("loose.bin"), &bytes)?;
    workspace_run(
        &fixture,
        &workspace,
        &["add", "loose.bin", "-m", "loose content"],
    )?;
    change(&fixture, &workspace, "after.txt", "another publication")?;
    let content = wheat_client::local::content_store(&store)?;
    let loose = content.path(wheat_core::ContentId::of(&bytes));
    ensure!(loose.is_file(), "fixture did not produce loose content");
    drop(content);
    let head = fs::read(store.join("repository.head"))?;
    let repacked = result(&fixture.workspace_trace(
        audit,
        &format!("repack-content-{layout}"),
        &workspace,
        &["--format=json", "repack", "--force"],
    )?)?;
    let generations = store.join("storage/content-generations");
    ensure!(
        repacked["validated"] == true
            && repacked["no_op"] == false
            && repacked["content_records"]
                .as_u64()
                .is_some_and(|count| count > 0)
            && generations.read_dir()?.next().transpose()?.is_some(),
        "did not create a content generation: {repacked}"
    );
    ensure!(
        !loose.try_exists()?,
        "repack did not retire the loose record"
    );

    // Model a reopen after losing the recorded content-generation check and
    // leaving a packed staging temporary behind. Restoring a loose file by
    // itself would not restore the corresponding catalog entry.
    let generation_check = generations.join("checked");
    if generation_check.try_exists()? {
        fs::remove_file(generation_check)?;
    }
    let stale = stale_packed_temporary(&workspace)?;
    fixture.workspace_trace(
        audit,
        &format!("recover-content-{layout}"),
        &workspace,
        &["validate"],
    )?;
    ensure!(
        !stale.try_exists()?,
        "recovery did not remove stale packed staging"
    );

    seed_unreachable_loose_object(&store)?;
    audit.run(
        &format!("gc-{layout}"),
        &fixture.root,
        &[&fixture.stores, &store, &control],
        &child_command("local-gc")?,
    )?;
    ensure!(
        fs::read(store.join("repository.head"))? == head,
        "maintenance changed repository authority"
    );
    let retired = store.join("storage/retired");
    ensure!(
        retired.read_dir()?.next().transpose()?.is_some(),
        "GC did not leave a retired sweep to recover"
    );
    fixture.workspace_trace(
        audit,
        &format!("recover-retired-{layout}"),
        &workspace,
        &["validate"],
    )?;
    ensure!(
        !retired.try_exists()?,
        "opening the store did not remove the retired sweep"
    );
    Ok(())
}

fn seed_unreachable_loose_object(store: &Path) -> Result<()> {
    // Force a valid, otherwise unused object through the real loose catalog
    // path, without manufacturing a large revision or editing SQLite by hand.
    let storage = store.join("storage");
    let objects = PackedObjectStore::open_with_loose_threshold(&storage, 0)?;
    let empty = wheat_core::DirectoryNode::default().id();
    // Use an object that is different from the empty root reachable in init.
    let bytes = wheat_core::DirectoryNode::new([(
        "unreachable".to_owned(),
        wheat_core::DirectoryEntry::Directory(empty),
    )])?
    .canonical_bytes();
    let id = wheat_core::ObjectId::of_canonical_bytes(&bytes);
    tokio::runtime::Runtime::new()?.block_on(objects.put_if_absent(id, &bytes))?;
    let encoded = id.to_string();
    ensure!(
        storage
            .join("loose-objects")
            .join(&encoded[..2])
            .join(&encoded[2..])
            .is_file(),
        "fixture did not create a loose object"
    );
    Ok(())
}

pub(super) fn collect_local_store(root: &Path) -> Result<()> {
    let store = workspace_store(&root.join("workspace"));
    let local = wheat_client::local::open(&store)?;
    // This disposable, single-workspace store has no other process or writer.
    // Use the same packed collection API as server GC, rather than wrapping
    // the store in a different server network layout just to invoke admin GC.
    let heads = std::collections::BTreeMap::from([((), local.heads.read()?.envelope)]);
    let pin = local.objects.pin();
    tokio::runtime::Runtime::new()?.block_on(async {
        let validated = validate_heads(&local.objects, heads.clone()).await?;
        let collected = collect_structure(
            &local.objects,
            &validated,
            &heads,
            SnapshotLimits::default(),
        )
        .await?;
        ensure!(
            collected.sweep.objects_dropped > 0 && collected.sweep.loose_objects_retired == 1,
            "GC did not remove unreachable packed and loose objects: {collected}"
        );
        Ok::<(), anyhow::Error>(())
    })?;
    // Let the traced child exit normally without releasing the read pin, as a
    // crash would. The next traced open must clean up the real sweep debris.
    std::mem::forget(pin);
    Ok(())
}
