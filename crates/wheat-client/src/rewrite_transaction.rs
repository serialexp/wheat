//! Recoverable store-scoped metadata transactions for history rewrites.
//!
//! Graph planning is intentionally outside this module.  A planner supplies the exact old and
//! new workspace metadata plus the two repository heads.  This layer authenticates and locks the
//! registry snapshot, durably records both sides, and makes recovery an all-old/all-new decision.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wheat_store::{PublicationBarrier, RepositoryHead};

use crate::{
    local::LocalRepository,
    materialization::WorkspaceLock,
    sys::{self, Creation, OpenFile, Rename, verified_path::single_link},
    workspace_metadata::{SerializedHead, WorkspaceMetadata},
    workspace_registry::{WorkspacePin, WorkspaceRegistry},
    workspace_registry_service,
};

const FORMAT: &str = "wheat-store-rewrite-transaction";
const VERSION: u32 = 1;
const TRANSACTION_FILE: &str = "rewrite-transaction.json";
const RETIRED_TRANSACTION_FILE: &str = ".rewrite-transaction.retired";
const LOCK_FILE: &str = "rewrite.lock";
const MAX_WORKSPACES: usize = 4096;
const MAX_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct WorkspaceRewrite {
    pub root: PathBuf,
    pub old: WorkspaceMetadata,
    pub new: WorkspaceMetadata,
}

#[derive(Clone, Debug)]
pub struct RewritePlan {
    pub expected_head: RepositoryHead,
    pub proposed_head: RepositoryHead,
    pub workspaces: Vec<WorkspaceRewrite>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transaction {
    format: String,
    version: u32,
    store_id: Uuid,
    expected_head: SerializedHead,
    proposed_head: SerializedHead,
    workspaces: Vec<TransactionWorkspace>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransactionWorkspace {
    root: PathBuf,
    old: WorkspaceMetadata,
    new: WorkspaceMetadata,
    old_pin: WorkspacePin,
    new_pin: WorkspacePin,
}

#[cfg(test)]
fn begin<'a>(store_root: &'a Path, plan: RewritePlan) -> Result<RewriteGuard<'a>> {
    let guard = RewriteGuard::acquire(store_root)?;
    stage_with_guard(plan, &guard)?;
    Ok(guard)
}

#[cfg(test)]
fn recover(store_root: &Path, repository: &LocalRepository) -> Result<()> {
    let _operation = StoreOperationGuard::acquire(store_root, repository)?;
    Ok(())
}

fn stage_with_guard(plan: RewritePlan, guard: &RewriteGuard<'_>) -> Result<()> {
    let store_root = guard.store_root;
    settle_retired_transaction(&guard.directory)?;
    ensure!(
        sys::entry_kind_at(&guard.directory, TRANSACTION_FILE)?.is_none(),
        "a store rewrite transaction already requires recovery"
    );
    let store = crate::workspace_metadata::StoreMetadata::read(store_root)?;
    ensure!(
        plan.expected_head.generation < plan.proposed_head.generation,
        "rewrite proposed head must advance the repository generation"
    );
    ensure!(
        !plan.workspaces.is_empty() && plan.workspaces.len() <= MAX_WORKSPACES,
        "rewrite must affect between 1 and {MAX_WORKSPACES} workspaces"
    );

    let registry = WorkspaceRegistry::new(store_root, store.store_id)?;
    let pins = authenticated_registry(&registry, store_root, store.store_id)?;
    let requested: BTreeSet<_> = plan
        .workspaces
        .iter()
        .map(|item| item.old.workspace_id)
        .collect();
    ensure!(
        requested.len() == plan.workspaces.len(),
        "duplicate workspace in rewrite plan"
    );
    let registered: BTreeSet<_> = pins.iter().map(|pin| pin.workspace_id).collect();
    ensure!(
        requested == registered,
        "rewrite plan must cover every registered workspace"
    );

    let mut workspaces = plan.workspaces;
    workspaces.sort_by(|left, right| left.root.as_os_str().cmp(right.root.as_os_str()));
    for item in &workspaces {
        authenticate_pair(item, store_root, store.store_id)?;
        let pin = pins
            .iter()
            .find(|pin| pin.workspace_id == item.old.workspace_id)
            .context("rewrite workspace is absent from authenticated registry")?;
        ensure!(
            item.root.canonicalize()? == pin.workspace_path,
            "rewrite workspace path does not match its registration"
        );
    }
    guard.lock_workspaces(&workspaces)?;
    // Re-read after locking to close the authentication/lock race.
    for item in &workspaces {
        authenticate_current(item)?;
    }

    let transaction = Transaction {
        format: FORMAT.into(),
        version: VERSION,
        store_id: store.store_id,
        expected_head: plan.expected_head.into(),
        proposed_head: plan.proposed_head.into(),
        workspaces: workspaces
            .into_iter()
            .map(|item| {
                let old_pin =
                    workspace_registry_service::pin_for(&item.root, store_root, &item.old)?;
                let new_pin =
                    workspace_registry_service::pin_for(&item.root, store_root, &item.new)?;
                Ok(TransactionWorkspace {
                    root: item.root,
                    old: item.old,
                    new: item.new,
                    old_pin,
                    new_pin,
                })
            })
            .collect::<Result<Vec<_>>>()?,
    };
    write_transaction(&guard.directory, &transaction)?;
    Ok(())
}

/// Store-wide admission guard for every operation whose result depends on the repository head.
///
/// Lock order is always the store operation lock first, then workspace locks in canonical path
/// order. Callers that also need their current workspace lock must acquire it only after this
/// guard. Recovery temporarily takes every workspace lock named by a staged rewrite, chooses the
/// old or new side from the repository head, and releases those workspace locks before returning.
/// The store lock remains held, so no unrelated operation can observe the staged transaction and
/// advance the head between recovery/planning and its compare-and-swap.
pub struct StoreOperationGuard<'a> {
    _rewrite: RewriteGuard<'a>,
}

impl<'a> StoreOperationGuard<'a> {
    #[tracing::instrument(name = "store_lock", level = "debug", skip_all)]
    pub fn acquire(store_root: &'a Path, repository: &LocalRepository) -> Result<Self> {
        let rewrite = RewriteGuard::acquire(store_root)?;
        settle_retired_transaction(&rewrite.directory)?;
        if let Some((transaction, witness)) =
            read_transaction_file(&rewrite.directory, TRANSACTION_FILE)?
        {
            rewrite.lock_transaction_workspaces(&transaction)?;
            recover_transaction(&rewrite, repository, &transaction, &witness)?;
            rewrite.workspace_locks.borrow_mut().clear();
        }
        Ok(Self { _rewrite: rewrite })
    }

    /// Stage a rewrite while retaining the same store admission held during planning.
    pub fn stage(&self, store_root: &Path, plan: RewritePlan) -> Result<()> {
        ensure!(
            self._rewrite.store_root == store_root,
            "store operation guard belongs to another store"
        );
        stage_with_guard(plan, &self._rewrite)
    }

    /// Resolve the transaction staged through this guard after its repository CAS.
    pub fn recover_staged(&self, store_root: &Path, repository: &LocalRepository) -> Result<()> {
        recover_locked(store_root, repository, &self._rewrite)
    }
}

/// Recover while retaining the guard that staged the transaction.
pub fn recover_locked(
    store_root: &Path,
    repository: &LocalRepository,
    guard: &RewriteGuard<'_>,
) -> Result<()> {
    ensure!(
        guard.store_root == store_root,
        "rewrite guard belongs to another store"
    );
    let (transaction, witness) = read_transaction_file(&guard.directory, TRANSACTION_FILE)?
        .context("rewrite transaction is not staged")?;
    ensure!(
        transaction.store_id == repository.store_id,
        "rewrite transaction store identity mismatch"
    );
    if guard.workspace_locks.borrow().len() != transaction.workspaces.len() {
        guard.lock_transaction_workspaces(&transaction)?;
    }
    recover_transaction(guard, repository, &transaction, &witness)
}

fn recover_transaction(
    guard: &RewriteGuard<'_>,
    repository: &LocalRepository,
    transaction: &Transaction,
    witness: &File,
) -> Result<()> {
    let expected: RepositoryHead = transaction.expected_head.into();
    let proposed: RepositoryHead = transaction.proposed_head.into();
    let head = repository.heads.read_for_recovery(expected, proposed)?;
    let use_new = if head == expected {
        false
    } else if head == proposed {
        true
    } else {
        bail!(
            "rewrite transaction cannot recover at unrelated repository head generation {}",
            head.generation
        );
    };
    apply_side(guard, transaction, witness, use_new, |_| Ok(()))
}

fn apply_side(
    guard: &RewriteGuard<'_>,
    transaction: &Transaction,
    witness: &File,
    use_new: bool,
    mut checkpoint: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    let barrier = PublicationBarrier::new("client.rewrite-intent.retire", witness)?;
    barrier.check_directory(&guard.directory)?;
    let registry = WorkspaceRegistry::new(guard.store_root, transaction.store_id)?;
    for (index, item) in transaction.workspaces.iter().enumerate() {
        let (metadata, pin) = if use_new {
            (&item.new, &item.new_pin)
        } else {
            (&item.old, &item.old_pin)
        };
        metadata
            .replace_prepared(&item.root)
            .with_context(|| format!("prepare rewrite metadata for {}", item.root.display()))?
            .publish()
            .map_err(anyhow::Error::new)?;
        registry.publish(pin)?;
        checkpoint(index + 1)?;
    }
    let current = sys::open_file_at(&guard.directory, TRANSACTION_FILE, OpenFile::READ)?;
    ensure!(
        sys::same_file_handles(&current, witness)?,
        "rewrite intent changed before retirement"
    );
    sys::rename_at(
        &guard.directory,
        TRANSACTION_FILE,
        &guard.directory,
        RETIRED_TRANSACTION_FILE,
        Rename::NoReplace,
    )
    .context("retire completed rewrite transaction")?;
    barrier.mutated();
    finish_retirement(&guard.directory, barrier)
}

fn settle_retired_transaction(directory: &File) -> Result<()> {
    let Some((_, file)) = read_transaction_file(directory, RETIRED_TRANSACTION_FILE)? else {
        return Ok(());
    };
    ensure!(
        sys::entry_kind_at(directory, TRANSACTION_FILE)?.is_none(),
        "active and retired rewrite intents coexist"
    );
    let barrier = PublicationBarrier::new("client.rewrite-intent.retire-retry", &file)?;
    finish_retirement(directory, barrier)
}

fn finish_retirement(directory: &File, barrier: PublicationBarrier<'_>) -> Result<()> {
    // A visible tombstone is not yet proof that the original intent is gone.
    // Once the rename is durable, the tombstone is garbage: its disappearance
    // need not persist, and future admission can settle it again if it returns.
    barrier.sync_directory(directory)?;
    let durable = barrier.finish()?;
    sys::remove_file_at(directory, RETIRED_TRANSACTION_FILE)
        .context("discard retired rewrite transaction")?;
    durable.acknowledge();
    Ok(())
}

pub(crate) fn preflight_workspaces(store_root: &Path) -> Result<Vec<(PathBuf, WorkspaceMetadata)>> {
    let store = crate::workspace_metadata::StoreMetadata::read(store_root)?;
    let registry = WorkspaceRegistry::new(store_root, store.store_id)?;
    authenticated_registry(&registry, store_root, store.store_id)?
        .into_iter()
        .map(|pin| {
            let root = crate::sys::open_directory(&pin.workspace_path)?;
            let control = crate::sys::open_directory_at(&root, ".wheat")?;
            let metadata = WorkspaceMetadata::read_from_control(&control, &pin.workspace_path)?;
            authenticate(&metadata, &pin, store_root, store.store_id)?;
            ensure!(
                !crate::materialization::journal_exists(&control)?,
                crate::outcome::CliFailure::stale(format!(
                    "workspace {} has an unresolved materialization; recover it before squashing",
                    pin.workspace_path.display()
                ))
            );
            Ok((pin.workspace_path, metadata))
        })
        .collect()
}

fn authenticated_registry(
    registry: &WorkspaceRegistry,
    store_root: &Path,
    store_id: Uuid,
) -> Result<Vec<WorkspacePin>> {
    let mut retained = Vec::new();
    for pin in registry.enumerate()? {
        match fs::symlink_metadata(&pin.workspace_path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                registry.remove(pin.workspace_id, pin.registration_token)?;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "inspect registered workspace {}",
                        pin.workspace_path.display()
                    )
                });
            }
            Ok(metadata) => {
                ensure!(
                    !metadata.file_type().is_symlink(),
                    "registered workspace path is a symbolic link: {}",
                    pin.workspace_path.display()
                );
                ensure!(
                    metadata.is_dir(),
                    "registered workspace path is not a directory: {}",
                    pin.workspace_path.display()
                );
                let current = WorkspaceMetadata::read(&pin.workspace_path)?;
                authenticate(&current, &pin, store_root, store_id)?;
                retained.push(pin);
            }
        }
    }
    Ok(retained)
}

fn authenticate(
    metadata: &WorkspaceMetadata,
    pin: &WorkspacePin,
    store_root: &Path,
    store_id: Uuid,
) -> Result<()> {
    ensure!(
        metadata.workspace_id == pin.workspace_id,
        "registered workspace identity mismatch"
    );
    ensure!(
        metadata.registration_token == pin.registration_token,
        "registered workspace token mismatch"
    );
    ensure!(
        metadata.store.store_id == store_id,
        "registered workspace store identity mismatch"
    );
    ensure!(
        metadata.store.path == store_root.canonicalize()?,
        "registered workspace store path mismatch"
    );
    Ok(())
}

fn authenticate_pair(item: &WorkspaceRewrite, store_root: &Path, store_id: Uuid) -> Result<()> {
    ensure!(
        item.root.is_absolute(),
        "rewrite workspace path must be absolute"
    );
    ensure!(
        item.old.workspace_id == item.new.workspace_id,
        "rewrite changes workspace identity"
    );
    ensure!(
        item.old.registration_token == item.new.registration_token,
        "rewrite changes registration token"
    );
    ensure!(
        item.old.store == item.new.store,
        "rewrite changes workspace store"
    );
    ensure!(
        item.old.store.store_id == store_id,
        "rewrite workspace belongs to another store"
    );
    ensure!(
        item.old.store.path == store_root.canonicalize()?,
        "rewrite workspace store path mismatch"
    );
    Ok(())
}

fn authenticate_current(item: &WorkspaceRewrite) -> Result<()> {
    let current = WorkspaceMetadata::read(&item.root)?;
    ensure!(
        current == item.old || current == item.new,
        "workspace metadata changed before rewrite staging"
    );
    Ok(())
}

fn open_store_directory(store_root: &Path) -> Result<File> {
    sys::open_directory(store_root)
        .with_context(|| format!("open rewrite store directory {}", store_root.display()))
}

fn write_transaction(directory: &File, transaction: &Transaction) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(transaction)?;
    bytes.push(b'\n');
    ensure!(
        bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
        "rewrite transaction exceeds the {MAX_DOCUMENT_BYTES}-byte limit"
    );
    let name = format!(".rewrite-{}.tmp", Uuid::new_v4());
    let temporary = sys::open_file_at(
        directory,
        &name,
        OpenFile {
            read: false,
            write: true,
            append: false,
            creation: Creation::New,
            mode: 0o600,
        },
    )
    .context("create rewrite transaction temporary file")?;
    let publish = (|| -> io::Result<_> {
        (&temporary).write_all(&bytes)?;
        temporary.sync_all()?;
        let barrier = PublicationBarrier::new("client.rewrite-intent.install", &temporary)?;
        barrier.check_directory(directory)?;
        sys::rename_at(
            directory,
            &name,
            directory,
            TRANSACTION_FILE,
            Rename::NoReplace,
        )?;
        Ok(barrier)
    })();
    let barrier = match publish {
        Ok(barrier) => barrier,
        Err(error) => {
            // Only clean up after our exclusive create succeeded. After rename,
            // leave the visible intent available even if the barrier fails.
            let _ = sys::remove_file_at(directory, &name);
            return Err(error).context("publish rewrite transaction");
        }
    };
    barrier.mutated();
    barrier
        .sync_directory(directory)
        .context("sync staged rewrite transaction")?;
    barrier.finish()?.acknowledge();
    Ok(())
}

pub fn pinned_roots(store_root: &Path) -> Result<crate::workspace_registry::WorkspaceRootSet> {
    let directory = open_store_directory(store_root)?;
    let mut roots = crate::workspace_registry::WorkspaceRootSet::default();
    if let Some(transaction) = read_transaction(&directory)? {
        // The transaction itself is the union pin. Retain both repository authorities even when
        // no workspace happens to have a materialized head on either side.
        roots
            .repository_envelopes
            .insert(transaction.expected_head.envelope);
        roots
            .repository_envelopes
            .insert(transaction.proposed_head.envelope);
        for workspace in transaction.workspaces {
            roots.union_with(workspace.old_pin.roots());
            roots.union_with(workspace.new_pin.roots());
        }
    }
    Ok(roots)
}

fn read_transaction(directory: &File) -> Result<Option<Transaction>> {
    Ok(read_transaction_file(directory, TRANSACTION_FILE)?.map(|(transaction, _)| transaction))
}

fn read_transaction_file(directory: &File, name: &str) -> Result<Option<(Transaction, File)>> {
    let file = match sys::open_file_at(directory, name, OpenFile::READ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("open rewrite transaction"),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_DOCUMENT_BYTES && single_link(&file)?,
        "invalid rewrite transaction file"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&file)
        .take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
        "rewrite transaction is too large"
    );
    let transaction: Transaction = serde_json::from_slice(&bytes)?;
    ensure!(
        transaction.format == FORMAT && transaction.version == VERSION,
        "unsupported rewrite transaction format"
    );
    ensure!(
        !transaction.store_id.is_nil(),
        "rewrite transaction has nil store identity"
    );
    ensure!(
        !transaction.workspaces.is_empty() && transaction.workspaces.len() <= MAX_WORKSPACES,
        "invalid rewrite workspace count"
    );
    Ok(Some((transaction, file)))
}

pub struct RewriteGuard<'a> {
    store_root: &'a Path,
    workspace_locks: std::cell::RefCell<Vec<WorkspaceLock>>,
    _store_lock: File,
    directory: File,
}

impl<'a> RewriteGuard<'a> {
    fn acquire(store_root: &'a Path) -> Result<Self> {
        let directory = open_store_directory(store_root)?;
        let file = sys::open_file_at(&directory, LOCK_FILE, OpenFile::LOCK)
            .context("open store rewrite lock")?;
        ensure!(
            single_link(&file)?,
            "store rewrite lock is not a regular single-link file"
        );
        file.try_lock()
            .with_context(|| "store rewrite is locked by another operation")?;
        Ok(Self {
            store_root,
            workspace_locks: std::cell::RefCell::new(Vec::new()),
            _store_lock: file,
            directory,
        })
    }

    fn lock_workspaces(&self, workspaces: &[WorkspaceRewrite]) -> Result<()> {
        let mut locks = self.workspace_locks.borrow_mut();
        for item in workspaces {
            locks.push(WorkspaceLock::acquire(&item.root)?);
        }
        Ok(())
    }

    fn lock_transaction_workspaces(&self, transaction: &Transaction) -> Result<()> {
        self.lock_transaction_workspaces_except(transaction, Path::new(""))
    }

    fn lock_transaction_workspaces_except(
        &self,
        transaction: &Transaction,
        already_locked: &Path,
    ) -> Result<()> {
        let mut roots: Vec<_> = transaction
            .workspaces
            .iter()
            .map(|item| item.root.as_path())
            .collect();
        roots.sort_by(|left, right| left.as_os_str().cmp(right.as_os_str()));
        let mut locks = self.workspace_locks.borrow_mut();
        if !locks.is_empty() {
            return Ok(());
        }
        for root in roots {
            let current = WorkspaceMetadata::read(root)?;
            let item = transaction
                .workspaces
                .iter()
                .find(|item| item.root == root)
                .expect("root came from transaction");
            ensure!(
                current.workspace_id == item.old.workspace_id
                    && current.registration_token == item.old.registration_token,
                "rewrite workspace identity mismatch during recovery"
            );
            if root != already_locked {
                locks.push(WorkspaceLock::acquire(root)?);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wheat_core::{RepositoryEnvelopeId, TreeId, ViewId};
    use wheat_store::PublicationStore;

    fn transaction_path(store_root: &Path) -> PathBuf {
        store_root.join(TRANSACTION_FILE)
    }

    fn view(byte: u8) -> ViewId {
        ViewId::from_digest([byte; 32])
    }

    fn setup() -> (
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        LocalRepository,
        WorkspaceMetadata,
    ) {
        let temporary = tempfile::tempdir().unwrap();
        let store_root = temporary.path().join("store");
        fs::create_dir(&store_root).unwrap();
        crate::local::initialize(&store_root).unwrap();
        let store = crate::workspace_metadata::StoreMetadata::create(&store_root).unwrap();
        let store_root = store_root.canonicalize().unwrap();
        let workspace_root = temporary.path().join("workspace");
        fs::create_dir(&workspace_root).unwrap();
        let metadata = WorkspaceMetadata::new(
            store_root.clone(),
            store.store_id,
            Some("main".into()),
            view(1),
            None,
        );
        metadata.initialize(&workspace_root).unwrap();
        workspace_registry_service::reconcile(&workspace_root, &store_root, &metadata).unwrap();
        let workspace_root = workspace_root.canonicalize().unwrap();
        let repository = crate::local::open(&store_root).unwrap();
        (temporary, store_root, workspace_root, repository, metadata)
    }

    fn plan(repository: &LocalRepository, root: PathBuf, old: WorkspaceMetadata) -> RewritePlan {
        let expected = repository.heads.read().unwrap();
        let mut new = old.clone();
        new.basis = view(2);
        new.observed_label_binding = view(3);
        new.selected_frontier = Some(view(4));
        if let Some(materialized) = &mut new.materialized {
            materialized.view = view(5);
            materialized.tree = TreeId::from_digest([6; 32]);
        }
        RewritePlan {
            expected_head: expected,
            proposed_head: RepositoryHead {
                generation: expected.generation + 1,
                envelope: RepositoryEnvelopeId::from_digest([9; 32]),
            },
            workspaces: vec![WorkspaceRewrite { root, old, new }],
        }
    }

    #[test]
    fn recovery_chooses_old_or_new_exclusively_and_is_idempotent() {
        for advance in [false, true] {
            let (_temporary, store_root, workspace_root, repository, old) = setup();
            fs::write(workspace_root.join("payload"), b"untouched").unwrap();
            let plan = plan(&repository, workspace_root.clone(), old.clone());
            let proposed = plan.proposed_head;
            let new = plan.workspaces[0].new.clone();
            let guard = begin(&store_root, plan).unwrap();
            if advance {
                repository
                    .heads
                    .compare_and_advance(repository.heads.read().unwrap(), proposed)
                    .unwrap();
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let parent_sync = if cfg!(target_os = "macos") {
                    "durability.fsync"
                } else {
                    "durability.directory-sync"
                };
                // No workspace writes or evidence retirement may start until the
                // selected side's observed head crosses both barriers.
                for (cut, site) in [parent_sync, "durability.device-flush"]
                    .into_iter()
                    .enumerate()
                {
                    let (result, sites) =
                        wheat_store::publication_fault::capture(Some(cut), || {
                            recover_locked(&store_root, &repository, &guard)
                        });
                    result.unwrap_err();
                    assert_eq!(sites.get(cut), Some(&site), "{sites:?}");
                    assert_eq!(WorkspaceMetadata::read(&workspace_root).unwrap(), old);
                    assert!(transaction_path(&store_root).is_file());
                }
            }
            recover_locked(&store_root, &repository, &guard).unwrap();
            assert_eq!(
                WorkspaceMetadata::read(&workspace_root).unwrap(),
                if advance { new } else { old }
            );
            assert_eq!(
                fs::read(workspace_root.join("payload")).unwrap(),
                b"untouched"
            );
            drop(guard);
            recover(&store_root, &repository).unwrap();
        }
    }

    #[test]
    fn interrupted_metadata_application_recovers_every_workspace_to_one_side() {
        let (_temporary, store_root, workspace_root, repository, old) = setup();
        let second_root = workspace_root.parent().unwrap().join("workspace-2");
        fs::create_dir(&second_root).unwrap();
        let mut second = WorkspaceMetadata::new(
            store_root.clone(),
            repository.store_id,
            Some("main".into()),
            view(1),
            None,
        );
        second.initialize(&second_root).unwrap();
        workspace_registry_service::reconcile(&second_root, &store_root, &second).unwrap();
        let second_root = second_root.canonicalize().unwrap();
        let mut rewrite = plan(&repository, workspace_root.clone(), old);
        second.basis = view(1);
        let mut second_new = second.clone();
        second_new.basis = view(7);
        rewrite.workspaces.push(WorkspaceRewrite {
            root: second_root.clone(),
            old: second.clone(),
            new: second_new.clone(),
        });
        let proposed = rewrite.proposed_head;
        let first_new = rewrite.workspaces[0].new.clone();
        let guard = begin(&store_root, rewrite).unwrap();
        repository
            .heads
            .compare_and_advance(repository.heads.read().unwrap(), proposed)
            .unwrap();
        let (transaction, witness) = read_transaction_file(&guard.directory, TRANSACTION_FILE)
            .unwrap()
            .unwrap();
        assert!(
            apply_side(&guard, &transaction, &witness, true, |completed| {
                if completed == 1 {
                    bail!("simulated crash")
                } else {
                    Ok(())
                }
            })
            .is_err()
        );
        drop(guard);
        recover(&store_root, &repository).unwrap();
        assert_eq!(WorkspaceMetadata::read(&workspace_root).unwrap(), first_new);
        assert_eq!(WorkspaceMetadata::read(&second_root).unwrap(), second_new);
    }

    #[test]
    fn unrelated_head_fails_closed_without_changing_metadata() {
        let (_temporary, store_root, workspace_root, repository, old) = setup();
        let rewrite = plan(&repository, workspace_root.clone(), old.clone());
        let guard = begin(&store_root, rewrite).unwrap();
        let expected = repository.heads.read().unwrap();
        repository
            .heads
            .compare_and_advance(
                expected,
                RepositoryHead {
                    generation: expected.generation + 1,
                    envelope: RepositoryEnvelopeId::from_digest([8; 32]),
                },
            )
            .unwrap();
        assert!(recover_locked(&store_root, &repository, &guard).is_err());
        assert_eq!(WorkspaceMetadata::read(&workspace_root).unwrap(), old);
        assert!(transaction_path(&store_root).is_file());
    }

    #[test]
    fn ordinary_store_operation_recovers_each_staged_side_before_a_third_head() {
        for publish_rewrite in [false, true] {
            let (_temporary, store_root, workspace_root, repository, old) = setup();
            let rewrite = plan(&repository, workspace_root.clone(), old.clone());
            let proposed = rewrite.proposed_head;
            let new = rewrite.workspaces[0].new.clone();
            let guard = begin(&store_root, rewrite).unwrap();
            if publish_rewrite {
                repository
                    .heads
                    .compare_and_advance(repository.heads.read().unwrap(), proposed)
                    .unwrap();
            }
            drop(guard);

            // Label/resolve/fetch/publish enter through this same admission wrapper. Recovery must
            // finish before any of them can plan from or advance the repository authority.
            let operation = StoreOperationGuard::acquire(&store_root, &repository).unwrap();
            assert!(!transaction_path(&store_root).exists());
            assert_eq!(
                WorkspaceMetadata::read(&workspace_root).unwrap(),
                if publish_rewrite { new } else { old }
            );
            let recovered = repository.heads.read().unwrap();
            let third = RepositoryHead {
                generation: recovered.generation + 1,
                envelope: RepositoryEnvelopeId::from_digest([7; 32]),
            };
            repository
                .heads
                .compare_and_advance(recovered, third)
                .unwrap();
            drop(operation);
            assert_eq!(repository.heads.read().unwrap(), third);
        }
    }

    #[test]
    fn affected_workspace_lock_and_identity_mismatch_fail_before_staging() {
        let (_temporary, store_root, workspace_root, repository, old) = setup();
        let held = WorkspaceLock::acquire(&workspace_root).unwrap();
        assert!(
            begin(
                &store_root,
                plan(&repository, workspace_root.clone(), old.clone())
            )
            .is_err()
        );
        assert!(!transaction_path(&store_root).exists());
        drop(held);

        let mut mismatched = old.clone();
        mismatched.registration_token = Uuid::now_v7();
        mismatched
            .replace_prepared(&workspace_root)
            .unwrap()
            .publish()
            .unwrap();
        assert!(begin(&store_root, plan(&repository, workspace_root, mismatched)).is_err());
        assert!(!transaction_path(&store_root).exists());
    }

    #[test]
    fn store_admission_rejects_a_multiply_linked_lock() {
        let (temporary, store_root, _workspace_root, repository, _old) = setup();
        let other = temporary.path().join("other-lock");
        fs::write(&other, b"unchanged").unwrap();
        fs::hard_link(&other, store_root.join(LOCK_FILE)).unwrap();

        assert!(StoreOperationGuard::acquire(&store_root, &repository).is_err());
        assert_eq!(fs::read(&other).unwrap(), b"unchanged");

        fs::remove_file(store_root.join(LOCK_FILE)).unwrap();
        let _guard = StoreOperationGuard::acquire(&store_root, &repository).unwrap();
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn rewrite_intent_install_and_retirement_retry_terminal_barriers() {
        use wheat_store::publication_fault::capture;

        let dir_sync = if cfg!(target_os = "macos") {
            "durability.fsync"
        } else {
            "durability.directory-sync"
        };
        let expected = [dir_sync, "durability.device-flush"];
        for cut in 0..expected.len() {
            let (_temporary, store, workspace, repository, old) = setup();
            let guard = RewriteGuard::acquire(&store).unwrap();
            let (result, sites) = capture(Some(cut), || {
                stage_with_guard(plan(&repository, workspace, old), &guard)
            });
            result.unwrap_err();
            assert_eq!(sites, expected[..=cut]);
            assert!(transaction_path(&store).is_file());
            drop(guard);
            recover(&store, &repository).unwrap();
            assert!(!transaction_path(&store).exists());
        }

        let run = |cut| {
            let (_temporary, store, workspace, repository, old) = setup();
            let rewrite = plan(&repository, workspace.clone(), old);
            let next = rewrite.workspaces[0].new.clone();
            let guard = begin(&store, rewrite).unwrap();
            repository
                .heads
                .compare_and_advance(
                    repository.heads.read().unwrap(),
                    RepositoryHead::from(
                        read_transaction(&guard.directory)
                            .unwrap()
                            .unwrap()
                            .proposed_head,
                    ),
                )
                .unwrap();
            let (result, sites) = capture(cut, || recover_locked(&store, &repository, &guard));
            assert_eq!(WorkspaceMetadata::read(&workspace).unwrap(), next);
            assert!(!transaction_path(&store).exists());
            drop(guard);
            if cut.is_some() {
                let (retry, reached) = capture(None, || recover(&store, &repository));
                retry.unwrap();
                assert_eq!(reached, expected);
            }
            (result, sites)
        };
        let (result, sites) = run(None);
        result.unwrap();
        assert_eq!(sites[sites.len() - 2..], expected);
        for cut in sites.len() - 2..sites.len() {
            let (result, reached) = run(Some(cut));
            result.unwrap_err();
            assert_eq!(reached, sites[..=cut]);
        }
    }

    #[test]
    fn publishing_a_transaction_does_not_replace_an_existing_entry() {
        let (_temporary, store_root, workspace_root, repository, old) = setup();
        let guard = begin(&store_root, plan(&repository, workspace_root, old)).unwrap();
        let mut transaction = read_transaction(&guard.directory).unwrap().unwrap();
        let staged_bytes = fs::read(transaction_path(&store_root)).unwrap();
        transaction.proposed_head.generation += 1;

        assert!(write_transaction(&guard.directory, &transaction).is_err());
        assert_eq!(
            fs::read(transaction_path(&store_root)).unwrap(),
            staged_bytes
        );
        assert!(fs::read_dir(&store_root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".rewrite-")
        }));
    }

    #[test]
    fn recovery_removes_the_transaction_from_the_held_store_directory() {
        let (temporary, store_root, workspace_root, repository, old) = setup();
        let guard = begin(&store_root, plan(&repository, workspace_root, old)).unwrap();
        let (transaction, witness) = read_transaction_file(&guard.directory, TRANSACTION_FILE)
            .unwrap()
            .unwrap();
        let moved = temporary.path().join("moved-store");

        apply_side(&guard, &transaction, &witness, false, |_| {
            fs::rename(&store_root, &moved)?;
            fs::create_dir(&store_root)?;
            fs::write(transaction_path(&store_root), b"unrelated entry")?;
            assert_eq!(
                read_transaction(&guard.directory)?,
                Some(transaction.clone())
            );
            Ok(())
        })
        .unwrap();

        assert!(!transaction_path(&moved).exists());
        assert_eq!(
            fs::read(transaction_path(&store_root)).unwrap(),
            b"unrelated entry"
        );
    }

    #[test]
    fn staged_transaction_pins_both_complete_metadata_sides() {
        let (_temporary, store_root, workspace_root, repository, old) = setup();
        let rewrite = plan(&repository, workspace_root, old);
        let old_basis = rewrite.workspaces[0].old.basis;
        let new_basis = rewrite.workspaces[0].new.basis;
        let guard = begin(&store_root, rewrite).unwrap();
        let roots = pinned_roots(&store_root).unwrap();
        assert!(roots.views.contains(&old_basis));
        assert!(roots.views.contains(&new_basis));
        drop(guard);
    }

    #[test]
    fn strict_bounded_transaction_reader_rejects_unknown_fields_and_oversize() {
        let root = tempfile::tempdir().unwrap();
        let directory = open_store_directory(root.path()).unwrap();
        fs::write(transaction_path(root.path()), br#"{"format":"wheat-store-rewrite-transaction","version":1,"store_id":"00000000-0000-0000-0000-000000000001","expected_head":{"generation":0,"envelope":"0000000000000000000000000000000000000000000000000000000000000000"},"proposed_head":{"generation":1,"envelope":"0000000000000000000000000000000000000000000000000000000000000000"},"workspaces":[],"extra":true}"#).unwrap();
        assert!(read_transaction(&directory).is_err());
        fs::write(
            transaction_path(root.path()),
            vec![b'x'; MAX_DOCUMENT_BYTES as usize + 1],
        )
        .unwrap();
        assert!(read_transaction(&directory).is_err());
    }
}
