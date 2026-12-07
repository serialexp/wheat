PRAGMA journal_mode = OFF;
PRAGMA synchronous = OFF;
PRAGMA cache_size = -8192;
PRAGMA temp_store = FILE;

CREATE TABLE changes (
    change_id BLOB PRIMARY KEY NOT NULL,
    object_id BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE aggregate_content (
    content_id BLOB PRIMARY KEY NOT NULL
) WITHOUT ROWID;
CREATE TABLE retained_objects (
    family INTEGER NOT NULL,
    object_id BLOB NOT NULL,
    PRIMARY KEY (family, object_id)
) WITHOUT ROWID;
CREATE TABLE revision_records (
    object_id BLOB PRIMARY KEY NOT NULL,
    change_id BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE application_records (
    object_id BLOB PRIMARY KEY NOT NULL,
    revision_id BLOB NOT NULL,
    conflict_id BLOB
) WITHOUT ROWID;
-- Structural tree receipts are context-free but retain subtree height so a
-- node authenticated shallowly cannot evade the directory-depth limit later.
CREATE TABLE verified_tree_auth (
    tree_id BLOB PRIMARY KEY NOT NULL,
    height INTEGER NOT NULL
) WITHOUT ROWID;

-- Semantic receipts remain context-specific: aggregate membership is
-- independent of structural tree authentication.
CREATE TABLE verified_tree_semantics (
    tree_id BLOB NOT NULL,
    aggregate_id BLOB NOT NULL,
    PRIMARY KEY (tree_id, aggregate_id)
) WITHOUT ROWID;

-- A wide directory's chunk, proved with the subtree of chunks below it: its
-- entries are filed under the key bytes above it, which a chunk reused elsewhere
-- must be reached at again, and the receipt carries the entries below it (for
-- the tree's count) and the greatest height of their subdirectories.
CREATE TABLE verified_chunk_auth (
    chunk_id BLOB PRIMARY KEY NOT NULL,
    key_above BLOB NOT NULL,
    entries INTEGER NOT NULL,
    height INTEGER NOT NULL
) WITHOUT ROWID;

-- Every file below a chunk names content in the aggregate.
CREATE TABLE verified_chunk_semantics (
    chunk_id BLOB NOT NULL,
    aggregate_id BLOB NOT NULL,
    PRIMARY KEY (chunk_id, aggregate_id)
) WITHOUT ROWID;

-- One tree's file-content multiplicities, compared against its view's content
-- map when a lineage edge cannot be checked by diff. Disk-backed so a large tree
-- stays bounded in memory.
CREATE TABLE tree_content_counts (
    content_id BLOB PRIMARY KEY NOT NULL,
    count INTEGER NOT NULL CHECK (count > 0)
) WITHOUT ROWID;
-- A radix node can be reused under different incoming prefixes. Receipts must
-- name that reconstructed prefix as well as the external validation context.
CREATE TABLE verified_radix_nodes (
    kind INTEGER NOT NULL,
    context_id BLOB NOT NULL,
    node_id BLOB NOT NULL,
    prefix BLOB NOT NULL,
    PRIMARY KEY (kind, context_id, node_id, prefix)
) WITHOUT ROWID;
-- Pair receipts are contextual: compressed nodes can be reached at multiple prefixes.
-- A receipt is written only after the whole subtree has been checked and contributes
-- no conflict evidence, so pruning it cannot hide reverse-conflict validation.
CREATE TABLE verified_map_pairs (
    application_node BLOB NOT NULL,
    revision_node BLOB NOT NULL,
    prefix BLOB NOT NULL,
    application_skip INTEGER NOT NULL,
    revision_skip INTEGER NOT NULL,
    retained_root BLOB NOT NULL,
    conflict_root BLOB NOT NULL,
    PRIMARY KEY (
        application_node, revision_node, prefix, application_skip, revision_skip,
        retained_root, conflict_root
    )
) WITHOUT ROWID;

-- Conflict evidence is stream-produced during paired map verification. Keeping it
-- disk-backed avoids an unbounded verifier HashSet and makes reverse checks exact.
CREATE TABLE produced_conflicts (
    conflict_root BLOB NOT NULL,
    conflict_id BLOB NOT NULL,
    PRIMARY KEY (conflict_root, conflict_id)
) WITHOUT ROWID;

-- The retained views' lineage edges, read once from the lineage map so the checks
-- that follow it do not hold the graph in memory.
CREATE TABLE lineage_edges (
    parent BLOB NOT NULL,
    child BLOB NOT NULL,
    PRIMARY KEY (parent, child)
) WITHOUT ROWID;
CREATE INDEX lineage_edges_by_child ON lineage_edges(child, parent);

-- Each retained view's weight, with its top bit flipped so the signed integers sort
-- as the unsigned weights do. Every lineage edge increases the weight, so weight
-- order visits a view after all its parents.
CREATE TABLE view_weights (
    weight INTEGER NOT NULL,
    view_id BLOB NOT NULL,
    PRIMARY KEY (weight, view_id)
) WITHOUT ROWID;
CREATE UNIQUE INDEX view_weights_by_view ON view_weights(view_id);

-- Views whose content map is proven equal to their tree's content, reached from the
-- base view through lineage edges.
CREATE TABLE lineage_reached (
    view_id BLOB PRIMARY KEY NOT NULL
) WITHOUT ROWID;

-- Verification scratch has no durability value and is deleted with the run. Keep
-- its millions of membership and receipt operations in one transaction instead
-- of paying SQLite's per-statement autocommit machinery.
BEGIN IMMEDIATE;
