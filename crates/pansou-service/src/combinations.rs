use super::{Progress, Source, Subscription};
use moka::sync::Cache;
use pansou_cache::{SnapshotRef, Store};
use pansou_core::{Config, PluginIndex};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

// Selected plugins already follow registry order. Keep the binary digests so
// a hit needs neither per-plugin hex strings nor individual store lookups.
type Key = Vec<[u8; 32]>;

pub(super) struct Combination {
    members: Box<[SnapshotRef]>,
    pub index: PluginIndex,
}

impl Combination {
    fn subscriptions(&self) -> Option<Vec<Subscription>> {
        self.members
            .iter()
            .map(|member| {
                member
                    .upgrade()
                    .map(Progress::cached)
                    .map(Subscription::Ready)
            })
            .collect()
    }

    fn matches(&self, parts: &[Progress]) -> bool {
        self.members.iter().zip(parts).all(|(member, part)| {
            member
                .upgrade()
                .is_some_and(|snapshot| Arc::ptr_eq(&snapshot, &part.snapshot))
        })
    }
}

pub(super) struct CombinationCache {
    entries: Cache<Key, Arc<Combination>>,
    capacity: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl CombinationCache {
    /// Carve out a bounded share of the existing L1 budget.
    pub fn allocate(storage: &mut Config, plugins: &[Source]) -> Option<Self> {
        let capacity = (storage.budget.l1_bytes / 8).min(4 << 20);
        if storage.cache.is_none()
            || capacity < 1024
            || storage.ttl.as_secs() == 0
            || plugins
                .iter()
                .filter(|p| p.cache_scope().is_none())
                .nth(1)
                .is_none()
        {
            return None;
        }
        storage.budget.l1_bytes -= capacity;
        let entries = Cache::builder()
            .max_capacity(capacity as u64)
            .time_to_live(storage.ttl)
            .weigher(|key: &Key, group: &Arc<Combination>| {
                // Account for cache metadata, digests and weak allocation headers.
                let bytes = 512 + key.len() * 128 + group.index.bytes();
                bytes.min(u32::MAX as usize) as u32
            })
            .build();
        Some(Self {
            entries,
            capacity,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    pub fn usage(&self) -> serde_json::Value {
        serde_json::json!({
            "hits": self.hits.load(Ordering::Relaxed),
            "misses": self.misses.load(Ordering::Relaxed),
            "weight": self.entries.weighted_size(),
            "capacity": self.capacity,
        })
    }

    pub fn get(&self, keys: &[[u8; 32]]) -> Option<(Vec<Subscription>, Arc<Combination>)> {
        if let Some(group) = self.entries.get(keys)
            && let Some(subscriptions) = group.subscriptions()
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Some((subscriptions, group));
        }
        self.misses.fetch_add(1, Ordering::Relaxed);
        None
    }

    pub async fn remember(
        &self,
        store: &Store,
        keys: Key,
        parts: &[Progress],
    ) -> Option<Arc<Combination>> {
        // Only whole snapshots that passed the combined payload limit are
        // eligible. An all-empty search must retry even on a repeated query.
        let complete = parts.iter().all(|p| {
            p.pending == 0
                && matches!(p.state, "succeeded" | "cached")
                && p.snapshot.missing.is_empty()
        });
        if !complete || parts.iter().all(|p| p.snapshot.records.is_empty()) {
            return None;
        }
        let mut members = Vec::with_capacity(keys.len());
        for (digest, part) in keys.iter().zip(parts) {
            members.push(
                store
                    .snapshot_ref(&hex::encode(digest), &part.snapshot)
                    .await?,
            );
        }
        // Coalesce concurrent subscribers of the same completed batch. A
        // racing refresh can publish a different group before we get here.
        let entry = self.entries.entry(keys).or_insert_with_if(
            || {
                let rows: Vec<_> = parts
                    .iter()
                    .map(|p| p.snapshot.records.as_slice())
                    .collect();
                Arc::new(Combination {
                    members: members.into_boxed_slice(),
                    index: PluginIndex::new(&rows),
                })
            },
            |old| old.members.iter().any(|m| m.upgrade().is_none()),
        );
        (entry.is_fresh() || entry.value().matches(parts)).then(|| entry.into_value())
    }
}
