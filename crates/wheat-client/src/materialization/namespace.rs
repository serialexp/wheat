//! Native namespace validation and journaled spelling-only workspace renames.

use super::*;
use crate::workspace_names::{LeafKind, ParentNamespace};
use std::collections::BTreeMap;
use wheat_store::TreeListing;

#[derive(Default)]
struct NamespaceChild {
    target: bool,
    directory: bool,
    source: Option<usize>,
    destination: Option<usize>,
}

#[tracing::instrument(level = "debug", skip_all)]
pub(super) async fn preflight_names<'a>(
    lock: &WorkspaceLock,
    installs: &'a [Install],
    submodules: &'a SubmoduleDirectories,
    selected: impl Iterator<Item = &'a str>,
    repository: &LocalRepository,
    target_tree: Option<TreeId>,
) -> Result<Vec<(usize, usize, Respell)>> {
    let mut parents = BTreeMap::<&str, BTreeMap<&str, NamespaceChild>>::new();
    let mut path_bytes = 0usize;
    let mut add =
        |path: &'a str, target: bool, directory: bool, index: Option<usize>| -> Result<()> {
            path_bytes = path_bytes
                .checked_add(path.len())
                .context("namespace path byte count overflow")?;
            ensure!(
                path_bytes <= MAX_TOTAL_PATH_BYTES,
                "namespace preflight exceeds path byte limit"
            );
            let (parent, name) = split_leaf(path);
            let leaf = parents.entry(parent).or_default().entry(name).or_default();
            leaf.target |= target;
            leaf.directory |= directory && target;
            if let Some(index) = index {
                if target {
                    leaf.destination = Some(index);
                } else {
                    leaf.source = Some(index);
                }
            }
            for ancestor in path_ancestors(path) {
                let (parent, name) = split_leaf(ancestor);
                let child = parents.entry(parent).or_default().entry(name).or_default();
                child.target |= target;
                child.directory |= target;
            }
            Ok(())
        };
    for (index, install) in installs.iter().enumerate() {
        add(&install.path, install.new.is_some(), false, Some(index))?;
    }
    for path in &submodules.ensure {
        add(path, true, true, None)?;
    }
    for path in &submodules.release {
        add(path, false, true, None)?;
    }
    for path in selected {
        add(path, true, false, None)?;
    }

    let mut pairs = Vec::new();
    let mut manual_prefixes = HashMap::new();
    let mut targets = Vec::new();
    let mut sources = Vec::new();
    let mut lookup = Vec::new();
    let mut path = Vec::<String>::new();
    let store = MerkleTreeStore::new(&repository.objects);
    for (relative, mut children) in parents {
        let mut directory = lock.root().try_clone()?;
        let mut inherited = false;
        for component in relative
            .split('/')
            .filter(|component| !component.is_empty())
        {
            match sys::entry_kind_at(&directory, component)? {
                Some(sys::EntryKind::Directory) => {
                    directory = open_dir_at(&directory, component)?;
                }
                _ => {
                    inherited = true;
                    break;
                }
            }
        }
        let namespace = ParentNamespace::from_directory(&directory)?;
        if namespace.is_byte_exact() {
            continue;
        }
        let mut used = 0;
        for component in relative.split('/').filter(|part| !part.is_empty()) {
            if used == path.len() {
                path.push(String::new());
            }
            path[used].clear();
            path[used].push_str(component);
            used += 1;
        }
        let target_entries = if let Some(tree) = target_tree {
            let limit = std::num::NonZeroUsize::new(MAX_SELECTED_FILES + 1).unwrap();
            match store
                .list_directory(tree, &path[..used], None, limit)
                .await?
            {
                TreeListing::Directory(page) => {
                    ensure!(
                        page.next.is_none() && page.entries.len() <= MAX_SELECTED_FILES,
                        "too many target siblings to verify native name equivalence"
                    );
                    page.entries
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        // The delta chooses which parents to examine, not which children survive.
        // An ancestor of a removal can still occupy a target namespace slot.
        if target_tree.is_some() {
            for child in children.values_mut() {
                child.target = false;
                child.directory = false;
            }
            for (name, entry) in &target_entries {
                if let Some(child) = children.get_mut(name.as_str()) {
                    child.target = true;
                    child.directory = match entry {
                        wheat_core::DirectoryEntry::Directory(_) => true,
                        wheat_core::DirectoryEntry::File(value) => {
                            value.kind == FileKind::GitSubmodule
                        }
                    };
                }
            }
        }
        // This buffer borrows the current decoded tree directory and cannot
        // outlive it. Other per-parent scratch is reused.
        let mut names = Vec::with_capacity(children.len() + target_entries.len() + RESERVED.len());
        names.extend(children.keys().copied());
        let affected = names.len();
        names.extend(
            target_entries
                .iter()
                .map(|(name, _)| name.as_str())
                .filter(|name| !children.contains_key(name)),
        );
        if relative.is_empty() {
            names.extend(RESERVED.iter().copied());
        }
        let aliases = if inherited {
            namespace.compare_inherited_siblings(lock.control(), &names)?
        } else {
            namespace.compare_siblings(lock.control(), &names)?
        };
        targets.clear();
        targets.resize(names.len(), None);
        sources.clear();
        sources.resize(names.len(), None);
        for index in affected..names.len() {
            if let Some(first) = targets[aliases[index]].replace(index) {
                ensure!(
                    names[first] == names[index],
                    "workspace name collision in {relative:?}: {:?} and {:?}",
                    names[first],
                    names[index]
                );
            }
        }
        for (index, child) in children.values().enumerate() {
            let slot = aliases[index];
            if child.target {
                if let Some(first) = targets[slot].replace(index) {
                    ensure!(
                        names[first] == names[index],
                        "workspace name collision in {relative:?}: {:?} and {:?}",
                        names[first],
                        names[index]
                    );
                }
            } else if child.source.is_some() {
                sources[slot] = Some(index);
            }
        }
        if inherited {
            continue;
        }
        lookup.clear();
        for name in &names[..affected] {
            lookup.push(sys::entry_kind_at(&directory, name)?);
        }
        if lookup.iter().all(Option::is_none) {
            continue;
        }
        let exact = namespace.exact_live_kinds(&names[..affected])?;
        for (index, child) in children.values().enumerate() {
            if !child.target || lookup[index].is_none() || exact[index].is_some() {
                continue;
            }
            let to = names[index];
            if child.directory || lookup[index] == Some(sys::EntryKind::Directory) {
                let source = names[..affected]
                    .iter()
                    .enumerate()
                    .find_map(|(candidate, name)| {
                        (aliases[candidate] == aliases[index] && exact[candidate].is_some())
                            .then_some(*name)
                    });
                match source {
                    Some(from) => bail!(
                        "workspace directory spelling {from:?} aliases {to:?} in {relative:?}; rename the directory manually before retrying"
                    ),
                    None => bail!(
                        "workspace directory spelling {to:?} is an alias in {relative:?}; rename the directory manually before retrying"
                    ),
                }
            }
            let Some(from_index) = sources[aliases[index]] else {
                if let Some(stored) = namespace.stored_alias(lock.control(), to)? {
                    bail!(
                        "workspace name {to:?} in {relative:?} aliases untracked entry {stored:?}"
                    );
                }
                bail!("workspace name {to:?} in {relative:?} aliases an existing untracked entry");
            };
            let from = names[from_index];
            let source_index = children[from].source.context("missing respelling source")?;
            let destination_index = child
                .destination
                .context("missing respelling destination")?;
            let value = installs[source_index]
                .old
                .context("missing respelling preimage")?;
            ensure!(
                exact[from_index].is_some()
                    && installs[destination_index].old.is_none()
                    && installs[destination_index].new == Some(value)
                    && !installs[destination_index].empty_directory,
                "cannot atomically respell {from:?} as {to:?} in {relative:?}; rename the entry explicitly before retrying"
            );
            ensure!(
                authenticate_leaf_at(
                    &directory,
                    from,
                    &value_preimage(&repository.content, value)?
                )?,
                "workspace path {from:?} changed before respelling; preserved its bytes"
            );
            let kind = match value.kind {
                FileKind::Regular => LeafKind::Regular,
                FileKind::Executable => LeafKind::Executable,
                FileKind::Symlink => LeafKind::Symlink,
                _ => bail!("cannot respell unsupported leaf {from:?}"),
            };
            let mode = match namespace.probe_atomic_respelling(lock.control(), from, to, kind)? {
                Some(sys::Rename::NoReplace) => RespellMode::Exclusive,
                Some(sys::Rename::Replace) => RespellMode::ReplaceAlias,
                _ => bail!(
                    "cannot atomically respell {from:?} as {to:?} in {relative:?}; rename the entry explicitly before retrying"
                ),
            };
            pairs.push((
                source_index,
                destination_index,
                Respell {
                    from: from.to_owned(),
                    mode,
                },
            ));
        }
        for (index, child) in children.values().enumerate() {
            if child.target || lookup[index].is_none() || exact[index].is_some() {
                continue;
            }
            let from = names[index];
            if let Some(source_index) = child.source
                && let Some(to_index) = targets[aliases[index]]
                && to_index < affected
                && exact[to_index].is_some()
                && let Some(destination_index) = children[names[to_index]].destination
                && let Some(old) = installs[source_index].old
                && installs[source_index].new.is_none()
                && !installs[source_index].empty_directory
                && installs[destination_index].old.is_none()
                && installs[destination_index].new == Some(old)
                && !installs[destination_index].empty_directory
                && authenticate_leaf_at(
                    &directory,
                    names[to_index],
                    &value_preimage(&repository.content, old)?,
                )?
            {
                pairs.push((
                    source_index,
                    destination_index,
                    Respell {
                        from: from.to_owned(),
                        mode: RespellMode::AdoptLeaf,
                    },
                ));
                continue;
            }
            if child.source.is_none()
                && let Some(to_index) = targets[aliases[index]]
                && to_index < affected
                && exact[to_index] == Some(sys::EntryKind::Directory)
                && children[names[to_index]].directory
            {
                manual_prefixes.insert(
                    join_path(relative, from),
                    join_path(relative, names[to_index]),
                );
                continue;
            }
            bail!(
                "workspace name {from:?} in {relative:?} aliases an existing entry; refusing to remove it"
            );
        }
    }
    if !manual_prefixes.is_empty() {
        let destinations: HashMap<_, _> = installs
            .iter()
            .enumerate()
            .filter(|(_, install)| install.old.is_none() && install.new.is_some())
            .map(|(index, install)| (install.path.as_str(), index))
            .collect();
        let mut destination = String::new();
        for (index, install) in installs.iter().enumerate() {
            let Some(old) = install.old.filter(|_| install.new.is_none()) else {
                continue;
            };
            let Some((prefix, target)) = path_ancestors(&install.path)
                .find_map(|prefix| manual_prefixes.get(prefix).map(|target| (prefix, target)))
            else {
                continue;
            };
            destination.clear();
            destination.push_str(target);
            destination.push_str(&install.path[prefix.len()..]);
            let to = *destinations.get(destination.as_str()).with_context(|| {
                format!(
                    "manually renamed directory has no matching target for {:?}",
                    install.path
                )
            })?;
            ensure!(
                installs[to].new == Some(old),
                "manually renamed directory changes the tracked value of {:?}",
                install.path
            );
            pairs.push((
                index,
                to,
                Respell {
                    from: install.path.clone(),
                    mode: RespellMode::AdoptDirectory,
                },
            ));
        }
    }
    Ok(pairs)
}

fn join_path(parent: &str, leaf: &str) -> String {
    if parent.is_empty() {
        leaf.to_owned()
    } else {
        format!("{parent}/{leaf}")
    }
}

pub(super) fn split_leaf(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// The published journal authorizes respellings before the first ordinary batch
/// intent. A restart in this phase checks both exact spellings and resumes from
/// whichever one is present. No staging files or content replacement are needed.
pub(super) fn apply_respellings(
    root: &File,
    control: &File,
    repository: &LocalRepository,
    progress: &File,
    installs: &[Install],
) -> Result<()> {
    let mut parents = BTreeMap::<&str, Vec<(&Install, &Respell, &str)>>::new();
    for install in installs {
        if let Some(respell) = &install.respell
            && respell.mode.renames()
        {
            let (parent, to) = split_leaf(&install.path);
            parents
                .entry(parent)
                .or_default()
                .push((install, respell, to));
        }
    }
    let mut names = Vec::new();
    for operations in parents.into_values() {
        let (parent, _) = open_parent(root, &operations[0].0.path)?;
        let namespace = ParentNamespace::from_directory(&parent)?;
        ensure!(
            !namespace.is_byte_exact(),
            "respelling journal refers to a byte-exact namespace"
        );
        names.clear();
        names.extend(
            operations
                .iter()
                .flat_map(|(_, respell, to)| [respell.from.as_str(), *to]),
        );
        let aliases = namespace.compare_siblings(control, &names)?;
        let before = namespace.exact_live_kinds(&names)?;
        // In addition to authenticating the pair, require distinct native slots
        // across all operations in this parent. Inode equality is not enough.
        for (index, (install, respell, to)) in operations.iter().enumerate() {
            let slot = index * 2;
            ensure!(
                aliases[slot] == slot && aliases[slot + 1] == slot,
                "respelling pair {:?} and {to:?} does not occupy an independent native name",
                respell.from
            );
            let source = before[slot].is_some();
            ensure!(
                source != before[slot + 1].is_some(),
                "expected exactly one live spelling for {:?} and {to:?}",
                respell.from
            );
            let expected = value_preimage(
                &repository.content,
                install.old.context("missing respelling preimage")?,
            )?;
            let live = if source { respell.from.as_str() } else { *to };
            ensure!(
                authenticate_leaf_at(&parent, live, &expected)?,
                "workspace path {:?} changed before respelling; preserved its bytes",
                install.path
            );
            if source {
                checkpoint("before-spelling-rename")?;
                sys::rename_at(&parent, &respell.from, &parent, to, respell.mode.into())?;
                checkpoint("spelling-renamed")?;
            }
        }
        sys::sync_directory(&parent)?;
        sys::finish_directory_barrier(progress)?;
        let after = namespace.exact_live_kinds(&names)?;
        for (index, (install, respell, to)) in operations.iter().enumerate() {
            let slot = index * 2;
            let expected = value_preimage(
                &repository.content,
                install.old.context("missing respelling preimage")?,
            )?;
            ensure!(
                after[slot].is_none()
                    && after[slot + 1].is_some()
                    && authenticate_leaf_at(&parent, to, &expected)?,
                "respelling {:?} to {to:?} did not produce the expected entry; preserved workspace bytes",
                respell.from
            );
        }
    }
    Ok(())
}
/// Verify user-performed respelling without authorizing filesystem mutation.
/// A pair differs by exactly one component: a directory or the leaf itself.
pub(super) fn authenticate_adoptions(
    root: &File,
    control: &File,
    repository: &LocalRepository,
    installs: &[Install],
) -> Result<()> {
    let mut parents = BTreeMap::<&str, BTreeSet<&str>>::new();
    let mut aliases = BTreeMap::<&str, BTreeSet<(&str, &str, bool)>>::new();
    for install in installs {
        let Some(adoption) = install.respell.as_ref().filter(|r| !r.mode.renames()) else {
            continue;
        };
        let (to_parent, to_leaf) = split_leaf(&install.path);
        if adoption.mode == RespellMode::AdoptLeaf {
            aliases
                .entry(to_parent)
                .or_default()
                .insert((&adoption.from, to_leaf, false));
            let mut relative = to_parent;
            let mut child = to_leaf;
            loop {
                parents.entry(relative).or_default().insert(child);
                if relative.is_empty() {
                    break;
                }
                (relative, child) = split_leaf(relative);
            }
            continue;
        }
        let (from_parent, from_leaf) = split_leaf(&adoption.from);
        ensure!(
            from_leaf == to_leaf,
            "manually renamed directory changes the tracked leaf spelling"
        );
        let mut differences = 0;
        let mut offset = 0usize;
        let mut source = from_parent.split('/');
        for to in to_parent.split('/') {
            let from = source
                .next()
                .context("manually renamed directory changes path depth")?;
            let common = &to_parent[..offset.saturating_sub(1)];
            if from != to {
                differences += 1;
                aliases.entry(common).or_default().insert((from, to, true));
            }
            parents.entry(common).or_default().insert(to);
            offset += to.len() + 1;
        }
        ensure!(
            differences == 1 && source.next().is_none(),
            "invalid manually renamed directory pair"
        );
        parents.entry(to_parent).or_default().insert(to_leaf);
    }
    let mut names = Vec::new();
    for (relative, children) in parents {
        let mut parent = root.try_clone()?;
        for part in relative.split('/').filter(|part| !part.is_empty()) {
            parent = open_dir_at(&parent, part)?;
        }
        let namespace = ParentNamespace::from_directory(&parent)?;
        names.clear();
        names.extend(children);
        let exact_count = names.len();
        let pairs = aliases.get(relative);
        if let Some(pairs) = pairs {
            names.extend(pairs.iter().flat_map(|&(from, to, _)| [from, to]));
            let classes = namespace.compare_siblings(control, &names)?;
            for i in (exact_count..names.len()).step_by(2) {
                ensure!(
                    classes[i] == classes[i + 1],
                    "manually renamed names {:?} and {:?} are not aliases",
                    names[i],
                    names[i + 1]
                );
            }
        }
        let live = namespace.exact_live_kinds(&names)?;
        ensure!(
            live[..exact_count].iter().all(Option::is_some),
            "manually renamed entries do not have the exact target spellings under {relative:?}"
        );
        for (i, &(_, _, directory)) in (exact_count..names.len())
            .step_by(2)
            .zip(pairs.into_iter().flatten())
        {
            ensure!(
                live[i].is_none()
                    && live[i + 1]
                        .is_some_and(|kind| (kind == sys::EntryKind::Directory) == directory),
                "manually renamed entry {:?} has not been stored as {:?}",
                names[i],
                names[i + 1]
            );
        }
    }
    for install in installs
        .iter()
        .filter(|install| install.respell.as_ref().is_some_and(|r| !r.mode.renames()))
    {
        let expected = value_preimage(
            &repository.content,
            install
                .new
                .context("missing manually renamed target value")?,
        )?;
        ensure!(
            authenticate_workspace_preimage_in(
                root,
                Path::new(&install.path),
                &expected,
                MAX_FILE_BYTES
            )?,
            "manually renamed tracked path {:?} has changed; preserved workspace bytes",
            install.path
        );
    }
    Ok(())
}
