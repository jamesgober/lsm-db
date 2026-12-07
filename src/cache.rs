//! A shared cache of decoded data blocks.
//!
//! A point lookup that reaches a run decodes one data block: a positioned read,
//! a CRC32C check, and a parse. When the same blocks are read repeatedly — a hot
//! working set over a stable run — that work is pure waste. The [`BlockCache`]
//! keeps recently-read decoded blocks so a repeat lookup returns an
//! [`Arc`]-shared block with no I/O, no checksum, and no parse.
//!
//! The cache is sharded to cut lock contention between reader threads, and each
//! shard uses **CLOCK** (second-chance) eviction (the classic O(1) buffer-pool
//! policy) to approximate LRU without a per-access linked-list write.
//!
//! Capacity is counted in bytes: each block is charged the memory its decoded
//! form holds (its keys and values plus a fixed cost per entry), and a shard
//! evicts until its blocks fit its share of the capacity. A block larger than
//! a quarter of a shard is not cached at all, so one large value cannot push
//! out a shard's whole working set. A capacity of zero disables the cache, and
//! every lookup decodes directly.
//!
//! Point lookups and the first block a scan reads from each run populate the
//! cache. The rest of a scan, and compaction, read each block once and would
//! only pollute it, so they bypass it.
//!
//! With [`LsmConfig::cache_index`](crate::LsmConfig::cache_index), the
//! runs' block indexes are held here too, in partitions of
//! [`INDEX_PARTITION`](crate::sstable::INDEX_PARTITION) handles: a partition
//! is cached on its first read (not its second, as a data block is) and
//! survives more sweeps of the eviction hand than a data block does, so
//! the data blocks a long walk reads go first.
//!
//! An engine builds a cache of its own unless its configuration names a
//! [`crate::BlockCache`] to share with other engines. Run ids are unique in the
//! process, so engines sharing a cache never share a key; a run dropped from
//! a shared cache's engine takes its blocks with it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use crate::record::Record;
use crate::sstable::BlockHandle;

/// A decoded data block: its entries in ascending key order.
pub(crate) type DecodedBlock = Vec<(Vec<u8>, Record)>;

/// Most shards. A small power of two keeps the shard-select mask cheap while
/// spreading contention across reader threads.
const MAX_SHARDS: usize = 16;

/// Capacity per remembered first miss: the admission window holds about as
/// many blocks as the shard could cache.
const ADMIT_BYTES_PER_KEY: usize = 4 * 1024;

/// Fewest first misses a shard remembers.
const MIN_ADMIT_WINDOW: usize = 16;

/// Smallest share of the capacity a shard gets: a small cache has fewer
/// shards rather than shards too small to hold a block.
const MIN_SHARD_BYTES: usize = 256 * 1024;

/// The memory a decoded entry holds besides its key and value bytes: the
/// entry itself in the block's vector and the two heap allocations, rounded
/// up for the allocator's own overhead.
const ENTRY_OVERHEAD: usize = std::mem::size_of::<(Vec<u8>, Record)>() + 32;

/// The memory a decoded block holds, as the cache charges it.
pub(crate) fn charge_of(block: &DecodedBlock) -> usize {
    block
        .iter()
        .fold(std::mem::size_of::<DecodedBlock>(), |sum, (key, record)| {
            sum + ENTRY_OVERHEAD + key.len() + record.value_len()
        })
}

/// A partition of a run's block index: the handles of up to
/// [`INDEX_PARTITION`](crate::sstable::INDEX_PARTITION) consecutive blocks.
pub(crate) type IndexPart = Vec<BlockHandle>;

/// The memory a cached index partition holds, as the cache charges it: its
/// handles, and each handle's key with 16 bytes for the allocator.
pub(crate) fn charge_of_index(part: &IndexPart) -> usize {
    part.iter().fold(
        std::mem::size_of::<IndexPart>() + std::mem::size_of_val(part.as_slice()),
        |sum, handle| sum + handle.last_key.len() + 16,
    )
}

/// Identifies a block: which run, which block (or index partition) within
/// it, and which of the two. The run id is unique per
/// [`SsTable`](crate::sstable::SsTable) instance in the process, so keys
/// never collide across runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockKey {
    pub(crate) run_id: u64,
    pub(crate) block_idx: u32,
    /// An index partition rather than a data block.
    pub(crate) index: bool,
}

/// Hashed as the two words a key was before it had a kind (the kind in the
/// block index's top bit, which no run reaches), so the shard maps pay for
/// no third write.
impl std::hash::Hash for BlockKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.run_id);
        state.write_u32(self.block_idx ^ (u32::from(self.index) << 31));
    }
}

impl BlockKey {
    /// Data block `block_idx` of run `run_id`.
    pub(crate) const fn data(run_id: u64, block_idx: u32) -> Self {
        BlockKey {
            run_id,
            block_idx,
            index: false,
        }
    }

    /// Index partition `part` of run `run_id`.
    pub(crate) const fn index(run_id: u64, part: u32) -> Self {
        BlockKey {
            run_id,
            block_idx: part,
            index: true,
        }
    }
}

/// What a slot holds.
#[derive(Debug, Clone)]
enum Cached {
    Data(Arc<DecodedBlock>),
    Index(Arc<IndexPart>),
}

/// Sweeps of the eviction hand a data block survives unread after it was
/// last read, and an index partition. A partition serves every block it
/// names, so it outlasts them.
const DATA_CHANCES: u8 = 1;
const INDEX_CHANCES: u8 = 3;

/// One resident block in a shard.
#[derive(Debug)]
struct Slot {
    key: BlockKey,
    block: Cached,
    /// What the block is charged against the shard's budget.
    charge: usize,
    /// CLOCK chances left: set on access, lowered by the eviction hand.
    referenced: u8,
}

impl Cached {
    const fn chances(&self) -> u8 {
        match self {
            Cached::Data(_) => DATA_CHANCES,
            Cached::Index(_) => INDEX_CHANCES,
        }
    }
}

/// One shard: the resident blocks, a CLOCK eviction hand over them, and a
/// byte budget.
#[derive(Debug)]
struct Shard {
    slots: Vec<Slot>,
    index: HashMap<BlockKey, usize>,
    hand: usize,
    /// Sum of the resident blocks' charges; never above `budget`.
    bytes: usize,
    budget: usize,
    /// Blocks that missed once lately, oldest first, at most `window`: a
    /// second miss within the window admits the block.
    missed: HashSet<BlockKey>,
    missed_order: VecDeque<BlockKey>,
    window: usize,
}

impl Shard {
    fn with_budget(budget: usize) -> Self {
        Shard {
            slots: Vec::new(),
            index: HashMap::new(),
            hand: 0,
            bytes: 0,
            budget,
            missed: HashSet::new(),
            missed_order: VecDeque::new(),
            window: (budget / ADMIT_BYTES_PER_KEY).max(MIN_ADMIT_WINDOW),
        }
    }

    /// Whether a block that just missed should be cached: true when it
    /// missed once already within the window. A first miss is remembered;
    /// past the window the oldest is forgotten. (A key admitted stays in the
    /// queue until its turn, so the window is approximate.)
    fn admit(&mut self, key: BlockKey) -> bool {
        if self.missed.remove(&key) {
            return true;
        }
        while self.missed_order.len() >= self.window {
            if let Some(old) = self.missed_order.pop_front() {
                let _ = self.missed.remove(&old);
            }
        }
        let _ = self.missed.insert(key);
        self.missed_order.push_back(key);
        false
    }

    /// The largest block this shard caches: a quarter of its budget, or a
    /// whole small budget up to 16 KiB, so even a tiny cache holds a block.
    fn max_charge(&self) -> usize {
        (self.budget / 4).max(self.budget.min(16 * 1024))
    }

    fn get(&mut self, key: BlockKey) -> Option<Cached> {
        let i = *self.index.get(&key)?;
        let slot = self.slots.get_mut(i)?;
        slot.referenced = slot.block.chances();
        Some(slot.block.clone())
    }

    fn insert(&mut self, key: BlockKey, block: Cached, charge: usize) {
        if charge > self.max_charge() {
            return; // too large to cache, or the shard is disabled
        }
        if let Some(i) = self.index.get(&key).copied() {
            self.remove(i);
        }
        while self.bytes + charge > self.budget && !self.slots.is_empty() {
            self.evict_one();
        }
        self.bytes += charge;
        let _ = self.index.insert(key, self.slots.len());
        let referenced = block.chances();
        self.slots.push(Slot {
            key,
            block,
            charge,
            referenced,
        });
    }

    /// Evict the block the CLOCK hand reaches first with no chances left,
    /// taking one from each block it passes. Ends within
    /// `INDEX_CHANCES + 1` sweeps.
    fn evict_one(&mut self) {
        for _ in 0..(usize::from(INDEX_CHANCES) + 1) * self.slots.len() {
            if self.hand >= self.slots.len() {
                self.hand = 0;
            }
            let slot = &mut self.slots[self.hand];
            if slot.referenced > 0 {
                slot.referenced -= 1;
                self.hand += 1;
            } else {
                self.remove(self.hand);
                return;
            }
        }
    }

    /// Drop every block of run `run_id`, cached or remembered as a first miss.
    fn forget_run(&mut self, run_id: u64) {
        // Backwards: `remove` moves the last slot, already checked, into `i`.
        for i in (0..self.slots.len()).rev() {
            if self.slots[i].key.run_id == run_id {
                self.remove(i);
            }
        }
        if self.hand >= self.slots.len() {
            self.hand = 0;
        }
        self.missed.retain(|key| key.run_id != run_id);
        self.missed_order.retain(|key| key.run_id != run_id);
    }

    /// Remove the block in slot `i`. The last slot moves into its place.
    fn remove(&mut self, i: usize) {
        let old = self.slots.swap_remove(i);
        let _ = self.index.remove(&old.key);
        self.bytes -= old.charge;
        if let Some(moved) = self.slots.get(i) {
            let _ = self.index.insert(moved.key, i);
        }
    }
}

/// A sharded, CLOCK-evicting cache of decoded data blocks, shared across all
/// runs of one engine, or of several, behind an [`Arc`].
#[derive(Debug)]
pub(crate) struct BlockCache {
    shards: Vec<Mutex<Shard>>,
    enabled: bool,
    capacity: usize,
    /// Built for several engines: a run drops its blocks when it closes.
    shared: bool,
}

impl BlockCache {
    /// Build a cache holding at most `capacity_bytes` of decoded blocks, as
    /// [`charge_of`] counts them. A capacity of zero returns a disabled cache
    /// that never stores anything.
    pub(crate) fn new(capacity_bytes: usize) -> Arc<Self> {
        Arc::new(Self::build(capacity_bytes, false))
    }

    /// A cache for several engines to share: as [`new`](Self::new), and
    /// each run drops its blocks from it when the run closes.
    pub(crate) fn new_shared(capacity_bytes: usize) -> Arc<Self> {
        Arc::new(Self::build(capacity_bytes, true))
    }

    fn build(capacity_bytes: usize, shared: bool) -> Self {
        let enabled = capacity_bytes > 0;
        let mut shards = MAX_SHARDS;
        while shards > 1 && capacity_bytes / shards < MIN_SHARD_BYTES {
            shards /= 2;
        }
        let budget = capacity_bytes / shards;
        let shards = (0..shards)
            .map(|_| Mutex::new(Shard::with_budget(budget)))
            .collect();
        BlockCache {
            shards,
            enabled,
            capacity: capacity_bytes,
            shared,
        }
    }

    /// The capacity it was built with, in bytes.
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Whether it was built for several engines to share.
    pub(crate) const fn is_shared(&self) -> bool {
        self.shared
    }

    /// Whether a block that just missed is cached now: on its second miss
    /// within the admission window (a window of about one remembered block per
    /// 4 KiB of capacity). A block read once, as in a walk over a store larger
    /// than the cache, is searched where it lies and never decoded for the
    /// cache, and the blocks read again stay. Always false when disabled.
    pub(crate) fn admit(&self, key: BlockKey) -> bool {
        if !self.enabled {
            return false;
        }
        self.shard(key)
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .admit(key)
    }

    /// Fetch a cached data block, marking it recently used.
    pub(crate) fn get(&self, key: BlockKey) -> Option<Arc<DecodedBlock>> {
        match self.get_cached(key)? {
            Cached::Data(block) => Some(block),
            Cached::Index(_) => None,
        }
    }

    /// Fetch a cached index partition, marking it recently used.
    pub(crate) fn get_index(&self, key: BlockKey) -> Option<Arc<IndexPart>> {
        match self.get_cached(key)? {
            Cached::Index(part) => Some(part),
            Cached::Data(_) => None,
        }
    }

    fn get_cached(&self, key: BlockKey) -> Option<Cached> {
        if !self.enabled {
            return None;
        }
        self.shard(key)
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
    }

    /// Insert a freshly-decoded block, charged `charge` bytes (see
    /// [`charge_of`]).
    pub(crate) fn insert(&self, key: BlockKey, block: Arc<DecodedBlock>, charge: usize) {
        self.insert_cached(key, Cached::Data(block), charge);
    }

    /// Insert an index partition, charged as [`charge_of_index`] counts it.
    pub(crate) fn insert_index(&self, key: BlockKey, part: Arc<IndexPart>) {
        let charge = charge_of_index(&part);
        self.insert_cached(key, Cached::Index(part), charge);
    }

    fn insert_cached(&self, key: BlockKey, block: Cached, charge: usize) {
        if !self.enabled {
            return;
        }
        self.shard(key)
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, block, charge);
    }

    /// Drop every block of run `run_id`: for a run compaction removed, whose
    /// blocks no new reader asks for. A reader still holding the run may
    /// cache one again; eviction removes it in time.
    pub(crate) fn forget_run(&self, run_id: u64) {
        if !self.enabled {
            return;
        }
        for shard in &self.shards {
            shard
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .forget_run(run_id);
        }
    }

    /// The bytes charged by the resident blocks, and how many blocks there
    /// are. Takes each shard's lock in turn.
    pub(crate) fn usage(&self) -> (usize, usize) {
        self.shards.iter().fold((0, 0), |(bytes, blocks), s| {
            let shard = s.lock().unwrap_or_else(|p| p.into_inner());
            (bytes + shard.bytes, blocks + shard.slots.len())
        })
    }

    /// Total bytes charged by the resident blocks. Test-only.
    #[cfg(test)]
    pub(crate) fn resident_bytes(&self) -> usize {
        self.usage().0
    }

    fn shard(&self, key: BlockKey) -> &Mutex<Shard> {
        // Mix the key to a shard index. The shard count is a power of two, so
        // a mask selects the shard without a division.
        let mut h = key.run_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        h ^= u64::from(key.block_idx).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
        if key.index {
            h ^= 0x1656_67B1_9E37_79F9;
        }
        &self.shards[(h as usize) & (self.shards.len() - 1)]
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn block(n: u8) -> Arc<DecodedBlock> {
        Arc::new(vec![(vec![n], Record::Value(vec![n]))])
    }

    fn charge(b: &Arc<DecodedBlock>) -> usize {
        charge_of(b)
    }

    fn key(run: u64, blk: u32) -> BlockKey {
        BlockKey::data(run, blk)
    }

    #[test]
    fn test_hit_after_insert() {
        let c = BlockCache::new(1 << 20);
        assert!(c.get(key(1, 0)).is_none());
        let b = block(7);
        c.insert(key(1, 0), Arc::clone(&b), charge(&b));
        let got = c.get(key(1, 0)).expect("hit");
        assert_eq!(got[0].0, vec![7]);
    }

    /// A block is admitted on its second miss within the window; a first
    /// miss is forgotten once the window has moved past it.
    #[test]
    fn test_admits_a_block_on_its_second_miss() {
        let c = BlockCache::new(1 << 20);
        assert!(!c.admit(key(1, 0)), "a first miss is remembered only");
        assert!(c.admit(key(1, 0)), "a second miss admits");
        assert!(!c.admit(key(1, 0)), "admitting forgets the miss");

        // One shard at this size: its window is a block per 4 KiB.
        let window = (1 << 20) / ADMIT_BYTES_PER_KEY;
        assert!(!c.admit(key(9, 0)));
        for i in 0..window as u32 {
            let _ = c.admit(key(2, i));
        }
        assert!(!c.admit(key(9, 0)), "a miss past the window is forgotten");
        assert!(
            !BlockCache::new(0).admit(key(1, 0)),
            "a disabled cache admits nothing"
        );
    }

    /// Forgetting a run drops its blocks and its remembered misses and
    /// keeps every other run's.
    #[test]
    fn test_forget_run_drops_only_that_run() {
        let c = BlockCache::new(1 << 20);
        for run in [1, 2] {
            for blk in 0..20 {
                let b = block(blk as u8);
                c.insert(key(run, blk), Arc::clone(&b), charge(&b));
            }
        }
        assert!(!c.admit(key(1, 99)));
        let one = charge(&block(0));
        assert_eq!(c.usage(), (40 * one, 40));

        c.forget_run(1);
        assert_eq!(c.usage(), (20 * one, 20));
        assert!((0..20).all(|blk| c.get(key(1, blk)).is_none()));
        assert!((0..20).all(|blk| c.get(key(2, blk)).is_some()));
        assert!(!c.admit(key(1, 99)), "the run's first miss is forgotten");

        // The cache stays usable: the CLOCK hand is back in range.
        let b = block(7);
        c.insert(key(3, 0), Arc::clone(&b), charge(&b));
        assert!(c.get(key(3, 0)).is_some());
        BlockCache::new(0).forget_run(1);
    }

    #[test]
    fn test_disabled_never_stores() {
        let c = BlockCache::new(0);
        let b = block(1);
        c.insert(key(1, 0), Arc::clone(&b), charge(&b));
        assert!(c.get(key(1, 0)).is_none());
    }

    #[test]
    fn test_distinct_keys_coexist() {
        let c = BlockCache::new(1 << 20);
        for (k, n) in [(key(1, 0), 1), (key(1, 1), 2), (key(2, 0), 3)] {
            let b = block(n);
            c.insert(k, Arc::clone(&b), charge(&b));
        }
        assert_eq!(c.get(key(1, 0)).unwrap()[0].0, vec![1]);
        assert_eq!(c.get(key(1, 1)).unwrap()[0].0, vec![2]);
        assert_eq!(c.get(key(2, 0)).unwrap()[0].0, vec![3]);
    }

    #[test]
    fn test_eviction_bounds_a_shard() {
        // A budget for one block. Further keys force evictions; the shard
        // never holds more than its budget.
        let one = charge(&block(1));
        let mut shard = Shard::with_budget(one);
        shard.insert(key(1, 0), Cached::Data(block(1)), one);
        assert!(shard.get(key(1, 0)).is_some());
        // Inserting a second key (ref bit of the first is set, so one sweep
        // clears it, then it is evicted).
        shard.insert(key(1, 1), Cached::Data(block(2)), one);
        shard.insert(key(1, 2), Cached::Data(block(3)), one);
        // At most one resident; the most recently inserted is present.
        assert!(shard.get(key(1, 2)).is_some());
        let resident = [key(1, 0), key(1, 1), key(1, 2)]
            .into_iter()
            .filter(|k| shard.get(*k).is_some())
            .count();
        assert_eq!(resident, 1, "a one-block budget holds exactly one block");
        assert_eq!(shard.bytes, one);
    }

    /// An index partition outlasts a data block in a full shard: the hand
    /// takes the data block first, and a partition is cached on its first
    /// read.
    #[test]
    fn test_an_index_partition_outlasts_data_blocks() {
        let part: Arc<IndexPart> = Arc::new(Vec::new());
        let one = charge(&block(1));
        let mut shard = Shard::with_budget(charge_of_index(&part) + one);
        shard.insert(
            BlockKey::index(1, 0),
            Cached::Index(Arc::clone(&part)),
            charge_of_index(&part),
        );
        for blk in 0..3 {
            shard.insert(key(1, blk), Cached::Data(block(blk as u8)), one);
        }
        assert!(shard.get(BlockKey::index(1, 0)).is_some());
        assert!(shard.get(key(1, 2)).is_some());
        assert!(shard.get(key(1, 0)).is_none());

        let c = BlockCache::new(1 << 20);
        c.insert_index(BlockKey::index(7, 3), Arc::clone(&part));
        assert!(c.get_index(BlockKey::index(7, 3)).is_some());
        // Kinds never answer for each other.
        assert!(c.get(BlockKey::data(7, 3)).is_none());
        assert!(c.get_index(BlockKey::data(7, 3)).is_none());
        c.forget_run(7);
        assert!(c.get_index(BlockKey::index(7, 3)).is_none());
    }

    #[test]
    fn test_reinsert_same_key_updates() {
        let c = BlockCache::new(1 << 20);
        let (b1, b9) = (block(1), block(9));
        c.insert(key(5, 2), Arc::clone(&b1), charge(&b1));
        c.insert(key(5, 2), Arc::clone(&b9), charge(&b9));
        assert_eq!(c.get(key(5, 2)).unwrap()[0].0, vec![9]);
        assert_eq!(c.resident_bytes(), charge(&b9));
    }

    /// Large blocks are charged their bytes. With 8 MiB configured, blocks
    /// of one 256 KiB value each used to fill 2,048 slots (512 MiB). Now
    /// the resident bytes stay within the capacity, and a block larger
    /// than a quarter of a shard (128 KiB of an 8 MiB cache) is not kept.
    #[test]
    fn test_capacity_bounds_bytes_not_blocks() {
        let value_block = |i: u32| -> Arc<DecodedBlock> {
            Arc::new(vec![(
                i.to_be_bytes().to_vec(),
                Record::Value(vec![0; 256 << 10]),
            )])
        };
        let small = BlockCache::new(8 << 20);
        for i in 0..64u32 {
            let b = value_block(i);
            small.insert(key(1, i), Arc::clone(&b), charge(&b));
        }
        assert_eq!(
            small.resident_bytes(),
            0,
            "256 KiB blocks pass an 8 MiB cache by"
        );

        let capacity = 64 << 20;
        let c = BlockCache::new(capacity);
        for i in 0..512u32 {
            let b = value_block(i);
            c.insert(key(1, i), Arc::clone(&b), charge(&b));
        }
        assert!(c.resident_bytes() <= capacity, "{}", c.resident_bytes());
        assert!(c.resident_bytes() > capacity / 2, "{}", c.resident_bytes());
    }

    /// A small cache has fewer, larger shards, so a 4 KiB block still fits.
    #[test]
    fn test_small_cache_still_holds_a_block() {
        let c = BlockCache::new(16 * 1024);
        assert_eq!(c.shards.len(), 1);
        let b: Arc<DecodedBlock> = Arc::new(
            (0..40u32)
                .map(|i| (i.to_be_bytes().to_vec(), Record::Value(vec![1; 90])))
                .collect(),
        );
        c.insert(key(1, 0), Arc::clone(&b), charge(&b));
        assert!(c.get(key(1, 0)).is_some());
    }
}
