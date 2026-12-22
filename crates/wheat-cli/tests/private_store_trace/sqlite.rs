//! SQLite pathname handoffs observed in the Linux CLI fixture matrix.
use std::path::{Component, Path};

#[derive(Clone, Copy)]
pub(super) enum Vfs {
    Open,
    MapShared,
    Delete,
    UnmapShared,
}

pub(super) fn provenance<'a>(call: &str, frames: impl Iterator<Item = &'a str>) -> Option<Vfs> {
    let mut result = None;
    // Consume all frames even for calls that cannot be handoffs.
    for frame in frames {
        let symbol = frame
            .rsplit_once('(')
            .and_then(|(_, tail)| tail.split_once('+'))
            .map(|(symbol, _)| symbol);
        result = result.or(match (call, symbol) {
            ("openat", Some("unixOpen")) => Some(Vfs::Open),
            ("openat", Some("unixOpenSharedMemory")) => Some(Vfs::MapShared),
            ("unlink", Some("unixDelete")) => Some(Vfs::Delete),
            ("unlink", Some("unixShmUnmap")) => Some(Vfs::UnmapShared),
            _ => None,
        });
    }
    result
}

pub(super) fn reviewed(operation: &str, fixture: &Path, path: &Path, vfs: Vfs) -> bool {
    let Some(relative) = path.strip_prefix(fixture).ok() else {
        return false;
    };
    let mut components = relative.components().map(|part| match part {
        Component::Normal(name) => name.to_str(),
        _ => None,
    });
    let mut parts = [""; 7];
    let mut len = 0;
    for part in &mut components {
        let Some(part) = part else {
            return false;
        };
        let Some(slot) = parts.get_mut(len) else {
            return false;
        };
        *slot = part;
        len += 1;
    }
    let Some((leaf, parents)) = parts[..len].split_last() else {
        return false;
    };
    let db = match parents {
        ["stores", id] if uuid::Uuid::parse_str(id).is_ok() => "frontiers.sqlite",
        ["stores", id, "storage", "packed"] if uuid::Uuid::parse_str(id).is_ok() => {
            "catalog-locator.sqlite3"
        }
        ["workspace", ".wheat"] if operation == "status" => "stat.sqlite",
        ["source", "content", "packed"] if operation == "bundle-export" => {
            "catalog-locator.sqlite3"
        }
        ["source", "networks", id, "storage", "packed"]
            if operation == "bundle-export" && network(id) =>
        {
            "catalog-locator.sqlite3"
        }
        ["exchange", stage, "structure", "storage", "packed"]
        | ["exchange", stage, "content", "packed"]
            if operation == "bundle-export" && staging(stage, "bundle") =>
        {
            "catalog-locator.sqlite3"
        }
        ["target", "content", "packed"] if operation == "bundle-import" => {
            "catalog-locator.sqlite3"
        }
        ["target", ".wheat-imports", id, stage, "storage", "packed"]
            if operation == "bundle-import" && network(id) && staging(stage, id) =>
        {
            "catalog-locator.sqlite3"
        }
        _ => return false,
    };
    matches!(
        (vfs, leaf.strip_prefix(db)),
        (Vfs::Open, Some("" | "-journal" | "-wal"))
            | (Vfs::MapShared | Vfs::UnmapShared, Some("-shm"))
            | (Vfs::Delete, Some("-journal" | "-wal"))
    )
}

fn network(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn staging(leaf: &str, target: &str) -> bool {
    leaf.strip_prefix('.')
        .and_then(|leaf| leaf.strip_prefix(target))
        .and_then(|leaf| leaf.strip_prefix(".wheat-stage-"))
        .and_then(|leaf| leaf.strip_suffix(".tmp"))
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}
