//! Git LFS pointers through a staged import: a resolver's objects replace the
//! pointers, checked against them as they stream, and what cannot be expanded fails
//! the import closed unless the import keeps pointers. Also [`StageImportLimits`].

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::Mutex,
};

use sha2::{Digest, Sha256};
use wheat_core::{FileKind, FileValue, Tree, VerifiedContent};
use wheat_git::{
    StageImportLimits, StageImportOptions, StagedImportError, finalize_import,
    journal::{JournalError, LfsPolicy},
    lfs::{
        BlobResolver, BlobResolverError, LfsRequest, MissingLfsObject, MissingLfsReason,
        ResolvedBlob,
    },
    stage_import,
};
use wheat_store::{
    ContentStore, ContentStoreError, LocalPublicationStore, PackedObjectStore, RepositoryReader,
};

fn git(root: &Path, args: &[&str]) -> String {
    git_with_input(root, args, None)
}

fn git_with_input(root: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.unwrap_or_default())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// The pointer Git LFS commits for an object of `size` bytes named `oid`.
fn pointer_to(oid: [u8; 32], size: u64) -> Vec<u8> {
    format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {size}\n",
        hex::encode(oid)
    )
    .into_bytes()
}

fn pointer(object: &[u8]) -> Vec<u8> {
    pointer_to(sha256(object), object.len() as u64)
}

/// Stages `bytes` at `path` with Git file mode `mode` (`100644`, `100755`, `120000`).
fn add(root: &Path, mode: &str, path: &str, bytes: &[u8]) {
    let blob = git_with_input(root, &["hash-object", "-w", "--stdin"], Some(bytes));
    git(
        root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("{mode},{blob},{path}"),
        ],
    );
}

/// Commits the index and names the commit `branch`; returns the commit.
fn commit(root: &Path, message: &str, branch: &str) -> gix::ObjectId {
    git(root, &["commit", "-q", "-m", message]);
    git(root, &["branch", branch]);
    gix::ObjectId::from_hex(git(root, &["rev-parse", "HEAD"]).as_bytes()).unwrap()
}

fn repository() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    git(root.path(), &["init", "-q", "-b", "main"]);
    root
}

/// An LFS store in memory that counts what it is asked for.
#[derive(Default)]
struct Store {
    objects: Mutex<HashMap<[u8; 32], Vec<u8>>>,
    asked: Mutex<HashMap<[u8; 32], usize>>,
}

impl Store {
    fn with(objects: &[&[u8]]) -> Self {
        let store = Self::default();
        for object in objects {
            store.insert(sha256(object), object);
        }
        store
    }

    /// Serves `bytes` for `oid`, whatever their digest.
    fn insert(&self, oid: [u8; 32], bytes: &[u8]) {
        self.objects.lock().unwrap().insert(oid, bytes.to_vec());
    }

    fn asked(&self, object: &[u8]) -> usize {
        self.asked_for(sha256(object))
    }

    fn asked_for(&self, oid: [u8; 32]) -> usize {
        self.asked.lock().unwrap().get(&oid).copied().unwrap_or(0)
    }
}

impl BlobResolver for Store {
    fn resolve<'r>(
        &'r self,
        request: &LfsRequest<'_>,
    ) -> Result<ResolvedBlob<'r>, BlobResolverError> {
        *self
            .asked
            .lock()
            .unwrap()
            .entry(request.pointer.oid)
            .or_default() += 1;
        Ok(
            match self.objects.lock().unwrap().get(&request.pointer.oid) {
                Some(bytes) => ResolvedBlob::Stream(Box::new(std::io::Cursor::new(bytes.clone()))),
                None => ResolvedBlob::Missing,
            },
        )
    }
}

fn expanding(store: &Store) -> StageImportOptions<'_> {
    StageImportOptions {
        blob_resolver: Some(store),
        ..StageImportOptions::default()
    }
}

/// An import of one Git repository into `directory`.
struct Import<'a> {
    source: &'a Path,
    objects: PackedObjectStore,
    content: ContentStore,
    directory: &'a Path,
}

impl<'a> Import<'a> {
    fn new(source: &'a Path, directory: &'a Path) -> Self {
        let objects = PackedObjectStore::create(directory.join("storage")).unwrap();
        let content = objects.content_store();
        Self {
            source,
            objects,
            content,
            directory,
        }
    }

    async fn stage(&self, options: &StageImportOptions<'_>) -> Result<(), StagedImportError> {
        loop {
            let progress = stage_import(
                self.source,
                &self.directory.join("import.sqlite"),
                &self.objects,
                &self.content,
                None,
                options,
            )
            .await?;
            if progress.complete {
                return Ok(());
            }
        }
    }

    /// Stages and publishes everything, and returns each label's tree.
    async fn publish(&self, options: &StageImportOptions<'_>) -> BTreeMap<String, Tree> {
        self.stage(options).await.unwrap();
        let head = finalize_import(
            self.source,
            &self.directory.join("import.sqlite"),
            &self.objects,
            &self.content,
            &LocalPublicationStore::new(self.directory.join("repository.head")),
            "refs/heads/main",
            options,
        )
        .await
        .unwrap();
        let reader = RepositoryReader::new(&self.objects, &self.content);
        let envelope = reader.envelope(head.envelope).await.unwrap();
        reader.validate_complete(envelope.state).await.unwrap();
        let labels = reader.view_label_manifest(envelope.labels).await.unwrap();
        let repository = reader.hydrate(envelope.state).await.unwrap();
        labels
            .labels
            .iter()
            .map(|(name, label)| {
                (
                    name.clone(),
                    repository.view(label.view).unwrap().tree.clone(),
                )
            })
            .collect()
    }

    fn read(&self, tree: &Tree, path: &str) -> Vec<u8> {
        self.content.get(tree[path].content).unwrap().to_vec()
    }
}

fn value(bytes: &[u8], kind: FileKind) -> FileValue {
    FileValue {
        content: VerifiedContent::new(bytes.to_vec()).id(),
        kind,
    }
}

/// A large object, past the size the import holds whole, so it streams into chunks.
fn large_object() -> Vec<u8> {
    let mut bytes = vec![0_u8; 17 * 1024 * 1024 + 3];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = (index.wrapping_mul(2_654_435_761) >> 13) as u8;
    }
    bytes
}

#[tokio::test]
async fn pointers_expand_into_their_objects_and_each_object_streams_once() {
    let shared: &[u8] = b"the shared object\n";
    let tool: &[u8] = b"#!/bin/sh\necho tool\n";
    let linked: &[u8] = b"an object only a symlink points at\n";
    let crlf: &[u8] = b"line one\r\nline two\r\n";
    let large = large_object();
    let store = Store::with(&[shared, tool, linked, crlf, &large]);

    let history = repository();
    let r = history.path();
    add(r, "100644", "a.bin", &pointer(shared));
    add(r, "100644", "b.bin", &pointer(shared));
    add(r, "100755", "tool", &pointer(tool));
    // A symlink's target is never a pointer, whatever it says.
    add(r, "120000", "link", &pointer(linked));
    // Nor is a file that merely starts like one.
    let mentions = [pointer(shared).as_slice(), b"and more\n"].concat();
    add(r, "100644", "notes.txt", &mentions);
    // A gitlink has no blob to look at.
    add(
        r,
        "160000",
        "sub",
        b"1111111111111111111111111111111111111111",
    );
    commit(r, "pointers", "first");

    // The shared object again at a new path, and a pointer turning into another.
    add(r, "100644", "c.bin", &pointer(shared));
    add(r, "100644", "a.bin", &pointer(&large));
    commit(r, "more pointers", "second");

    // A pointer turning into an ordinary file, and an object whose text is CRLF.
    add(r, "100644", "b.bin", b"no longer a pointer\n");
    add(r, "100644", "crlf.txt", &pointer(crlf));
    commit(r, "less pointers", "third");

    let directory = tempfile::tempdir().unwrap();
    let import = Import::new(r, directory.path());
    let trees = import.publish(&expanding(&store)).await;

    let first = &trees["first"];
    assert_eq!(first["a.bin"], value(shared, FileKind::Regular));
    assert_eq!(import.read(first, "a.bin"), shared);
    assert_eq!(first["b.bin"], value(shared, FileKind::Regular));
    assert_eq!(first["tool"], value(tool, FileKind::Executable));
    assert_eq!(first["link"], value(&pointer(linked), FileKind::Symlink));
    assert_eq!(first["notes.txt"], value(&mentions, FileKind::Regular));
    assert_eq!(first["sub"].kind, FileKind::GitSubmodule);

    let second = &trees["second"];
    assert_eq!(second["a.bin"], value(&large, FileKind::Regular));
    assert_eq!(import.read(second, "a.bin"), large);
    assert_eq!(second["c.bin"], value(shared, FileKind::Regular));

    let main = &trees["main"];
    assert_eq!(
        main["b.bin"],
        value(b"no longer a pointer\n", FileKind::Regular)
    );
    // Expanded text is stored as any imported text is: with LF line endings.
    assert_eq!(
        main["crlf.txt"],
        value(b"line one\nline two\n", FileKind::Regular)
    );

    // Each object streamed once, though three paths in two commits name `shared`;
    // CRLF text takes a second pass to canonicalize.
    assert_eq!(store.asked(shared), 1);
    assert_eq!(store.asked(tool), 1);
    assert_eq!(store.asked(&large), 1);
    assert_eq!(store.asked(crlf), 2);
    assert_eq!(store.asked(linked), 0);
}

#[tokio::test]
async fn an_expanded_import_matches_a_plain_import_of_the_same_bytes() {
    let object: &[u8] = b"the object\r\nwith CRLF\r\n";
    let store = Store::with(&[object]);
    let pointers = repository();
    add(pointers.path(), "100644", "file", &pointer(object));
    commit(pointers.path(), "pointer", "first");
    add(pointers.path(), "100644", "file", b"edited\n");
    commit(pointers.path(), "edit", "second");
    let plain = repository();
    add(plain.path(), "100644", "file", object);
    commit(plain.path(), "pointer", "first");
    add(plain.path(), "100644", "file", b"edited\n");
    commit(plain.path(), "edit", "second");

    let expanded_directory = tempfile::tempdir().unwrap();
    let expanded = Import::new(pointers.path(), expanded_directory.path())
        .publish(&expanding(&store))
        .await;
    let plain_directory = tempfile::tempdir().unwrap();
    let direct = Import::new(plain.path(), plain_directory.path())
        .publish(&StageImportOptions::default())
        .await;
    assert_eq!(expanded, direct);
}

#[tokio::test]
async fn a_missing_object_fails_its_commit_closed_until_the_store_has_it() {
    let present: &[u8] = b"present\n";
    let missing: &[u8] = b"missing\n";
    let other: &[u8] = b"also missing\n";
    let history = repository();
    let r = history.path();
    add(r, "100644", "present", &pointer(present));
    commit(r, "present", "first");
    add(r, "100644", "missing", &pointer(missing));
    add(r, "100644", "other", &pointer(other));
    let failing = commit(r, "missing", "second");

    let store = Store::with(&[present]);
    let directory = tempfile::tempdir().unwrap();
    let import = Import::new(r, directory.path());
    let mut options = expanding(&store);
    options.limits.max_missing_lfs_reports = 1;
    let error = import.stage(&options).await.unwrap_err();
    let StagedImportError::MissingLfsObjects {
        missing: reported,
        total,
    } = error
    else {
        panic!("{error:?}");
    };
    assert_eq!(total, 2);
    assert_eq!(
        reported,
        vec![MissingLfsObject {
            oid: sha256(missing),
            size: missing.len() as u64,
            path: "missing".into(),
            commit: failing,
            reason: MissingLfsReason::NotFound,
        }]
    );

    // Nothing of the failed commit was kept, not even that the objects were missing:
    // once the store has them the import expands them. The commit before it was kept,
    // so its object is not streamed again.
    store.insert(sha256(missing), missing);
    store.insert(sha256(other), other);
    let main = &import.publish(&options).await["main"];
    assert_eq!(main["missing"], value(missing, FileKind::Regular));
    assert_eq!(main["other"], value(other, FileKind::Regular));
    assert_eq!(store.asked(present), 1);
    assert_eq!(store.asked(missing), 2);
    assert_eq!(store.asked(other), 2);
}

#[tokio::test]
async fn a_pointer_naming_extensions_is_never_expanded() {
    let object: &[u8] = b"cleaned by an extension\n";
    let mut extended = String::from_utf8(pointer(object)).unwrap();
    extended.insert_str(
        extended.find("oid").unwrap(),
        &format!("ext-0-foo sha256:{}\n", hex::encode(sha256(b"before"))),
    );
    let history = repository();
    add(history.path(), "100644", "file", extended.as_bytes());
    let at = commit(history.path(), "extended", "first");
    let store = Store::with(&[object]);

    let directory = tempfile::tempdir().unwrap();
    let error = Import::new(history.path(), directory.path())
        .stage(&expanding(&store))
        .await
        .unwrap_err();
    let StagedImportError::MissingLfsObjects { missing, total: 1 } = error else {
        panic!("{error:?}");
    };
    assert_eq!(missing[0].reason, MissingLfsReason::Extensions);
    assert_eq!(missing[0].commit, at);
    assert_eq!(store.asked(object), 0);
}

#[tokio::test]
async fn allowing_missing_objects_keeps_their_pointers() {
    let present: &[u8] = b"present\n";
    let missing = pointer(b"missing\n");
    let mut extended = String::from_utf8(pointer(present)).unwrap();
    extended.insert_str(
        extended.find("oid").unwrap(),
        &format!("ext-0-foo sha256:{}\n", hex::encode(sha256(b"before"))),
    );
    let history = repository();
    add(history.path(), "100644", "present", &pointer(present));
    add(history.path(), "100644", "missing", &missing);
    add(history.path(), "100644", "extended", extended.as_bytes());
    commit(history.path(), "pointers", "first");
    add(history.path(), "100644", "missing", b"replaced\n");
    commit(history.path(), "replace", "second");

    let store = Store::with(&[present]);
    let options = StageImportOptions {
        allow_missing_lfs_pointers: true,
        ..expanding(&store)
    };
    let directory = tempfile::tempdir().unwrap();
    let import = Import::new(history.path(), directory.path());
    let trees = import.publish(&options).await;
    let first = &trees["first"];
    assert_eq!(first["present"], value(present, FileKind::Regular));
    assert_eq!(first["missing"], value(&missing, FileKind::Regular));
    assert_eq!(import.read(first, "missing"), missing);
    assert_eq!(
        first["extended"],
        value(extended.as_bytes(), FileKind::Regular)
    );
    assert_eq!(
        trees["main"]["missing"],
        value(b"replaced\n", FileKind::Regular)
    );
}

#[tokio::test]
async fn an_object_unlike_its_pointer_fails_the_import() {
    let object: &[u8] = b"the object's bytes\n";
    let impostor: &[u8] = b"not the object bytes\n";
    let cases: [(Vec<u8>, &[u8]); 3] = [
        // Shorter than the pointer says.
        (pointer_to(sha256(object), object.len() as u64 + 1), object),
        // Longer.
        (pointer_to(sha256(object), object.len() as u64 - 1), object),
        // As long, but other bytes.
        (pointer(object), &impostor[..object.len()]),
    ];
    for (index, (pointer, served)) in cases.into_iter().enumerate() {
        let history = repository();
        add(history.path(), "100644", "file", &pointer);
        let at = commit(history.path(), "pointer", "first");
        let store = Store::default();
        store.insert(sha256(object), served);
        let directory = tempfile::tempdir().unwrap();
        let error = Import::new(history.path(), directory.path())
            .stage(&expanding(&store))
            .await
            .unwrap_err();
        let StagedImportError::LfsObjectInvalid {
            oid,
            path,
            commit,
            source,
        } = error
        else {
            panic!("case {index}: {error:?}");
        };
        assert_eq!(
            (oid.as_str(), path.as_str(), commit),
            (hex::encode(sha256(object)).as_str(), "file", at)
        );
        match index {
            0 => assert!(
                matches!(*source, ContentStoreError::ShorterThanExpected { .. }),
                "{source:?}"
            ),
            1 => assert!(
                matches!(*source, ContentStoreError::LongerThanExpected { .. }),
                "{source:?}"
            ),
            _ => assert!(
                matches!(*source, ContentStoreError::Sha256Mismatch { .. }),
                "{source:?}"
            ),
        }
    }
}

struct Unreachable;

impl BlobResolver for Unreachable {
    fn resolve<'r>(
        &'r self,
        _request: &LfsRequest<'_>,
    ) -> Result<ResolvedBlob<'r>, BlobResolverError> {
        Err("the LFS server is down".into())
    }
}

#[tokio::test]
async fn a_resolver_that_fails_fails_the_import() {
    let history = repository();
    add(history.path(), "100644", "file", &pointer(b"object\n"));
    commit(history.path(), "pointer", "first");
    let directory = tempfile::tempdir().unwrap();
    let error = Import::new(history.path(), directory.path())
        .stage(&StageImportOptions {
            blob_resolver: Some(&Unreachable),
            // Allowing missing objects does not cover a store that cannot be asked.
            allow_missing_lfs_pointers: true,
            ..StageImportOptions::default()
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, StagedImportError::LfsResolver { path, .. } if path == "file"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_journal_keeps_the_lfs_policy_it_was_staged_with() {
    let object: &[u8] = b"object\n";
    let store = Store::with(&[object]);
    let history = repository();
    add(history.path(), "100644", "file", &pointer(object));
    commit(history.path(), "pointer", "first");
    let directory = tempfile::tempdir().unwrap();
    let import = Import::new(history.path(), directory.path());
    import.stage(&expanding(&store)).await.unwrap();

    for (options, requested) in [
        (StageImportOptions::default(), LfsPolicy::Literal),
        (
            StageImportOptions {
                allow_missing_lfs_pointers: true,
                ..expanding(&store)
            },
            LfsPolicy::Expand {
                allow_missing: true,
            },
        ),
    ] {
        let error = import.stage(&options).await.unwrap_err();
        let StagedImportError::Journal(JournalError::LfsPolicyMismatch {
            journal,
            requested: actual,
        }) = error
        else {
            panic!("{error:?}");
        };
        assert_eq!(
            journal,
            LfsPolicy::Expand {
                allow_missing: false
            }
        );
        assert_eq!(actual, requested);
    }
    import.stage(&expanding(&store)).await.unwrap();
}

#[tokio::test]
async fn limits_bound_the_refs_an_import_pins() {
    let history = repository();
    add(history.path(), "100644", "file", b"file\n");
    commit(history.path(), "one", "first");
    git(history.path(), &["tag", "v1"]);
    // main, first and v1.
    let limited = |max_refs| StageImportOptions {
        limits: StageImportLimits {
            max_refs,
            ..StageImportLimits::default()
        },
        ..StageImportOptions::default()
    };

    let directory = tempfile::tempdir().unwrap();
    let error = Import::new(history.path(), directory.path())
        .stage(&limited(2))
        .await
        .unwrap_err();
    assert!(
        matches!(error, StagedImportError::TooManyRefs { limit: 2 }),
        "{error:?}"
    );
    let directory = tempfile::tempdir().unwrap();
    let trees = Import::new(history.path(), directory.path())
        .publish(&limited(3))
        .await;
    assert_eq!(trees.len(), 3);
}

#[tokio::test]
async fn limits_bound_the_files_an_import_stores() {
    // Longer than its pointer, which is within the limit.
    let object = [b'x'; 201];
    let object: &[u8] = &object;
    let store = Store::with(&[object]);
    let limited = |store| StageImportOptions {
        limits: StageImportLimits {
            max_file_bytes: 200,
            ..StageImportLimits::default()
        },
        ..expanding(store)
    };
    for bytes in [object.to_vec(), pointer(object)] {
        let history = repository();
        add(history.path(), "100644", "small", &[b'y'; 200]);
        commit(history.path(), "small", "first");
        add(history.path(), "100644", "file", &bytes);
        let at = commit(history.path(), "large", "second");
        let directory = tempfile::tempdir().unwrap();
        let error = Import::new(history.path(), directory.path())
            .stage(&limited(&store))
            .await
            .unwrap_err();
        let StagedImportError::FileTooLarge {
            commit,
            path,
            length,
            limit,
        } = error
        else {
            panic!("{error:?}");
        };
        assert_eq!(
            (commit, path.as_str(), length, limit),
            (at, "file", 201, 200)
        );
        // An object past the limit is not fetched.
        assert_eq!(store.asked(object), 0);
    }
}
