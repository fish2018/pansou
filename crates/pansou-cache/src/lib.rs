mod checks;
pub use checks::{CheckEntry, CheckStore};
mod layout;
#[cfg(test)]
mod shard_tests;
use anyhow::{Result, ensure};
use moka::future::Cache;
use pansou_core::{Config, MEDIA_TAGS_REVISION, MediaTags, Record};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex, RwLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    task::JoinHandle,
};

const ROWS: TableDefinition<&str, &[u8]> = TableDefinition::new("snapshots");
const EXPIRY: TableDefinition<(u64, &str), u64> = TableDefinition::new("snapshot_expiry");
const META: TableDefinition<&str, u64> = TableDefinition::new("metadata");
const META_SCHEMA: &str = "schema";
const META_GENERATION: &str = "generation";
const META_BYTES: &str = "bytes";
const MAX_ENTRY: usize = 4 << 20;
// Absorb bursts of small snapshots without reserving more payload memory.
// In-flight and queued payloads share the same semaphore until commit.
const WRITE_QUEUE_ITEMS: usize = 256;
// A full channel can be drained by a single transaction, even on a hot shard.
const WRITE_BATCH_ITEMS: usize = WRITE_QUEUE_ITEMS;
const WRITE_BATCH_WAIT: Duration = Duration::from_millis(12);
const INLINE_ENCODE_BYTES: u32 = 8 << 10;
#[cfg(test)]
const REDB_CACHE_BYTES: usize = 8 << 20;
type SharedDatabase = Arc<RwLock<Option<Database>>>;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Snapshot {
    pub generation: u64,
    pub revision: u64,
    pub expires_at: u64,
    pub records: Vec<Record>,
    pub missing: Vec<String>,
}
impl Snapshot {
    pub fn record_bytes(&self) -> usize {
        self.records.iter().map(Record::estimated_bytes).sum()
    }

    fn weight(&self) -> u32 {
        let records = self.record_bytes();
        let coverage = self
            .missing
            .iter()
            .map(|name| size_of::<String>() + name.len())
            .sum::<usize>();
        records
            .saturating_add(coverage)
            .saturating_add(512)
            .min(u32::MAX as usize) as u32
    }

    pub fn version(&self) -> (u64, u64) {
        (self.generation, self.revision)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Serialize, Deserialize)]
struct Entry<'a> {
    schema: u8,
    generation: u64,
    revision: u64,
    expires_at: u64,
    encoding: u8,
    compressed: bool,
    len: usize,
    #[serde(serialize_with = "serialize_body")]
    body: &'a [u8],
}

// Postcard uses the same length prefix for byte slices and u8 sequences.
// Serialize the whole body in one copy instead of pushing one byte at a time.
fn serialize_body<S: serde::Serializer>(body: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(body)
}

impl<'a> Entry<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let entry: Self = postcard::from_bytes(data).ok()?;
        (entry.schema == 1
            && matches!(entry.encoding, 1..=6)
            && entry.len <= MAX_ENTRY
            && entry.body.len() <= MAX_ENTRY + 65536)
            .then_some(entry)
    }
    fn decode(self) -> Option<Snapshot> {
        if self.expires_at <= now() {
            return None;
        }
        let raw;
        let bytes = if self.compressed {
            raw = lz4_flex::decompress(self.body, self.len).ok()?;
            raw.as_slice()
        } else {
            self.body
        };
        if bytes.len() != self.len {
            return None;
        }
        let (records, missing) = match self.encoding {
            1 => (postcard::from_bytes(bytes).ok()?, Vec::new()),
            2 => {
                // Existing partial snapshots include the old retry timestamp.
                let (records, missing, _): (_, _, u64) = postcard::from_bytes(bytes).ok()?;
                (records, missing)
            }
            5 | 6 => {
                // Keep the old postcard body independently recoverable.
                let (mut records, missing, extension) = if self.encoding == 5 {
                    let (records, extension) = postcard::take_from_bytes(bytes).ok()?;
                    (records, Vec::new(), extension)
                } else {
                    let ((records, missing, _), extension): ((Vec<Record>, Vec<String>, u64), _) =
                        postcard::take_from_bytes(bytes).ok()?;
                    (records, missing, extension)
                };
                decode_tags(&mut records, extension);
                (records, missing)
            }
            _ => return None,
        };
        Some(Snapshot {
            generation: self.generation,
            revision: self.revision,
            expires_at: self.expires_at,
            records,
            missing,
        })
    }
}

fn tag_extension<'a>(records: &[Record], mut data: &'a [u8]) -> Option<&'a [u8]> {
    let mut number = || {
        let (prefix, rest) = data.split_at_checked(4)?;
        data = rest;
        Some(u32::from_le_bytes(prefix.try_into().ok()?))
    };
    if number()? != MEDIA_TAGS_REVISION || number()? as usize != records.len() {
        return None;
    }
    Some(data)
}

fn read_tags<'a>(row: &Record, data: &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let (count, data) = data.split_at_checked(4)?;
    if u32::from_le_bytes(count.try_into().ok()?) as usize != row.links.len() {
        return None;
    }
    data.split_at_checked(row.links.len().checked_mul(8)?)
}

fn decode_tags(records: &mut [Record], extension: &[u8]) {
    let Some(start) = tag_extension(records, extension) else {
        return;
    };
    let parse = |chunk: &[u8; 8]| MediaTags::from_bits(u64::from_le_bytes(*chunk));
    let mut data = start;
    for row in &*records {
        let Some((tags, rest)) = read_tags(row, data) else {
            return;
        };
        if tags
            .as_chunks::<8>()
            .0
            .iter()
            .any(|chunk| parse(chunk).is_none())
        {
            return;
        }
        data = rest;
    }
    if !data.is_empty() {
        return;
    }
    data = start;
    for row in records {
        let Some((tags, rest)) = read_tags(row, data) else {
            return;
        };
        for (link, bits) in row.links.iter_mut().zip(tags.as_chunks::<8>().0) {
            link.media_tags = parse(bits).unwrap_or_default();
        }
        data = rest;
    }
}

fn encode(snapshot: &Snapshot, threshold: usize) -> Result<Vec<u8>> {
    let (mut encoding, mut raw) = if snapshot.missing.is_empty() {
        (1, postcard::to_allocvec(&snapshot.records)?)
    } else {
        (
            2,
            postcard::to_allocvec(&(&snapshot.records, &snapshot.missing, snapshot.expires_at))?,
        )
    };
    ensure!(raw.len() <= MAX_ENTRY, "oversize snapshot");
    let mut tagged = false;
    let mut extension_len = 8;
    for row in &snapshot.records {
        tagged |= row.links.iter().any(|link| link.media_tags.is_processed());
        extension_len += 4 + 8 * row.links.len();
    }
    if tagged && extension_len <= MAX_ENTRY - raw.len() {
        raw.reserve_exact(extension_len);
        raw.extend(MEDIA_TAGS_REVISION.to_le_bytes());
        raw.extend((snapshot.records.len() as u32).to_le_bytes());
        for row in &snapshot.records {
            raw.extend((row.links.len() as u32).to_le_bytes());
            for link in &row.links {
                raw.extend(link.media_tags.bits().to_le_bytes());
            }
        }
        encoding += 4;
    }
    let len = raw.len();
    let body = if len >= threshold {
        let compressed = lz4_flex::compress(&raw);
        if compressed.len() < len {
            drop(raw);
            compressed
        } else {
            raw
        }
    } else {
        raw
    };
    let entry = Entry {
        schema: 1,
        generation: snapshot.generation,
        revision: snapshot.revision,
        expires_at: snapshot.expires_at,
        encoding,
        compressed: body.len() < len,
        len,
        body: &body,
    };
    // Three u64 varints, two bounded lengths and the schema/encoding flags.
    Ok(postcard::to_extend(
        &entry,
        Vec::with_capacity(body.len() + 48),
    )?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Commit {
    Committed,
    Stale,
    Rejected,
    NotRetained,
    Failed(CacheFailure),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheFailure {
    DiskFull,
    Io,
    Database,
}
#[derive(Debug)]
pub enum Write {
    Queued(oneshot::Receiver<Commit>),
    L1Only,
    Stale,
    Disabled,
}
struct Pending {
    enqueued: tokio::time::Instant,
    key: String,
    version: (u64, u64),
    data: Arc<Encoded>,
    // Keep the weak lock registry entry alive until the writer finishes.
    _slot: Arc<Mutex<Weak<Encoded>>>,
    ack: oneshot::Sender<Commit>,
}
struct Encoded {
    bytes: Vec<u8>,
    _permit: OwnedSemaphorePermit,
}
struct Cached {
    snapshot: Arc<Snapshot>,
    weight: u32,
    // One L1 slot per query. Only the owning session can reuse its contents.
    session: Option<[u8; 16]>,
    // Moka or a concurrent reader can still hold the entry after its removal.
    evicted: AtomicBool,
}

impl Cached {
    fn new(snapshot: Arc<Snapshot>, session: Option<[u8; 16]>) -> Self {
        Self {
            weight: snapshot.weight(),
            snapshot,
            session,
            evicted: AtomicBool::new(false),
        }
    }

    fn valid_at(&self, session: Option<[u8; 16]>, at: u64) -> bool {
        self.session == session
            && self.snapshot.expires_at > at
            && !self.evicted.load(Ordering::Acquire)
    }
}

/// A non-owning reference to one specific public L1 entry.
pub struct SnapshotRef(Weak<Cached>);

impl SnapshotRef {
    pub fn upgrade(&self) -> Option<Arc<Snapshot>> {
        self.upgrade_at(now())
    }

    fn upgrade_at(&self, at: u64) -> Option<Arc<Snapshot>> {
        let entry = self.0.upgrade()?;
        entry.valid_at(None, at).then(|| entry.snapshot.clone())
    }
}

// Cumulative timings per batch. The queue sample is for its oldest entry.
#[derive(Clone, Copy, Default, Serialize)]
struct WriterStats {
    batches: u64,
    oldest_queue_wait_us: u64,
    batch_wait_us: u64,
    blocking_wait_us: u64,
    commit_us: u64,
    committed: u64,
    stale: u64,
    not_retained: u64,
    rejected: u64,
    failed: u64,
}

#[derive(Serialize)]
pub struct CacheUsage {
    shard_count: usize,
    shards: Vec<ShardUsage>,
    writer: WriterStats,
    l1_weight: u64,
    redb_logical_bytes: u64,
    queue_bytes: usize,
    dropped_writes: u64,
}

/// Only the key lookup takes the synchronous lock. Each active key owns its
/// async lock until the last waiter leaves, including when a task is cancelled.
pub struct KeyLocks<T> {
    entries: StdMutex<HashMap<String, Weak<Mutex<T>>>>,
}

impl<T: Default> Default for KeyLocks<T> {
    fn default() -> Self {
        Self {
            entries: StdMutex::default(),
        }
    }
}

impl<T: Default> KeyLocks<T> {
    pub fn get(&self, key: &str) -> Arc<Mutex<T>> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = entries.get(key).and_then(Weak::upgrade) {
            return active;
        }
        if entries.len() >= 64 && entries.len() == entries.capacity() {
            entries.retain(|_, lock| lock.strong_count() > 0);
        }
        let lock = Arc::new(Mutex::new(T::default()));
        entries.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

#[derive(Serialize)]
struct ShardUsage {
    id: usize,
    queued: usize,
    dropped_writes: u64,
    redb_logical_bytes: u64,
    writer: WriterStats,
}

impl WriterStats {
    fn add(&mut self, other: &Self) {
        self.batches += other.batches;
        self.oldest_queue_wait_us += other.oldest_queue_wait_us;
        self.batch_wait_us += other.batch_wait_us;
        self.blocking_wait_us += other.blocking_wait_us;
        self.commit_us += other.commit_us;
        self.committed += other.committed;
        self.stale += other.stale;
        self.not_retained += other.not_retained;
        self.rejected += other.rejected;
        self.failed += other.failed;
    }
}

struct Shard {
    db: SharedDatabase,
    tx: mpsc::Sender<Pending>,
    writer: JoinHandle<()>,
    dropped: AtomicU64,
    progress: Arc<ShardProgress>,
    stats: Arc<StdMutex<WriterStats>>,
}

struct ShardProgress {
    committed_bytes: AtomicU64,
    // All completed batches are covered. In-flight versions remain in their key slots.
    high: AtomicU64,
}

impl Shard {
    fn start(part: layout::Partition) -> Self {
        let db = Arc::new(RwLock::new(Some(part.db)));
        let (tx, rx) = mpsc::channel(WRITE_QUEUE_ITEMS);
        let progress = Arc::new(ShardProgress {
            committed_bytes: AtomicU64::new(part.bytes),
            high: AtomicU64::new(part.high),
        });
        let stats = Arc::new(StdMutex::new(WriterStats::default()));
        let writer = tokio::spawn(writer(
            db.clone(),
            part.path,
            rx,
            part.limit,
            part.pages,
            progress.clone(),
            stats.clone(),
        ));
        Self {
            db,
            tx,
            writer,
            dropped: AtomicU64::new(0),
            progress,
            stats,
        }
    }
}

pub struct Store {
    shards: Vec<Shard>,
    _directory_lock: Option<std::fs::File>,
    queue_bytes: usize,
    l1: Cache<String, Arc<Cached>>,
    queue: Arc<Semaphore>,
    threshold: usize,
    generation: AtomicU64,
    locks: KeyLocks<Weak<Encoded>>,
}

impl Store {
    pub fn open(config: &Config) -> Result<Self> {
        let (lock, parts) = match &config.cache {
            Some(dir) => {
                let (lock, parts) = layout::open(dir, config, "search")?;
                (Some(lock), parts)
            }
            None => (None, Vec::new()),
        };
        Ok(Self::start(config, lock, parts))
    }
    fn start(config: &Config, lock: Option<std::fs::File>, parts: Vec<layout::Partition>) -> Self {
        let high = parts.iter().map(|s| s.high).max().unwrap_or(0);
        Self {
            shards: parts.into_iter().map(Shard::start).collect(),
            _directory_lock: lock,
            queue_bytes: config.budget.queue_bytes,
            l1: Cache::builder()
                .max_capacity(config.budget.l1_bytes as u64)
                .weigher(|_: &String, v: &Arc<Cached>| v.weight)
                .eviction_listener(|_, entry, _| entry.evicted.store(true, Ordering::Release))
                .build(),
            queue: Arc::new(Semaphore::new(config.budget.queue_bytes)),
            threshold: config.compress_at,
            generation: AtomicU64::new(high + 1),
            locks: KeyLocks::default(),
        }
    }
    fn shard(&self, key: &str) -> Option<&Shard> {
        if self.shards.is_empty() {
            return None;
        }
        self.shards.get(layout::index(key, self.shards.len()))
    }
    pub fn usage(&self) -> CacheUsage {
        let mut total = WriterStats::default();
        let shards: Vec<_> = self
            .shards
            .iter()
            .enumerate()
            .map(|(id, shard)| {
                let writer = *shard
                    .stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                total.add(&writer);
                ShardUsage {
                    id,
                    writer,
                    queued: shard.tx.max_capacity() - shard.tx.capacity(),
                    dropped_writes: shard.dropped.load(Ordering::Relaxed),
                    redb_logical_bytes: shard.progress.committed_bytes.load(Ordering::Relaxed),
                }
            })
            .collect();
        CacheUsage {
            shard_count: shards.len(),
            writer: total,
            l1_weight: self.l1.weighted_size(),
            redb_logical_bytes: shards.iter().map(|s| s.redb_logical_bytes).sum(),
            queue_bytes: self.queue_bytes - self.queue.available_permits(),
            dropped_writes: shards.iter().map(|s| s.dropped_writes).sum(),
            shards,
        }
    }
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed)
    }
    pub async fn get_l1(&self, key: &str) -> Option<Arc<Snapshot>> {
        self.get_l1_for(key, None).await
    }
    pub async fn get_l1_for(&self, key: &str, session: Option<[u8; 16]>) -> Option<Arc<Snapshot>> {
        let hit = self.l1.get(key).await?;
        hit.valid_at(session, now()).then(|| hit.snapshot.clone())
    }
    /// Only bind a derived result to the exact public snapshot used to build it.
    pub async fn snapshot_ref(&self, key: &str, snapshot: &Arc<Snapshot>) -> Option<SnapshotRef> {
        let hit = self.l1.get(key).await?;
        (Arc::ptr_eq(&hit.snapshot, snapshot) && hit.valid_at(None, now()))
            .then(|| SnapshotRef(Arc::downgrade(&hit)))
    }
    /// The caller serializes writes for the same key. Session snapshots live only in L1.
    pub async fn put_session(&self, key: String, session: [u8; 16], snapshot: Arc<Snapshot>) {
        if snapshot.expires_at > now() {
            let cached = Cached::new(snapshot, Some(session));
            self.l1.insert(key, Arc::new(cached)).await;
        }
    }
    pub async fn get(&self, key: &str) -> Result<Option<Arc<Snapshot>>> {
        if let Some(hit) = self.get_l1(key).await {
            return Ok(Some(hit));
        }
        let Some(shard) = self.shard(key) else {
            return Ok(None);
        };
        let slot = self.locks.get(key).lock_owned().await;
        if let Some(hit) = self.get_l1(key).await {
            return Ok(Some(hit));
        }
        let read = Self::read_entry(shard, key, &slot, |entry| {
            entry
                .decode()
                .map(|snapshot| Cached::new(Arc::new(snapshot), None))
        })
        .await?;
        let Some(hit) = read else { return Ok(None) };
        if hit.snapshot.expires_at <= now() {
            return Ok(None);
        }
        let snapshot = hit.snapshot.clone();
        self.l1.insert(key.to_owned(), Arc::new(hit)).await;
        Ok(Some(snapshot))
    }
    async fn read_entry<T: Send + 'static>(
        shard: &Shard,
        key: &str,
        slot: &Weak<Encoded>,
        decode: impl FnOnce(Entry<'_>) -> Option<T> + Send + 'static,
    ) -> Result<Option<T>> {
        // L1 can evict an entry while a slow shard is still committing it.
        // Read that exact queued version without retaining a second snapshot.
        let pending = slot.upgrade();
        if pending.is_none() && shard.progress.committed_bytes.load(Ordering::Acquire) == 0 {
            return Ok(None);
        }
        let db = shard.db.clone();
        let name = key.to_owned();
        let read = tokio::task::spawn_blocking(move || -> Result<Option<T>> {
            if let Some(data) = pending {
                return Ok(Entry::parse(&data.bytes).and_then(decode));
            }
            let database = db.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(db) = database.as_ref() else {
                return Ok(None);
            };
            let table = db.begin_read()?.open_table(ROWS)?;
            let Some(value) = table.get(name.as_str())? else {
                return Ok(None);
            };
            Ok(Entry::parse(value.value()).and_then(decode))
        })
        .await?;
        match read {
            Ok(read) => Ok(read),
            Err(error) => {
                tracing::warn!(error=%error, "cache read failed, treating as miss");
                Ok(None)
            }
        }
    }
    pub async fn put(&self, key: String, snapshot: Arc<Snapshot>) -> Result<Write> {
        let Some(shard) = self.shard(&key) else {
            return Ok(Write::Disabled);
        };
        let version = snapshot.version();
        let slot = self.locks.get(&key);
        let mut pending = slot.lock().await;
        let cached = self.get_l1(&key).await;
        if cached.as_ref().is_some_and(|old| old.version() >= version)
            || snapshot.expires_at <= now()
        {
            return Ok(Write::Stale);
        }
        let queued = pending.upgrade();
        if let Some(data) = &queued
            && let Some(entry) = Entry::parse(&data.bytes)
            && (entry.generation, entry.revision) >= version
        {
            return Ok(Write::Stale);
        }
        // New generations above this shard's watermark cannot have a durable
        // predecessor of equal or greater version. The transaction rechecks it.
        let cold = (cached.is_none()
            && queued.is_none()
            && version.0 <= shard.progress.high.load(Ordering::Acquire))
        .then(|| shard.db.clone());
        drop(cached);
        drop(queued);
        let threshold = self.threshold;
        let cached = Cached::new(snapshot, None);
        let inline = cold.is_none() && cached.weight <= INLINE_ENCODE_BYTES;
        let prepare = move || -> Result<_> {
            if let Some(db) = cold {
                match stored_version(&db, &key) {
                    Ok(Some(old)) if old >= version => return Ok((key, cached, None)),
                    Err(error) => {
                        tracing::warn!(%error,"cache version read failed, treating as miss")
                    }
                    _ => (),
                }
            }
            let bytes = encode(&cached.snapshot, threshold)?;
            Ok((key, cached, Some(bytes)))
        };
        let (key, cached, bytes) = if inline {
            prepare()?
        } else {
            tokio::task::spawn_blocking(prepare).await??
        };
        let Some(bytes) = bytes.filter(|_| cached.snapshot.expires_at > now()) else {
            return Ok(Write::Stale);
        };
        self.l1.insert(key.clone(), Arc::new(cached)).await;
        Ok(self.enqueue(shard, key, version, bytes, slot.clone(), &mut pending))
    }
    fn enqueue(
        &self,
        shard: &Shard,
        key: String,
        version: (u64, u64),
        bytes: Vec<u8>,
        slot: Arc<Mutex<Weak<Encoded>>>,
        pending: &mut Weak<Encoded>,
    ) -> Write {
        let Ok(permit) = self
            .queue
            .clone()
            .try_acquire_many_owned(bytes.len() as u32)
        else {
            shard.dropped.fetch_add(1, Ordering::Relaxed);
            return Write::L1Only;
        };
        let Ok(reservation) = shard.tx.try_reserve() else {
            shard.dropped.fetch_add(1, Ordering::Relaxed);
            return Write::L1Only;
        };
        let (ack, rx) = oneshot::channel();
        let data = Arc::new(Encoded {
            bytes,
            _permit: permit,
        });
        *pending = Arc::downgrade(&data);
        reservation.send(Pending {
            enqueued: tokio::time::Instant::now(),
            key,
            version,
            data,
            _slot: slot,
            ack,
        });
        Write::Queued(rx)
    }
    pub async fn shutdown(self) -> Result<()> {
        // Close every sender before joining so all writers drain concurrently.
        let mut closing = tokio::task::JoinSet::new();
        for Shard { tx, db, writer, .. } in self.shards {
            drop(tx);
            closing.spawn(async move {
                writer.await?;
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let database = Arc::into_inner(db)
                        .ok_or_else(|| anyhow::anyhow!("database still in use"))?
                        .into_inner()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(database) = database {
                        database.close()?;
                    }
                    Ok(())
                })
                .await?
            });
        }
        let mut result = Ok(());
        while let Some(closed) = closing.join_next().await {
            result = result.and(closed.map_err(anyhow::Error::from).and_then(|r| r));
        }
        result
    }
    pub fn expiry(ttl: Duration) -> u64 {
        now().saturating_add(ttl.as_secs())
    }
}

fn stored_version(db: &SharedDatabase, key: &str) -> Result<Option<(u64, u64)>> {
    let handle = db.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(database) = handle.as_ref() else {
        return Ok(None);
    };
    let table = database.begin_read()?.open_table(ROWS)?;
    Ok(table.get(key)?.and_then(|value| {
        let entry = Entry::parse(value.value())?;
        (entry.expires_at > now()).then_some((entry.generation, entry.revision))
    }))
}

async fn writer(
    db: SharedDatabase,
    db_path: PathBuf,
    mut rx: mpsc::Receiver<Pending>,
    limit: usize,
    redb_bytes: usize,
    progress: Arc<ShardProgress>,
    stats: Arc<StdMutex<WriterStats>>,
) {
    while let Some(first) = rx.recv().await {
        let dequeued = tokio::time::Instant::now();
        let queue_wait = dequeued.saturating_duration_since(first.enqueued);
        // A backlogged entry has already spent part of its batching window in the queue.
        let deadline = first.enqueued + WRITE_BATCH_WAIT;
        let mut batch = vec![first];
        while batch.len() < WRITE_BATCH_ITEMS {
            let room = WRITE_BATCH_ITEMS - batch.len();
            let received = tokio::time::timeout_at(deadline, rx.recv_many(&mut batch, room)).await;
            if !matches!(received, Ok(1..)) {
                break;
            }
        }
        let db = db.clone();
        let path = db_path.clone();
        let progress = progress.clone();
        let stats = stats.clone();
        let ready = tokio::time::Instant::now();
        let task = tokio::task::spawn_blocking(move || {
            let started = tokio::time::Instant::now();
            let high = batch.iter().map(|item| item.version.0).max().unwrap_or(0);
            let result =
                commit_with_recovery(&db, &path, redb_bytes, || commit_shared(&db, &batch, limit));
            let elapsed = started.elapsed();
            // Advance before releasing any queued version, including on I/O
            // failure where the durability of a transaction can be uncertain.
            progress.high.fetch_max(high, Ordering::Release);
            match &result {
                Ok((_, bytes)) => progress.committed_bytes.store(*bytes, Ordering::Release),
                Err(error) => tracing::error!(%error, "cache commit failed"),
            }
            let statuses = match result {
                Ok((statuses, _)) => statuses,
                Err(error) => vec![Commit::Failed(classify_failure(&error)); batch.len()],
            };
            {
                let mut totals = stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                totals.batches += 1;
                totals.oldest_queue_wait_us += queue_wait.as_micros() as u64;
                totals.batch_wait_us += (ready - dequeued).as_micros() as u64;
                totals.blocking_wait_us += (started - ready).as_micros() as u64;
                totals.commit_us += elapsed.as_micros() as u64;
                for status in &statuses {
                    match status {
                        Commit::Committed => totals.committed += 1,
                        Commit::Stale => totals.stale += 1,
                        Commit::NotRetained => totals.not_retained += 1,
                        Commit::Rejected => totals.rejected += 1,
                        Commit::Failed(_) => totals.failed += 1,
                    }
                }
            }
            for (item, status) in batch.into_iter().zip(statuses) {
                let _ = item.ack.send(status);
            }
        });
        if let Err(e) = task.await {
            tracing::error!(error=%e,"cache writer task failed");
        }
    }
}

fn commit_shared(
    db: &SharedDatabase,
    batch: &[Pending],
    limit: usize,
) -> Result<(Vec<Commit>, u64)> {
    let database = db.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    // A previous reopen can itself fail while the disk is still full.
    let database = database.as_ref().ok_or(redb::Error::PreviousIo)?;
    Ok(commit(database, batch, limit)?)
}

fn commit_with_recovery<T>(
    db: &SharedDatabase,
    path: &std::path::Path,
    redb_bytes: usize,
    mut operation: impl FnMut() -> Result<T>,
) -> Result<T> {
    retry_commit(&mut operation).or_else(|error| {
        if !previous_io(&error) {
            return Err(error);
        }
        reopen_database(db, path, redb_bytes)?;
        operation()
    })
}

fn reopen_database(db: &SharedDatabase, path: &std::path::Path, redb_bytes: usize) -> Result<()> {
    let mut database = db
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(old) = database.take()
        && let Err(error) = old.close()
    {
        tracing::warn!(error=%error, "closing failed cache database");
    }
    match Database::builder().set_cache_size(redb_bytes).open(path) {
        Ok(reopened) => {
            *database = Some(reopened);
            Ok(())
        }
        Err(error) => {
            tracing::error!(error=%error, "cache database reopen failed");
            Err(redb::Error::from(error).into())
        }
    }
}

fn previous_io(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<redb::Error>(),
            Some(redb::Error::PreviousIo)
        )
    })
}

fn retry_commit<T>(mut operation: impl FnMut() -> Result<T>) -> Result<T> {
    let mut last_error = None;
    for attempt in 0..3 {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) if attempt < 2 && retryable(&error) => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(10 * (attempt + 1)));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("cache retry exhausted")))
}

fn retryable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let io = cause.downcast_ref::<std::io::Error>().or_else(|| {
            match cause.downcast_ref::<redb::Error>() {
                Some(redb::Error::Io(io)) => Some(io),
                _ => None,
            }
        });
        io.is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut
            )
        })
    })
}

fn classify_failure(error: &anyhow::Error) -> CacheFailure {
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return if io.kind() == std::io::ErrorKind::StorageFull {
                CacheFailure::DiskFull
            } else {
                CacheFailure::Io
            };
        }
        if let Some(redb::Error::Io(io)) = cause.downcast_ref::<redb::Error>() {
            return if io.kind() == std::io::ErrorKind::StorageFull {
                CacheFailure::DiskFull
            } else {
                CacheFailure::Io
            };
        }
    }
    CacheFailure::Database
}

fn prune(
    table: &mut redb::Table<'_, &str, &[u8]>,
    expiry: &mut redb::Table<'_, (u64, &str), u64>,
    mut total: u64,
    limit: usize,
) -> Result<u64, redb::Error> {
    let now = now();
    loop {
        let Some((expiry_key, size)) = expiry.first()? else {
            break;
        };
        let (expires, name) = expiry_key.value();
        if total <= limit as u64 && expires > now {
            break;
        }
        let oldest = (expires, name.to_owned());
        let entry_size = size.value();
        drop(expiry_key);
        drop(size);
        expiry.remove((oldest.0, oldest.1.as_str()))?;
        table.remove(oldest.1.as_str())?;
        total = total.saturating_sub(entry_size);
    }
    Ok(total)
}

// Normalize redb's transaction, table and commit errors before classifying I/O failures.
fn commit(
    db: &Database,
    batch: &[Pending],
    limit: usize,
) -> Result<(Vec<Commit>, u64), redb::Error> {
    let txn = db.begin_write()?;
    let mut statuses = vec![Commit::Rejected; batch.len()];
    // Opening or migrating a shard initializes its metadata before any writes.
    let mut metadata = txn.open_table(META)?;
    let previous_total = metadata.get(META_BYTES)?.map_or(0, |value| value.value());
    let mut total = previous_total;
    {
        let mut table = txn.open_table(ROWS)?;
        let mut expiry = txn.open_table(EXPIRY)?;
        // Check the durable version once per key. An accepted revision can be
        // superseded in this batch, but a rejected one must not displace it.
        let mut winners =
            HashMap::<&str, (usize, u64, Option<(u64, u64)>)>::with_capacity(batch.len());
        for (i, item) in batch.iter().enumerate() {
            let Some(entry) = Entry::parse(&item.data.bytes) else {
                continue;
            };
            if item.data.bytes.len().saturating_add(item.key.len()) > limit {
                continue;
            }
            let key = item.key.as_str();
            let previous_index = if let Some(&(previous, _, index)) = winners.get(key) {
                if batch[previous].version >= item.version {
                    statuses[i] = Commit::Stale;
                    continue;
                }
                statuses[previous] = Commit::NotRetained;
                index
            } else if let Some(old) = table.get(key)?
                && let Some(v) = Entry::parse(old.value())
            {
                if (v.generation, v.revision) >= item.version {
                    statuses[i] = Commit::Stale;
                    continue;
                }
                let size = (old.value().len() + key.len()) as u64;
                total = total.saturating_sub(size);
                Some((v.expires_at, size))
            } else {
                None
            };
            winners.insert(key, (i, entry.expires_at, previous_index));
            statuses[i] = Commit::Committed;
        }
        for (&key, &(i, expires_at, previous_index)) in &winners {
            let bytes = batch[i].data.bytes.as_slice();
            let size = (bytes.len() + key.len()) as u64;
            table.insert(key, bytes)?;
            if previous_index != Some((expires_at, size)) {
                if let Some((old_expiry, _)) = previous_index
                    && old_expiry != expires_at
                {
                    expiry.remove((old_expiry, key))?;
                }
                expiry.insert((expires_at, key), size)?;
            }
            total += size;
        }
        let before_prune = total;
        total = prune(&mut table, &mut expiry, total, limit)?;
        if total < before_prune {
            for (key, (i, _, _)) in winners {
                if table.get(key)?.is_none() {
                    statuses[i] = Commit::NotRetained;
                }
            }
        }
    }
    let high = metadata
        .get(META_GENERATION)?
        .map_or(0, |value| value.value());
    let next = batch
        .iter()
        .map(|item| item.version.0)
        .max()
        .unwrap_or(high);
    if next > high {
        metadata.insert(META_GENERATION, next)?;
    }
    if total != previous_total {
        metadata.insert(META_BYTES, total)?;
    }
    drop(metadata);
    txn.commit()?;
    Ok((statuses, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use redb::ReadableTableMetadata;

    fn queued(key: &str, snapshot: &Snapshot, queue: &Arc<Semaphore>) -> Result<Pending> {
        let bytes = encode(snapshot, usize::MAX)?;
        let permit = queue.clone().try_acquire_many_owned(bytes.len() as u32)?;
        let (ack, _) = oneshot::channel();
        Ok(Pending {
            enqueued: tokio::time::Instant::now(),
            key: key.to_owned(),
            version: snapshot.version(),
            data: Arc::new(Encoded {
                bytes,
                _permit: permit,
            }),
            _slot: Arc::default(),
            ack,
        })
    }

    #[test]
    fn encoding_keeps_the_smaller_body_and_reads_legacy_lz4() -> Result<()> {
        let mut snapshot = Snapshot {
            expires_at: now() + 600,
            ..Default::default()
        };
        let bytes = encode(&snapshot, 0)?;
        let entry = Entry::parse(&bytes).ok_or_else(|| anyhow::anyhow!("missing entry"))?;
        assert!(!entry.compressed);
        let legacy_body = lz4_flex::compress(entry.body);
        let legacy = Entry {
            body: &legacy_body,
            compressed: true,
            ..entry
        };
        let legacy_bytes = postcard::to_allocvec(&legacy)?;
        assert_eq!(
            Entry::parse(&legacy_bytes).and_then(Entry::decode).as_ref(),
            Some(&snapshot)
        );

        snapshot.missing.push("retry".into());
        snapshot.records.push(Record {
            content: "x".repeat(4096),
            ..Default::default()
        });
        let bytes = encode(&snapshot, 0)?;
        let entry = Entry::parse(&bytes).ok_or_else(|| anyhow::anyhow!("missing entry"))?;
        assert!(entry.compressed);
        assert_eq!(entry.decode(), Some(snapshot));
        Ok(())
    }

    #[test]
    fn tagged_snapshots_keep_the_old_body_and_ignore_bad_extensions() -> Result<()> {
        let tags = MediaTags::from_bits((1 << 63) | (1 << 1)).expect("4K mask");
        for missing in [vec![], vec!["retry".into()]] {
            let snapshot = Snapshot {
                expires_at: now() + 600,
                records: vec![Record {
                    title: "release".into(),
                    links: vec![
                        pansou_core::Link {
                            media_tags: tags,
                            ..Default::default()
                        },
                        pansou_core::Link::default(),
                    ],
                    ..Default::default()
                }],
                missing,
                ..Default::default()
            };
            let bytes = encode(&snapshot, usize::MAX)?;
            let entry = Entry::parse(&bytes).expect("tagged encoding");
            assert_eq!(
                entry.encoding,
                if snapshot.missing.is_empty() { 5 } else { 6 }
            );
            assert_eq!(
                Entry::parse(&bytes).and_then(Entry::decode),
                Some(snapshot.clone())
            );
            let mut untagged = snapshot.clone();
            untagged.records[0].links[0].media_tags = MediaTags::default();
            let legacy = encode(&untagged, 0)?;
            assert_eq!(
                Entry::parse(&legacy).and_then(Entry::decode),
                Some(untagged.clone())
            );
            for body in [&entry.body[..entry.len - 1], &entry.body[..entry.len - 8]] {
                let broken = Entry {
                    len: body.len(),
                    body,
                    ..entry
                };
                assert_eq!(broken.decode(), Some(untagged.clone()));
            }
        }
        Ok(())
    }

    #[test]
    fn retry_recovers_transient_io_and_classifies_disk_full() -> Result<()> {
        let mut attempts = 0;
        let value = retry_commit(|| {
            attempts += 1;
            if attempts < 3 {
                return Err(
                    redb::Error::Io(std::io::Error::from(std::io::ErrorKind::Interrupted)).into(),
                );
            }
            Ok(7)
        });
        assert_eq!(value?, 7);
        assert_eq!(attempts, 3);
        let error: anyhow::Error =
            redb::Error::Io(std::io::Error::from(std::io::ErrorKind::StorageFull)).into();
        assert_eq!(classify_failure(&error), CacheFailure::DiskFull);
        assert!(!retryable(&error));
        Ok::<(), anyhow::Error>(())
    }

    #[test]
    fn previous_io_reopens_database_and_retries_batch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("search.redb");
        let database = Database::builder()
            .set_cache_size(REDB_CACHE_BYTES)
            .create(&path)?;
        let shared = Arc::new(RwLock::new(Some(database)));
        let mut attempts = 0;
        let result = commit_with_recovery(&shared, &path, REDB_CACHE_BYTES, || {
            attempts += 1;
            if attempts == 1 {
                return Err(redb::Error::PreviousIo.into());
            }
            Ok(7)
        });
        assert_eq!(result?, 7);
        assert_eq!(attempts, 2);
        let database = shared
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reopened = database
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("database unavailable"))?;
        let _ = reopened.begin_read()?;
        Ok(())
    }

    #[tokio::test]
    async fn commit_batch_orders_versions_and_rejects_oversize_entry() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            cache: Some(dir.path().to_owned()),
            cache_shards: 1,
            cache_bytes: usize::MAX,
            compress_at: usize::MAX,
            ..Config::from_env()
        };
        let store = Store::open(&config)?;
        let old = Snapshot {
            generation: 9,
            revision: 1,
            expires_at: now() + 600,
            records: vec![Record {
                title: "old".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let new = Snapshot {
            revision: 2,
            records: vec![Record {
                title: "new".into(),
                ..Default::default()
            }],
            ..old.clone()
        };
        let oversized = Snapshot {
            generation: 10,
            records: vec![Record {
                title: "x".repeat(4096),
                ..Default::default()
            }],
            ..old.clone()
        };
        let earlier = queued("ordered", &old, &store.queue)?;
        let first = queued("ordered", &new, &store.queue)?;
        let second = queued("ordered", &old, &store.queue)?;
        let third = queued("too-large", &oversized, &store.queue)?;
        let maximum = first.data.bytes.len() + first.key.len();
        let (statuses, total) = commit_shared(
            &store.shards[0].db,
            &[earlier, first, second, third],
            maximum,
        )?;
        assert_eq!(total, maximum as u64);
        assert_eq!(
            statuses,
            [
                Commit::NotRetained,
                Commit::Committed,
                Commit::Stale,
                Commit::Rejected
            ]
        );
        store.shutdown().await?;
        let store = Store::open(&config)?;
        assert_eq!(store.get("ordered").await?.as_deref(), Some(&new));
        assert!(store.get("too-large").await?.is_none());
        store.shutdown().await
    }

    #[tokio::test]
    async fn batch_budget_reports_evicted_entry_as_not_retained() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            cache: Some(dir.path().to_owned()),
            cache_shards: 1,
            cache_bytes: usize::MAX,
            compress_at: usize::MAX,
            ..Config::from_env()
        };
        let store = Store::open(&config)?;
        let pending = ["a", "b", "c"]
            .into_iter()
            .enumerate()
            .map(|(index, key)| {
                queued(
                    key,
                    &Snapshot {
                        generation: index as u64 + 1,
                        revision: 1,
                        expires_at: now() + 600,
                        records: vec![Record {
                            title: "same-size".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    &store.queue,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        let one_entry = pending[0].data.bytes.len() + pending[0].key.len();
        let limit = one_entry * 2;
        let (statuses, total) = commit_shared(&store.shards[0].db, &pending, limit)?;
        assert_eq!(total, limit as u64);
        assert_eq!(
            statuses,
            [Commit::NotRetained, Commit::Committed, Commit::Committed]
        );
        store.shutdown().await?;
        let store = Store::open(&config)?;
        assert!(store.get("a").await?.is_none());
        assert!(store.get("b").await?.is_some());
        assert!(store.get("c").await?.is_some());
        store.shutdown().await
    }
    #[tokio::test]
    async fn updates_keep_expiration_index_and_logical_size_consistent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            cache: Some(dir.path().to_owned()),
            cache_shards: 1,
            compress_at: usize::MAX,
            ..Config::from_env()
        };
        let store = Store::open(&config)?;
        let shard = &store.shards[0];
        let mut snapshot = Snapshot {
            generation: 9,
            expires_at: now() + 600,
            records: vec![Record {
                title: "old".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let initial_expiry = snapshot.expires_at;
        let mut sizes = Vec::new();
        for (revision, title, expires_at) in [
            (1, "old", initial_expiry),
            (2, "new", initial_expiry),
            (3, "larger title", initial_expiry),
            (4, "larger title", initial_expiry + 30),
        ] {
            snapshot.revision = revision;
            snapshot.records[0].title = title.into();
            snapshot.expires_at = expires_at;
            let item = queued("key", &snapshot, &store.queue)?;
            let size = (item.data.bytes.len() + item.key.len()) as u64;
            sizes.push(size);
            let (statuses, total) = commit_shared(&shard.db, &[item], config.cache_bytes)?;
            assert_eq!(statuses, [Commit::Committed]);
            assert_eq!(total, size);
            let db = shard
                .db
                .read()
                .map_err(|_| anyhow::anyhow!("shard lock poisoned"))?;
            let read = db
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("missing shard database"))?
                .begin_read()?;
            let index = read.open_table(EXPIRY)?;
            assert_eq!(index.len()?, 1);
            assert_eq!(
                index.get((expires_at, "key"))?.map(|v| v.value()),
                Some(size)
            );
        }
        assert_eq!(sizes[0], sizes[1]);
        assert!(sizes[2] > sizes[1]);
        store.shutdown().await?;
        let reopened = Store::open(&config)?;
        assert_eq!(reopened.usage().redb_logical_bytes, sizes[3]);
        assert_eq!(reopened.get("key").await?.as_deref(), Some(&snapshot));
        reopened.shutdown().await
    }

    #[tokio::test]
    async fn session_changes_replace_one_l1_entry_without_persisting_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            cache: Some(dir.path().to_owned()),
            cache_shards: 1,
            ..Config::with_workers(1)
        };
        let store = Store::open(&config)?;
        let key = "plugin-query";
        let first = [1; 16];
        let second = [2; 16];
        for session in [first, second] {
            let snapshot = Arc::new(Snapshot {
                generation: store.next_generation(),
                expires_at: now() + 600,
                ..Default::default()
            });
            store
                .put_session(key.into(), session, snapshot.clone())
                .await;
            assert!(store.snapshot_ref(key, &snapshot).await.is_none());
            assert_eq!(store.get_l1_for(key, Some(session)).await, Some(snapshot));
            assert!(store.get_l1(key).await.is_none());
            assert!(store.get(key).await?.is_none());
        }
        assert!(store.get_l1_for(key, Some(first)).await.is_none());
        store.l1.run_pending_tasks().await;
        assert_eq!(store.l1.entry_count(), 1);
        store.shutdown().await?;

        let reopened = Store::open(&config)?;
        assert_eq!(reopened.usage().redb_logical_bytes, 0);
        assert!(reopened.get_l1_for(key, Some(second)).await.is_none());
        reopened.shutdown().await
    }

    #[tokio::test]
    async fn durable_and_ordered() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            cache: Some(dir.path().to_owned()),
            compress_at: 1,
            ..Config::from_env()
        };
        let store = Store::open(&config)?;
        let snapshot = Arc::new(Snapshot {
            generation: 5,
            revision: 2,
            records: vec![Record {
                title: "test".repeat(50),
                links: vec![pansou_core::Link {
                    media_tags: MediaTags::from_bits((1 << 63) | 2).expect("4K mask"),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            expires_at: now() + 600,
            ..Default::default()
        });
        let Write::Queued(ack) = store.put("k".into(), snapshot.clone()).await? else {
            panic!("queue")
        };
        assert_eq!(ack.await?, Commit::Committed);
        let stats = store.usage().writer;
        assert_eq!(stats.batches, 1);
        assert_eq!(stats.committed, 1);
        assert_eq!(stats.failed, 0);
        let committed = store.usage().redb_logical_bytes;
        assert_eq!(committed, (encode(&snapshot, 1)?.len() + 1) as u64);
        let old = Arc::new(Snapshot {
            revision: 1,
            ..(*snapshot).clone()
        });
        assert!(matches!(
            store.put("k".into(), old.clone()).await?,
            Write::Stale
        ));
        let full = store
            .queue
            .try_acquire_many(config.budget.queue_bytes as u32)?;
        assert!(matches!(
            store.put("x".into(), snapshot.clone()).await?,
            Write::L1Only
        ));
        assert_eq!(store.get("x").await?, Some(snapshot.clone()));
        assert_eq!(store.usage().dropped_writes, 1);
        assert_eq!(store.usage().queue_bytes, config.budget.queue_bytes);
        drop(full);
        store.shutdown().await?;
        let store = Store::open(&config)?;
        assert_eq!(store.usage().redb_logical_bytes, committed);
        assert!(store.next_generation() > 5);
        assert!(matches!(store.put("k".into(), old).await?, Write::Stale));
        assert_eq!(store.get("k").await?, Some(snapshot));
        assert!(store.get_l1_for("k", Some([1; 16])).await.is_none());
        assert!(store.get("x").await?.is_none());
        store.shutdown().await
    }

    #[derive(Debug)]
    struct FaultFile {
        inner: redb::backends::FileBackend,
        full: Arc<std::sync::atomic::AtomicBool>,
    }

    impl redb::StorageBackend for FaultFile {
        fn len(&self) -> Result<u64, redb::BackendError> {
            self.inner.len()
        }
        fn set_len(&self, len: u64) -> Result<(), redb::BackendError> {
            self.inner.set_len(len)
        }
        fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), redb::BackendError> {
            self.inner.read(offset, out)
        }
        fn sync_data(&self) -> Result<(), redb::BackendError> {
            self.inner.sync_data()
        }
        fn write(&self, offset: u64, data: &[u8]) -> Result<(), redb::BackendError> {
            if self.full.load(Ordering::Acquire) {
                return Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
            }
            self.inner.write(offset, data)
        }
    }

    #[tokio::test]
    async fn writer_reports_disk_full_then_accepts_a_recovery_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            cache: Some(dir.path().to_owned()),
            cache_shards: 1,
            cache_bytes: usize::MAX,
            compress_at: usize::MAX,
            ..Config::from_env()
        };
        let store = Store::open(&config)?;
        let path = dir.path().join("search.redb");
        let full = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let db = &store.shards[0].db;
            let mut handle = db
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(old) = handle.take() {
                old.close()?;
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?;
            *handle = Some(
                Database::builder()
                    .set_cache_size(REDB_CACHE_BYTES)
                    .create_with_backend(FaultFile {
                        inner: redb::backends::FileBackend::new(file),
                        full: full.clone(),
                    })?,
            );
        }
        let expires_at = now() + 600;
        let make_snapshot = |revision, title: &str| {
            Arc::new(Snapshot {
                generation: 1,
                revision,
                expires_at,
                records: vec![Record {
                    title: title.into(),
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
        full.store(true, Ordering::Release);
        let first = store
            .put("fault-injection".into(), make_snapshot(1, "failed"))
            .await?;
        let Write::Queued(first) = first else {
            anyhow::bail!("the first write was not queued")
        };
        assert_eq!(first.await?, Commit::Failed(CacheFailure::DiskFull));
        assert_eq!(store.usage().redb_logical_bytes, 0);
        assert_eq!(store.usage().writer.failed, 1);

        full.store(false, Ordering::Release);
        let second = store
            .put("fault-injection".into(), make_snapshot(2, "recovered"))
            .await?;
        let Write::Queued(second) = second else {
            anyhow::bail!("the recovery write was not queued")
        };
        assert_eq!(second.await?, Commit::Committed);
        assert!(store.usage().redb_logical_bytes > 0);
        assert_eq!(store.usage().writer.committed, 1);
        assert_eq!(store.usage().writer.failed, 1);
        store.shutdown().await?;

        let store = Store::open(&config)?;
        assert_eq!(
            store.get("fault-injection").await?.as_deref(),
            Some(make_snapshot(2, "recovered").as_ref())
        );
        store.shutdown().await
    }

    #[tokio::test]
    async fn disk_budget_evicts_oldest_entries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = Config {
            cache: Some(dir.path().to_owned()),
            cache_shards: 1,
            cache_bytes: 1500,
            compress_at: usize::MAX,
            ..Config::from_env()
        };
        let store = Store::open(&config)?;
        for (generation, key) in [(1, "a"), (2, "b"), (3, "c")] {
            let snapshot = Arc::new(Snapshot {
                generation,
                revision: 1,
                expires_at: now() + 600,
                records: vec![Record {
                    title: (key.to_owned() + &"x".repeat(650)),
                    ..Default::default()
                }],
                ..Default::default()
            });
            let Write::Queued(ack) = store.put(key.into(), snapshot).await? else {
                anyhow::bail!("write was not queued")
            };
            assert_eq!(ack.await?, Commit::Committed);
        }
        store.shutdown().await?;
        let store = Store::open(&config)?;
        assert!(store.get("a").await?.is_none());
        assert!(store.get("b").await?.is_some());
        assert!(store.get("c").await?.is_some());
        store.shutdown().await
    }
}
