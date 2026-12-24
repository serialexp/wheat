#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::{
    fmt::Write as _,
    io::{BufRead as _, IsTerminal as _, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, ExitCode, Stdio},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;
use wheat_core::{
    ChangeId, ContentId, EditFailure, EditTransition, FileKind, FileValue, ObjectId,
    ProjectedCommit, RepositoryError, RevisionEdits, RevisionId, ViewId, diff_model::DiffLimits,
    guarded::Limits,
};
use wheat_store::{
    Arrival, BatchObjectStore, ContentStoreError, ImmutableObjectStore, MergeBudget,
    MerkleTreeStore, PersistedConflictResolution, PersistedRepositoryMutator, PublicationStore,
    RepositoryReader, finalize_mutation_publication, prepare_mutation_publication,
    prepare_mutation_publication_moving_label,
};
mod command_output;

use command_output::{
    clap_error, emit_error, emit_success, requested_format, require_supported_platform,
    write_stderr,
};
use discovery::{
    allocate_store_root, canonical_store_path, discover_workspace, resolve_context,
    resolve_store_root, store_home,
};
use local::{content_store, open, projection_path, revision_with_edits, runtime};
use materialization::materialize_resolved;
use wheat_client::authoring_metadata::UserConfig;
use wheat_client::outcome::{CliFailure, OutputFormat, Success};
use wheat_client::{
    active_changes, authoring, authoring_metadata, blame_inspection, conflict_inspection,
    credential, diff_render, discovery, dot_git, edit_move, frontier_service, git_pull,
    hidden_labels, ignore_import, import_trace, inspection, label_move, label_service, local,
    log_inspection, materialization, prompt, remote_config, repack, rewrite_transaction,
    selection_recovery, squash, squash_attribution, store_analyze, store_lookup, workspace,
    workspace_clone, workspace_diff, workspace_lifecycle, workspace_metadata,
    workspace_registry_service, workspace_scan, workspace_status,
};
use wheat_remote as remote;
use workspace_lifecycle::{ensure_fresh_workspace, initialize_workspace_directory};
use workspace_metadata::{PendingRepositoryOperation, StoreMetadata, WorkspaceMetadata};
use workspace_scan::ensure_workspace_clean_locked;

/// The most content `cat --format json` returns without `--no-limit`: its base64,
/// 4 bytes per 3, and the envelope fit the output limit.
const MAX_JSON_CAT_BYTES: usize = (wheat_client::outcome::MAX_OUTPUT_BYTES - 64 * 1024) / 4 * 3;

/// `--format`, as clap parses it.
#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum FormatArg {
    #[default]
    Human,
    Json,
}

impl From<FormatArg> for OutputFormat {
    fn from(format: FormatArg) -> Self {
        match format {
            FormatArg::Human => OutputFormat::Human,
            FormatArg::Json => OutputFormat::Json,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "wheat", version, about = "Wheat source control prototype")]
struct Cli {
    /// Explicit canonical Wheat store. Workspace discovery is used when omitted.
    #[arg(long, global = true)]
    store: Option<PathBuf>,
    /// Explicit workspace directory. Defaults to the current directory.
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    /// Output format for people or automation.
    #[arg(long, value_enum, default_value_t, global = true)]
    format: FormatArg,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialize an empty native repository and workspace.
    Init(InitArgs),
    /// Materialize the active label and its selected descendant frontier.
    Materialize(DotGitArgs),
    /// Switch to a label and one exact descendant frontier.
    Switch(FrontierSelectionArgs),
    /// Refresh the active label binding and descendant-frontier selection.
    Refresh(RefreshArgs),
    /// Join the active label's descendant frontiers into one view and switch to it.
    /// Each change keeps its revision; one that no longer applies cleanly is
    /// recorded as a conflict to resolve.
    Integrate(IntegrateArgs),
    /// Inspect descendant frontiers of a native label.
    #[command(subcommand)]
    Frontier(FrontierCommand),
    /// Restore tracked paths from the currently pinned materialized tree.
    Restore(RestoreArgs),
    /// Show repository and tracked workspace state.
    Status,
    /// Verify the complete retained repository state.
    Validate,
    /// Inspect logical changes and immutable revisions.
    Log(LogArgs),
    /// Show which change last wrote each line of a file in the effective view.
    Blame(BlameArgs),
    /// List changes active relative to this workspace's authoring basis.
    Changes,
    /// List native short labels in deterministic name order. Hidden labels, named
    /// with a leading dot, are left out unless `--hidden` is given or the remote
    /// shows them (`wheat remote labels`).
    Labels(LabelsArgs),
    /// Create, rename, or delete native short labels.
    #[command(subcommand)]
    Label(LabelCommand),
    /// Inspect durable conflicts and per-edit failure evidence.
    Conflicts,
    /// Compare workspace or retained immutable repository trees.
    Diff(DiffArgs),
    /// Read or write typed Wheat configuration.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Manage ignore rules.
    #[command(subcommand)]
    Ignore(IgnoreCommand),
    /// Inspect immutable edit definitions and lineage.
    Edits {
        #[arg(long)]
        revision: String,
    },
    /// Add explicitly selected workspace paths as a new revision.
    Add(AddArgs),
    /// Print retained content by its native identity.
    Cat {
        content: String,
        /// Print content of any size, streamed from the store, instead of refusing
        /// content past the output limit.
        #[arg(long)]
        no_limit: bool,
    },
    /// Create a logical change with its initial captured edit.
    #[command(subcommand)]
    Change(ChangeCommand),
    /// Resolve a durable conflict with an exact tree entry.
    Resolve(ResolveArgs),
    /// Squash every unpublished change in the selected stack.
    #[command(subcommand)]
    Stack(StackCommand),
    /// Inspect or detach workspaces sharing one repository store.
    #[command(subcommand)]
    Workspace(WorkspaceCommand),
    /// Run a maintenance operation on a Wheat server. The token from
    /// `credential.helper` must belong to an admin principal.
    Admin(AdminArgs),
    /// Storage analysis and maintenance.
    #[command(subcommand)]
    Store(StoreCommand),
    /// Repack a packed store without changing repository authority.
    Repack(RepackArgs),
    /// Import a local Git repository into a fresh Wheat repository.
    Import(ImportArgs),
    /// Project Wheat revision history and push it to a Git branch.
    Push(PushArgs),
    /// Clone a repository from a wheat-server via the native protocol.
    Clone(NativeCloneArgs),
    /// Fetch updates from a wheat-server via the native protocol.
    Fetch(NativeFetchArgs),
    /// Fetch, then join the active label's frontiers and switch the workspace to the
    /// result: `wheat fetch` followed by `wheat integrate`. Given a Git URL or path,
    /// append the Git branch's new commits and move local work above them instead.
    Pull(NativePullArgs),
    /// Publish local state to a wheat-server via the native protocol.
    Publish(NativePublishArgs),
    /// Settings of this store's native remote.
    #[command(subcommand)]
    Remote(RemoteCommand),
    /// Check out Git submodules the tree pins.
    #[command(subcommand)]
    Submodule(SubmoduleCommand),
}

#[derive(Debug, Subcommand)]
enum SubmoduleCommand {
    /// Clone each submodule `.gitmodules` describes and check out the commit the
    /// materialized tree pins, as `git submodule update --init` does. Only `https://`,
    /// `http://` and `ssh://` URLs are cloned, and a submodule with no `.gitmodules`
    /// entry never is. A checkout already there is left alone.
    Update(SubmoduleUpdateArgs),
}

#[derive(Debug, Args)]
struct SubmoduleUpdateArgs {
    /// The superproject's URL, which relative submodule URLs (`./`, `../`) resolve
    /// against.
    #[arg(long)]
    base_url: Option<String>,
    /// Submodule paths to update; every one `.gitmodules` describes when none are given.
    paths: Vec<String>,
}

#[derive(Debug, Args)]
struct LabelsArgs {
    /// List hidden labels too.
    #[arg(long)]
    hidden: bool,
}

#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// List, add or remove the glob patterns of hidden labels (named with a leading
    /// dot) that `wheat labels` lists anyway. `*` stays within one `/`-separated
    /// component and `**` crosses them: `.gothab/pr/*`.
    Labels {
        /// Show the hidden labels this pattern matches.
        #[arg(long, value_name = "GLOB")]
        add: Vec<String>,
        /// Stop showing them by this pattern.
        #[arg(long, value_name = "GLOB")]
        remove: Vec<String>,
    },
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Workspace to initialize. Defaults to the current directory.
    workspace: Option<PathBuf>,
    #[command(flatten)]
    store: StoreInWorkspaceArgs,
}

/// For commands that create a store with a new workspace.
#[derive(Debug, Args)]
struct StoreInWorkspaceArgs {
    /// Keep the new store inside the workspace, in `.wheat/store`, instead of under
    /// the store home, so the workspace directory holds everything (as a CI job that
    /// keeps only its checkout needs). Such a workspace can't be unregistered: delete
    /// its directory instead.
    #[arg(long)]
    store_in_workspace: bool,
}

impl StoreInWorkspaceArgs {
    /// Where the new store goes, given the global `--store`.
    fn location<'a>(
        &self,
        explicit_store: Option<&'a Path>,
    ) -> Result<workspace_lifecycle::StoreLocation<'a>> {
        use workspace_lifecycle::StoreLocation;
        Ok(match (self.store_in_workspace, explicit_store) {
            (true, Some(_)) => {
                return Err(CliFailure::invalid(
                    "--store-in-workspace makes a new store, so it takes no --store",
                ));
            }
            (true, None) => StoreLocation::InWorkspace,
            (false, Some(store)) => StoreLocation::Explicit(store),
            (false, None) => StoreLocation::Home,
        })
    }
}

/// For commands that write repository files into the workspace.
#[derive(Debug, Args)]
struct DotGitArgs {
    /// Write files inside `.git` directories without asking. Otherwise Wheat
    /// asks at a terminal and refuses when nobody can answer.
    #[arg(long)]
    allow_dot_git: bool,
}

impl DotGitArgs {
    fn gate(&self, format: OutputFormat) -> dot_git::DotGitGate {
        dot_git::DotGitGate::for_command(format, self.allow_dot_git)
    }
}

#[derive(Debug, Args)]
struct FrontierSelectionArgs {
    /// The label to follow. Omit it with `--view`.
    #[arg(required_unless_present = "view")]
    label: Option<String>,
    /// Exact descendant frontier view. Required when more than one exists.
    #[arg(long, conflicts_with = "view")]
    frontier: Option<String>,
    /// Show exactly this retained view and follow no label. `refresh`, `pull`,
    /// `integrate` and `frontier list` then refuse until a `switch` to a label.
    #[arg(long, conflicts_with = "label")]
    view: Option<String>,
    #[command(flatten)]
    dot_git: DotGitArgs,
}

#[derive(Debug, Args)]
struct IntegrateArgs {
    /// A descendant frontier of the active label to join; repeat for several.
    /// Defaults to all of them.
    #[arg(long = "frontier")]
    frontiers: Vec<String>,
    #[command(flatten)]
    label: KeepLabelArgs,
    #[command(flatten)]
    dot_git: DotGitArgs,
}

#[derive(Debug, Args)]
struct RefreshArgs {
    /// Exact descendant frontier view. Required when more than one exists.
    #[arg(long)]
    frontier: Option<String>,
    #[command(flatten)]
    label: KeepLabelArgs,
    #[command(flatten)]
    dot_git: DotGitArgs,
}

#[derive(Debug, Args)]
struct KeepLabelArgs {
    /// Leave the active label where it is instead of moving it to the joined view.
    #[arg(long)]
    keep_label: bool,
    /// Move the label even when that leaves frontiers of it behind.
    #[arg(long, conflicts_with = "keep_label")]
    force: bool,
}

impl KeepLabelArgs {
    fn policy(&self) -> LabelMovePolicy {
        LabelMovePolicy {
            keep: self.keep_label,
            force: self.force,
        }
    }
}

#[derive(Debug, Subcommand)]
enum FrontierCommand {
    /// List bounded descendant frontier views.
    List {
        /// Label to inspect; defaults to the workspace's active label.
        #[arg(long)]
        label: Option<String>,
    },
}

#[derive(Debug, Args)]
struct AdminArgs {
    /// The server, as `wheat://host:port` or `wheat+tls://host:port`.
    #[arg(long)]
    server: String,
    #[command(subcommand)]
    action: AdminAction,
}

/// Bundles and sources are names in the server's exchange directory
/// (`wheat-server --exchange-dir`); they are paths on the server, not here.
#[derive(Debug, Subcommand)]
enum AdminAction {
    /// Write the fork network that holds a repository to a bundle.
    Export {
        /// The repository, as `owner/repo`.
        repository: String,
        /// The bundle's name in the exchange directory.
        bundle: String,
    },
    /// Bring a network in from a bundle.
    Import {
        /// The bundle's name in the exchange directory.
        bundle: String,
        /// A name for a repository in the bundle, as `<repository id>=owner/repo`. Every
        /// repository the bundle holds needs one.
        #[arg(long = "name", value_name = "ID=OWNER/REPO", required = true)]
        names: Vec<String>,
    },
    /// Delete a repository, and its network with it when it is the last in it. Sessions
    /// using it end.
    Delete {
        /// The repository, as `owner/repo`.
        repository: String,
    },
    /// Take a standalone repository directory in as a new repository.
    Adopt {
        /// The directory's name in the exchange directory.
        source: String,
        /// The repository's name, as `owner/repo`.
        name: String,
    },
    /// Remove what the repository's network holds that no head of it reaches: the
    /// garbage every publish leaves. Publishes to the network wait meanwhile; fetches
    /// go on. Each head is validated first, and nothing is removed if one fails.
    Gc {
        /// A repository of the network, as `owner/repo`.
        repository: String,
        /// Count the garbage and delete nothing; publishes go on.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum IgnoreCommand {
    /// Copy each `.gitignore` Wheat falls back to into a sibling `.wheatignore`,
    /// without Git's own files (`.git`, `.gitmodules`, `.gitattributes`). Existing
    /// `.wheatignore` files are left alone, and the new ones are not added to a change.
    Import,
}

#[derive(Debug, Args)]
struct RestoreArgs {
    /// Tracked leaf or directory paths in the currently pinned tree.
    #[arg(required = true)]
    paths: Vec<String>,
    #[command(flatten)]
    dot_git: DotGitArgs,
}

#[derive(Debug, Args)]
struct DiffArgs {
    #[arg(long, conflicts_with_all = ["from", "to"])]
    revision: Option<String>,
    #[arg(long, requires = "to", conflicts_with = "revision")]
    from: Option<String>,
    #[arg(long, requires = "from", conflicts_with = "revision")]
    to: Option<String>,
    /// Stop working out line diffs after this many milliseconds; files not done
    /// by then are shown truncated. The default is 250.
    #[arg(long, value_name = "MILLISECONDS")]
    time_limit_ms: Option<u64>,
    /// Show only changes at or below these repository-relative paths.
    paths: Vec<String>,
}

/// The filter for `wheat diff PATH…`: each path is repository-relative, and one
/// trailing slash (as shell completion adds to directories) is accepted.
fn diff_path_filter(paths: Vec<String>) -> Result<wheat_store::TreePathFilter> {
    let mut roots = Vec::with_capacity(paths.len());
    for path in paths {
        let root = path.strip_suffix('/').unwrap_or(&path);
        materialization::validate_path(root)
            .map_err(|error| CliFailure::invalid(format!("invalid diff path {path:?}: {error}")))?;
        roots.push(root.to_owned());
    }
    Ok(wheat_store::TreePathFilter::new(roots))
}

#[derive(Debug, Subcommand)]
enum WorkspaceCommand {
    /// List workspaces registered against this repository store.
    List,
    /// Detach this workspace while preserving every materialized file.
    Unregister,
}

#[derive(Debug, Subcommand)]
enum StoreCommand {
    /// Show a detailed breakdown of where bytes live in the store.
    Analyze,
}

#[derive(Debug, Args)]
struct RepackArgs {
    /// Bypass the temporary-capacity preflight.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Set one typed configuration key.
    Set {
        /// Write user configuration instead of the current repository configuration.
        #[arg(long)]
        global: bool,
        /// Configuration key: actor.name, actor.email, core.editor, core.pager,
        /// core.default_label, core.default_format, or credential.helper (a
        /// shell command that prints `token=<token>` for native remotes).
        key: authoring_metadata::ConfigKey,
        value: String,
    },
}

#[derive(Debug, Subcommand)]
enum ChangeCommand {
    /// Create a logical change and select it in this workspace.
    New(Box<NewArgs>),
    /// Select an existing active change for subsequent `wheat add` commands.
    Select { change: String },
    /// Collapse the unpublished checkpoint suffix of one logical change.
    Squash {
        change: Option<String>,
        #[command(flatten)]
        options: SquashOptions,
    },
}

#[derive(Debug, Subcommand)]
enum StackCommand {
    /// Collapse unpublished checkpoint suffixes throughout the selected stack.
    Squash(SquashOptions),
}

#[derive(Debug, clap::Args)]
struct SquashOptions {
    /// Do not add `Co-authored-by` trailers for checkpoint authors other than you, for
    /// example when they are you under an old email. Trailers already in the messages stay.
    #[arg(long)]
    no_coauthors: bool,
}

impl SquashOptions {
    fn coauthors(&self) -> squash_attribution::Coauthors {
        if self.no_coauthors {
            squash_attribution::Coauthors::Omit
        } else {
            squash_attribution::Coauthors::Credit
        }
    }
}

#[derive(Debug, Subcommand)]
enum LabelCommand {
    /// Bind a new short label to an immutable retained view.
    Create {
        name: String,
        /// Exact retained view; defaults to the workspace's selected view.
        #[arg(long)]
        view: Option<String>,
        /// Annotate the label so `wheat push --tag` can publish it as an annotated
        /// Git tag. The configured actor is the tagger. Name tag labels `tags/<tag>`.
        #[arg(short = 'm', long)]
        message: Option<String>,
        /// Tag time (RFC3339) for an annotated label; defaults to now.
        #[arg(long, requires = "message")]
        tagged_at: Option<String>,
        /// Full repository head CAS guard: GENERATION:ENVELOPE.
        #[arg(long, value_parser = label_service::parse_expected_head)]
        expected_head: Option<wheat_store::RepositoryHead>,
    },
    /// Rename a label without changing its view or import provenance.
    Rename {
        old: String,
        new: String,
        /// Full repository head CAS guard: GENERATION:ENVELOPE.
        #[arg(long, value_parser = label_service::parse_expected_head)]
        expected_head: Option<wheat_store::RepositoryHead>,
    },
    /// Move a label to another view. The move must be forward (the new view has every
    /// change the label's view has, as it has it or later) and must leave no frontier of
    /// the label's view behind. Moving this workspace's label to the view it shows
    /// makes the workspace follow the label there.
    Move {
        name: String,
        /// Exact retained view; defaults to the workspace's selected view.
        #[arg(long)]
        view: Option<String>,
        /// Move the label even when the move is not forward or leaves frontiers behind.
        #[arg(long)]
        force: bool,
        /// Full repository head CAS guard: GENERATION:ENVELOPE.
        #[arg(long, value_parser = label_service::parse_expected_head)]
        expected_head: Option<wheat_store::RepositoryHead>,
    },
    /// Delete a label, unless it is selected by the current workspace.
    Delete {
        name: String,
        /// Full repository head CAS guard: GENERATION:ENVELOPE.
        #[arg(long, value_parser = label_service::parse_expected_head)]
        expected_head: Option<wheat_store::RepositoryHead>,
    },
}

#[derive(Debug, Args)]
struct NewArgs {
    /// Logical changes this change depends on. Omit to build on the current working frontier.
    #[arg(long = "depends-on", conflicts_with = "independent")]
    dependencies: Vec<String>,
    /// Create a root change against the repository base instead of the current working frontier.
    #[arg(long)]
    independent: bool,
    #[command(flatten)]
    metadata: NewMetadataArgs,
    #[command(flatten)]
    edit: EditArgs,
}

#[derive(Debug, Args)]
struct NewMetadataArgs {
    /// Native revision message. Its first nonempty line is the stable change title.
    #[arg(short = 'm', long)]
    message: Option<String>,
    /// Stable logical-change description.
    #[arg(long)]
    description: Option<String>,
    /// Creator timestamp as RFC3339. Defaults to the current local time.
    #[arg(long)]
    created_at: Option<String>,
    /// Author timestamp as RFC3339. Defaults to the current local time.
    #[arg(long)]
    authored_at: Option<String>,
    /// Committer timestamp as RFC3339. Defaults to the current local time.
    #[arg(long)]
    committed_at: Option<String>,
}

#[derive(Debug, Args)]
struct RevisionMetadataArgs {
    /// Optional note for this immutable revision.
    #[arg(short = 'm', long)]
    message: Option<String>,
    /// Author timestamp as RFC3339. Defaults to the current local time.
    #[arg(long)]
    authored_at: Option<String>,
    /// Committer timestamp as RFC3339. Defaults to the current local time.
    #[arg(long)]
    committed_at: Option<String>,
}

#[derive(Debug, Args)]
struct LogArgs {
    /// List only the changes that touch this repository-relative file, or anything
    /// below this directory, newest first.
    path: Option<String>,
    /// With a path, list only changes before this position in the history (the
    /// `--before` a previous page printed).
    #[arg(long, requires = "path")]
    before: Option<u64>,
    /// With a path, list at most this many changes.
    #[arg(long, requires = "path")]
    limit: Option<std::num::NonZeroUsize>,
}

#[derive(Debug, Args)]
struct BlameArgs {
    /// The repository-relative file.
    path: String,
    /// Walk at most this many of the file's changes, newest first; older lines are
    /// left unresolved.
    #[arg(long)]
    limit: Option<std::num::NonZeroUsize>,
}

#[derive(Debug, Args)]
struct AddArgs {
    /// Active logical change to revise instead of the workspace selection.
    #[arg(long)]
    change: Option<String>,
    /// Advanced stale-state assertion retained for low-level automation.
    #[arg(long, hide = true)]
    predecessor: Option<String>,
    /// Capture all non-ignored modified and deleted tracked paths instead of
    /// naming them explicitly. New untracked files are excluded; name them, or a
    /// directory holding them, to include them.
    #[arg(long)]
    all: bool,
    /// Repository-relative workspace paths. Required unless --all is used. A directory
    /// (`.` for the whole workspace) takes, as `git add` does, its changed and deleted
    /// tracked files and its untracked files no ignore rule covers, never what is in
    /// `.git`.
    paths: Vec<String>,
    #[command(flatten)]
    metadata: RevisionMetadataArgs,
    /// Wider guard as PATH:START:END, using byte offsets in canonical-LF workspace content.
    #[arg(long = "guard", value_parser = parse_guard)]
    guards: Vec<GuardRange>,
    /// Move blocks and files that later changes wrote into the change without asking, when
    /// your edit overlaps them.
    #[arg(long)]
    force: bool,
}

#[derive(Clone, Debug)]
struct GuardRange {
    path: String,
    range: std::ops::Range<usize>,
}

fn change_message(value: Option<String>, format: OutputFormat) -> Result<String> {
    if let Some(value) = value {
        return Ok(value);
    }
    if format == OutputFormat::Json {
        return Err(CliFailure::invalid(
            "change message is required for JSON output; pass --message <message>",
        ));
    }
    if !std::io::stdin().is_terminal() {
        return Err(CliFailure::invalid(
            "change message is required in non-interactive use; pass --message <message>",
        ));
    }
    write_stderr(format_args!("Change message: "));
    std::io::stderr().flush()?;
    let mut value = String::new();
    std::io::stdin()
        .lock()
        .take(1024 * 1024 + 1)
        .read_line(&mut value)?;
    if value.ends_with('\n') {
        value.pop();
        if value.ends_with('\r') {
            value.pop();
        }
    }
    Ok(value)
}

fn parse_guard(value: &str) -> std::result::Result<GuardRange, String> {
    let (prefix, end) = value.rsplit_once(':').ok_or("expected PATH:START:END")?;
    let (path, start) = prefix.rsplit_once(':').ok_or("expected PATH:START:END")?;
    let start = start
        .parse()
        .map_err(|_| "START must be an unsigned byte offset")?;
    let end = end
        .parse()
        .map_err(|_| "END must be an unsigned byte offset")?;
    Ok(GuardRange {
        path: path.to_owned(),
        range: start..end,
    })
}

#[derive(Debug, Args)]
struct EditArgs {
    /// Repository-relative path to edit.
    #[arg(long)]
    path: Option<String>,
    /// Expected current UTF-8 content; omit when creating a path.
    #[arg(long)]
    expected: Option<String>,
    /// Expected file kind (defaults to regular).
    #[arg(long, value_enum)]
    expected_kind: Option<CliFileKind>,
    /// Replacement UTF-8 content; omit with --delete or for a mode-only edit.
    #[arg(long, conflicts_with = "delete")]
    value: Option<String>,
    /// Replacement file kind (defaults to the expected kind for an existing path, regular for a new path).
    #[arg(long, value_enum)]
    replacement_kind: Option<CliFileKind>,
    /// Delete the path.
    #[arg(long)]
    delete: bool,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
enum CliFileKind {
    #[default]
    Regular,
    Executable,
    Symlink,
}

impl From<CliFileKind> for FileKind {
    fn from(value: CliFileKind) -> Self {
        match value {
            CliFileKind::Regular => Self::Regular,
            CliFileKind::Executable => Self::Executable,
            CliFileKind::Symlink => Self::Symlink,
        }
    }
}

#[derive(Debug, Args)]
struct ImportArgs {
    /// Local Git repository path or remote Git URL to import.
    source: String,
    /// Fresh workspace to create. Defaults to the current directory.
    workspace: Option<PathBuf>,
    /// Git ref to use as the workspace's active label.
    /// All local branches, tags, and remote-tracking branches are imported
    /// regardless; this only selects which one becomes the workspace default.
    #[arg(long, default_value = "refs/heads/main")]
    branch: String,
    /// Write bounded internal import diagnostics as JSON Lines.
    #[arg(long, value_name = "PATH")]
    trace: Option<PathBuf>,
    #[command(flatten)]
    dot_git: DotGitArgs,
}

#[derive(Clone, Debug)]
enum PushSource {
    Label(String),
    View(ViewId),
}

impl FromStr for PushSource {
    type Err = String;

    fn from_str(source: &str) -> std::result::Result<Self, Self::Err> {
        if let Some(name) = source.strip_prefix("label:") {
            if name.is_empty() {
                return Err("label selector requires a name".into());
            }
            return Ok(Self::Label(name.into()));
        }
        ViewId::from_str(source)
            .map(Self::View)
            .map_err(|_| "source must be label:<name> or an exact view ID".into())
    }
}

#[derive(Debug, Args)]
struct PushArgs {
    /// Git remote URL. It is passed to Git and never persisted by Wheat.
    remote: String,
    /// Full destination branch ref, for example refs/heads/main.
    #[arg(long, required_unless_present = "tag")]
    to: Option<String>,
    /// Push annotated label tags/TAG as Git tag refs/tags/TAG. Its commit must
    /// already be on a remote branch. A remote tag that differs (the label moved) is
    /// replaced only with --force-with-lease.
    #[arg(long, conflicts_with_all = ["to", "source"])]
    tag: Option<String>,
    /// Advanced source override: label:NAME or an exact retained view ID.
    #[arg(long)]
    source: Option<PushSource>,
    /// Replace an unknown/diverged destination, or a differing remote tag, only if it
    /// still has the observed OID.
    #[arg(long)]
    force_with_lease: bool,
}

#[derive(Debug, Args)]
struct NativeCloneArgs {
    /// Wheat server URL: wheat://host:port/owner/repo.
    url: String,
    /// Workspace directory. Defaults to a directory named after the repository.
    workspace: Option<PathBuf>,
    /// Show the hidden labels (named with a leading dot) this glob pattern matches;
    /// kept on the remote binding (`wheat remote labels`).
    #[arg(long = "label", value_name = "GLOB")]
    labels: Vec<String>,
    /// Show exactly this view and follow no label, as `wheat switch --view` does,
    /// instead of the default label.
    #[arg(long)]
    view: Option<String>,
    #[command(flatten)]
    store: StoreInWorkspaceArgs,
    #[command(flatten)]
    dot_git: DotGitArgs,
}

#[derive(Debug, Args)]
struct NativeFetchArgs {
    /// Override the remote URL (wheat://host:port/owner/repo).
    #[arg(long)]
    remote: Option<String>,
    /// Take the remote's history and labels as they are, dropping local work the
    /// remote lacks instead of keeping it alongside.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct NativePullArgs {
    /// A Git URL or path to pull from, or a wheat:// URL to pull natively.
    #[arg(conflicts_with = "remote")]
    url: Option<String>,
    /// The Git branch to pull. Defaults to the Git ref the active label was
    /// imported from.
    #[arg(long, requires = "url")]
    from: Option<String>,
    /// Override the remote URL (wheat://host:port/owner/repo).
    #[arg(long)]
    remote: Option<String>,
    /// Leave the active label where it is instead of moving it to the joined view.
    #[arg(long)]
    keep_label: bool,
    #[command(flatten)]
    dot_git: DotGitArgs,
}

#[derive(Debug, Args)]
struct NativePublishArgs {
    /// Override the remote URL (wheat://host:port/owner/repo).
    #[arg(long)]
    remote: Option<String>,
    /// Force publish (skip monotonicity checks on the server).
    #[arg(long)]
    force: bool,
    /// Publish without moving the active label to this workspace's view.
    #[arg(long)]
    keep_label: bool,
    /// Move the active label even when the move is not forward or leaves frontiers
    /// of it behind, here and on the server.
    #[arg(long, conflicts_with = "keep_label")]
    force_label: bool,
}

#[derive(Debug, Args)]
struct ResolveArgs {
    /// Conflicted paths, each resolved to its workspace file (a missing file deletes it).
    /// With none, every path of the conflict. A resolution must cover every path its
    /// conflict's failed edits wrote.
    paths: Vec<String>,
    /// Conflicted revision (inferred from the paths, or the only conflict, when omitted).
    #[arg(long)]
    revision: Option<String>,
    /// Resolved UTF-8 content for the one named path, in place of its workspace file; for
    /// a Git submodule, the commit it pins in hex.
    #[arg(long, conflicts_with = "delete")]
    value: Option<String>,
    /// Resolved file kind with --value (defaults to the target tree's existing kind, or
    /// regular for a new path).
    #[arg(long, value_enum, conflicts_with = "delete")]
    kind: Option<CliFileKind>,
    /// Resolve the one named path by deleting it.
    #[arg(long)]
    delete: bool,
    #[command(flatten)]
    metadata: RevisionMetadataArgs,
}

fn main() -> ExitCode {
    // Reports when dropped, after the command's output.
    let _span_trace = wheat_trace::install_from_env();
    let args = std::env::args_os().collect::<Vec<_>>();
    let requested = requested_format(&args);
    if let Err(error) = require_supported_platform() {
        return emit_error(requested, "cli", &error);
    }
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(error) => return clap_error(requested, error),
    };
    let format = OutputFormat::from(cli.format);
    let command = command_name(&cli.command);
    let code = match tracing::info_span!("command", command).in_scope(|| execute(cli)) {
        Ok(success) => emit_success(format, success),
        Err(error) => emit_error(format, command, &error),
    };
    if let Err(error) = wheat_client::store_stats::write() {
        eprintln!("wheat: writing WHEAT_STORE_STATS failed: {error}");
    }
    code
}

/// Runs an admin operation on a server and waits for it to end.
fn admin(arguments: AdminArgs) -> Result<Success> {
    use wheat_remote::admin::{self as remote_admin, Finished, Operation, Refused};

    let command = match &arguments.action {
        AdminAction::Export { .. } => "admin.export",
        AdminAction::Import { .. } => "admin.import",
        AdminAction::Adopt { .. } => "admin.adopt",
        AdminAction::Delete { .. } => "admin.delete",
        AdminAction::Gc { .. } => "admin.gc",
    };
    let operation = match arguments.action {
        AdminAction::Export { repository, bundle } => Operation::Export { repository, bundle },
        AdminAction::Import { bundle, names } => Operation::Import {
            bundle,
            names: names
                .iter()
                .map(|given| {
                    let (id, name) = given.split_once('=').ok_or_else(|| {
                        CliFailure::invalid(format!("--name {given} is not ID=OWNER/REPO"))
                    })?;
                    let id = uuid::Uuid::parse_str(id)
                        .map_err(|error| CliFailure::invalid(format!("--name {given}: {error}")))?;
                    Ok((id, name.to_owned()))
                })
                .collect::<Result<_>>()?,
        },
        AdminAction::Adopt { source, name } => Operation::Adopt { source, name },
        AdminAction::Delete { repository } => Operation::Delete { repository },
        AdminAction::Gc {
            repository,
            dry_run,
        } => Operation::Gc {
            repository,
            dry_run,
        },
    };
    let url = remote::parse_admin_url(&arguments.server)?;
    let token = credential::token_for(&UserConfig::from_environment()?, None, &url)?;

    let rt = runtime()?;
    let finished = rt.block_on(async {
        let mut session = remote::open_admin(&url, &token).await?;
        let finished = remote_admin::run(&mut session, &operation, |phase| {
            write_stderr(format_args!("{phase}\n"));
        })
        .await;
        remote::close(&mut session).await?;
        finished
    });
    match finished {
        Ok(Finished::Succeeded(message)) => Success::new(
            command,
            json!({ "message": message }),
            format!("{message}\n"),
        ),
        Ok(Finished::Failed(message)) => Err(CliFailure::conflict(message)),
        Err(error) => match error.downcast_ref::<Refused>() {
            Some(refused) if refused.retryable => {
                Err(CliFailure::unavailable(refused.message.clone()))
            }
            Some(refused) => Err(CliFailure::invalid(refused.message.clone())),
            None => Err(error),
        },
    }
}

fn command_name(command: &Command) -> &'static str {
    match command {
        Command::Init(_) => "init",
        Command::Materialize(_) => "materialize",
        Command::Switch(_) => "switch",
        Command::Refresh(_) => "refresh",
        Command::Integrate(_) => "integrate",
        Command::Frontier(FrontierCommand::List { .. }) => "frontier.list",
        Command::Restore(_) => "restore",
        Command::Status => "status",
        Command::Validate => "validate",
        Command::Log(_) => "log",
        Command::Blame(_) => "blame",
        Command::Changes => "changes",
        Command::Labels(_) => "labels",
        Command::Label(LabelCommand::Create { .. }) => "label.create",
        Command::Label(LabelCommand::Rename { .. }) => "label.rename",
        Command::Label(LabelCommand::Move { .. }) => "label.move",
        Command::Label(LabelCommand::Delete { .. }) => "label.delete",
        Command::Conflicts => "conflicts",
        Command::Diff(_) => "diff",
        Command::Config(ConfigCommand::Set { .. }) => "config.set",
        Command::Ignore(IgnoreCommand::Import) => "ignore.import",
        Command::Edits { .. } => "edits",
        Command::Add(_) => "add",
        Command::Cat { .. } => "cat",
        Command::Change(ChangeCommand::New(_)) => "change.new",
        Command::Change(ChangeCommand::Select { .. }) => "change.select",
        Command::Change(ChangeCommand::Squash { .. }) => "change.squash",
        Command::Stack(StackCommand::Squash(_)) => "stack.squash",
        Command::Resolve(_) => "resolve",
        Command::Admin(AdminArgs { action, .. }) => match action {
            AdminAction::Export { .. } => "admin.export",
            AdminAction::Import { .. } => "admin.import",
            AdminAction::Adopt { .. } => "admin.adopt",
            AdminAction::Delete { .. } => "admin.delete",
            AdminAction::Gc { .. } => "admin.gc",
        },
        Command::Workspace(WorkspaceCommand::List) => "workspace.list",
        Command::Workspace(WorkspaceCommand::Unregister) => "workspace.unregister",
        Command::Store(StoreCommand::Analyze) => "store.analyze",
        Command::Repack(_) => "repack",
        Command::Import(_) => "import",
        Command::Push(_) => "push",
        Command::Clone(_) => "clone",
        Command::Fetch(_) => "fetch",
        Command::Pull(_) => "pull",
        Command::Publish(_) => "publish",
        Command::Remote(RemoteCommand::Labels { .. }) => "remote.labels",
        Command::Submodule(SubmoduleCommand::Update(_)) => "submodule.update",
    }
}

fn execute(cli: Cli) -> Result<Success> {
    let format = OutputFormat::from(cli.format);
    let requested_workspace = cli.workspace.unwrap_or_else(|| PathBuf::from("."));
    match cli.command {
        Command::Init(arguments) => init_workspace(
            arguments
                .workspace
                .as_deref()
                .unwrap_or(&requested_workspace),
            arguments.store.location(cli.store.as_deref())?,
        ),
        Command::Materialize(dot_git) => materialize_active_workspace(
            &requested_workspace,
            cli.store.as_deref(),
            "materialize",
            dot_git.gate(format),
        ),
        Command::Switch(arguments) => {
            let to = match (arguments.label, parse_optional_view(arguments.view)?) {
                (Some(label), None) => SwitchTo::Label {
                    label,
                    frontier: parse_optional_view(arguments.frontier)?,
                },
                (None, Some(view)) => SwitchTo::View(view),
                _ => unreachable!("clap requires exactly one of a label and --view"),
            };
            switch_workspace(
                &requested_workspace,
                cli.store.as_deref(),
                to,
                "switch",
                arguments.dot_git.gate(format),
            )
        }
        Command::Integrate(arguments) => {
            let dot_git = arguments.dot_git.gate(format);
            let frontiers = arguments
                .frontiers
                .into_iter()
                .map(|value| ViewId::from_str(&value).context("invalid frontier view ID"))
                .collect::<Result<Vec<_>>>()?;
            integrate_workspace(
                &requested_workspace,
                cli.store.as_deref(),
                &frontiers,
                arguments.label.policy(),
                "integrate",
                dot_git,
            )
        }
        Command::Refresh(arguments) => refresh_workspace(
            &requested_workspace,
            cli.store.as_deref(),
            parse_optional_view(arguments.frontier)?,
            arguments.label.policy(),
            arguments.dot_git.gate(format),
        ),
        Command::Frontier(FrontierCommand::List { label }) => {
            let context = resolve_context(&requested_workspace, cli.store.as_deref())?;
            let label = match label {
                Some(label) => label,
                None => context
                    .workspace
                    .followed_label("frontier list")?
                    .to_owned(),
            };
            let local = open(&context.store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
            let document = runtime()?.block_on(frontier_service::list(&local, &label))?;
            let mut human = String::new();
            for frontier in &document.frontiers {
                writeln!(human, "{frontier}")?;
            }
            Success::new("frontier.list", &document, human)
        }
        Command::Restore(arguments) => {
            let restored = authoring::restore(
                &requested_workspace,
                cli.store.as_deref(),
                &arguments.paths,
                arguments.dot_git.gate(format),
            )?;
            Success::new(
                "restore",
                json!({ "restored": restored }),
                format!("restored {restored} tracked path(s)\n"),
            )
        }
        Command::Status => {
            // JSON gives every modified file's content ID; the human form only says
            // which changed, so a long file whose samples changed is not read whole.
            let ids = match format {
                OutputFormat::Json => wheat_client::workspace_scan::ContentIds::Required,
                OutputFormat::Human => wheat_client::workspace_scan::ContentIds::Optional,
            };
            let status = workspace_status::read(&requested_workspace, cli.store.as_deref(), ids)?;
            let mut output = String::new();
            // Print diagnostics to stderr (they're informational, not command output).
            for diagnostic in &status.diagnostics {
                write_stderr(format_args!("note: {diagnostic}\n"));
            }
            match &status.active_label {
                Some(label) => writeln!(output, "active label: {label}")?,
                None => writeln!(output, "active label: none (this workspace shows one view)")?,
            }
            writeln!(output, "basis view: {}", status.basis)?;
            writeln!(output, "effective view: {}", status.effective_view)?;
            writeln!(output, "tracked changes: {}", status.changes.len())?;
            if status.label_binding_drifted {
                writeln!(output, "active label binding changed since refresh")?;
            }
            if status.authority_advanced {
                writeln!(output, "repository advanced since materialization")?;
            }
            for change in &status.changes {
                let kind = if change.deleted {
                    "deleted"
                } else if change.content_changed && change.kind_changed {
                    "modified+kind"
                } else if change.content_changed {
                    "modified"
                } else {
                    "kind"
                };
                writeln!(output, "{kind} {}", change.path)?;
            }
            let untracked_count = status.untracked.iter().filter(|u| !u.ignored).count();
            if untracked_count > 0 {
                writeln!(output, "untracked files: {untracked_count}")?;
                for entry in &status.untracked {
                    if !entry.ignored {
                        let suffix = if entry.is_directory { "/" } else { "" };
                        writeln!(output, "untracked {}{suffix}", entry.path)?;
                    }
                }
            }
            Success::new("status", &status, output)
        }
        Command::Validate => {
            let store_root = resolve_store_root(&requested_workspace, cli.store.as_deref())?;
            let local = open(&store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&store_root, &local)?;
            let head = local.heads.read()?;
            let runtime = runtime()?;
            let state = runtime.block_on(async {
                let reader = RepositoryReader::new(&local.objects, &local.content);
                let envelope = reader.envelope(head.envelope).await?;
                reader.validate_complete(envelope.state).await?;
                Ok::<_, wheat_store::RepositoryPublicationError>(envelope.state)
            })?;
            Success::new(
                "validate",
                json!({ "state": state.to_string() }),
                format!("valid state: {state}\n"),
            )
        }
        Command::Log(arguments) => {
            let context = resolve_context(&requested_workspace, cli.store.as_deref())?;
            let local = open(&context.store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
            let workspace = WorkspaceMetadata::read(&context.root)?;
            // Packed repositories hold their catalog lock for the handle lifetime; admission is
            // retained independently while the inspector reopens the same store.
            drop(local);
            let path = arguments.path.map(|path| log_inspection::LogPath {
                path,
                before: arguments.before,
                limit: arguments.limit,
            });
            log_inspection::inspect(
                &context.store_root,
                workspace.effective_view(),
                path,
                format,
            )
        }
        Command::Blame(arguments) => {
            let context = resolve_context(&requested_workspace, cli.store.as_deref())?;
            let local = open(&context.store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
            let workspace = WorkspaceMetadata::read(&context.root)?;
            // As for `log`: the inspector reopens the store, so the handle goes first.
            drop(local);
            blame_inspection::inspect(
                &context.store_root,
                workspace.effective_view(),
                blame_inspection::BlamePath {
                    path: arguments.path,
                    limit: arguments.limit,
                },
                format,
            )
        }
        Command::Submodule(SubmoduleCommand::Update(arguments)) => {
            let report = wheat_client::submodules::update(
                &requested_workspace,
                cli.store.as_deref(),
                &wheat_client::submodules::UpdateRequest {
                    paths: arguments.paths,
                    base_url: arguments.base_url,
                },
            )?;
            let mut human = String::new();
            for submodule in &report.submodules {
                use wheat_client::submodules::SubmoduleOutcome;
                let (path, commit) = (&submodule.path, &submodule.commit);
                match &submodule.outcome {
                    SubmoduleOutcome::CheckedOut { url } => {
                        writeln!(human, "checked out {path} at {commit} from {url}")?
                    }
                    SubmoduleOutcome::Current => writeln!(human, "{path} is already at {commit}")?,
                    SubmoduleOutcome::LeftAtOtherCommit { checked_out } => writeln!(
                        human,
                        "left {path} at {checked_out}; the tree pins {commit}"
                    )?,
                    SubmoduleOutcome::NotInGitmodules => writeln!(
                        human,
                        "skipped {path}: .gitmodules does not say where it comes from"
                    )?,
                }
            }
            if report.submodules.is_empty() {
                writeln!(human, "no submodules to update")?;
            }
            Success::new("submodule.update", &report, human)
        }
        Command::Ignore(IgnoreCommand::Import) => {
            let context = resolve_context(&requested_workspace, cli.store.as_deref())?;
            let local = open(&context.store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
            let imported = ignore_import::import(&context.root, &local, &context.workspace)?;
            let mut human = String::new();
            for path in &imported.written {
                writeln!(human, "wrote {path}")?;
            }
            for skipped in &imported.skipped {
                writeln!(human, "skipped {}: {}", skipped.path, skipped.reason)?;
            }
            if imported.truncated {
                writeln!(
                    human,
                    "the workspace walk hit its limits; some .gitignore files may remain"
                )?;
            }
            if imported.written.is_empty() {
                writeln!(human, "no .gitignore needed importing")?;
            } else {
                writeln!(
                    human,
                    "add the new .wheatignore files to a change to keep them"
                )?;
            }
            Success::new("ignore.import", &imported, human)
        }
        Command::Changes => {
            let document = active_changes::read(&requested_workspace, cli.store.as_deref())?;
            let human = active_changes::render_human(&document)?;
            Success::new("changes", &document, human)
        }
        Command::Labels(arguments) => {
            let store_root = resolve_store_root(&requested_workspace, cli.store.as_deref())?;
            let local = open(&store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&store_root, &local)?;
            let filter = hidden_labels::LabelFilter::of_store(&store_root, arguments.hidden)?;
            label_service::list(&local, &filter)
        }
        Command::Remote(RemoteCommand::Labels { add, remove }) => {
            let store_root = resolve_store_root(&requested_workspace, cli.store.as_deref())?;
            let local = open(&store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&store_root, &local)?;
            hidden_labels::edit_shown(&store_root, &add, &remove)
        }
        Command::Label(arguments) => {
            let explicit_store = cli.store.as_deref().map(canonical_store_path).transpose()?;
            let context = if let Some(store) = &explicit_store {
                discover_workspace(&requested_workspace)
                    .ok()
                    .filter(|context| &context.store_root == store)
            } else {
                Some(resolve_context(&requested_workspace, None)?)
            };
            let store_root = explicit_store
                .or_else(|| context.as_ref().map(|context| context.store_root.clone()))
                .expect("workspace resolution is required without --store");
            let local = open(&store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&store_root, &local)?;
            match arguments {
                LabelCommand::Create {
                    name,
                    view,
                    message,
                    tagged_at,
                    expected_head,
                } => {
                    let annotation = message
                        .map(|message| {
                            authoring_metadata::annotation(
                                &UserConfig::from_environment()?,
                                &store_root,
                                message,
                                tagged_at.as_deref(),
                            )
                        })
                        .transpose()?;
                    let view = match view {
                        Some(view) => ViewId::from_str(&view).context("invalid view ID")?,
                        None => context
                            .as_ref()
                            .map(|context| context.workspace.effective_view())
                            .ok_or_else(|| {
                                CliFailure::invalid(
                                    "label create without a workspace requires an explicit --view",
                                )
                            })?,
                    };
                    label_service::create(&local, name, view, annotation, expected_head)
                }
                LabelCommand::Rename {
                    old,
                    new,
                    expected_head,
                } => {
                    reject_selected_label_mutation(context.as_ref(), &old, "rename")?;
                    label_service::rename(&local, old, new, expected_head)
                }
                LabelCommand::Move {
                    name,
                    view,
                    force,
                    expected_head,
                } => move_label(
                    context,
                    &local,
                    name,
                    parse_optional_view(view)?,
                    force,
                    expected_head,
                ),
                LabelCommand::Delete {
                    name,
                    expected_head,
                } => {
                    reject_selected_label_mutation(context.as_ref(), &name, "delete")?;
                    label_service::delete(&local, name, expected_head)
                }
            }
        }
        Command::Conflicts => {
            let context = resolve_context(&requested_workspace, cli.store.as_deref())?;
            let local = open(&context.store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
            let workspace = WorkspaceMetadata::read(&context.root)?;
            let document = runtime()?.block_on(conflict_inspection::inspect(
                &local,
                &context.store_root,
                workspace.effective_view(),
            ))?;
            let mut human = Vec::new();
            conflict_inspection::human(&document, &mut human)?;
            Success::new("conflicts", &document, human)
        }
        Command::Diff(arguments) => {
            let filter = diff_path_filter(arguments.paths)?;
            let comparison = if let Some(revision) = arguments.revision {
                let revision = RevisionId::from_str(&revision)
                    .map_err(|_| CliFailure::invalid("invalid revision ID"))?;
                workspace_diff::Comparison::Revision(revision)
            } else if let (Some(from), Some(to)) = (arguments.from, arguments.to) {
                workspace_diff::Comparison::Views { from, to }
            } else {
                workspace_diff::Comparison::Workspace
            };
            let mut limits = DiffLimits::default();
            if let Some(milliseconds) = arguments.time_limit_ms {
                limits.deadline = Duration::from_millis(milliseconds);
            }
            let document = workspace_diff::compare(
                &requested_workspace,
                cli.store.as_deref(),
                comparison,
                &filter,
                limits,
            )?;
            let human = diff_render::human_bytes(&document)?;
            Success::new("diff", &document, human)
        }
        Command::Config(ConfigCommand::Set { global, key, value }) => {
            let store_root = if global {
                None
            } else {
                Some(resolve_store_root(
                    &requested_workspace,
                    cli.store.as_deref(),
                )?)
            };
            let key_name = key.name();
            authoring_metadata::set(
                &UserConfig::from_environment()?,
                store_root.as_deref(),
                global,
                key,
                &value,
            )?;
            Success::new(
                "config.set",
                json!({ "global": global, "key": key_name }),
                Vec::new(),
            )
        }
        Command::Edits { revision } => {
            let store_root = resolve_store_root(&requested_workspace, cli.store.as_deref())?;
            let revision = RevisionId::from_str(&revision)
                .map_err(|_| CliFailure::invalid("invalid revision ID"))?;
            let (revision, edits) = revision_with_edits(&store_root, revision)?;
            let mut output = String::new();
            inspection::edits(&revision, &edits, &mut output)?;
            Success::new(
                "edits",
                json!({ "revision": revision.id().to_string(), "text": output }),
                output.clone(),
            )
        }
        Command::Add(arguments) => {
            if arguments.all && !arguments.paths.is_empty() {
                return Err(CliFailure::invalid(
                    "--all and explicit paths are mutually exclusive",
                ));
            }
            if !arguments.all && arguments.paths.is_empty() {
                return Err(CliFailure::invalid(
                    "at least one workspace path is required; use --all to capture all modified tracked paths",
                ));
            }
            let paths = if arguments.all {
                authoring::AddPaths::Modified
            } else {
                authoring::AddPaths::Listed(arguments.paths)
            };
            let change = arguments
                .change
                .as_deref()
                .map(ChangeId::from_str)
                .transpose()
                .context("invalid change ID")?;
            let predecessor = arguments
                .predecessor
                .as_deref()
                .map(RevisionId::from_str)
                .transpose()
                .context("invalid predecessor revision ID")?;
            let mut guards = std::collections::BTreeMap::new();
            for guard in arguments.guards {
                guards
                    .entry(guard.path)
                    .or_insert_with(Vec::new)
                    .push(guard.range);
            }
            let force = arguments.force;
            let added = authoring::add(
                &requested_workspace,
                cli.store.as_deref(),
                &UserConfig::from_environment()?,
                authoring::AddRequest {
                    paths,
                    change,
                    predecessor,
                    guards,
                    message: arguments.metadata.message.unwrap_or_default(),
                    authored_at: arguments.metadata.authored_at,
                    committed_at: arguments.metadata.committed_at,
                },
                |change, moves| {
                    if force {
                        return Ok(());
                    }
                    prompt::with_terminal(format, |io| edit_move::confirm(change, moves, io))
                },
            )?;
            let mut output = String::new();
            writeln!(
                output,
                "added {} path(s) to change {} — {}",
                added.paths, added.change, added.title
            )?;
            writeln!(output, "revision {}", added.revision)?;
            for line in &added.moves {
                writeln!(output, "moved {line}")?;
            }
            if change.is_some()
                && added.selected != Some(added.change)
                && let Some(selected) = added.selected
            {
                writeln!(output, "selected change remains {selected}")?;
            }
            print_reapplied(&mut output, &added.reapplied)?;
            for path in &added.diverged {
                writeln!(output, "diverged {path}")?;
            }
            if added.materialize_required {
                writeln!(
                    output,
                    "lineage changed: the working view includes changes this workspace has not materialized; run `wheat materialize` to update it",
                )?;
            }
            Success::new(
                "add",
                json!({
                    "change": added.change.to_string(),
                    "revision": added.revision.to_string(),
                    "paths": added.paths,
                    "moved": added.moved.iter().map(|moved| json!({
                        "path": moved.path,
                        "from": moved.from.to_string(),
                        "revision": moved.revision.to_string(),
                        "edit": moved.edit.to_string(),
                    })).collect::<Vec<_>>(),
                    "reapplied": added.reapplied.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "materialize_required": added.materialize_required,
                    "diverged": added.diverged,
                }),
                output,
            )
        }
        Command::Cat { content, no_limit } => {
            let store_root = resolve_store_root(&requested_workspace, cli.store.as_deref())?;
            let id = ContentId::from_str(&content)
                .map_err(|_| CliFailure::invalid("invalid content ID"))?;
            let store = content_store(&store_root)?;
            if no_limit {
                let reader = store.reader(id)?;
                let result = json!({ "content_id": id.to_string(), "length": reader.len() });
                return Success::streamed("cat", result, reader);
            }
            let limit = if format == OutputFormat::Json {
                MAX_JSON_CAT_BYTES
            } else {
                wheat_client::outcome::MAX_OUTPUT_BYTES
            };
            let bytes = match store.get_bounded(id, limit) {
                Err(error @ ContentStoreError::TooLarge { .. }) => {
                    return Err(anyhow::Error::new(error)
                        .context("`wheat cat --no-limit` prints content past the output limit"));
                }
                result => result?,
            };
            let mut result = json!({ "content_id": id.to_string(), "length": bytes.len() });
            result["base64"] = json!(BASE64.encode(&bytes));
            Success::raw("cat", result, bytes)
        }
        Command::Change(ChangeCommand::New(arguments)) => {
            let dependencies = arguments
                .dependencies
                .iter()
                .map(|value| ChangeId::from_str(value).context("invalid dependency change ID"))
                .collect::<Result<std::collections::BTreeSet<_>>>()?;
            let message = change_message(arguments.metadata.message, format)?;
            let edit = arguments.edit;
            let has_edit = edit.path.is_some()
                || edit.expected.is_some()
                || edit.expected_kind.is_some()
                || edit.value.is_some()
                || edit.replacement_kind.is_some()
                || edit.delete;
            let expected_given = edit.expected.is_some();
            let created = authoring::create_change(
                &requested_workspace,
                cli.store.as_deref(),
                &UserConfig::from_environment()?,
                authoring::NewChange {
                    dependencies,
                    independent: arguments.independent,
                    metadata: authoring_metadata::MetadataArgs {
                        message,
                        description: arguments.metadata.description,
                        created_at: arguments.metadata.created_at,
                        authored_at: arguments.metadata.authored_at,
                        committed_at: arguments.metadata.committed_at,
                    },
                },
                |content| {
                    if has_edit {
                        capture_initial_edit(content, edit)
                    } else {
                        Ok(RevisionEdits::default())
                    }
                },
            )
            .map_err(|error| explain_initial_edit(error, expected_given))?;
            let change = created.change;
            let mut output = String::new();
            writeln!(output, "change {change}")?;
            writeln!(output, "revision {}", created.revision)?;
            print_reapplied(&mut output, &created.reapplied)?;
            Success::new(
                "change.new",
                json!({
                    "change": change.to_string(),
                    "revision": created.revision.to_string(),
                    "reapplied": created.reapplied.iter().map(ToString::to_string).collect::<Vec<_>>(),
                }),
                output,
            )
        }
        Command::Change(ChangeCommand::Select { change }) => {
            let change = ChangeId::from_str(&change)
                .map_err(|_| CliFailure::invalid("invalid change ID"))?;
            let title =
                authoring::select_change(&requested_workspace, cli.store.as_deref(), change)?;
            Success::new(
                "change.select",
                json!({ "change": change.to_string(), "title": title }),
                format!("selected change {change} — {title}\n"),
            )
        }
        Command::Change(ChangeCommand::Squash { change, options }) => squash::execute(
            &requested_workspace,
            cli.store.as_deref(),
            &UserConfig::from_environment()?,
            squash::Scope::Change(change.as_deref()),
            options.coauthors(),
        ),
        Command::Stack(StackCommand::Squash(options)) => squash::execute(
            &requested_workspace,
            cli.store.as_deref(),
            &UserConfig::from_environment()?,
            squash::Scope::Stack,
            options.coauthors(),
        ),
        Command::Resolve(arguments) => {
            let context = resolve_context(&requested_workspace, cli.store.as_deref())?;
            resolve(&context.root, &context.store_root, arguments)
        }
        Command::Admin(arguments) => admin(arguments),
        Command::Workspace(WorkspaceCommand::List) => {
            list_workspaces(&requested_workspace, cli.store.as_deref())
        }
        Command::Workspace(WorkspaceCommand::Unregister) => {
            unregister_workspace(&requested_workspace, cli.store.as_deref())
        }
        Command::Store(StoreCommand::Analyze) => {
            let store_root = resolve_store_root(&requested_workspace, cli.store.as_deref())?;
            store_analyze::analyze(&store_root)
        }
        Command::Repack(arguments) => {
            let store_root = resolve_store_root(&requested_workspace, cli.store.as_deref())?;
            let local = open(&store_root)?;
            let _operation =
                rewrite_transaction::StoreOperationGuard::acquire(&store_root, &local)?;
            let backend = repack::PackedRepackBackend::new(&store_root, &local);
            let stdin = std::io::stdin();
            let stderr = std::io::stderr();
            let interactive = stdin.is_terminal() && stderr.is_terminal();
            let mut input = stdin.lock();
            let mut diagnostics = stderr.lock();
            let mut io = repack::RepackIo {
                input: &mut input,
                diagnostics: &mut diagnostics,
                interactive,
            };
            repack::run(
                &backend,
                arguments.force,
                || repack::available_bytes(&store_root),
                &mut io,
            )
        }
        Command::Import(arguments) => {
            let dot_git = arguments.dot_git.gate(format);
            import(
                arguments,
                cli.store.as_deref(),
                &requested_workspace,
                dot_git,
            )
        }
        Command::Clone(arguments) => {
            let dot_git = arguments.dot_git.gate(format);
            native_clone(arguments, cli.store.as_deref(), dot_git)
        }
        Command::Fetch(arguments) => {
            native_fetch(&requested_workspace, cli.store.as_deref(), arguments)
        }
        Command::Pull(arguments) => {
            let dot_git = arguments.dot_git.gate(format);
            match arguments.url {
                Some(url) if !remote::is_wheat_url(&url) => git_pull::pull(
                    &requested_workspace,
                    cli.store.as_deref(),
                    &UserConfig::from_environment()?,
                    &url,
                    arguments.from.as_deref(),
                    dot_git,
                ),
                url => {
                    if arguments.from.is_some() {
                        return Err(CliFailure::invalid(
                            "--from names a Git branch; a native pull takes the label's own",
                        ));
                    }
                    native_pull(
                        &requested_workspace,
                        cli.store.as_deref(),
                        url.or(arguments.remote),
                        LabelMovePolicy {
                            keep: arguments.keep_label,
                            force: false,
                        },
                        dot_git,
                    )
                }
            }
        }
        Command::Publish(arguments) => {
            native_publish(&requested_workspace, cli.store.as_deref(), arguments)
        }
        Command::Push(PushArgs {
            remote,
            tag: Some(tag),
            force_with_lease,
            ..
        }) => push_tag(
            &resolve_store_root(&requested_workspace, cli.store.as_deref())?,
            &remote,
            &tag,
            force_with_lease,
        ),
        Command::Push(mut arguments) => {
            let store_root = if arguments.source.is_none() {
                let context = resolve_context(&requested_workspace, cli.store.as_deref()).map_err(
                    |_| {
                        CliFailure::invalid(
                            "push without --source requires a discoverable matching Wheat workspace",
                        )
                    },
                )?;
                arguments.source = Some(PushSource::View(context.workspace.effective_view()));
                context.store_root
            } else {
                resolve_store_root(&requested_workspace, cli.store.as_deref())?
            };
            push(&store_root, arguments)
        }
    }
}

fn import(
    arguments: ImportArgs,
    explicit_store: Option<&Path>,
    default_workspace: &Path,
    dot_git: dot_git::DotGitGate,
) -> Result<Success> {
    let workspace_root = arguments.workspace.as_deref().unwrap_or(default_workspace);
    ensure_fresh_workspace(workspace_root)?;
    let store_root = explicit_store
        .map(Path::to_path_buf)
        .unwrap_or(allocate_store_root()?);
    if store_root.exists() {
        return Err(CliFailure::invalid(format!(
            "Wheat store destination already exists: {}",
            store_root.display()
        )));
    }
    let mut trace = arguments
        .trace
        .as_deref()
        .map(import_trace::ImportTrace::create)
        .transpose()?;
    let local_source = Path::new(&arguments.source);
    let clone;
    let remote_clone = !local_source.exists();
    if let Some(trace) = &mut trace {
        trace.started(remote_clone);
    }
    let source = if !remote_clone {
        local_source
    } else {
        let started = std::time::Instant::now();
        if let Some(trace) = &mut trace {
            trace.phase_started("remote_clone");
        }
        clone = clone_remote_for_import(&arguments.source)?;
        if let Some(trace) = &mut trace {
            trace.phase_finished("remote_clone", started.elapsed());
        }
        clone.path()
    };
    let runtime = runtime()?;
    let head_result = if let Some(trace) = &mut trace {
        runtime.block_on(wheat_git::atomic_import_with_observer(
            source,
            &store_root,
            &arguments.branch,
            |event| trace.atomic_event(event),
        ))
    } else {
        runtime.block_on(wheat_git::atomic_import(
            source,
            &store_root,
            &arguments.branch,
        ))
    };
    let head = match head_result {
        Ok(head) => head,
        Err(error) => {
            if let Some(mut trace) = trace {
                trace.error("atomic_import");
                let _ = trace.finish();
            }
            return Err(error.into());
        }
    };
    let phase_started = std::time::Instant::now();
    if let Some(trace) = &mut trace {
        trace.phase_started("store_metadata");
    }
    let store = StoreMetadata::create(&store_root)?;
    let canonical_store = canonical_store_path(&store_root)?;
    if let Some(trace) = &mut trace {
        trace.phase_finished("store_metadata", phase_started.elapsed());
    }
    let selected_label = wheat_git::ref_to_label_name(&arguments.branch).to_owned();
    let phase_started = std::time::Instant::now();
    if let Some(trace) = &mut trace {
        trace.phase_started("resolve_frontier");
    }
    let repository = open(&store_root)?;
    let resolved = runtime.block_on(frontier_service::resolve_freshly_validated_import(
        &repository,
        head,
        &selected_label,
    ))?;
    if let Some(trace) = &mut trace {
        trace.phase_finished("resolve_frontier", phase_started.elapsed());
    }
    let workspace = WorkspaceMetadata::new(
        canonical_store,
        store.store_id,
        Some(selected_label.clone()),
        resolved.basis,
        resolved.selected_frontier,
    );
    drop(repository);
    let phase_started = std::time::Instant::now();
    if let Some(trace) = &mut trace {
        trace.phase_started("workspace_metadata");
    }
    initialize_workspace_directory(workspace_root)?;
    workspace_registry_service::reconcile(workspace_root, &store_root, &workspace)?;
    workspace.initialize(workspace_root)?;
    if let Some(trace) = &mut trace {
        trace.phase_finished("workspace_metadata", phase_started.elapsed());
    }
    let phase_started = std::time::Instant::now();
    if let Some(trace) = &mut trace {
        trace.phase_started("materialize");
    }
    let (view, materialized_root) = materialize_resolved(
        workspace_root,
        Some(&store_root),
        Some(selected_label),
        resolved,
        dot_git,
    )?;
    if let Some(trace) = &mut trace {
        trace.phase_finished("materialize", phase_started.elapsed());
    }
    if let Some(mut trace) = trace {
        trace.complete(head.generation);
        trace.finish()?;
    }
    let human = format!(
        "materialized view {view} in {}\nimported {} at generation {}\nenvelope {}\n",
        materialized_root.display(),
        arguments.branch,
        head.generation,
        head.envelope,
    );
    Success::new(
        "import",
        json!({
            "branch": arguments.branch,
            "generation": head.generation,
            "envelope": head.envelope.to_string(),
        }),
        human,
    )
}

fn init_workspace(
    workspace_root: &Path,
    location: workspace_lifecycle::StoreLocation<'_>,
) -> Result<Success> {
    let initialized = workspace_lifecycle::init(workspace_root, location)?;
    let view = initialized.view;
    Success::new(
        "init",
        json!({ "view": view.to_string() }),
        format!(
            "materialized view {view} in {}\ninitialized Wheat workspace at {}\nstore {}\n",
            initialized.materialized_root.display(),
            workspace_root.display(),
            initialized.store_root.display(),
        ),
    )
}

fn reject_selected_label_mutation(
    context: Option<&discovery::ResolvedWorkspace>,
    name: &str,
    operation: &str,
) -> Result<()> {
    if context.is_some_and(|context| context.workspace.active_label.as_deref() == Some(name)) {
        return Err(CliFailure::invalid(format!(
            "cannot {operation} label {name}: it is selected by this workspace"
        )));
    }
    Ok(())
}

/// `wheat label move`, inside the workspace's lock when there is one, so the workspace
/// it may rebind has finished any interrupted operation first.
fn move_label(
    context: Option<discovery::ResolvedWorkspace>,
    repository: &wheat_client::local::LocalRepository,
    name: String,
    view: Option<ViewId>,
    force: bool,
    expected_head: Option<wheat_store::RepositoryHead>,
) -> Result<Success> {
    let Some(mut context) = context else {
        let view = view.ok_or_else(|| {
            CliFailure::invalid("label move without a workspace requires an explicit --view")
        })?;
        return label_service::move_label_command(
            repository,
            name,
            view,
            force,
            expected_head,
            None,
        );
    };
    let lock = materialization::WorkspaceLock::acquire(&context.root)?;
    context.workspace = lock.read_metadata(&context.root)?;
    runtime()?.block_on(materialization::recover_locked(
        &context.root,
        &lock,
        repository,
        &mut context.workspace,
    ))?;
    selection_recovery::recover(&context.root, &lock, repository, &mut context.workspace)?;
    let view = view.unwrap_or_else(|| context.workspace.effective_view());
    label_service::move_label_command(
        repository,
        name,
        view,
        force,
        expected_head,
        Some(label_service::MovingWorkspace {
            root: &context.root,
            store_root: &context.store_root,
            metadata: &mut context.workspace,
        }),
    )
}

fn materialize_active_workspace(
    workspace: &Path,
    explicit_store: Option<&Path>,
    command: &'static str,
    dot_git: dot_git::DotGitGate,
) -> Result<Success> {
    let mut context = resolve_context(workspace, explicit_store)?;
    let repository = open(&context.store_root)?;
    let _operation =
        rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &repository)?;
    let lock = materialization::WorkspaceLock::acquire(&context.root)?;
    context.workspace = lock.read_metadata(&context.root)?;
    runtime()?.block_on(materialization::recover_locked(
        &context.root,
        &lock,
        &repository,
        &mut context.workspace,
    ))?;
    selection_recovery::recover(&context.root, &lock, &repository, &mut context.workspace)?;
    let resolved = runtime()?.block_on(frontier_service::pinned(
        &repository,
        context.workspace.basis,
        context.workspace.selected_frontier,
    ))?;
    let view = resolved.effective_view();
    let label = context.workspace.active_label.clone();
    runtime()?.block_on(materialization::materialize_locked(
        &context.root,
        &lock,
        &repository,
        &mut context.workspace,
        resolved.head,
        label,
        resolved.basis,
        resolved.selected_frontier,
        resolved.tree,
        dot_git,
    ))?;
    Success::new(
        command,
        json!({ "view": view.to_string() }),
        format!("materialized view {view} in {}\n", context.root.display()),
    )
}

/// What `switch_workspace` moves a workspace to.
enum SwitchTo {
    /// A label, at its view or the given descendant frontier of it.
    Label {
        label: String,
        frontier: Option<ViewId>,
    },
    /// Exactly this view, following no label.
    View(ViewId),
}

fn switch_workspace(
    workspace: &Path,
    explicit_store: Option<&Path>,
    to: SwitchTo,
    command: &'static str,
    dot_git: dot_git::DotGitGate,
) -> Result<Success> {
    let mut context = resolve_context(workspace, explicit_store)?;
    let repository = open(&context.store_root)?;
    let _operation =
        rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &repository)?;
    let lock = materialization::WorkspaceLock::acquire(&context.root)?;
    context.workspace = lock.read_metadata(&context.root)?;
    runtime()?.block_on(materialization::recover_locked(
        &context.root,
        &lock,
        &repository,
        &mut context.workspace,
    ))?;
    selection_recovery::recover(&context.root, &lock, &repository, &mut context.workspace)?;
    ensure_workspace_clean_locked(&lock, &repository, &context.workspace)?;
    let (label, resolved) = match to {
        SwitchTo::Label { label, frontier } => {
            let resolved =
                runtime()?.block_on(frontier_service::resolve(&repository, &label, frontier))?;
            (Some(label), resolved)
        }
        SwitchTo::View(view) => (
            None,
            runtime()?.block_on(frontier_service::resolve_view(&repository, view))?,
        ),
    };
    let view = resolved.effective_view();
    runtime()?.block_on(materialization::materialize_locked(
        &context.root,
        &lock,
        &repository,
        &mut context.workspace,
        resolved.head,
        label.clone(),
        resolved.basis,
        resolved.selected_frontier,
        resolved.tree,
        dot_git,
    ))?;
    let root = context.root;
    let human = match &label {
        Some(label) => format!(
            "{command} selected label {label} at view {view} in {}\n",
            root.display()
        ),
        None => format!(
            "{command} selected view {view}, following no label, in {}\n",
            root.display()
        ),
    };
    Success::new(
        command,
        json!({ "label": label, "view": view.to_string() }),
        human,
    )
}

const KEEP_LABEL_HINT: &str =
    "pass --keep-label to leave the label where it is, or --force to move it anyway";

/// How a command that joins frontiers treats the active label.
#[derive(Clone, Copy, Debug, Default)]
struct LabelMovePolicy {
    /// Leave the label where it is.
    keep: bool,
    /// Move it even when that leaves frontiers behind.
    force: bool,
}

/// `wheat refresh`: re-read the active label. When the label's view does not cover the
/// workspace's (a fetch moved the label underneath it), the workspace's work would be
/// lost by switching, so refresh integrates it with the label's view as `integrate`
/// does; otherwise it switches to the label's view or its one frontier.
fn refresh_workspace(
    workspace: &Path,
    explicit_store: Option<&Path>,
    frontier: Option<ViewId>,
    policy: LabelMovePolicy,
    dot_git: dot_git::DotGitGate,
) -> Result<Success> {
    let (label, covered) = {
        let mut context = resolve_context(workspace, explicit_store)?;
        let repository = open(&context.store_root)?;
        let _operation =
            rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &repository)?;
        let lock = materialization::WorkspaceLock::acquire(&context.root)?;
        context.workspace = lock.read_metadata(&context.root)?;
        let runtime = runtime()?;
        runtime.block_on(materialization::recover_locked(
            &context.root,
            &lock,
            &repository,
            &mut context.workspace,
        ))?;
        selection_recovery::recover(&context.root, &lock, &repository, &mut context.workspace)?;
        let label = context.workspace.followed_label("refresh")?.to_owned();
        let listed = runtime.block_on(frontier_service::list(&repository, &label))?;
        let effective = context.workspace.effective_view();
        let covered = effective == listed.basis
            || listed.frontiers.contains(&effective)
            || runtime.block_on(async {
                let reader = RepositoryReader::new(&repository.objects, &repository.content);
                let from = reader.view(effective).await?;
                let to = reader.view(listed.basis).await?;
                let mut budget = MergeBudget::STANDARD;
                Ok::<_, anyhow::Error>(reader.forward(&from, &to, &mut budget).await?.is_none())
            })?;
        (label, covered)
    };
    if covered {
        return switch_workspace(
            workspace,
            explicit_store,
            SwitchTo::Label { label, frontier },
            "refresh",
            dot_git,
        );
    }
    if frontier.is_some() {
        return Err(CliFailure::invalid(format!(
            "label {label} moved to a view that does not have this workspace's work, so \
             refresh integrates the two and takes no --frontier"
        )));
    }
    integrate_workspace(workspace, explicit_store, &[], policy, "refresh", dot_git)
}

/// Join the active label's descendant frontiers, or the chosen ones, into one view and
/// materialize it, moving the label there unless `--keep-label`. The workspace's own
/// view joins them when the label moved to a view that does not cover it. One frontier
/// that covers the label's view needs no join: the label moves to it.
fn integrate_workspace(
    workspace: &Path,
    explicit_store: Option<&Path>,
    chosen: &[ViewId],
    policy: LabelMovePolicy,
    command: &'static str,
    dot_git: dot_git::DotGitGate,
) -> Result<Success> {
    let mut context = resolve_context(workspace, explicit_store)?;
    let repository = open(&context.store_root)?;
    let _operation =
        rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &repository)?;
    let lock = materialization::WorkspaceLock::acquire(&context.root)?;
    context.workspace = lock.read_metadata(&context.root)?;
    let runtime = runtime()?;
    runtime.block_on(materialization::recover_locked(
        &context.root,
        &lock,
        &repository,
        &mut context.workspace,
    ))?;
    selection_recovery::recover(&context.root, &lock, &repository, &mut context.workspace)?;
    ensure_workspace_clean_locked(&lock, &repository, &context.workspace)?;

    let label = context.workspace.followed_label(command)?.to_owned();
    let listed = runtime.block_on(frontier_service::list(&repository, &label))?;
    let reader = RepositoryReader::new(&repository.objects, &repository.content);
    let mut budget = MergeBudget::STANDARD;
    let effective = context.workspace.effective_view();
    let uncovered = effective != listed.basis
        && !listed.frontiers.contains(&effective)
        && runtime.block_on(async {
            let from = reader.view(effective).await?;
            let to = reader.view(listed.basis).await?;
            Ok::<_, anyhow::Error>(reader.forward(&from, &to, &mut budget).await?.is_some())
        })?;
    let mut candidates = listed.frontiers.clone();
    if uncovered {
        candidates.push(effective);
        candidates.sort();
    }
    let frontiers = if chosen.is_empty() {
        candidates
    } else {
        for view in chosen {
            if !candidates.contains(view) {
                return Err(CliFailure::invalid(format!(
                    "view {view} is not a descendant frontier of label {label}"
                )));
            }
        }
        let mut chosen = chosen.to_vec();
        chosen.sort();
        chosen.dedup();
        chosen
    };

    let only_covering = match frontiers.as_slice() {
        [] => None,
        [only] => runtime.block_on(async {
            let from = reader.view(listed.basis).await?;
            let to = reader.view(*only).await?;
            Ok::<_, anyhow::Error>(
                reader
                    .forward(&from, &to, &mut budget)
                    .await?
                    .is_none()
                    .then_some(*only),
            )
        })?,
        _ => None,
    };
    if frontiers.is_empty() || (only_covering.is_some() && policy.keep) {
        return Success::new(
            command,
            json!({ "integrated": false, "label": label, "label_moved": null }),
            format!("label {label} has nothing to integrate\n"),
        );
    }
    if let Some(view) = only_covering {
        // Nothing to join: the label moves to the frontier, under the same checks.
        let moved = label_service::move_label(
            &repository,
            label.clone(),
            view,
            policy.force,
            KEEP_LABEL_HINT,
            None,
            Some(label_service::MovingWorkspace {
                root: &context.root,
                store_root: &context.store_root,
                metadata: &mut context.workspace,
            }),
        )?;
        let tree = runtime.block_on(reader.view(view))?.tree;
        runtime.block_on(materialization::materialize_locked(
            &context.root,
            &lock,
            &repository,
            &mut context.workspace,
            moved.head,
            Some(label.clone()),
            view,
            None,
            tree,
            dot_git,
        ))?;
        return Success::new(
            command,
            json!({
                "integrated": false,
                "label": label,
                "view": view.to_string(),
                "label_moved": { "from": listed.basis.to_string(), "to": view.to_string() },
            }),
            format!(
                "moved label {label} from view {} to view {view}\n",
                listed.basis
            ),
        );
    }

    let expected = repository.heads.read()?;
    let objects = BatchObjectStore::new(&repository.objects, 1024, 8 * 1024 * 1024);
    let mutator = PersistedRepositoryMutator::new(&objects, &repository.content, &repository.heads);
    let (prepared, outcome) = runtime
        .block_on(mutator.integrate(expected, listed.basis, &frontiers))
        .map_err(integration_failure)?;
    let view = outcome.resulting_view;
    let label_move = if policy.keep {
        None
    } else {
        if !policy.force {
            // The joined view is staged in the batch, not yet in the head.
            let staged = RepositoryReader::new(&objects, &repository.content);
            let refusal = runtime.block_on(async {
                let source = staged.view(listed.basis).await?;
                let target = staged.view(view).await?;
                label_move::check_target(
                    &staged,
                    &source,
                    &target,
                    view,
                    listed.frontiers.clone(),
                    &mut budget,
                )
                .await
            })?;
            if !refusal.is_empty() {
                return Err(CliFailure::label_move_refused(format!(
                    "cannot move label {label} to view {view}: {}; {KEEP_LABEL_HINT}",
                    refusal.describe(&label, view)
                )));
            }
        }
        Some(wheat_store::LabelMove {
            name: label.clone(),
            from: listed.basis,
            to: view,
        })
    };
    let publication = runtime.block_on(prepare_mutation_publication_moving_label(
        &objects,
        &repository.content,
        &repository.heads,
        prepared,
        label_move.as_ref(),
    ))?;
    runtime.block_on(objects.flush())?;
    let head = runtime.block_on(finalize_mutation_publication(publication))?;

    let tree = runtime.block_on(reader.view(view))?.tree;
    let (basis, selected) = match label_move {
        Some(_) => (view, None),
        None => (listed.basis, (view != listed.basis).then_some(view)),
    };
    let materialized = runtime.block_on(materialization::materialize_locked(
        &context.root,
        &lock,
        &repository,
        &mut context.workspace,
        head,
        Some(label.clone()),
        basis,
        selected,
        tree,
        dot_git,
    ));
    if let Err(error) = materialized {
        // The joined view is recorded; only the workspace still shows the old one.
        let switch = match label_move {
            Some(_) => format!("wheat switch {label}"),
            None => format!("wheat switch {label} --frontier {view}"),
        };
        return Err(error.context(format!(
            "the frontiers were joined into view {view}, but the workspace was not \
             switched to it; run `{switch}`"
        )));
    }

    let mut human = format!(
        "joined {} frontiers of label {label} into view {view}\ncomposed {} changes\n",
        frontiers.len(),
        outcome.composed.len()
    );
    if !outcome.reapplied.is_empty() {
        writeln!(
            human,
            "reapplied {} changes of label {label} above them",
            outcome.reapplied.len()
        )?;
    }
    for (change, revision) in &outcome.combined {
        writeln!(
            human,
            "combined the revisions of {change} into revision {revision}"
        )?;
    }
    for change in &outcome.conflicted {
        writeln!(human, "conflicted {change}")?;
    }
    if !outcome.conflicted.is_empty() {
        writeln!(human, "see `wheat conflicts` to resolve them")?;
    }
    if label_move.is_some() {
        writeln!(human, "moved label {label} to view {view}")?;
    }
    let ids = |ids: &[ChangeId]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
    Success::new(
        command,
        json!({
            "integrated": true,
            "label": label,
            "view": view.to_string(),
            "frontiers": frontiers.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "composed": ids(&outcome.composed),
            "reapplied": ids(&outcome.reapplied),
            "combined": outcome.combined.keys().map(ToString::to_string).collect::<Vec<_>>(),
            "conflicted": ids(&outcome.conflicted),
            "label_moved": label_move.map(|moved| json!({
                "from": moved.from.to_string(),
                "to": moved.to.to_string(),
            })),
        }),
        human,
    )
}

/// Frontiers that cannot be joined yet are a conflict the user settles, and too many
/// revisions of one change to combine at once a limit; anything else is a failure to
/// read or write the store.
fn integration_failure(error: wheat_store::RepositoryMutationError) -> anyhow::Error {
    use wheat_store::RepositoryMutationError as Mutation;
    match error {
        Mutation::RevisionsDoNotCombine { .. } => CliFailure::conflict(error.to_string()),
        Mutation::TooManyRevisions { .. } => CliFailure::limit(error.to_string()),
        other => anyhow::Error::new(other),
    }
}

/// Fill a freshly created workspace (init, import, clone).
fn parse_optional_view(value: Option<String>) -> Result<Option<ViewId>> {
    value
        .map(|value| ViewId::from_str(&value).context("invalid frontier view ID"))
        .transpose()
}

fn clone_remote_for_import(remote: &str) -> Result<tempfile::TempDir> {
    let directory = tempfile::tempdir().context("create temporary Git clone directory")?;
    let status = ProcessCommand::new("git")
        .arg("clone")
        .arg("--mirror")
        .arg("--")
        .arg(remote)
        .arg(directory.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("spawn git clone for Wheat import")?;
    if !status.success() {
        return Err(CliFailure::transport(format!(
            "git clone for Wheat import failed with status {:?}",
            status.code()
        )));
    }
    Ok(directory)
}

fn push(root: &std::path::Path, arguments: PushArgs) -> Result<Success> {
    let destination = arguments
        .to
        .clone()
        .context("push requires --to or --tag")?;
    let local = open(root)?;
    let _operation = rewrite_transaction::StoreOperationGuard::acquire(root, &local)?;
    let expected = local.heads.read()?;
    let runtime = runtime()?;
    let (base, selected, state) = runtime.block_on(async {
        let reader = RepositoryReader::new(&local.objects, &local.content);
        let envelope = reader.envelope(expected.envelope).await?;
        let state = reader.state(envelope.state).await?;
        let selected = match arguments
            .source
            .as_ref()
            .context("push source was not resolved")?
        {
            PushSource::Label(name) => reader
                .view_label_manifest(envelope.labels)
                .await?
                .labels
                .get(name)
                .map(|label| label.view)
                .with_context(|| format!("unknown Wheat label {name}"))?,
            PushSource::View(view) => *view,
        };
        reader.retained_view(&state, selected).await?;
        Ok::<_, anyhow::Error>((state.base_view, selected, state))
    })?;
    let prepared = runtime.block_on(wheat_git::bridge::prepare_push(
        &local.objects,
        &local.content,
        selected,
        base,
        state.changes,
        state.projected_commits,
        &projection_path(root)?,
        &arguments.remote,
        &destination,
        arguments.force_with_lease,
    ))?;
    if local.heads.read()? != expected {
        return Err(CliFailure::stale(
            "Wheat repository changed while preparing the Git projection; retry the push",
        ));
    }
    // Record how each native application projects before Git has it, so that whatever
    // happens to the push, a pull recognises the commits wherever this state reaches.
    let members = prepared
        .export
        .projected
        .iter()
        .filter(|application| !application.reused_anchor && !application.imported)
        .filter_map(|application| {
            let commit = application.commit_oid.as_bytes().try_into().ok()?;
            Some(ProjectedCommit::new(commit, application.application_id))
        })
        .collect::<Vec<_>>();
    let mutator = PersistedRepositoryMutator::new(&local.objects, &local.content, &local.heads);
    if let Some(mutation) =
        runtime.block_on(mutator.record_projected_commits(expected, selected, members))?
    {
        let publication = runtime.block_on(prepare_mutation_publication(
            &local.objects,
            &local.content,
            &local.heads,
            mutation,
        ))?;
        runtime.block_on(finalize_mutation_publication(publication))?;
    }
    let projected = prepared
        .export
        .projected
        .iter()
        .filter(|application| !application.reused_anchor)
        .count();
    let new_commits = prepared.new_commits;
    let tip = prepared
        .export
        .tip
        .context("projection did not produce a Git commit")?;
    let work = prepared.export.work;
    let report = wheat_git::bridge::publish_prepared(prepared)?;
    let outcome = report.refs.first().context("git returned no ref status")?;
    let up_to_date = matches!(outcome.status, wheat_git::push::RefStatus::UpToDate);
    let human = if up_to_date {
        format!("{destination} is already at {tip}\n")
    } else {
        format!(
            "pushed {new_commits} commit{} (one per change) to {destination} at {tip}\n",
            if new_commits == 1 { "" } else { "s" },
        )
    };
    Success::new(
        "push",
        json!({
            "destination": destination,
            "tip": tip.to_string(),
            "projected_commits": projected,
            "pushed_commits": new_commits,
            "up_to_date": up_to_date,
            "export": {
                "trees_read": work.trees_read,
                "contents_read": work.contents_read,
            },
        }),
        human,
    )
}

/// `wheat push --tag <tag>`: publish annotated label `tags/<tag>` as `refs/tags/<tag>`.
fn push_tag(
    root: &std::path::Path,
    remote: &str,
    tag: &str,
    force_with_lease: bool,
) -> Result<Success> {
    let label_name = format!("tags/{tag}");
    let local = open(root)?;
    let _operation = rewrite_transaction::StoreOperationGuard::acquire(root, &local)?;
    let expected = local.heads.read()?;
    let runtime = runtime()?;
    let (base, label, changes) = runtime.block_on(async {
        let reader = RepositoryReader::new(&local.objects, &local.content);
        let envelope = reader.envelope(expected.envelope).await?;
        let state = reader.state(envelope.state).await?;
        let label = reader
            .view_label_manifest(envelope.labels)
            .await?
            .labels
            .remove(&label_name)
            .ok_or_else(|| {
                CliFailure::invalid(format!(
                    "unknown Wheat label {label_name}; create it with `wheat label create {label_name} -m <message>`"
                ))
            })?;
        reader.retained_view(&state, label.view).await?;
        Ok::<_, anyhow::Error>((state.base_view, label, state.changes))
    })?;
    let annotation = label.annotation.as_ref().ok_or_else(|| {
        CliFailure::invalid(format!(
            "label {label_name} has no annotation, so it cannot be an annotated tag; delete it and run `wheat label create {label_name} -m <message>`"
        ))
    })?;
    let prepared = runtime.block_on(wheat_git::bridge::prepare_tag_push(
        &local.objects,
        &local.content,
        label.view,
        base,
        changes,
        annotation,
        &projection_path(root)?,
        remote,
        tag,
        force_with_lease,
    ))?;
    if local.heads.read()? != expected {
        return Err(CliFailure::stale(
            "Wheat repository changed while preparing the Git tag; retry the push",
        ));
    }
    let tag_ref = prepared.tag_ref.clone();
    let tag_object = prepared.tag_object;
    let commit = prepared.commit;
    let replaced = prepared
        .replaces
        .as_ref()
        .map(|replaced| replaced.as_str().to_owned());
    let up_to_date = wheat_git::bridge::publish_tag(prepared)?.is_none();
    let human = match (&replaced, up_to_date) {
        (_, true) => format!("{tag_ref} is already tag {tag_object} for commit {commit}\n"),
        (Some(replaced), false) => format!(
            "replaced {tag_ref} (was tag {replaced}) with tag {tag_object} for commit {commit}\n"
        ),
        (None, false) => format!("pushed {tag_ref} as tag {tag_object} for commit {commit}\n"),
    };
    Success::new(
        "push",
        json!({
            "destination": tag_ref,
            "tag": tag,
            "label": label_name,
            "tag_oid": tag_object.to_string(),
            "commit_oid": commit.to_string(),
            "up_to_date": up_to_date,
            "replaced_tag_oid": replaced,
        }),
        human,
    )
}

fn resolve(
    workspace_root: &std::path::Path,
    store_root: &std::path::Path,
    arguments: ResolveArgs,
) -> Result<Success> {
    if arguments
        .paths
        .iter()
        .any(|path| path.len() > conflict_inspection::MAX_PATH_BYTES)
    {
        return Err(CliFailure::limit(
            "resolution path exceeds conflict inspection limit",
        ));
    }
    let given_value = arguments.value.is_some() || arguments.delete || arguments.kind.is_some();
    if given_value && arguments.paths.len() != 1 {
        return Err(CliFailure::invalid(
            "--value, --kind and --delete resolve exactly one named path",
        ));
    }
    let (_, revision_metadata) = authoring_metadata::metadata(
        &UserConfig::from_environment()?,
        store_root,
        authoring_metadata::MetadataArgs {
            message: arguments.metadata.message.unwrap_or_default(),
            description: None,
            created_at: None,
            authored_at: arguments.metadata.authored_at,
            committed_at: arguments.metadata.committed_at,
        },
        false,
    )?;
    let local = open(store_root)?;
    let _operation = rewrite_transaction::StoreOperationGuard::acquire(store_root, &local)?;
    let _workspace_lock = materialization::WorkspaceLock::acquire(workspace_root)?;
    let mut metadata = WorkspaceMetadata::read(workspace_root)?;
    let runtime = runtime()?;
    let document = runtime.block_on(conflict_inspection::inspect(
        &local,
        store_root,
        metadata.effective_view(),
    ))?;
    let conflict = choose_conflict(
        document.conflicts,
        arguments.revision.as_deref(),
        &arguments.paths,
    )?;
    let conflict_paths = conflict
        .edits
        .iter()
        .map(|edit| edit.path.clone())
        .collect::<std::collections::BTreeSet<_>>();
    let paths = if arguments.paths.is_empty() {
        conflict_paths.clone()
    } else {
        arguments.paths.iter().cloned().collect()
    };
    if let Some(outside) = paths.iter().find(|path| !conflict_paths.contains(*path)) {
        return Err(CliFailure::conflict(format!(
            "{outside} is not conflicted in revision {}",
            conflict.revision_id
        )));
    }
    let expected = local.heads.read()?;
    let objects = BatchObjectStore::new(&local.objects, 1024, 8 * 1024 * 1024);
    // Store/authenticate content before metadata referring to it is prepared.
    let mut resolved = std::collections::BTreeMap::new();
    if given_value {
        let path = arguments.paths[0].clone();
        let value = match arguments.value {
            Some(value) => {
                let kind = match arguments.kind {
                    Some(kind) => kind.into(),
                    None => runtime
                        .block_on(target_kind(&objects, &local.content, &conflict, &path))?
                        .unwrap_or(FileKind::Regular),
                };
                let content = put_captured_value(&local.content, &value, kind)?;
                Some(FileValue { content, kind })
            }
            None if arguments.delete => None,
            None => return Err(CliFailure::invalid("--kind needs --value")),
        };
        resolved.insert(path, value);
    } else {
        for path in paths {
            let value = wheat_client::workspace::store_workspace_value(
                workspace_root,
                &path,
                &local.content,
            )?;
            resolved.insert(path, value);
        }
    }
    let resolved_paths = resolved.keys().cloned().collect::<Vec<_>>();
    let resolution = PersistedConflictResolution {
        metadata: revision_metadata,
        conflict_revision: conflict.revision_id,
        application: conflict.application_id,
        resolved,
    };
    let mutator = PersistedRepositoryMutator::new(&objects, &local.content, &local.heads);
    let (prepared, outcome) = runtime.block_on(mutator.resolve_conflict(
        expected,
        metadata.basis,
        metadata.effective_view(),
        resolution,
    ))?;
    let resulting_frontier = prepared.resulting_view();
    let publication = runtime.block_on(prepare_mutation_publication(
        &objects,
        &local.content,
        &local.heads,
        prepared,
    ))?;
    // The resolved paths the workspace holds as the resolution has them are settled into
    // the materialized pin, as `add` settles what it captures, so `status` doesn't show
    // them changed. Settled before anything is published; its tree nodes join the batch
    // flushed below.
    let settlement = metadata
        .materialized
        .as_ref()
        .map(|pinned| {
            runtime.block_on(wheat_client::capture_settlement::settle(
                workspace_root,
                &objects,
                &local.content,
                pinned,
                publication.proposed(),
                resulting_frontier,
                conflict.change_id,
                &resolved_paths,
            ))
        })
        .transpose()?;
    metadata.pending_repository_operation = Some(PendingRepositoryOperation {
        expected_head: publication.expected().into(),
        proposed_head: publication.proposed().into(),
        resulting_frontier,
        selected_change: metadata.selected_change,
        rebinds: false,
    });
    match &settlement {
        // Root the settled pin before metadata can reference it.
        Some(settlement) => workspace_registry_service::transition_materialization(
            workspace_root,
            store_root,
            &metadata,
            settlement.materialized.repository_head.into(),
            settlement.materialized.view,
            settlement.materialized.tree,
        )?,
        None => workspace_registry_service::reconcile(workspace_root, store_root, &metadata)?,
    }
    metadata
        .replace_prepared(workspace_root)?
        .publish()
        .map_err(|error| anyhow::anyhow!(error))?;
    runtime.block_on(objects.flush())?;
    runtime.block_on(finalize_mutation_publication(publication))?;
    metadata.selected_frontier =
        (resulting_frontier != metadata.basis).then_some(resulting_frontier);
    metadata.pending_repository_operation = None;
    if let Some(settlement) = &settlement {
        metadata.materialized = Some(settlement.materialized.clone());
    }
    metadata
        .replace_prepared(workspace_root)?
        .publish()
        .map_err(|error| anyhow::anyhow!(error))?;
    workspace_registry_service::reconcile(workspace_root, store_root, &metadata)?;
    let materialize_required = settlement.as_ref().is_none_or(|settled| !settled.complete);
    let mut output = String::new();
    writeln!(output, "revision {}", outcome.revision_id)?;
    print_reapplied(&mut output, &outcome.reapplied)?;
    if materialize_required {
        writeln!(
            output,
            "the working view differs from the workspace; run `wheat materialize` to update it"
        )?;
    }
    Success::new(
        "resolve",
        json!({
            "revision": outcome.revision_id.to_string(),
            "reapplied": outcome.reapplied.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "materialize_required": materialize_required,
        }),
        output,
    )
}

/// Adds how to fix a `change new` initial edit whose `--expected` does not match the
/// path, which is the usual way it fails to apply. A whole-file edit fails with
/// `ExpectedFileMismatch`; a text edit against a missing or different file fails with
/// `KindMismatch` or `NoMatch`.
fn explain_initial_edit(error: anyhow::Error, expected_given: bool) -> anyhow::Error {
    let Some(RepositoryError::InvalidEdits(rejected)) = command_output::repository_error(&error)
    else {
        return error;
    };
    let hint = rejected.iter().find_map(|edit| {
        let path = &edit.path;
        match (&edit.reason, edit.target.is_some(), expected_given) {
            (EditFailure::ExpectedFileMismatch, true, false) => Some(format!(
                "{path} already exists; pass --expected with its current content to change it"
            )),
            (EditFailure::ExpectedFileMismatch | EditFailure::KindMismatch, false, true) => Some(
                format!("{path} does not exist; omit --expected to create it"),
            ),
            (
                EditFailure::ExpectedFileMismatch
                | EditFailure::KindMismatch
                | EditFailure::NoMatch,
                true,
                true,
            ) => Some(format!(
                "{path} does not match --expected; check its current content and --expected-kind"
            )),
            _ => None,
        }
    });
    match hint {
        Some(hint) => error.context(hint),
        None => error,
    }
}

/// Captures the initial whole-file edit for `change new`.
fn capture_initial_edit(
    store: &wheat_store::ContentStore,
    arguments: EditArgs,
) -> Result<RevisionEdits> {
    let expected_kind: FileKind = arguments.expected_kind.unwrap_or_default().into();
    let replacement_kind = arguments
        .replacement_kind
        .map(Into::into)
        .unwrap_or(expected_kind);
    let before =
        arguments
            .expected
            .as_deref()
            .map(|bytes| wheat_core::edit_capture::FileSnapshot {
                kind: expected_kind,
                bytes: bytes.as_bytes(),
            });
    let after = (!arguments.delete)
        .then(|| arguments.value.as_deref().or(arguments.expected.as_deref()))
        .flatten()
        .map(|bytes| wheat_core::edit_capture::FileSnapshot {
            kind: replacement_kind,
            bytes: bytes.as_bytes(),
        });
    let path = arguments
        .path
        .context("--path is required when supplying an initial edit")?;
    if !arguments.delete && arguments.value.is_none() && arguments.replacement_kind.is_none() {
        return Err(CliFailure::invalid(
            "--value, --replacement-kind, or --delete is required for an initial edit",
        ));
    }
    let captured =
        wheat_core::edit_capture::capture_edit(&path, before, after, None, Limits::default())?;
    workspace::persist_content(store, captured.content)?;
    Ok(RevisionEdits {
        transition: EditTransition {
            added: captured.edits.keys().copied().collect(),
            ..Default::default()
        },
        edits: captured.edits,
    })
}

/// The conflict `resolve` works on: the one `revision` names, else the one whose failed
/// edits wrote any of `paths`, else the only one.
fn choose_conflict(
    conflicts: Vec<conflict_inspection::ConflictEntry>,
    revision: Option<&str>,
    paths: &[String],
) -> Result<conflict_inspection::ConflictEntry> {
    if let Some(revision) = revision {
        let revision = RevisionId::from_str(revision)
            .map_err(|_| CliFailure::invalid("invalid revision ID"))?;
        return conflicts
            .into_iter()
            .find(|conflict| conflict.revision_id == revision)
            .ok_or_else(|| {
                CliFailure::conflict("revision is not the current conflicted application")
            });
    }
    let mut matching = conflicts
        .into_iter()
        .filter(|conflict| {
            paths.is_empty() || conflict.edits.iter().any(|edit| paths.contains(&edit.path))
        })
        .collect::<Vec<_>>();
    match (matching.len(), paths.is_empty()) {
        (1, _) => Ok(matching.pop().expect("one matching conflict")),
        (0, true) => Err(CliFailure::conflict("there is no conflict to resolve")),
        (0, false) => Err(CliFailure::conflict(
            "no current conflicted revision affects the requested path",
        )),
        (_, true) => Err(CliFailure::conflict(
            "several revisions are conflicted; name a path or --revision",
        )),
        (_, false) => Err(CliFailure::conflict(
            "multiple current conflicted revisions affect the requested paths; specify --revision",
        )),
    }
}

/// The kind `path` has in the tree the conflicted revision was applied to.
async fn target_kind(
    objects: &impl ImmutableObjectStore,
    content: &wheat_store::ContentStore,
    conflict: &conflict_inspection::ConflictEntry,
    path: &str,
) -> Result<Option<FileKind>> {
    let reader = RepositoryReader::new(objects, content);
    let application = reader.application(conflict.application_id).await?;
    let target = reader.view(application.target_view).await?;
    let components = path.split('/').map(str::to_owned).collect::<Vec<_>>();
    Ok(MerkleTreeStore::new(objects)
        .lookup(target.tree, &components)
        .await?
        .map(|value| value.kind))
}

fn put_captured_value(
    store: &wheat_store::ContentStore,
    value: &str,
    kind: FileKind,
) -> Result<ContentId> {
    match kind {
        FileKind::Symlink => return Ok(store.put(value.as_bytes())?),
        FileKind::GitSubmodule => {
            let commit = wheat_client::submodules::parse_commit_hex(value)
                .map_err(|error| CliFailure::invalid(format!("--value: {error}")))?;
            return Ok(store.put(&commit)?);
        }
        FileKind::Regular | FileKind::Executable => {}
    }
    let captured = wheat_core::text_capture::capture(value.as_bytes());
    let bytes = match &captured {
        wheat_core::text_capture::CapturedBytes::Text(value) => value.as_bytes(),
        wheat_core::text_capture::CapturedBytes::Binary(value) => value.as_ref(),
    };
    Ok(store.put(bytes)?)
}

// ---------------------------------------------------------------------------
// Native protocol commands: clone, fetch, publish
// ---------------------------------------------------------------------------

fn native_clone(
    arguments: NativeCloneArgs,
    explicit_store: Option<&Path>,
    dot_git: dot_git::DotGitGate,
) -> Result<Success> {
    let start = match parse_optional_view(arguments.view.clone())? {
        Some(view) => workspace_clone::CloneStart::View(view),
        None => workspace_clone::CloneStart::DefaultLabel,
    };
    let location = arguments.store.location(explicit_store)?;
    if let Some(source) = workspace_clone::local_source(&arguments.url) {
        if arguments.store.store_in_workspace {
            return Err(CliFailure::invalid(
                "--store-in-workspace needs a native remote: a clone of a local store shares that store",
            ));
        }
        let workspace_root = arguments.workspace.unwrap_or_else(|| {
            let name = source
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("workspace");
            PathBuf::from(format!("{name}-workspace"))
        });
        if let Some(store) = explicit_store {
            let source_store = discover_workspace(&source)
                .map(|context| context.store_root)
                .unwrap_or_else(|_| source.clone());
            if canonical_store_path(store)? != canonical_store_path(&source_store)? {
                return Err(CliFailure::invalid(
                    "explicit Wheat store does not match the local clone source",
                ));
            }
        }
        return workspace_clone::clone_local(
            &source,
            &workspace_root,
            &arguments.labels,
            start,
            dot_git,
        );
    }
    let parsed = remote::parse_wheat_url(&arguments.url)?;

    // Derive workspace directory from repo name if not provided.
    let workspace_root = arguments.workspace.unwrap_or_else(|| {
        let name = parsed
            .repo_name
            .rsplit('/')
            .next()
            .unwrap_or(&parsed.repo_name);
        PathBuf::from(name)
    });

    ensure_fresh_workspace(&workspace_root)?;
    // Checked before anything is created.
    let filter = hidden_labels::LabelFilter::new(&shown_patterns(&arguments.labels), false)?;

    let existing_store = if let workspace_lifecycle::StoreLocation::InWorkspace = location {
        None
    } else if let Some(store) = explicit_store {
        let store = canonical_store_path(store)?;
        let config = remote_config::RemoteConfig::read(&store)?
            .context("explicit Wheat store has no native remote configuration")?;
        if !config.has_same_identity(&parsed) {
            return Err(CliFailure::invalid(
                "explicit Wheat store tracks a different native remote",
            ));
        }
        Some(store)
    } else {
        store_lookup::find_remote_store(&store_home()?, &parsed)?
    };
    if let Some(store_root) = existing_store {
        return workspace_clone::clone_local(
            &store_root,
            &workspace_root,
            &arguments.labels,
            start,
            dot_git,
        );
    }

    // Ask the helper before creating anything, so a failure leaves no store.
    let token = credential::token_for(&UserConfig::from_environment()?, None, &parsed)?;
    // Removed again unless the clone gets as far as `keep`, so a clone that fails to
    // connect, authenticate, fetch, validate or set up the workspace leaves no store.
    let mut new_store = workspace_lifecycle::NewStore::place(&workspace_root, location)?;
    new_store.create()?;
    let store_root = new_store.verified_root()?.to_path_buf();

    let objects = wheat_store::PackedObjectStore::create(store_root.join("storage"))?;
    let heads = wheat_store::LocalPublicationStore::new(store_root.join("repository.head"));

    let rt = runtime()?;
    let (head, fetched, content_count) = rt.block_on(async {
        let (mut session, state) = remote::open(&parsed, &token).await?;

        // Fetch all structural objects.
        let staged = remote::staged(&objects);
        let fetched = remote::fetch_objects(&mut session, 1, &staged, state.envelope, None).await?;

        // Fetch all content.
        let content_count = remote::fetch_content(&mut session, 2, &staged, state.envelope, None)
            .await?
            .fetched;
        // Nothing here is trusted yet, so the whole head is checked before the store
        // keeps it.
        staged.flush().await?;
        let content = objects.content_store();
        RepositoryReader::new(&objects, &content)
            .validate_admitted_arrival(state.envelope, Arrival::Bootstrap)
            .await
            .context("the remote's head failed validation")?;

        write_stderr(format_args!(
            "fetched {} objects ({} pulled), {content_count} content blobs\n",
            fetched.pushed + fetched.pulled,
            fetched.pulled,
        ));

        remote::close(&mut session).await?;
        let head = wheat_store::RepositoryHead {
            generation: state.generation,
            envelope: state.envelope,
        };
        new_store.verified_root()?;
        heads.initialize(head)?;
        Ok::<_, anyhow::Error>((head, fetched, content_count))
    })?;
    // Release the packed store's process lock; the workspace reopens the store below.
    drop(objects);

    // Write store metadata.
    let store = new_store.create_metadata()?;

    // Write remote config.
    let mut remote_cfg = remote_config::RemoteConfig::new(&arguments.url, &head);
    remote_cfg.shown_hidden_labels = shown_patterns(&arguments.labels);
    new_store.write_remote_config(&remote_cfg)?;
    let canonical_store = canonical_store_path(new_store.verified_root()?)?;

    // Initialize the workspace and materialize: the default label, at its own view
    // when it has several descendant frontiers (`wheat switch --frontier` picks one
    // later), or exactly the view asked for.
    initialize_workspace_directory(&workspace_root)?;
    let repository = open(&store_root)?;
    let (label_name, resolved) =
        rt.block_on(workspace_clone::resolve_start(&repository, &filter, start))?;
    drop(repository);
    let workspace = workspace_metadata::WorkspaceMetadata::new(
        canonical_store,
        store.store_id,
        label_name.clone(),
        resolved.basis,
        resolved.selected_frontier,
    );
    workspace_registry_service::reconcile(&workspace_root, &store_root, &workspace)?;
    workspace.initialize(&workspace_root)?;
    new_store.keep();
    let (view, materialized_root) = materialize_resolved(
        &workspace_root,
        Some(&store_root),
        label_name,
        resolved,
        dot_git,
    )?;

    let human = format!(
        "cloned {} into {}\nmaterialized view {view}\ngeneration {}, envelope {}\n",
        arguments.url,
        materialized_root.display(),
        head.generation,
        head.envelope,
    );
    Success::new(
        "clone",
        json!({
            "url": arguments.url,
            "generation": head.generation,
            "envelope": head.envelope.to_string(),
            "objects": fetched.pushed + fetched.pulled,
            "pushed": fetched.pushed,
            "pulled": fetched.pulled,
            "wants": fetched.wants,
            "content": content_count,
        }),
        human,
    )
}

/// `patterns` as a remote binding keeps them: sorted, without repeats.
fn shown_patterns(patterns: &[String]) -> Vec<String> {
    let patterns: std::collections::BTreeSet<&String> = patterns.iter().collect();
    patterns.into_iter().cloned().collect()
}

fn native_fetch(
    workspace: &Path,
    explicit_store: Option<&Path>,
    arguments: NativeFetchArgs,
) -> Result<Success> {
    let context = resolve_context(workspace, explicit_store)?;
    let local = open(&context.store_root)?;
    let _operation =
        rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
    let local_head = local.heads.read()?;

    // Resolve remote URL.
    let (parsed, remote_cfg) = resolve_remote(&context.store_root, arguments.remote.as_deref())?;

    let last_fetched = remote_cfg.last_fetched_head()?;

    let token = credential::token_for(
        &UserConfig::from_environment()?,
        Some(&context.store_root),
        &parsed,
    )?;
    let rt = runtime()?;
    let staged = remote::staged(&local.objects);
    let (remote_state, since, fetched, content) = rt.block_on(async {
        let (mut session, state) = remote::open(&parsed, &token).await?;

        if state.generation == last_fetched.generation && state.envelope == last_fetched.envelope {
            remote::close(&mut session).await?;
            return Ok((
                state,
                None,
                remote::FetchedObjects::default(),
                remote::FetchedContent::default(),
            ));
        }

        // The last fetch left its whole closure and content here, so only what
        // that envelope lacks needs to come.
        let since = last_fetched.envelope;
        let since_object = ObjectId::from_digest(*since.as_bytes());
        let since = (*since.as_bytes() != [0; 32]
            && local.objects.exists_many(&[since_object]).await? == [true])
        .then_some(since);
        let fetched =
            remote::fetch_objects(&mut session, 1, &staged, state.envelope, since).await?;

        let content =
            remote::fetch_content(&mut session, 2, &staged, state.envelope, since).await?;

        remote::close(&mut session).await?;
        Ok::<_, anyhow::Error>((state, since, fetched, content))
    })?;

    let remote_moved = remote_state.generation != last_fetched.generation
        || remote_state.envelope != last_fetched.envelope;
    // A local head other than the last fetched or published one holds work the
    // remote lacks. It is kept: the new head joins it with the remote's history,
    // and labels merge against the last fetch. --force takes the remote as it is.
    let kept_local = !arguments.force && local_head.envelope != last_fetched.envelope;
    let replacing_local = arguments.force && local_head.envelope != remote_state.envelope;

    // Prepare the immutable union in the same stage as the transfer. It is not
    // authoritative: even a union error waits until the remote itself has been
    // validated, so a rewritten remote still gets the validation diagnostic.
    let union = (remote_moved && !arguments.force).then(|| {
        let reader = RepositoryReader::new(&staged, staged.content());
        rt.block_on(reader.union_envelopes_under(
            since,
            local_head.envelope,
            remote_state.envelope,
            wheat_store::LabelPolicy::Fetch,
        ))
    });
    // Seal the remaining fetched and authored records together before validating
    // the arrival from destination backing or changing the head or remote config.
    rt.block_on(staged.flush())?;
    let reader = RepositoryReader::new(&local.objects, &local.content);
    if remote_moved || replacing_local {
        // The last fetched envelope was validated when it arrived, so only what the
        // remote added since needs checking; without one here, all of it does. A
        // forced fetch may take a history that lost something, so it is checked whole.
        let arrival = if arguments.force {
            Arrival::Forced
        } else {
            since.map_or(Arrival::Bootstrap, Arrival::Extends)
        };
        rt.block_on(reader.validate_admitted_arrival(remote_state.envelope, arrival))
            .with_context(|| match arrival {
                Arrival::Extends(_) => {
                    "the remote's head failed validation; if its history was rewritten by a \
                     forced publish, `wheat fetch --force` takes it as it is"
                }
                Arrival::Bootstrap | Arrival::Forced => "the remote's head failed validation",
            })?;
    }
    let envelope = if let Some(union) = union {
        let union = union.map_err(union_failure)?;
        refuse_hiding_frontiers(
            &context.store_root,
            &local,
            &local.objects,
            &reader,
            local_head,
            &union,
        )?;
        union.envelope
    } else if arguments.force {
        remote_state.envelope
    } else {
        local_head.envelope
    };

    if !remote_moved && envelope == local_head.envelope {
        return Success::new(
            "fetch",
            json!({ "up_to_date": true, "generation": local_head.generation }),
            "already up to date\n".to_string(),
        );
    }

    // One local generation on however many generations the remote moved.
    let new_head = if envelope == local_head.envelope {
        local_head
    } else {
        if envelope != remote_state.envelope {
            // A locally authored join needs structural admission too, not a
            // replay of the remote's already verified semantics.
            rt.block_on(reader.require_admitted_structure(local_head.envelope, envelope))?;
        }
        let new_head = local_head.next(envelope)?;
        local
            .heads
            .compare_and_advance(local_head, new_head)
            .map_err(|e| anyhow::anyhow!("failed to update local head: {e}"))?;
        new_head
    };

    if remote_moved {
        let mut updated_cfg = remote_cfg;
        updated_cfg.set_last_fetched(&wheat_store::RepositoryHead {
            generation: remote_state.generation,
            envelope: remote_state.envelope,
        });
        updated_cfg.write(&context.store_root)?;
    }

    let human = format!(
        "fetched {} objects ({} pulled in {} requests{}), {} content blobs\n{}updated to generation {}, envelope {}\n",
        fetched.pushed + fetched.pulled,
        fetched.pulled,
        fetched.wants,
        if fetched.incremental {
            ", incremental"
        } else {
            ""
        },
        content.fetched,
        if kept_local {
            "kept the local work the remote lacks\n"
        } else {
            ""
        },
        new_head.generation,
        new_head.envelope,
    );
    Success::new(
        "fetch",
        json!({
            "up_to_date": false,
            "kept_local": kept_local,
            "generation": new_head.generation,
            "envelope": new_head.envelope.to_string(),
            "objects": fetched.pushed + fetched.pulled,
            "pushed": fetched.pushed,
            "pulled": fetched.pulled,
            "wants": fetched.wants,
            "incremental": fetched.incremental,
            "content": content.fetched,
            "content_checked": content.checked,
        }),
        human,
    )
}

/// `wheat fetch`, then `wheat integrate`. With one frontier left there is nothing to
/// join, so the workspace moves to it as `wheat refresh` would.
fn native_pull(
    workspace: &Path,
    explicit_store: Option<&Path>,
    remote: Option<String>,
    policy: LabelMovePolicy,
    dot_git: dot_git::DotGitGate,
) -> Result<Success> {
    let fetched = native_fetch(
        workspace,
        explicit_store,
        NativeFetchArgs {
            remote,
            force: false,
        },
    )?;
    let after_fetch = |error: anyhow::Error| {
        error.context(
            "the fetch is kept, but the workspace was not updated; \
             settle this, then run `wheat integrate`",
        )
    };
    let mut integrated =
        integrate_workspace(workspace, explicit_store, &[], policy, "integrate", dot_git)
            .map_err(after_fetch)?;
    if integrated.result["integrated"] == false && integrated.result["label_moved"].is_null() {
        let label = resolve_context(workspace, explicit_store)?
            .workspace
            .followed_label("pull")?
            .to_owned();
        integrated = switch_workspace(
            workspace,
            explicit_store,
            SwitchTo::Label {
                label,
                frontier: None,
            },
            "pull",
            dot_git,
        )
        .map_err(after_fetch)?;
    }
    let mut human = fetched.human;
    human.extend_from_slice(&integrated.human);
    Success::raw(
        "pull",
        json!({ "fetch": fetched.result, "integrate": integrated.result }),
        human,
    )
}

/// Refuses a fetch whose label changes would hide frontiers of the local labels' views
/// that no workspace registered with this store shows: the work on them would only be
/// reachable by view ID.
fn refuse_hiding_frontiers<O: ImmutableObjectStore>(
    store_root: &Path,
    local: &wheat_client::local::LocalRepository,
    objects: &O,
    reader: &RepositoryReader<'_, O>,
    local_head: wheat_store::RepositoryHead,
    union: &wheat_store::EnvelopeUnion,
) -> Result<()> {
    if union.label_changes.is_empty() {
        return Ok(());
    }
    let shown =
        wheat_client::workspace_registry::WorkspaceRegistry::new(store_root, local.store_id)?
            .enumerate()?
            .into_iter()
            .map(|pin| pin.stable.selected_frontier.unwrap_or(pin.stable.basis))
            .collect();
    let hidden = runtime()?.block_on(async {
        let envelope = reader.envelope(local_head.envelope).await?;
        let state = reader.state(envelope.state).await?;
        let labels = reader.view_label_manifest(envelope.labels).await?.labels;
        let mut budget = MergeBudget::STANDARD;
        label_move::hidden_by_fetch(
            reader,
            objects,
            wheat_client::frontier_service::LabelFrontiers {
                index: &local.frontiers,
                labels: &labels,
            },
            &state,
            &union.label_changes,
            &shown,
            &mut budget,
        )
        .await
    })?;
    if hidden.is_empty() {
        return Ok(());
    }
    let named = hidden
        .iter()
        .map(|hidden| {
            let views = hidden
                .views
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!("label {} ({views})", hidden.label)
        })
        .collect::<Vec<_>>()
        .join("; ");
    Err(CliFailure::conflict(format!(
        "the remote moved or deleted labels in a way that would hide work no workspace \
         shows: {named}; integrate it or switch a workspace to it, then fetch again"
    )))
}

/// A fetch that cannot keep the local work beside the remote's is a conflict the user
/// settles; anything else is a failure to read or write the store.
fn union_failure(error: wheat_store::RepositoryUnionError) -> anyhow::Error {
    use wheat_store::RepositoryUnionError as Union;
    match error {
        Union::DivergentLabels(_) => CliFailure::conflict(format!(
            "{error}; move them to agree, or use `wheat fetch --force` to take the remote's"
        )),
        Union::DivergentChanges(_) | Union::DifferentBaseView { .. } => CliFailure::conflict(
            format!("{error}; use `wheat fetch --force` to take the remote's history"),
        ),
        other => anyhow::Error::new(other).context("joining the local and remote histories"),
    }
}

fn native_publish(
    workspace: &Path,
    explicit_store: Option<&Path>,
    arguments: NativePublishArgs,
) -> Result<Success> {
    let context = resolve_context(workspace, explicit_store)?;
    let local = open(&context.store_root)?;
    let _operation =
        rewrite_transaction::StoreOperationGuard::acquire(&context.store_root, &local)?;
    // The published envelope carries the active label at this workspace's view. The
    // move is local and stays when the server refuses the publish; the next pull
    // reconciles it with the remote's label.
    // A workspace that follows no label publishes without moving one; only
    // `--force-label` asks for a label, and is refused there.
    let moved = if arguments.keep_label
        || (context.workspace.active_label.is_none() && !arguments.force_label)
    {
        None
    } else {
        Some(move_label_for_publish(
            &context,
            &local,
            arguments.force_label,
        )?)
        .filter(label_service::MovedLabel::moved)
    };
    let local_head = local.heads.read()?;

    // Resolve remote URL.
    let (parsed, mut remote_cfg) = if let Some(url) = arguments.remote.as_deref() {
        let parsed = remote::parse_wheat_url(url)?;
        // If no remote.meta exists, create one (first publish of a locally-initialized repo).
        let cfg = remote_config::RemoteConfig::read(&context.store_root)?.unwrap_or_else(|| {
            remote_config::RemoteConfig::new(
                url,
                &wheat_store::RepositoryHead {
                    generation: 0,
                    envelope: wheat_core::RepositoryEnvelopeId::from_digest([0u8; 32]),
                },
            )
        });
        if !cfg.has_same_identity(&parsed) {
            return Err(CliFailure::invalid(
                "explicit native remote does not match this store's tracked remote",
            ));
        }
        (parsed, cfg)
    } else {
        resolve_remote(&context.store_root, None)?
    };

    let last_fetched = remote_cfg.last_fetched_head()?;

    let token = credential::token_for(
        &UserConfig::from_environment()?,
        Some(&context.store_root),
        &parsed,
    )?;
    let rt = runtime()?;
    let staged = remote::staged(&local.objects);
    let (outcome, joined) = rt.block_on(async {
        let (mut session, state) = remote::open(&parsed, &token).await?;

        // The server joins this publish with whatever was published since the head
        // it names, so that is the last head fetched or published here. A first
        // publish has none and names the remote's current head.
        let is_first_publish =
            last_fetched.generation == 0 && *last_fetched.envelope.as_bytes() == [0u8; 32];
        let expected = if is_first_publish {
            wheat_store::RepositoryHead {
                generation: state.generation,
                envelope: state.envelope,
            }
        } else {
            last_fetched
        };

        // If the connection is lost, the publish is sent once more over a new one,
        // with the same key and the same expected head: the server answers it as it
        // did the first sending, so a publish that went through is not refused as stale.
        let publish_key = *uuid::Uuid::new_v4().as_bytes();
        let mut result = None;
        for attempt in 0..2 {
            if attempt > 0 {
                session = remote::open(&parsed, &token).await?.0;
            }
            match remote::publish(
                &mut session,
                1,
                publish_key,
                &local.objects,
                &local.content,
                local_head.envelope,
                &expected,
                arguments.force,
                arguments.force_label,
            )
            .await
            {
                Err(error) if attempt == 0 && remote::is_connection_lost(&error) => {
                    tracing::info!(%error, "publish: connection lost, sending it again");
                }
                answer => {
                    result = Some(answer?);
                    break;
                }
            }
        }
        let result = result.expect("the second attempt always answers");

        // A head the server joined holds others' work too. Fetch it from what was
        // just published, which the server now holds, so the store keeps the whole
        // closure of the head it records as fetched.
        let joined = match result {
            remote::PublishOutcome::Ok { new_envelope, .. }
                if new_envelope != local_head.envelope =>
            {
                let since = Some(local_head.envelope);
                remote::fetch_objects(&mut session, 2, &staged, new_envelope, since).await?;
                remote::fetch_content(&mut session, 3, &staged, new_envelope, since).await?;
                // The local head is this store's own, so only what the join added to
                // it needs checking.
                staged.flush().await?;
                RepositoryReader::new(&local.objects, &local.content)
                    .validate_admitted_arrival(new_envelope, Arrival::Extends(local_head.envelope))
                    .await
                    .context("the joined head failed validation")?;
                true
            }
            _ => false,
        };

        remote::close(&mut session).await?;
        Ok::<_, anyhow::Error>((result, joined))
    })?;

    match outcome {
        remote::PublishOutcome::Ok {
            new_generation,
            new_envelope,
        } => {
            if joined {
                local
                    .heads
                    .compare_and_advance(
                        local_head,
                        wheat_store::RepositoryHead {
                            generation: local_head.generation + 1,
                            envelope: new_envelope,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("failed to update local head: {e}"))?;
            }
            // Update remote config to track the new remote head.
            let new_remote_head = wheat_store::RepositoryHead {
                generation: new_generation,
                envelope: new_envelope,
            };
            remote_cfg.set_last_fetched(&new_remote_head);
            if let Some(url) = arguments.remote {
                remote_cfg.set_remote(&url, &parsed);
            }
            remote_cfg.write(&context.store_root)?;

            let mut human = format!(
                "published to generation {new_generation}, envelope {new_envelope}\n{}",
                if joined {
                    "joined with work published since the last fetch\n"
                } else {
                    ""
                }
            );
            if let Some(moved) = &moved {
                human.push_str(&format!(
                    "moved label {} from view {} to view {}\n",
                    moved.label.name, moved.from, moved.label.view
                ));
            }
            Success::new(
                "publish",
                json!({
                    "status": "ok",
                    "generation": new_generation,
                    "envelope": new_envelope.to_string(),
                    "joined": joined,
                    "label_moved": moved.as_ref().map(|moved| json!({
                        "from": moved.from.to_string(),
                        "label": &moved.label,
                    })),
                }),
                human,
            )
        }
        remote::PublishOutcome::Stale {
            remote_generation,
            remote_envelope,
            message,
        } => Err(CliFailure::stale(format!(
            "publish rejected: remote is at generation {remote_generation} (envelope {remote_envelope}); {message}{}",
            kept_move(moved.as_ref())
        ))),
        remote::PublishOutcome::Rejected { message } => Err(CliFailure::invalid(format!(
            "publish rejected: {message}{}",
            kept_move(moved.as_ref())
        ))),
        remote::PublishOutcome::Unavailable {
            message,
            retry_after,
        } => Err(CliFailure::unavailable(format!(
            "publish refused for now: {message}{}{}",
            retry_after.map_or_else(String::new, |after| format!(
                " (the server expects this to last about {} s)",
                after.as_secs()
            )),
            kept_move(moved.as_ref())
        ))),
        remote::PublishOutcome::Error { message } => Err(CliFailure::transport(format!(
            "publish error: {message}{}",
            kept_move(moved.as_ref())
        ))),
    }
}

const PUBLISH_LABEL_HINT: &str = "pass --keep-label to publish without moving the label, or \
                                  --force-label to move it anyway";

/// Moves the workspace's active label to its effective view before a publish, under
/// the checks `label move` makes, rebinding the workspace to it.
fn move_label_for_publish(
    context: &discovery::ResolvedWorkspace,
    repository: &wheat_client::local::LocalRepository,
    force: bool,
) -> Result<label_service::MovedLabel> {
    let lock = materialization::WorkspaceLock::acquire(&context.root)?;
    let mut workspace = lock.read_metadata(&context.root)?;
    runtime()?.block_on(materialization::recover_locked(
        &context.root,
        &lock,
        repository,
        &mut workspace,
    ))?;
    selection_recovery::recover(&context.root, &lock, repository, &mut workspace)?;
    let label = workspace
        .followed_label("publish --force-label")?
        .to_owned();
    label_service::move_label(
        repository,
        label,
        workspace.effective_view(),
        force,
        PUBLISH_LABEL_HINT,
        None,
        Some(label_service::MovingWorkspace {
            root: &context.root,
            store_root: &context.store_root,
            metadata: &mut workspace,
        }),
    )
}

/// What a failed publish adds when it moved the label locally first: the move stays.
fn kept_move(moved: Option<&label_service::MovedLabel>) -> String {
    moved.map_or_else(String::new, |moved| {
        format!(
            "; label {} stays moved to view {} here, and the next pull reconciles it with \
             the remote's",
            moved.label.name, moved.label.view
        )
    })
}

/// Resolve the remote URL from --remote flag or remote.meta.
fn resolve_remote(
    store_root: &Path,
    explicit_url: Option<&str>,
) -> Result<(remote::WheatUrl, remote_config::RemoteConfig)> {
    // Only publishing starts tracking a remote: a fetch needs the remote's history to be
    // this store's, which a clone or a first publish establishes.
    let untracked = || {
        CliFailure::invalid(
            "this store tracks no native remote: `wheat publish --remote <url>` publishes it \
             to one and tracks it from then on, or `wheat clone <url>` makes a new workspace",
        )
    };
    if let Some(url) = explicit_url {
        let parsed = remote::parse_wheat_url(url)?;
        let cfg = remote_config::RemoteConfig::read(store_root)?.ok_or_else(untracked)?;
        if !cfg.has_same_identity(&parsed) {
            return Err(CliFailure::invalid(
                "explicit native remote does not match this store's tracked remote",
            ));
        }
        Ok((parsed, cfg))
    } else {
        let cfg = remote_config::RemoteConfig::read(store_root)?.ok_or_else(untracked)?;
        let parsed = remote::parse_wheat_url(&cfg.url)?;
        Ok((parsed, cfg))
    }
}

fn list_workspaces(workspace: &Path, explicit_store: Option<&Path>) -> Result<Success> {
    workspace_lifecycle::list(workspace, explicit_store)
}

fn unregister_workspace(workspace: &Path, explicit_store: Option<&Path>) -> Result<Success> {
    workspace_lifecycle::unregister(workspace, explicit_store)
}

fn print_reapplied(output: &mut String, changes: &[ChangeId]) -> Result<()> {
    for change in changes {
        writeln!(output, "reapplied {change}")?;
    }
    Ok(())
}
