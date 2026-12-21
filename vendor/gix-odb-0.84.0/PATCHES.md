# Local patch provenance

- Package: `gix-odb 0.84.0`
- Source: https://crates.io/crates/gix-odb/0.84.0
- Crate SHA-256: `cf45d195b71cb6363886e7b466821bf4dffd7aba1b6b814ff75488e0061d72a7`
- Upstream repository: https://github.com/GitoxideLabs/gitoxide
- Published VCS commit: `0c541c7308aee674110dc4dbd2ccda6dceaf41e6`
- License: MIT OR Apache-2.0; both upstream license files are retained here.

## Local modification

Stock lazy loading marked every failed index open as missing and advanced the
load cursor. In particular, an `EMFILE` opening a packed index became an object
`NotFound`, and later lookups could still miss after descriptors were released.

Serialize index loads with changes to the index inventory. Only a successfully
loaded or genuinely absent index consumes its slot; other errors include the
path and original I/O error, and the next lookup can retry. Already-loaded
object lookup and pack decoding do not take the inventory lock. Pack directory
scans also distinguish disappearing files from other I/O failures, including
opening a multi-pack index. An invalid optional multi-pack index still falls
back to individual indices.

When upgrading, verify the new archive's checksum and check whether upstream
preserves I/O errors and leaves failed indices retryable. Use the resource
pressure regression in `crates/wheat-git/tests/import_modes.rs` to verify that
both immediate error classification and recovery on the same handle work.

A skipped index is made loadable again when a refresh finds it at the same
pathname, even if the inventory and pack IDs stay unchanged. The refresh
rewinds to the first revived index and reports progress only if an index loaded
or the inventory changed. `Handle::try_contains()` and
`loose::Store::try_contains()` preserve errors; object and header lookups and
full-length prefix disambiguation no longer use lossy filesystem/existence
checks. Wheat's export deduplication calls the fallible API instead of gix's
bool-based repository write helper.

The upstream `gix_pack::Find::contains` and `gix_object::Exists::exists`
signatures are still bool-only; their dynamic implementations (including the
cache and memory wrappers) are best-effort. Fallible callers should not use
those traits to conclude that an object is absent. The Option-returning
packing-location methods likewise cannot expose lookup errors; Wheat's Git
import and export paths do not use those methods.
