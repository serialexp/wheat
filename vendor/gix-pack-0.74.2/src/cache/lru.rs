use super::DecodeEntry;

#[cfg(feature = "pack-cache-lru-dynamic")]
mod memory {
    use std::num::NonZeroUsize;

    use clru::WeightScale;

    use super::DecodeEntry;
    use crate::cache::set_vec_to_slice;

    struct Entry {
        data: Vec<u8>,
        kind: gix_object::Kind,
        compressed_size: usize,
    }

    type Key = (u64, u64);
    struct CustomScale;

    impl WeightScale<Key, Entry> for CustomScale {
        fn weight(&self, _key: &Key, value: &Entry) -> usize {
            value.data.len()
        }
    }

    /// An LRU cache with hash map backing and an eviction rule based on the memory usage for object data in bytes.
    pub struct MemoryCappedHashmap {
        inner: clru::CLruCache<Key, Entry, std::collections::hash_map::RandomState, CustomScale>,
        free_list: Vec<Vec<u8>>,
        debug: gix_features::cache::Debug,
    }

    impl MemoryCappedHashmap {
        /// Return a new instance which evicts least recently used items if it uses more than `memory_cap_in_bytes`
        /// object data.
        pub fn new(memory_cap_in_bytes: usize) -> MemoryCappedHashmap {
            MemoryCappedHashmap {
                inner: clru::CLruCache::with_config(
                    clru::CLruCacheConfig::new(NonZeroUsize::new(memory_cap_in_bytes).expect("non zero"))
                        .with_scale(CustomScale),
                ),
                free_list: Vec::new(),
                debug: gix_features::cache::Debug::new(format!("MemoryCappedHashmap({memory_cap_in_bytes}B)")),
            }
        }
    }

    impl DecodeEntry for MemoryCappedHashmap {
        fn put(&mut self, pack_id: u64, offset: u64, data: &[u8], kind: gix_object::Kind, compressed_size: usize) {
            self.debug.put();
            let Some(data) = set_vec_to_slice(self.free_list.pop().unwrap_or_default(), data) else {
                return;
            };
            let res = self.inner.put_with_weight(
                (pack_id, offset),
                Entry {
                    data,
                    kind,
                    compressed_size,
                },
            );
            match res {
                Ok(Some(previous_entry)) => self.free_list.push(previous_entry.data),
                Ok(None) => {}
                Err((_key, value)) => self.free_list.push(value.data),
            }
        }

        fn get(&mut self, pack_id: u64, offset: u64, out: &mut Vec<u8>) -> Option<(gix_object::Kind, usize)> {
            let res = self.inner.get(&(pack_id, offset)).and_then(|e| {
                set_vec_to_slice(out, &e.data)?;
                Some((e.kind, e.compressed_size))
            });
            if res.is_some() {
                self.debug.hit();
            } else {
                self.debug.miss();
            }
            res
        }
    }
}

#[cfg(feature = "pack-cache-lru-dynamic")]
pub use memory::MemoryCappedHashmap;

#[cfg(feature = "pack-cache-lru-static")]
mod _static {
    use super::DecodeEntry;
    use crate::cache::set_vec_to_slice;
    struct Entry {
        pack_id: u64,
        offset: u64,
        data: Vec<u8>,
        kind: gix_object::Kind,
        compressed_size: usize,
    }

    /// A cache using a least-recently-used implementation capable of storing the `SIZE` most recent objects.
    /// The cache must be small as the search is 'naive' and the underlying data structure is a list ordered
    /// by recency. Values of 64 seem to improve performance.
    ///
    /// When a new object doesn't fit, the least recently used ones are evicted until it does (Gothab patch;
    /// upstream clears the whole cache instead, which the decoder's caching of delta bases would hit on
    /// nearly every put).
    pub struct StaticLinkedList<const SIZE: usize> {
        /// Most recently used first.
        entries: Vec<Entry>,
        debug: gix_features::cache::Debug,
        /// the amount of bytes we are currently holding, taking into account the capacities of all Vecs we keep.
        mem_used: usize,
        /// The total amount of memory we should be able to hold with all entries combined.
        mem_limit: usize,
    }

    impl<const SIZE: usize> StaticLinkedList<SIZE> {
        /// Create a new list with a memory limit of `mem_limit` in bytes. If 0, there is no memory limit.
        pub fn new(mem_limit: usize) -> Self {
            StaticLinkedList {
                entries: Vec::new(),
                debug: gix_features::cache::Debug::new(format!("StaticLinkedList<{SIZE}>")),
                mem_used: 0,
                mem_limit: if mem_limit == 0 { usize::MAX } else { mem_limit },
            }
        }

        fn position(&self, pack_id: u64, offset: u64) -> Option<usize> {
            self.entries
                .iter()
                .position(|e| e.pack_id == pack_id && e.offset == offset)
        }

        /// Remove the entry at `index`, returning its buffer for reuse.
        fn evict(&mut self, index: usize) -> Vec<u8> {
            let entry = self.entries.remove(index);
            self.mem_used -= entry.data.capacity();
            entry.data
        }
    }

    impl<const SIZE: usize> Default for StaticLinkedList<SIZE> {
        fn default() -> Self {
            Self::new(96 * 1024 * 1024)
        }
    }

    impl<const SIZE: usize> DecodeEntry for StaticLinkedList<SIZE> {
        fn put(&mut self, pack_id: u64, offset: u64, data: &[u8], kind: gix_object::Kind, compressed_size: usize) {
            // We cannot possibly hold this much.
            if SIZE == 0 || data.len() > self.mem_limit {
                return;
            }
            let mut buffer = match self.position(pack_id, offset) {
                Some(index) => self.evict(index),
                None => Vec::new(),
            };
            // Make room, least recently used first.
            while !self.entries.is_empty()
                && (self.entries.len() >= SIZE || data.len() > self.mem_limit - self.mem_used)
            {
                let evicted = self.evict(self.entries.len() - 1);
                if evicted.capacity() > buffer.capacity() {
                    buffer = evicted;
                }
            }
            if set_vec_to_slice(&mut buffer, data).is_none() {
                return;
            }
            if buffer.capacity() > self.mem_limit - self.mem_used {
                buffer.shrink_to_fit();
                if buffer.capacity() > self.mem_limit - self.mem_used {
                    return;
                }
            }
            self.debug.put();
            self.mem_used += buffer.capacity();
            self.entries.insert(
                0,
                Entry {
                    pack_id,
                    offset,
                    data: buffer,
                    kind,
                    compressed_size,
                },
            );
        }

        fn get(&mut self, pack_id: u64, offset: u64, out: &mut Vec<u8>) -> Option<(gix_object::Kind, usize)> {
            let res = self.position(pack_id, offset).and_then(|index| {
                let entry = &self.entries[index];
                set_vec_to_slice(&mut *out, &entry.data)?;
                let found = (entry.kind, entry.compressed_size);
                self.entries[..=index].rotate_right(1);
                Some(found)
            });
            if res.is_some() {
                self.debug.hit();
            } else {
                self.debug.miss();
            }
            res
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn no_limit() {
            let c = StaticLinkedList::<10>::new(0);
            assert_eq!(
                c.mem_limit,
                usize::MAX,
                "zero is automatically turned into a large limit that is equivalent to unlimited"
            );
        }

        #[test]
        fn journey() {
            let mut c = StaticLinkedList::<10>::new(100);
            assert_eq!(c.mem_limit, 100);
            assert_eq!(c.mem_used, 0);

            // enough memory for normal operation
            let mut last_mem_used = 0;
            for offset in 0..10 {
                c.put(0, offset, &[0], gix_object::Kind::Blob, 1);
                assert!(c.mem_used > last_mem_used);
                last_mem_used = c.mem_used;
            }
            assert_eq!(c.mem_used, 80, "there is a minimal vec size");
            assert_eq!(c.entries.len(), 10);

            // A full list evicts its least recently used entry.
            let mut out = Vec::new();
            assert!(c.get(0, 0, &mut out).is_some());
            c.put(0, 10, &(0..20).collect::<Vec<_>>(), gix_object::Kind::Blob, 1);
            assert_eq!(c.entries.len(), 10);
            assert!(c.get(0, 1, &mut out).is_none(), "the least recently used entry went");
            assert!(c.get(0, 0, &mut out).is_some(), "the recently read entry stayed");
            assert_eq!(c.mem_used, 72 + 20);

            // Over the memory limit, just enough of the least recently used entries go.
            c.put(0, 11, &(0..50).collect::<Vec<_>>(), gix_object::Kind::Blob, 1);
            assert_eq!(c.mem_used, 50 + 20 + 3 * 8);
            assert!(c.get(0, 10, &mut out).is_some());
            assert!(c.get(0, 0, &mut out).is_some());

            // Putting a key again replaces its entry.
            c.put(0, 11, &[1, 2, 3], gix_object::Kind::Tree, 7);
            assert_eq!(c.get(0, 11, &mut out), Some((gix_object::Kind::Tree, 7)));
            assert_eq!(out, [1, 2, 3]);

            let held = c.entries.len();
            c.put(0, 12, &(0..101).collect::<Vec<_>>(), gix_object::Kind::Blob, 1);
            assert_eq!(c.entries.len(), held, "objects that won't ever fit within the memory limit are ignored");
            assert!(c.mem_used <= c.mem_limit);
        }
    }
}

#[cfg(feature = "pack-cache-lru-static")]
pub use _static::StaticLinkedList;
