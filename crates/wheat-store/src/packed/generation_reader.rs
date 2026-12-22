//! Reusable authenticated content-generation index and shard reader.
//!
//! The catalog head selects the generation. A store handle retains its small
//! top-level index and loads shard manifests and pack handles on demand. One
//! read resolves a delta chain of at most `MAX_DELTA_CHAIN_DEPTH` bases, each
//! possibly in another shard, so the reader keeps that many shards plus the
//! target open; any more is evicted least-recently-used. A new head replaces
//! the whole reader before any lookup against the new generation.
use std::{
    ffi::OsStr,
    fs::File,
    io::{Read, Seek, SeekFrom},
};

use wheat_core::{ContentId, PhysicalContentGeneration};

use crate::content_store::MAX_DELTA_CHAIN_DEPTH;
use crate::{
    ContentGenerationEntry, ContentGenerationIndex, ContentStoreError, codec,
    content_generation::{
        content_generation_shard_pack_leaf, read_content_generation_index_in, read_content_shard_in,
    },
    directory_fs::PrivateDirectory,
};

/// Shards one chain read can touch: every base plus the target.
const OPEN_SHARDS: usize = MAX_DELTA_CHAIN_DEPTH + 1;

struct OpenShard {
    shard: usize,
    entries: Vec<ContentGenerationEntry>,
    pack: File,
}

pub(super) struct GenerationReader {
    authority: PhysicalContentGeneration,
    directory: PrivateDirectory,
    index: ContentGenerationIndex,
    /// Most recently used last.
    open: Vec<OpenShard>,
}

impl GenerationReader {
    pub(super) fn open(
        root: &PrivateDirectory,
        authority: PhysicalContentGeneration,
    ) -> Result<Self, String> {
        let generations = root
            .open_child(OsStr::new("content-generations"))
            .map_err(|error| error.to_string())?;
        let directory = generations
            .open_child(OsStr::new(&authority.generation.to_string()))
            .map_err(|error| error.to_string())?;
        let index = read_content_generation_index_in(&generations, authority)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            authority,
            directory,
            index,
            open: Vec::with_capacity(OPEN_SHARDS),
        })
    }

    pub(super) fn matches(&self, authority: PhysicalContentGeneration) -> bool {
        self.authority == authority
    }

    /// Open (or reuse) `shard` and move it to the most-recently-used slot.
    fn shard(&mut self, shard: usize) -> Result<&mut OpenShard, ContentStoreError> {
        if let Some(position) = self.open.iter().position(|open| open.shard == shard) {
            let open = self.open.remove(position);
            self.open.push(open);
        } else {
            let encoded = read_content_shard_in(&self.directory, shard)?;
            let entries = self
                .index
                .decode_shard(shard, &encoded)
                .map_err(|error| ContentStoreError::Io(std::io::Error::other(error.to_string())))?;
            let pack = self
                .directory
                .read_file(OsStr::new(&content_generation_shard_pack_leaf(shard)))?;
            if pack.metadata()?.len() != self.index.shards[shard].pack_length {
                return Err(ContentStoreError::Io(std::io::Error::other(
                    "content shard pack length differs from its manifest",
                )));
            }
            if self.open.len() == OPEN_SHARDS {
                self.open.remove(0);
            }
            self.open.push(OpenShard {
                shard,
                entries,
                pack,
            });
        }
        Ok(self.open.last_mut().expect("a shard was just opened"))
    }

    /// The reconstructed length of `id` from its authenticated shard manifest entry; the
    /// pack is not read.
    pub(super) fn logical_length(
        &mut self,
        id: ContentId,
    ) -> Result<Option<u64>, ContentStoreError> {
        let Some(shard) = self.index.shard_for(id) else {
            return Ok(None);
        };
        let open = self.shard(shard)?;
        Ok(open
            .entries
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
            .map(|index| open.entries[index].logical_length))
    }

    pub(super) fn read(
        &mut self,
        id: ContentId,
    ) -> Result<Option<(codec::EnvelopeHeader, Vec<u8>)>, ContentStoreError> {
        let Some(shard) = self.index.shard_for(id) else {
            return Ok(None);
        };
        let open = self.shard(shard)?;
        let Ok(index) = open.entries.binary_search_by_key(&id, |entry| entry.id) else {
            return Ok(None);
        };
        let entry = &open.entries[index];
        let length = usize::try_from(entry.physical_length).map_err(|_| {
            ContentStoreError::InvalidFormat {
                id,
                reason: "generation envelope length exceeds address space".into(),
            }
        })?;
        if length < codec::ENVELOPE_HEADER_LEN {
            return Err(ContentStoreError::InvalidFormat {
                id,
                reason: "generation envelope differs from manifest".into(),
            });
        }
        open.pack.seek(SeekFrom::Start(entry.pack_offset))?;
        let mut header_bytes = [0; codec::ENVELOPE_HEADER_LEN];
        open.pack.read_exact(&mut header_bytes)?;
        let mut payload = vec![0; length - codec::ENVELOPE_HEADER_LEN];
        open.pack.read_exact(&mut payload)?;
        let mut digest = blake3::Hasher::new();
        digest.update(&header_bytes);
        digest.update(&payload);
        if digest.finalize().as_bytes() != &entry.envelope_digest {
            return Err(ContentStoreError::InvalidFormat {
                id,
                reason: "generation envelope differs from manifest".into(),
            });
        }
        let header = codec::parse_envelope_header(&header_bytes).map_err(|error| {
            ContentStoreError::InvalidFormat {
                id,
                reason: error.to_string(),
            }
        })?;
        Ok(Some((header, payload)))
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::{
        ContentGenerationManifest, content_generation_index_path,
        content_generation_shard_manifest_path, content_generation_shard_pack_path,
    };
    use std::fs;

    #[test]
    fn cold_shard_stays_in_held_generation_after_directory_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let generations = temp.path().join("content-generations");
        let live = generations.join("1");
        fs::create_dir_all(&live).unwrap();
        let body = b"held generation";
        let id = ContentId::of(body);
        let envelope = codec::encode_envelope(body).unwrap();
        let manifest = ContentGenerationManifest::new(
            1,
            vec![ContentGenerationEntry {
                id,
                pack_offset: 0,
                physical_length: envelope.len() as u64,
                logical_length: body.len() as u64,
                envelope_digest: *blake3::hash(&envelope).as_bytes(),
                delta_base: None,
                delta_depth: 0,
            }],
        )
        .unwrap();
        let index_bytes = manifest.index().unwrap().encoded().unwrap();
        let authority = PhysicalContentGeneration {
            generation: 1,
            manifest: *blake3::hash(&index_bytes).as_bytes(),
        };
        fs::write(
            content_generation_index_path(&generations, 1, &authority.manifest),
            index_bytes,
        )
        .unwrap();
        fs::write(
            content_generation_shard_manifest_path(&generations, 1, 0),
            manifest.encode_shard(0).unwrap(),
        )
        .unwrap();
        fs::write(
            content_generation_shard_pack_path(&generations, 1, 0),
            envelope,
        )
        .unwrap();
        let root = PrivateDirectory::open(temp.path(), false).unwrap();
        let mut reader = GenerationReader::open(&root, authority).unwrap();
        fs::rename(&live, generations.join("displaced")).unwrap();
        fs::create_dir(&live).unwrap();
        fs::write(
            content_generation_shard_manifest_path(&generations, 1, 0),
            b"replacement",
        )
        .unwrap();
        assert_eq!(reader.logical_length(id).unwrap(), Some(body.len() as u64));
    }
}
