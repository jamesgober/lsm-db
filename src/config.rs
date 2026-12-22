//! Engine configuration.
//!
//! [`LsmConfig`] is the Tier-2 tuning surface. The Tier-1 entry point
//! [`Lsm::open`](crate::Lsm::open) uses [`LsmConfig::default`], so most callers
//! never name this type. Reach for it when the default write-buffer size does
//! not suit the workload. [`BlockCache`] is a block cache several engines can
//! share, so a process with many stores bounds their cached blocks with one
//! number.

use std::sync::Arc;

/// Default memtable capacity: 4 MiB of live key and value bytes.
///
/// Chosen as a balance for the foundation release — small enough that flushes
/// stay cheap and predictable, large enough that bulk loads do not flush on
/// every handful of writes. Tune with [`LsmConfig::memtable_capacity`].
pub const DEFAULT_MEMTABLE_CAPACITY: usize = 4 * 1024 * 1024;

/// Default number of on-disk runs that triggers a background compaction.
///
/// Each flush adds a run, and every point read may have to consult each run, so
/// the run count bounds read amplification. When it reaches this many, the
/// background compactor merges the runs into one. Tune with
/// [`LsmConfig::compaction_trigger`].
pub const DEFAULT_COMPACTION_TRIGGER: usize = 4;

/// Default block-cache capacity: 8 MiB of decoded data blocks.
///
/// The cache holds recently-read run blocks so a repeat point lookup over a hot
/// working set returns with no I/O, checksum, or parse. Set to `0` to disable
/// it. Tune with [`LsmConfig::block_cache_capacity`].
pub const DEFAULT_BLOCK_CACHE_CAPACITY: usize = 8 * 1024 * 1024;

/// Default share of a value file's bytes that no run points to any more, in
/// percent, at which a compaction rewrites the file's live values (50).
/// Since 1.13.
///
/// See [`LsmConfig::value_file_rewrite`].
pub const DEFAULT_VALUE_FILE_REWRITE: u8 = 50;

/// Tuning parameters for an [`Lsm`](crate::Lsm) engine.
///
/// Construct with [`LsmConfig::new`] (or [`LsmConfig::default`]) and refine with
/// the chained setters, then pass to [`Lsm::open_with`](crate::Lsm::open_with).
///
/// # Examples
///
/// ```
/// use lsm_db::LsmConfig;
///
/// // A 64 KiB write buffer — flushes often, keeps resident memory tiny.
/// let config = LsmConfig::new().memtable_capacity(64 * 1024);
/// assert_eq!(config.memtable_capacity_bytes(), 64 * 1024);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsmConfig {
    memtable_capacity: usize,
    compaction_trigger: usize,
    block_cache_capacity: usize,
    /// A cache shared with other engines, used instead of one of
    /// `block_cache_capacity` bytes.
    shared_cache: Option<BlockCache>,
    /// Runs' block indexes are read through the block cache in partitions.
    cache_index: bool,
    /// Removed files are overwritten with zeros before they are unlinked.
    secure_delete: bool,
    /// Values at least this long go to value files; `None`: values stay in
    /// the runs.
    value_separation: Option<usize>,
    /// The garbage share, in percent, at which a value file is rewritten.
    value_file_rewrite: u8,
    /// The bytes per second background compaction writes at most; 0: as
    /// fast as it can.
    compaction_rate: u64,
}

/// A block cache that several engines share.
///
/// By default each [`Lsm`](crate::Lsm) builds a block cache of its own, of
/// [`LsmConfig::block_cache_capacity`] bytes, so a process with many stores
/// holds one cache per store. Build one `BlockCache` and pass it to each
/// store's [`LsmConfig::block_cache`] instead, and the stores' cached blocks
/// together stay within its capacity: a busy store takes the room an idle one
/// leaves. Run ids are unique in the process, so stores never read each
/// other's blocks, and a store's blocks leave the cache when it closes.
///
/// The handle is cheap to clone; clones are the same cache. Two handles are
/// equal when they are the same cache.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use lsm_db::{BlockCache, Lsm, LsmConfig};
///
/// let cache = BlockCache::new(32 * 1024 * 1024);
/// let (a, b) = (tempfile::tempdir()?, tempfile::tempdir()?);
/// let accounts = Lsm::open_with(a.path(), LsmConfig::new().block_cache(&cache))?;
/// let content = Lsm::open_with(b.path(), LsmConfig::new().block_cache(&cache))?;
/// accounts.put(b"k", b"v")?;
/// content.put(b"k", b"w")?;
/// assert_eq!(cache.capacity(), 32 * 1024 * 1024);
/// assert!(cache.bytes() <= cache.capacity());
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct BlockCache {
    inner: Arc<crate::cache::BlockCache>,
}

impl BlockCache {
    /// A cache holding at most `capacity_bytes` of decoded blocks, each
    /// charged the memory its decoded form holds. `0` makes a cache that
    /// holds nothing.
    #[must_use]
    pub fn new(capacity_bytes: usize) -> Self {
        BlockCache {
            inner: crate::cache::BlockCache::new_shared(capacity_bytes),
        }
    }

    /// The capacity, in bytes.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    /// The bytes the cached blocks are charged now, over every store using
    /// the cache; never above [`capacity`](Self::capacity). Takes each of the
    /// cache's shard locks in turn.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.inner.usage().0
    }

    /// The blocks cached now, over every store using the cache.
    #[must_use]
    pub fn blocks(&self) -> usize {
        self.inner.usage().1
    }

    pub(crate) fn inner(&self) -> &Arc<crate::cache::BlockCache> {
        &self.inner
    }
}

impl std::fmt::Debug for BlockCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockCache")
            .field("capacity", &self.capacity())
            .finish_non_exhaustive()
    }
}

impl PartialEq for BlockCache {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Eq for BlockCache {}

impl LsmConfig {
    /// Start from the default configuration.
    ///
    /// Equivalent to [`LsmConfig::default`]; provided so configuration reads as
    /// a builder chain.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// let config = LsmConfig::new();
    /// assert_eq!(config, LsmConfig::default());
    /// ```
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the memtable capacity, in bytes of live key and value data.
    ///
    /// When the in-memory write buffer reaches this size, the next write
    /// triggers a flush to disk. A capacity of `0` flushes after every write,
    /// which is useful in tests but rarely otherwise.
    ///
    /// The figure counts key and value bytes only, not per-entry bookkeeping, so
    /// peak resident memory is somewhat higher than the configured number.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// let config = LsmConfig::new().memtable_capacity(1 << 20); // 1 MiB
    /// assert_eq!(config.memtable_capacity_bytes(), 1 << 20);
    /// ```
    #[inline]
    #[must_use]
    pub fn memtable_capacity(mut self, bytes: usize) -> Self {
        self.memtable_capacity = bytes;
        self
    }

    /// The configured memtable capacity, in bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// assert_eq!(
    ///     LsmConfig::default().memtable_capacity_bytes(),
    ///     lsm_db::DEFAULT_MEMTABLE_CAPACITY,
    /// );
    /// ```
    #[inline]
    #[must_use]
    pub fn memtable_capacity_bytes(&self) -> usize {
        self.memtable_capacity
    }

    /// Set the number of on-disk runs that triggers a background compaction.
    ///
    /// Reads may consult every run, so this bounds read amplification: the
    /// engine keeps at most roughly this many runs before merging them into one
    /// in the background. Smaller values keep reads fast at the cost of more
    /// compaction work; larger values do the reverse. Values below `2` are
    /// treated as `2`, since merging a single run is pointless.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// let config = LsmConfig::new().compaction_trigger(8);
    /// assert_eq!(config.compaction_trigger_runs(), 8);
    /// ```
    #[inline]
    #[must_use]
    pub fn compaction_trigger(mut self, runs: usize) -> Self {
        self.compaction_trigger = runs.max(2);
        self
    }

    /// The configured compaction trigger, in number of runs.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// assert_eq!(
    ///     LsmConfig::default().compaction_trigger_runs(),
    ///     lsm_db::DEFAULT_COMPACTION_TRIGGER,
    /// );
    /// ```
    #[inline]
    #[must_use]
    pub fn compaction_trigger_runs(&self) -> usize {
        self.compaction_trigger
    }

    /// Set the block-cache capacity, in bytes of decoded data blocks.
    ///
    /// The cache keeps recently-read run blocks so a repeat point lookup over a
    /// hot working set returns with no I/O, checksum, or parse. Set to `0` to
    /// disable it (every lookup decodes directly). The capacity is approximate —
    /// it is counted in block-sized units — and shared across all of an engine's
    /// runs.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// // A 32 MiB block cache.
    /// let config = LsmConfig::new().block_cache_capacity(32 * 1024 * 1024);
    /// assert_eq!(config.block_cache_capacity_bytes(), 32 * 1024 * 1024);
    /// // Disable the cache.
    /// assert_eq!(LsmConfig::new().block_cache_capacity(0).block_cache_capacity_bytes(), 0);
    /// ```
    ///
    /// A cache named by [`block_cache`](Self::block_cache) before this call
    /// is no longer used: the engine builds a cache of its own.
    #[inline]
    #[must_use]
    pub fn block_cache_capacity(mut self, bytes: usize) -> Self {
        self.block_cache_capacity = bytes;
        self.shared_cache = None;
        self
    }

    /// Use `cache`, shared with other engines, instead of a block cache of
    /// the engine's own. Since 1.10. A later
    /// [`block_cache_capacity`](Self::block_cache_capacity) call builds a
    /// cache of the engine's own again.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::{BlockCache, LsmConfig};
    /// let cache = BlockCache::new(64 << 20);
    /// let config = LsmConfig::new().block_cache(&cache);
    /// assert_eq!(config.block_cache_capacity_bytes(), 64 << 20);
    /// assert_eq!(config.shared_block_cache(), Some(&cache));
    /// ```
    #[inline]
    #[must_use]
    pub fn block_cache(mut self, cache: &BlockCache) -> Self {
        self.shared_cache = Some(cache.clone());
        self
    }

    /// The shared cache [`block_cache`](Self::block_cache) named, if any.
    /// Since 1.10.
    #[inline]
    #[must_use]
    pub fn shared_block_cache(&self) -> Option<&BlockCache> {
        self.shared_cache.as_ref()
    }

    /// The configured block-cache capacity, in bytes: the shared cache's
    /// when [`block_cache`](Self::block_cache) named one.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// assert_eq!(
    ///     LsmConfig::default().block_cache_capacity_bytes(),
    ///     lsm_db::DEFAULT_BLOCK_CACHE_CAPACITY,
    /// );
    /// ```
    #[inline]
    #[must_use]
    pub fn block_cache_capacity_bytes(&self) -> usize {
        match &self.shared_cache {
            Some(cache) => cache.capacity(),
            None => self.block_cache_capacity,
        }
    }

    /// Hold each run's block index in the block cache, in partitions of 64
    /// block handles, instead of whole in memory for the run's life. Since
    /// 1.11; off by default.
    ///
    /// A run's index has one handle (the block's last key, its place, and
    /// its checksum) per 4 KiB data block, so it grows with the data: about
    /// 2 to 3% of the data's size for keys of a few dozen bytes. With this
    /// on, the engine keeps only a top level per run (one entry per
    /// partition, about a 64th of the index) and reads a partition through
    /// the block cache when a lookup or scan needs it, so the cache's
    /// capacity bounds the index too. A partition read from the file is
    /// checked against a checksum taken when the run was opened.
    ///
    /// Cost: a cached lookup takes one more cache lookup; one whose
    /// partition is not cached reads it from the file first (a few KiB).
    /// Partitions are cached on their first read and outlast data blocks in
    /// the cache. With a zero-capacity block cache the setting is ignored
    /// and the index is held whole. The run files do not change.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use lsm_db::{Lsm, LsmConfig};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let db = Lsm::open_with(dir.path(), LsmConfig::new().cache_index(true))?;
    /// db.put(b"k", b"v")?;
    /// db.flush()?;
    /// assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    #[must_use]
    pub const fn cache_index(mut self, on: bool) -> Self {
        self.cache_index = on;
        self
    }

    /// Whether [`cache_index`](Self::cache_index) is on. Since 1.11.
    #[inline]
    #[must_use]
    pub const fn cache_index_enabled(&self) -> bool {
        self.cache_index
    }

    /// Overwrite every file the store removes with zeros, and sync it,
    /// before unlinking it (off by default). Since 1.12.
    ///
    /// It covers the runs a compaction replaces and their filter sidecars,
    /// the output of a flush or compaction that failed, the orphans an open
    /// reclaims, and, with the `durability` feature, the write-ahead log
    /// emptied after each flush. A replaced run is wiped once the last read
    /// using it has finished, off that read's thread: the read's release
    /// wakes the compactor, which wipes it then. A deleted or overwritten
    /// value leaves the disk when a compaction merges the run that held it
    /// ([`Lsm::compact`](crate::Lsm::compact) does so on demand).
    ///
    /// Cost: a compaction writes the bytes of the runs it replaces a second
    /// time (as zeros) and syncs them, so it writes about twice as much.
    /// Reads and the write path are unchanged.
    ///
    /// In a store that separates values ([`value_separation`](Self::value_separation)),
    /// value files are covered too: a compaction rewrites the live values of a
    /// file whose garbage reaches the bound and wipes the old file, and
    /// [`Lsm::compact`](crate::Lsm::compact) rewrites every value file that
    /// holds a deleted or overwritten value, so none is left on disk when it
    /// returns.
    ///
    /// What it cannot reach: a copy-on-write file system, a disk that
    /// remaps blocks (SSD wear levelling), or a snapshot may keep the old
    /// bytes. The manifest is replaced by a rename, and names runs only.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use lsm_db::{Lsm, LsmConfig};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let db = Lsm::open_with(dir.path(), LsmConfig::new().secure_delete(true))?;
    /// db.put(b"k", b"secret")?;
    /// db.flush()?;
    /// db.delete(b"k")?;
    /// db.compact()?; // the run that held "secret" is zeroed and removed
    /// assert_eq!(db.get(b"k")?, None);
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    #[must_use]
    pub const fn secure_delete(mut self, on: bool) -> Self {
        self.secure_delete = on;
        self
    }

    /// Whether [`secure_delete`](Self::secure_delete) is on. Since 1.12.
    #[inline]
    #[must_use]
    pub const fn secure_delete_enabled(&self) -> bool {
        self.secure_delete
    }

    /// Keep each value of at least `min_bytes` in a value file, with a
    /// pointer to it in the run, instead of in the run itself (off by
    /// default). Since 1.13. A `min_bytes` of 0 is taken as 1.
    ///
    /// Compaction rewrites runs, and a value stored in a run is rewritten
    /// with it each time, so a large value can be written to disk many times
    /// over. A separated value is written once at the flush (or the first
    /// compaction, for a large value already in a run), and compaction moves
    /// only its 20-byte pointer. Reading a separated value costs one more
    /// read: the record in the value file, whose checksum and key are
    /// checked.
    ///
    /// A value file is rewritten by the next compaction once the share of
    /// its bytes no run points to any more reaches the
    /// [`value_file_rewrite`](Self::value_file_rewrite) bound (half, by
    /// default), so separated values take at most about twice their live
    /// size on disk.
    ///
    /// **Opting in is one way.** The store's manifest becomes version 2 at
    /// the open that turns this on, and stays so. A later open without the
    /// setting reads every separated value and keeps rewriting value files
    /// as they fill with garbage; new values just stay in the runs. Builds
    /// before 1.13 refuse the store at open, before reading any run: they
    /// report it as [`Error::Corruption`](crate::Error::Corruption) with the
    /// reason "manifest header missing or unrecognised". The fix for that
    /// error is to upgrade, not to restore a backup.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use lsm_db::{Lsm, LsmConfig};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let db = Lsm::open_with(dir.path(), LsmConfig::new().value_separation(8 * 1024))?;
    /// db.put(b"big", vec![7u8; 64 * 1024])?;
    /// db.put(b"small", b"stays in the run")?;
    /// db.flush()?;
    /// assert_eq!(db.value_space().files(), 1);
    /// assert_eq!(db.get(b"big")?, Some(vec![7u8; 64 * 1024]));
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    #[must_use]
    pub const fn value_separation(mut self, min_bytes: usize) -> Self {
        self.value_separation = Some(if min_bytes == 0 { 1 } else { min_bytes });
        self
    }

    /// The [`value_separation`](Self::value_separation) threshold, or `None`
    /// when values stay in the runs. Since 1.13.
    #[inline]
    #[must_use]
    pub const fn value_separation_bytes(&self) -> Option<usize> {
        self.value_separation
    }

    /// The share of a value file's bytes, in percent, that may be garbage
    /// (records no run points to any more) before a compaction rewrites its
    /// live values to a new file; default [`DEFAULT_VALUE_FILE_REWRITE`] (50).
    /// Clamped to 1..=99. Since 1.13.
    ///
    /// At bound `p`, value files take at most `100 / (100 - p)` times the
    /// bytes of the values they hold (twice, at 50), and a rewrite writes at
    /// most `(100 - p) / p` bytes for each byte it frees (one, at 50). A
    /// lower bound trades writes for space; a higher one, space for writes.
    /// Only a store that separates values has value files.
    #[inline]
    #[must_use]
    pub const fn value_file_rewrite(mut self, percent: u8) -> Self {
        self.value_file_rewrite = if percent < 1 {
            1
        } else if percent > 99 {
            99
        } else {
            percent
        };
        self
    }

    /// The [`value_file_rewrite`](Self::value_file_rewrite) bound, in
    /// percent. Since 1.13.
    #[inline]
    #[must_use]
    pub const fn value_file_rewrite_percent(&self) -> u8 {
        self.value_file_rewrite
    }

    /// Pace background compaction to at most `bytes_per_sec` bytes written
    /// per second; `0` (the default) leaves it unpaced. Since 1.15.
    ///
    /// A compaction merges every run into one, so it writes about as much
    /// as the store holds, and with [`secure_delete`](Self::secure_delete)
    /// as much again to wipe the runs it replaced. Unpaced, that burst
    /// competes for the disk with whatever else the process writes and
    /// syncs: a database's commit log, for one. Paced, the compactor sleeps
    /// whenever it is ahead of the rate, so the same bytes are spread over
    /// a longer time. Both the merge's output (runs and value files) and the
    /// compactor's wipes count.
    ///
    /// Pacing gives way rather than let reads degrade: while the store has
    /// twice [`compaction_trigger`](Self::compaction_trigger) runs or more,
    /// the compactor runs unpaced until it is back under. A compaction that
    /// [`Lsm::compact`](crate::Lsm::compact) runs or waits for, one running
    /// when the store closes, and wipes that [`Lsm::flush`](crate::Lsm::flush)
    /// waits for are not paced either: a caller waits on them. Nothing on disk changes; the setting only decides when the
    /// bytes are written. [`Lsm::set_compaction_rate`](crate::Lsm::set_compaction_rate)
    /// changes it while the store runs.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// let config = LsmConfig::new().compaction_rate(32 << 20); // 32 MiB/s
    /// assert_eq!(config.compaction_rate_bytes(), 32 << 20);
    /// assert_eq!(LsmConfig::new().compaction_rate_bytes(), 0);
    /// ```
    #[inline]
    #[must_use]
    pub const fn compaction_rate(mut self, bytes_per_sec: u64) -> Self {
        self.compaction_rate = bytes_per_sec;
        self
    }

    /// The [`compaction_rate`](Self::compaction_rate) in bytes per second;
    /// `0` when compaction is not paced. Since 1.15.
    ///
    /// # Examples
    ///
    /// ```
    /// use lsm_db::LsmConfig;
    /// assert_eq!(LsmConfig::new().compaction_rate(1 << 20).compaction_rate_bytes(), 1 << 20);
    /// ```
    #[inline]
    #[must_use]
    pub const fn compaction_rate_bytes(&self) -> u64 {
        self.compaction_rate
    }
}

impl Default for LsmConfig {
    /// The default configuration: a [`DEFAULT_MEMTABLE_CAPACITY`] write buffer
    /// and a [`DEFAULT_COMPACTION_TRIGGER`] run threshold.
    fn default() -> Self {
        LsmConfig {
            memtable_capacity: DEFAULT_MEMTABLE_CAPACITY,
            compaction_trigger: DEFAULT_COMPACTION_TRIGGER,
            block_cache_capacity: DEFAULT_BLOCK_CACHE_CAPACITY,
            shared_cache: None,
            cache_index: false,
            secure_delete: false,
            value_separation: None,
            value_file_rewrite: DEFAULT_VALUE_FILE_REWRITE,
            compaction_rate: 0,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_default_capacity_is_documented_constant() {
        assert_eq!(
            LsmConfig::default().memtable_capacity_bytes(),
            DEFAULT_MEMTABLE_CAPACITY
        );
    }

    #[test]
    fn test_builder_overrides_capacity() {
        let c = LsmConfig::new().memtable_capacity(123);
        assert_eq!(c.memtable_capacity_bytes(), 123);
    }

    /// The last of `block_cache` and `block_cache_capacity` decides; handles
    /// are equal only when they are the same cache.
    #[test]
    fn test_shared_cache_and_own_capacity_last_call_wins() {
        let cache = BlockCache::new(1 << 20);
        let shared = LsmConfig::new().block_cache_capacity(5).block_cache(&cache);
        assert_eq!(shared.shared_block_cache(), Some(&cache));
        assert_eq!(shared.block_cache_capacity_bytes(), 1 << 20);
        let own = shared.clone().block_cache_capacity(7);
        assert_eq!(own.shared_block_cache(), None);
        assert_eq!(own.block_cache_capacity_bytes(), 7);
        assert_eq!(cache.clone(), cache);
        assert_ne!(BlockCache::new(1 << 20), cache);
        assert_ne!(
            shared,
            LsmConfig::new().block_cache(&BlockCache::new(1 << 20))
        );
        assert_eq!((cache.bytes(), cache.blocks()), (0, 0));
    }

    #[test]
    fn test_new_equals_default() {
        assert_eq!(LsmConfig::new(), LsmConfig::default());
    }

    #[test]
    fn test_default_compaction_trigger_is_documented_constant() {
        assert_eq!(
            LsmConfig::default().compaction_trigger_runs(),
            DEFAULT_COMPACTION_TRIGGER
        );
    }

    #[test]
    fn test_compaction_trigger_override() {
        assert_eq!(
            LsmConfig::new()
                .compaction_trigger(8)
                .compaction_trigger_runs(),
            8
        );
    }

    #[test]
    fn test_compaction_trigger_clamped_to_two() {
        assert_eq!(
            LsmConfig::new()
                .compaction_trigger(0)
                .compaction_trigger_runs(),
            2
        );
        assert_eq!(
            LsmConfig::new()
                .compaction_trigger(1)
                .compaction_trigger_runs(),
            2
        );
    }
}
