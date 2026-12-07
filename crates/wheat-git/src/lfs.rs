//! Git LFS pointers and how a staged import expands them.
//!
//! A repository using Git LFS commits a small pointer file in place of each large
//! file; the file's bytes live in an LFS store, named by their SHA-256. A staged
//! import given a [`BlobResolver`] asks it for the object each pointer names and stores
//! the object's bytes in the Wheat tree instead of the pointer, checking them against
//! the pointer's size and digest as they stream (see `docs/design` in Gothab,
//! `git-to-wheat-conversion.md`).

use std::{fmt, io};

/// The `version` line every Git LFS v1 pointer starts with.
pub const LFS_SPEC_V1: &str = "https://git-lfs.github.com/spec/v1";

/// The longest file read as a pointer. Git LFS never writes one this long, so a
/// longer file is an ordinary file whatever it says.
pub const LFS_POINTER_MAX_BYTES: usize = 1024;

/// A Git LFS v1 pointer: the object a file stands for.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LfsPointer {
    /// The SHA-256 of the object's bytes.
    pub oid: [u8; 32],
    /// The object's length in bytes.
    pub size: u64,
    /// The clean extensions the object went through, by ascending priority. An object
    /// with extensions is not the file's bytes: they are what its smudge extensions
    /// turn back into the file.
    pub extensions: Vec<LfsExtension>,
}

/// One `ext-<priority>-<name>` line of a pointer.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LfsExtension {
    pub priority: u8,
    pub name: String,
    /// The SHA-256 of the object before this extension cleaned it.
    pub oid: [u8; 32],
}

impl LfsPointer {
    /// The object's SHA-256 as lowercase hex, as the pointer spells it.
    #[must_use]
    pub fn oid_hex(&self) -> String {
        hex::encode(self.oid)
    }
}

/// `bytes` as a Git LFS v1 pointer, or `None` when they are anything else.
///
/// The grammar is the spec's, strictly: at most [`LFS_POINTER_MAX_BYTES`] of UTF-8,
/// each line `key value` ended by a lone LF; `version` first and exactly
/// [`LFS_SPEC_V1`], then the other keys in ascending order, each once: any
/// `ext-<digit>-<word>` extensions, `oid sha256:<64 lowercase hex>`, and `size` in
/// decimal digits. A key the spec does not define, a blank line, a CR or anything
/// after the last LF makes the bytes an ordinary file, so a file that merely mentions
/// a pointer is never taken for one.
#[must_use]
pub fn parse_lfs_pointer(bytes: &[u8]) -> Option<LfsPointer> {
    if bytes.len() > LFS_POINTER_MAX_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
    let mut lines = text.split('\n');
    if lines.next()?.strip_prefix("version ")? != LFS_SPEC_V1 {
        return None;
    }
    let mut previous: Option<&str> = None;
    let mut oid = None;
    let mut size = None;
    let mut extensions = Vec::new();
    for line in lines {
        let (key, value) = line.split_once(' ')?;
        if previous.is_some_and(|previous| previous >= key) {
            return None;
        }
        previous = Some(key);
        match key {
            "oid" => oid = Some(parse_sha256(value)?),
            "size" => size = Some(parse_size(value)?),
            _ => extensions.push(parse_extension(key, value)?),
        }
    }
    Some(LfsPointer {
        oid: oid?,
        size: size?,
        extensions,
    })
}

/// `sha256:` and 64 lowercase hex digits.
fn parse_sha256(value: &str) -> Option<[u8; 32]> {
    let digits = value.strip_prefix("sha256:")?;
    if digits.len() != 64
        || !digits
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    let mut oid = [0; 32];
    hex::decode_to_slice(digits, &mut oid).ok()?;
    Some(oid)
}

/// Decimal digits only, within Git LFS's signed 64-bit size.
fn parse_size(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let size = value.parse::<u64>().ok()?;
    (size <= i64::MAX as u64).then_some(size)
}

/// `ext-<digit>-<word>` with a `sha256:` value.
fn parse_extension(key: &str, value: &str) -> Option<LfsExtension> {
    let rest = key.strip_prefix("ext-")?;
    let (priority, name) = rest.split_once('-')?;
    let [priority] = priority.as_bytes() else {
        return None;
    };
    if !priority.is_ascii_digit()
        || name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    Some(LfsExtension {
        priority: priority - b'0',
        name: name.to_owned(),
        oid: parse_sha256(value)?,
    })
}

/// What a staged import asks a [`BlobResolver`] for: the object `pointer` names, met
/// at `path` in Git commit `commit`.
#[derive(Clone, Copy, Debug)]
pub struct LfsRequest<'a> {
    pub pointer: &'a LfsPointer,
    pub path: &'a str,
    pub commit: gix::ObjectId,
}

/// A [`BlobResolver`]'s answer.
pub enum ResolvedBlob<'r> {
    /// The object's bytes. The import checks them against the pointer's size and
    /// SHA-256 as they stream and refuses the import when they differ, so a resolver
    /// need not check them itself.
    Stream(Box<dyn io::Read + 'r>),
    /// The object is not in the store. The import fails, listing every such object,
    /// unless missing objects are allowed: then it keeps the pointer as the file.
    Missing,
}

impl fmt::Debug for ResolvedBlob<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stream(_) => formatter.write_str("Stream(..)"),
            Self::Missing => formatter.write_str("Missing"),
        }
    }
}

/// An error a [`BlobResolver`] reports: the store could not be asked.
pub type BlobResolverError = Box<dyn std::error::Error + Send + Sync>;

/// Where a staged import finds the Git LFS objects pointers name.
///
/// The import asks once per distinct object (by SHA-256 and size) and remembers the
/// answer in its journal, so an object many commits point at streams once. It asks a
/// second time only for text with CR line endings, which it stores canonicalized as
/// it stores any text, and reading that takes a second pass. A pointer with
/// extensions is never asked about (see [`LfsPointer::extensions`]).
pub trait BlobResolver: Send + Sync {
    fn resolve<'r>(
        &'r self,
        request: &LfsRequest<'_>,
    ) -> Result<ResolvedBlob<'r>, BlobResolverError>;
}

/// A pointer whose object an import could not expand.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MissingLfsObject {
    /// The object's SHA-256.
    pub oid: [u8; 32],
    pub size: u64,
    /// The path the pointer is at in `commit`.
    pub path: String,
    /// The Git commit the import was staging when it met the pointer.
    pub commit: gix::ObjectId,
    pub reason: MissingLfsReason,
}

/// Why an object was not expanded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MissingLfsReason {
    /// The resolver does not have it.
    NotFound,
    /// The pointer names extensions, whose smudge step the import cannot run.
    Extensions,
}

impl fmt::Display for MissingLfsObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} ({} bytes) at {} in {}",
            hex::encode(self.oid),
            self.size,
            self.path,
            self.commit
        )?;
        if self.reason == MissingLfsReason::Extensions {
            formatter.write_str(", whose pointer names extensions")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
    const EXT: &str = "2f6e5e4b0e6f5e1bd2bbcb9e5e8f4c9f0a3e5c6d7b8a9f0e1d2c3b4a5f6e7d8c";

    fn pointer(lines: &[&str]) -> Vec<u8> {
        lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>()
            .into_bytes()
    }

    fn valid(extra: &[&str]) -> Vec<u8> {
        let mut lines = vec!["version https://git-lfs.github.com/spec/v1"];
        lines.extend_from_slice(extra);
        let oid = format!("oid sha256:{OID}");
        lines.push(&oid);
        lines.push("size 12345");
        pointer(&lines)
    }

    #[test]
    fn a_pointer_as_git_lfs_writes_it_parses() {
        let parsed = parse_lfs_pointer(&valid(&[])).unwrap();
        assert_eq!(parsed.oid_hex(), OID);
        assert_eq!(parsed.size, 12345);
        assert!(parsed.extensions.is_empty());
    }

    #[test]
    fn extensions_parse_in_priority_order() {
        let first = format!("ext-0-foo sha256:{EXT}");
        let second = format!("ext-1-bar_2 sha256:{OID}");
        let parsed = parse_lfs_pointer(&valid(&[&first, &second])).unwrap();
        assert_eq!(parsed.extensions.len(), 2);
        assert_eq!(parsed.extensions[0].priority, 0);
        assert_eq!(parsed.extensions[0].name, "foo");
        assert_eq!(hex::encode(parsed.extensions[0].oid), EXT);
        assert_eq!(parsed.extensions[1].name, "bar_2");

        // Out of order, a second digit, an empty or odd name, or a bad digest is not
        // a pointer.
        assert!(parse_lfs_pointer(&valid(&[&second, &first])).is_none());
        for bad in [
            format!("ext-10-foo sha256:{EXT}"),
            format!("ext-0- sha256:{EXT}"),
            format!("ext-0-fo.o sha256:{EXT}"),
            format!("ext-x-foo sha256:{EXT}"),
            "ext-0-foo sha256:abc".to_owned(),
        ] {
            assert!(parse_lfs_pointer(&valid(&[&bad])).is_none(), "{bad}");
        }
    }

    #[test]
    fn anything_off_the_grammar_is_an_ordinary_file() {
        let oid = format!("oid sha256:{OID}");
        let upper = format!("oid sha256:{}", OID.to_uppercase());
        let short = format!("oid sha256:{}", &OID[1..]);
        let sha1 = format!("oid sha1:{OID}");
        let version = "version https://git-lfs.github.com/spec/v1";
        let cases: Vec<Vec<u8>> = vec![
            // Wrong or missing version.
            pointer(&["version https://git-lfs.github.com/spec/v2", &oid, "size 1"]),
            pointer(&["version https://hawser.github.com/spec/v1", &oid, "size 1"]),
            pointer(&[&oid, "size 1"]),
            // The version not first.
            pointer(&[&oid, version, "size 1"]),
            // Digests other than 64 lowercase hex.
            pointer(&[version, &upper, "size 1"]),
            pointer(&[version, &short, "size 1"]),
            pointer(&[version, &sha1, "size 1"]),
            // Sizes other than plain decimal digits.
            pointer(&[version, &oid, "size -1"]),
            pointer(&[version, &oid, "size +1"]),
            pointer(&[version, &oid, "size 1.0"]),
            pointer(&[version, &oid, "size "]),
            pointer(&[version, &oid, "size 9223372036854775808"]),
            // A key missing, repeated, unknown or out of order.
            pointer(&[version, &oid]),
            pointer(&[version, "size 1"]),
            pointer(&[version, &oid, &oid, "size 1"]),
            pointer(&[version, &oid, "size 1", "zzz 1"]),
            pointer(&[version, "size 1", &oid]),
            // A blank line, or a key without a value.
            pointer(&[version, &oid, "size 1", ""]),
            pointer(&[version, &oid, "size"]),
        ];
        for case in cases {
            assert!(
                parse_lfs_pointer(&case).is_none(),
                "{}",
                String::from_utf8_lossy(&case)
            );
        }

        let mut crlf = valid(&[]);
        crlf.splice(crlf.len() - 1.., *b"\r\n");
        assert!(parse_lfs_pointer(&crlf).is_none(), "a CR");
        let mut unterminated = valid(&[]);
        unterminated.pop();
        assert!(parse_lfs_pointer(&unterminated).is_none(), "no final LF");
        let mut trailing = valid(&[]);
        trailing.extend_from_slice(b"more");
        assert!(
            parse_lfs_pointer(&trailing).is_none(),
            "bytes after the last LF"
        );
        assert!(parse_lfs_pointer(b"").is_none());
        assert!(parse_lfs_pointer(b"\xff\xfe").is_none());
        assert!(parse_lfs_pointer(b"fn main() {}\n").is_none());
    }

    #[test]
    fn a_file_past_the_pointer_bound_is_never_a_pointer() {
        // A grammatical pointer, padded with a long extension name to the bound.
        let base = valid(&[]).len() + "ext-0- sha256:\n".len() + 64;
        let at_bound = format!(
            "ext-0-{} sha256:{EXT}",
            "n".repeat(LFS_POINTER_MAX_BYTES - base)
        );
        let at_bound = valid(&[&at_bound]);
        assert_eq!(at_bound.len(), LFS_POINTER_MAX_BYTES);
        assert!(parse_lfs_pointer(&at_bound).is_some());
        let past = format!(
            "ext-0-{} sha256:{EXT}",
            "n".repeat(LFS_POINTER_MAX_BYTES - base + 1)
        );
        assert!(parse_lfs_pointer(&valid(&[&past])).is_none());
    }
}
