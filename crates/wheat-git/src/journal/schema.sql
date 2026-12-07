CREATE TABLE IF NOT EXISTS journal_identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    format_version INTEGER NOT NULL,
    source_snapshot BLOB NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS work (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    oid BLOB NOT NULL UNIQUE,
    status INTEGER NOT NULL CHECK (status IN (0, 1)),
    change_id BLOB,
    revision_id BLOB,
    view_id BLOB,
    application_id BLOB,
    CHECK (
        (status = 0 AND change_id IS NULL AND revision_id IS NULL
            AND view_id IS NULL AND application_id IS NULL)
        OR
        (status = 1 AND change_id IS NOT NULL AND revision_id IS NOT NULL
            AND view_id IS NOT NULL AND application_id IS NOT NULL)
    )
) STRICT;

CREATE TABLE IF NOT EXISTS work_parent (
    oid BLOB NOT NULL,
    position INTEGER NOT NULL CHECK (position >= 0),
    parent_oid BLOB NOT NULL,
    PRIMARY KEY (oid, position),
    FOREIGN KEY (oid) REFERENCES work(oid) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS work_parent_parent_oid ON work_parent(parent_oid);

-- Prepared mappings remain separate until backing-store proof and are gated by
-- journal format version 2; older prototype journals are deliberately restarted.
CREATE TABLE IF NOT EXISTS prepared_work (
    oid BLOB PRIMARY KEY,
    change_id BLOB NOT NULL,
    revision_id BLOB NOT NULL,
    view_id BLOB NOT NULL,
    application_id BLOB NOT NULL,
    FOREIGN KEY (oid) REFERENCES work(oid) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- The content a long Git blob was stored as, so a later commit replacing it records
-- its value without reading it again. `symlink` is 1 when it was stored byte exact
-- as a symlink target rather than as a file. Rows are a cache: a missing one is
-- derived again from the blob.
CREATE TABLE IF NOT EXISTS blob_content (
    oid BLOB NOT NULL,
    symlink INTEGER NOT NULL CHECK (symlink IN (0, 1)),
    content BLOB NOT NULL,
    PRIMARY KEY (oid, symlink)
) STRICT, WITHOUT ROWID;

-- How the import treats Git LFS pointers, bound on first use (see `LfsPolicy`): an
-- import resumed with another policy is refused.
CREATE TABLE IF NOT EXISTS lfs_policy (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    policy INTEGER NOT NULL CHECK (policy IN (0, 1, 2))
) STRICT;

-- What the import made of each Git LFS object, by SHA-256 and size: the content it
-- was expanded to, or NULL when it was missing and its pointers are kept. Every later
-- pointer to the object, on either side of a commit, takes this value, so an object
-- many commits point at streams once.
CREATE TABLE IF NOT EXISTS lfs_object (
    oid BLOB NOT NULL CHECK (length(oid) = 32),
    size INTEGER NOT NULL CHECK (size >= 0),
    content BLOB CHECK (content IS NULL OR length(content) = 32),
    PRIMARY KEY (oid, size)
) STRICT, WITHOUT ROWID;

-- Completed mappings inherited from another import of the same history (see
-- `ImportJournal::begin_seeding`) rather than staged here. A journal holding any
-- takes the before-side value of a pointer-shaped file from the parent view, which
-- the inherited history decided.
CREATE TABLE IF NOT EXISTS seeded_work (
    oid BLOB PRIMARY KEY,
    FOREIGN KEY (oid) REFERENCES work(oid) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- Seeded mappings whose first parent has not been seeded yet, with the view each
-- claims to build on. A mapping leaves when its parent arrives with that view; staging
-- is refused while any remain.
CREATE TABLE IF NOT EXISTS seed_open (
    oid BLOB PRIMARY KEY,
    target_view BLOB NOT NULL CHECK (length(target_view) = 32),
    FOREIGN KEY (oid) REFERENCES work(oid) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
