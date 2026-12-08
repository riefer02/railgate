//! Small sharded TTL cache, shared by the credential cache and the MCP schema
//! cache.
//!
//! Deliberately not a general-purpose cache: no eviction callbacks, no weight
//! accounting. Entries expire lazily on read and each shard is swept at most
//! once every 30 seconds, so a full shard never turns a request into a scan.

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Mutex,
    time::{Duration, Instant},
};

pub(crate) struct TtlCache<K, V> {
    shards: Vec<Mutex<Shard<K, V>>>,
    ttl: Duration,
    max_entries_per_shard: usize,
}

struct Shard<K, V> {
    entries: HashMap<K, Entry<V>>,
    last_swept: Instant,
}

struct Entry<V> {
    value: V,
    expires_at: Instant,
}

impl<K, V> TtlCache<K, V>
where
    K: Hash + Eq + Clone,
    V: Clone,
{
    /// A hard per-shard cap keeps a hostile client from growing the map at
    /// request rate between sweeps.
    pub(crate) fn with_capacity(ttl: Duration, max_entries: usize) -> Self {
        const SHARDS: usize = 16;

        Self {
            shards: (0..SHARDS)
                .map(|_| {
                    Mutex::new(Shard {
                        entries: HashMap::new(),
                        last_swept: Instant::now(),
                    })
                })
                .collect(),
            ttl,
            max_entries_per_shard: (max_entries / SHARDS).max(1),
        }
    }

    pub(crate) fn get(&self, key: &K) -> Option<V> {
        let now = Instant::now();
        let shard = self.shard(key);
        let mut shard = shard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        match shard.entries.get(key) {
            Some(entry) if entry.expires_at > now => Some(entry.value.clone()),
            Some(_) => {
                shard.entries.remove(key);
                None
            }
            None => None,
        }
    }

    pub(crate) fn insert(&self, key: K, value: V) {
        let now = Instant::now();
        let shard = self.shard(&key);
        let mut shard = shard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if now.saturating_duration_since(shard.last_swept) > Duration::from_secs(30) {
            shard
                .entries
                .retain(|_, entry| entry.expires_at > now);
            shard.last_swept = now;
        }

        // Hard cap: a hostile client must not grow the map between sweeps.
        // Re-inserting an existing key must not evict a different live entry,
        // and evicting the soonest-to-expire entry avoids churn.
        if shard.entries.len() >= self.max_entries_per_shard
            && !shard.entries.contains_key(&key)
            && let Some(oldest) = shard
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone())
        {
            shard.entries.remove(&oldest);
        }

        shard.entries.insert(
            key,
            Entry {
                value,
                expires_at: now + self.ttl,
            },
        );
    }

    pub(crate) fn invalidate(&self, key: &K) {
        self.shard(key)
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .remove(key);
    }

    pub(crate) fn clear(&self) {
        for shard in &self.shards {
            shard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .clear();
        }
    }

    pub(crate) fn retain<F>(&self, mut keep: F)
    where
        F: FnMut(&K, &V) -> bool,
    {
        for shard in &self.shards {
            shard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entries
                .retain(|key, entry| keep(key, &entry.value));
        }
    }

    fn shard(&self, key: &K) -> &Mutex<Shard<K, V>> {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let index = (hasher.finish() as usize) % self.shards.len();

        &self.shards[index]
    }
}
