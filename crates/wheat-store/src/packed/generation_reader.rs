//! Reusable authenticated content-generation index and shard reader.
//!
//! The catalog head selects the generation. A store handle retains its small
//! top-level index and loads shard manifests and pack handles on demand. One
//! read resolves a delta chain of at most `MAX_DELTA_CHAIN_DEPTH` bases, each
//! possibly in another shard, so the reader keeps that many shards plus the
//! target open; any more is evicted least-recently-used. A new head replaces
//! the whole reader before any lookup against the new generation.
use std::{ffi::OsStr, fs::File, sync::Arc};

use wheat_core::{ContentId, PhysicalContentGeneration};

use crate::content_store::MAX_DELTA_CHAIN_DEPTH;

use super::content_read::ContentRange;
use crate::{
    ContentGenerationEntry, ContentGenerationIndex, ContentStoreError, codec,
    content_generation::{
        content_generation_shard_pack_leaf, read_content_generation_index_in, read_content_shard_in,
    },
    directory_fs::PrivateDirectory,
};

/// Shards one chain read can touch: every base plus the target.
const OPEN_SHARDS: usize = MAX_DELTA_CHAIN_DEPTH + 1;

pub(super) struct OpenShard {
    shard: usize,
    entries: Vec<ContentGenerationEntry>,
    pack: File,
    held_pack: Option<Arc<File>>,
}

pub(super) struct GenerationReader {
    authority: PhysicalContentGeneration,
    directory: Arc<PrivateDirectory>,
    index: Arc<ContentGenerationIndex>,
    /// Most recently used last.
    open: Vec<OpenShard>,
}

/// Generation metadata an admission needs but does not hold, named under the
/// catalog and read and authenticated without it. The index grows with the
/// store and a shard lists up to `CONTENT_GENERATION_SHARD_ENTRIES` records.
pub(super) enum ColdGeneration {
    Index {
        root: Arc<PrivateDirectory>,
        authority: PhysicalContentGeneration,
    },
    Shard {
        directory: Arc<PrivateDirectory>,
        index: Arc<ContentGenerationIndex>,
        authority: PhysicalContentGeneration,
        shard: usize,
    },
}

/// What [`ColdGeneration::load`] authenticated, for [`GenerationReader::install`].
pub(super) enum LoadedGeneration {
    Index(GenerationReader),
    Shard {
        authority: PhysicalContentGeneration,
        open: OpenShard,
    },
}

impl ColdGeneration {
    pub(super) fn authority(&self) -> PhysicalContentGeneration {
        match self {
            Self::Index { authority, .. } | Self::Shard { authority, .. } => *authority,
        }
    }

    pub(super) fn load(self, id: ContentId) -> Result<LoadedGeneration, ContentStoreError> {
        match self {
            Self::Index { root, authority } => GenerationReader::open(&root, authority)
                .map(LoadedGeneration::Index)
                .map_err(|reason| ContentStoreError::InvalidFormat { id, reason }),
            Self::Shard {
                directory,
                index,
                authority,
                shard,
            } => Ok(LoadedGeneration::Shard {
                authority,
                open: OpenShard::load(&directory, &index, shard)?,
            }),
        }
    }
}

impl LoadedGeneration {
    pub(super) fn authority(&self) -> PhysicalContentGeneration {
        match self {
            Self::Index(reader) => reader.authority,
            Self::Shard { authority, .. } => *authority,
        }
    }
}

impl OpenShard {
    fn load(
        directory: &PrivateDirectory,
        index: &ContentGenerationIndex,
        shard: usize,
    ) -> Result<Self, ContentStoreError> {
        observe_metadata_read();
        let encoded = read_content_shard_in(directory, shard)?;
        let entries = index
            .decode_shard(shard, &encoded)
            .map_err(|error| ContentStoreError::Io(std::io::Error::other(error.to_string())))?;
        let pack = directory.read_file(OsStr::new(&content_generation_shard_pack_leaf(shard)))?;
        if pack.metadata()?.len() != index.shards[shard].pack_length {
            return Err(ContentStoreError::Io(std::io::Error::other(
                "content shard pack length differs from its manifest",
            )));
        }
        Ok(Self {
            shard,
            entries,
            pack,
            held_pack: None,
        })
    }
}

fn observe_metadata_read() {
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    super::trace::test_content_reads::observe(
        super::trace::test_content_reads::ReadWork::GenerationMetadataRead,
    );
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
        observe_metadata_read();
        let index = read_content_generation_index_in(&generations, authority)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            authority,
            directory: Arc::new(directory),
            index: Arc::new(index),
            open: Vec::with_capacity(OPEN_SHARDS),
        })
    }

    pub(super) fn matches(&self, authority: PhysicalContentGeneration) -> bool {
        self.authority == authority
    }

    /// The shard `id` would be in, if a lookup must first load it.
    pub(super) fn cold_shard(&self, id: ContentId) -> Option<ColdGeneration> {
        let shard = self.index.shard_for(id)?;
        if self.open.iter().any(|open| open.shard == shard) {
            return None;
        }
        Some(ColdGeneration::Shard {
            directory: Arc::clone(&self.directory),
            index: Arc::clone(&self.index),
            authority: self.authority,
            shard,
        })
    }

    /// Puts what was loaded without the catalog in `cached`, under a catalog
    /// that still selects its generation.
    pub(super) fn install(cached: &mut Option<Self>, loaded: LoadedGeneration) {
        match loaded {
            LoadedGeneration::Index(reader) => {
                // Another reader of the same generation may hold open shards.
                if !cached
                    .as_ref()
                    .is_some_and(|current| current.matches(reader.authority))
                {
                    *cached = Some(reader);
                }
            }
            LoadedGeneration::Shard { authority, open } => {
                if let Some(current) = cached.as_mut()
                    && current.matches(authority)
                    && !current.open.iter().any(|held| held.shard == open.shard)
                {
                    current.push_shard(open);
                }
            }
        }
    }

    fn push_shard(&mut self, open: OpenShard) {
        if self.open.len() == OPEN_SHARDS {
            self.open.remove(0);
        }
        self.open.push(open);
    }

    /// Open (or reuse) `shard` and move it to the most-recently-used slot.
    fn shard(&mut self, shard: usize) -> Result<&mut OpenShard, ContentStoreError> {
        if let Some(position) = self.open.iter().position(|open| open.shard == shard) {
            let open = self.open.remove(position);
            self.open.push(open);
        } else {
            let open = OpenShard::load(&self.directory, &self.index, shard)?;
            self.push_shard(open);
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

    pub(super) fn select(
        &mut self,
        id: ContentId,
    ) -> Result<Option<SelectedEnvelope>, ContentStoreError> {
        let Some(shard) = self.index.shard_for(id) else {
            return Ok(None);
        };
        let open = self.shard(shard)?;
        let Ok(index) = open.entries.binary_search_by_key(&id, |entry| entry.id) else {
            return Ok(None);
        };
        let entry = &open.entries[index];
        Ok(Some(SelectedEnvelope {
            range: ContentRange::select(
                &mut open.pack,
                &mut open.held_pack,
                entry.pack_offset,
                entry.physical_length,
            )?,
            digest: entry.envelope_digest,
        }))
    }

    pub(super) fn read(
        &mut self,
        id: ContentId,
    ) -> Result<Option<(codec::EnvelopeHeader, Vec<u8>)>, ContentStoreError> {
        self.select(id)?.map(|read| read.read(id)).transpose()
    }
}
/// Range and authenticated digest from the exact selected shard, independent
/// of later swaps of the cached generation reader.
pub(super) struct SelectedEnvelope {
    range: ContentRange,
    digest: [u8; 32],
}

impl SelectedEnvelope {
    pub(super) fn read(
        self,
        id: ContentId,
    ) -> Result<(codec::EnvelopeHeader, Vec<u8>), ContentStoreError> {
        let mut bytes = self.range.read()?;
        if bytes.len() < codec::ENVELOPE_HEADER_LEN
            || blake3::hash(&bytes).as_bytes() != &self.digest
        {
            return Err(ContentStoreError::InvalidFormat {
                id,
                reason: "generation envelope differs from manifest".into(),
            });
        }
        let header = codec::parse_envelope_header(&bytes[..codec::ENVELOPE_HEADER_LEN]).map_err(
            |error| ContentStoreError::InvalidFormat {
                id,
                reason: error.to_string(),
            },
        )?;
        bytes.drain(..codec::ENVELOPE_HEADER_LEN);
        Ok((header, bytes))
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
        let selected = reader.select(id).unwrap().expect("held original range");
        drop(reader);
        fs::remove_file(
            generations
                .join("displaced")
                .join(content_generation_shard_pack_leaf(0)),
        )
        .unwrap();
        let (header, bytes) = selected.read(id).unwrap();
        assert_eq!(header.logical_length, body.len() as u64);
        assert_eq!(bytes, body);
    }
}
