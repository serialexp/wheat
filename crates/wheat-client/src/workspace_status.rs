use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use wheat_core::{ViewId, diff_model::DiffDescriptor};

use crate::{
    discovery::resolve_context,
    local::open,
    materialization::WorkspaceLock,
    rewrite_transaction::StoreOperationGuard,
    workspace_scan::{self, ContentIds, WorkspaceScan},
    workspace_walk::{self, UntrackedClassification, WorkspaceWalkResult},
};

/// The workspace's tracked edits and untracked files against what it materialized.
/// With [`ContentIds::Optional`], a long file found modified by its samples has no
/// workspace descriptor (see [`workspace_scan::scan_locked`]).
pub fn read(
    workspace: &Path,
    explicit_store: Option<&Path>,
    ids: ContentIds,
) -> Result<WorkspaceStatus> {
    let mut context = resolve_context(workspace, explicit_store)?;
    let local = open(&context.store_root)?;
    let _operation = StoreOperationGuard::acquire(&context.store_root, &local)?;
    let lock = WorkspaceLock::acquire(&context.root)?;
    context.workspace = lock.read_metadata(&context.root)?;
    let scan = workspace_scan::scan_recover_locked(
        &context.root,
        &lock,
        &local,
        &context.workspace,
        0,
        &wheat_store::TreePathFilter::default(),
        ids,
    )?;
    let global = wheat_ignore::loader::read_global_ignore();
    let global_ref = global
        .as_ref()
        .map(|(content, path)| (content.as_str(), path.clone()));
    let mut ignore_stack = wheat_ignore::stack::IgnoreStack::new(global_ref, &[]);
    let walk = workspace_walk::walk_below_in(
        lock.root(),
        &context.root,
        &scan.tracked_paths,
        &scan.submodule_paths,
        &mut ignore_stack,
        workspace_walk::WalkLimits::default(),
        "",
    )?;
    Ok(WorkspaceStatus::from_scan(scan, walk))
}

#[derive(Debug, Serialize)]
pub struct WorkspaceStatus {
    pub schema_version: u32,
    pub materialized_view: ViewId,
    pub materialized_head_generation: u64,
    pub current_head_generation: u64,
    pub authority_advanced: bool,
    /// `null` for a workspace that shows one view and follows no label.
    pub active_label: Option<String>,
    pub basis: ViewId,
    pub observed_label_binding: ViewId,
    pub current_label_binding: Option<ViewId>,
    pub label_binding_drifted: bool,
    pub selected_frontier: Option<ViewId>,
    pub effective_view: ViewId,
    pub changes: Vec<TrackedChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub untracked: Vec<UntrackedFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
    /// What answering read; not part of the output.
    #[serde(skip)]
    pub reads: workspace_scan::ScanReads,
}

#[derive(Debug, Serialize)]
pub struct TrackedChange {
    pub path: String,
    pub content_changed: bool,
    pub kind_changed: bool,
    pub deleted: bool,
    pub baseline: DiffDescriptor,
    pub workspace: Option<DiffDescriptor>,
}

#[derive(Debug, Serialize)]
pub struct UntrackedFile {
    pub path: String,
    pub ignored: bool,
    pub is_directory: bool,
}

impl WorkspaceStatus {
    pub fn from_scan(scan: WorkspaceScan, walk: Option<WorkspaceWalkResult>) -> Self {
        let (untracked, diagnostics) = match walk {
            Some(walk_result) => {
                let mut diagnostics = Vec::new();
                let mut untracked_files = Vec::new();
                for entry in walk_result.untracked {
                    let ignored = match entry.classification {
                        UntrackedClassification::Untracked => false,
                        UntrackedClassification::Ignored => true,
                        UntrackedClassification::NestedRepository => {
                            diagnostics
                                .push(format!("nested git repository ignored: {}", entry.path));
                            continue;
                        }
                    };
                    untracked_files.push(UntrackedFile {
                        path: entry.path,
                        ignored,
                        is_directory: entry.is_directory,
                    });
                }
                if walk_result.gitignore_fallback_used {
                    diagnostics.push(
                        "using .gitignore (no .wheatignore found); \
                         run `wheat ignore import` to convert"
                            .to_owned(),
                    );
                }
                if walk_result.truncated {
                    diagnostics
                        .push("workspace scan truncated: traversal limits exceeded".to_owned());
                }
                (untracked_files, diagnostics)
            }
            None => (Vec::new(), Vec::new()),
        };

        Self {
            schema_version: 3,
            materialized_view: scan.materialized_view,
            materialized_head_generation: scan.materialized_head_generation,
            current_head_generation: scan.current_head_generation,
            authority_advanced: scan.authority_advanced,
            active_label: scan.active_label,
            basis: scan.basis,
            observed_label_binding: scan.observed_label_binding,
            current_label_binding: scan.current_label_binding,
            label_binding_drifted: scan.label_binding_drifted,
            selected_frontier: scan.selected_frontier,
            effective_view: scan.effective_view,
            changes: scan
                .changes
                .into_iter()
                .map(|change| TrackedChange {
                    path: change.path,
                    content_changed: change.content_changed,
                    kind_changed: change.kind_changed,
                    deleted: change.deleted,
                    baseline: change.baseline,
                    workspace: change.workspace,
                })
                .collect(),
            untracked,
            diagnostics,
            reads: scan.reads,
        }
    }
}

// Keep the From impl for backward-compatible callers (no walk result).
impl From<WorkspaceScan> for WorkspaceStatus {
    fn from(scan: WorkspaceScan) -> Self {
        Self::from_scan(scan, None)
    }
}
