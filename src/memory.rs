//! What an engine holds in memory.

/// What an [`Lsm`](crate::Lsm) holds in memory now, by structure: from
/// [`Lsm::memory`](crate::Lsm::memory).
///
/// Byte figures are heap estimates: the keys, values, and bits each structure
/// holds, plus a fixed allowance per entry for its container and the
/// allocator. They track what the engine holds, not what the allocator has
/// taken from the system, which can be more.
///
/// The write-ahead log of the `durability` feature holds no buffer of its
/// own beyond one record frame per writing thread, so it has no figure here.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    pub(crate) memtable_entries: usize,
    pub(crate) memtable_bytes: usize,
    pub(crate) memtable_capacity: usize,
    pub(crate) memtable_reserved_bytes: usize,
    pub(crate) block_cache_blocks: usize,
    pub(crate) block_cache_bytes: usize,
    pub(crate) block_cache_capacity: usize,
    pub(crate) block_cache_shared: bool,
    pub(crate) runs: usize,
    pub(crate) run_index_bytes: usize,
    pub(crate) run_filter_bytes: usize,
    pub(crate) retired_runs: usize,
    pub(crate) retired_bytes: usize,
    pub(crate) compaction_bytes: usize,
}

impl MemoryUsage {
    /// Records in the write buffer.
    #[must_use]
    pub const fn memtable_entries(&self) -> usize {
        self.memtable_entries
    }

    /// The heap the write buffer's records hold: the chunks their keys and
    /// values are copied into (4 KiB at first, growing to 256 KiB; a key or
    /// value of 32 KiB or more has an allocation of its own instead), and 40
    /// to 50 bytes per record for the sorted order. It falls to zero at each
    /// flush.
    #[must_use]
    pub const fn memtable_bytes(&self) -> usize {
        self.memtable_bytes
    }

    /// The write buffer's flush threshold, in key and value bytes (see
    /// [`LsmConfig::memtable_capacity`](crate::LsmConfig::memtable_capacity)).
    /// [`memtable_bytes`](Self::memtable_bytes) can pass it by the chunks'
    /// unused ends and the per-record overhead, and by dead bytes that
    /// overwrites leave until the buffer compacts them.
    #[must_use]
    pub const fn memtable_capacity(&self) -> usize {
        self.memtable_capacity
    }

    /// The heap the write buffer has allocated but not yet filled: the unused
    /// room in its record vectors, and chunks left spare when it compacted
    /// overwritten values. Zero after a flush. Since 1.8.
    #[must_use]
    pub const fn memtable_reserved_bytes(&self) -> usize {
        self.memtable_reserved_bytes
    }

    /// Decoded blocks in the block cache, with the index partitions it holds
    /// when [`LsmConfig::cache_index`](crate::LsmConfig::cache_index) is on.
    #[must_use]
    pub const fn block_cache_blocks(&self) -> usize {
        self.block_cache_blocks
    }

    /// The bytes the block cache charges its blocks; never above
    /// [`block_cache_capacity`](Self::block_cache_capacity).
    #[must_use]
    pub const fn block_cache_bytes(&self) -> usize {
        self.block_cache_bytes
    }

    /// The block cache's capacity in bytes (see
    /// [`LsmConfig::block_cache_capacity`](crate::LsmConfig::block_cache_capacity)).
    #[must_use]
    pub const fn block_cache_capacity(&self) -> usize {
        self.block_cache_capacity
    }

    /// Whether the block cache is a [`BlockCache`](crate::BlockCache) shared
    /// with other engines. Since 1.10. Its figures are then the whole
    /// cache's, the same in every engine sharing it, so a caller adding up
    /// several engines counts them once.
    #[must_use]
    pub const fn block_cache_shared(&self) -> bool {
        self.block_cache_shared
    }

    /// Sorted runs in the live set.
    #[must_use]
    pub const fn runs(&self) -> usize {
        self.runs
    }

    /// The heap the live runs' block indexes hold: one entry per data block,
    /// with the block's last key. With
    /// [`LsmConfig::cache_index`](crate::LsmConfig::cache_index) (since
    /// 1.11), the top levels only, one entry per 64 blocks; the partitions
    /// are in the block cache's figures.
    #[must_use]
    pub const fn run_index_bytes(&self) -> usize {
        self.run_index_bytes
    }

    /// The heap the live runs' bloom filters hold (feature `bloom`; 0
    /// without it).
    #[must_use]
    pub const fn run_filter_bytes(&self) -> usize {
        self.run_filter_bytes
    }

    /// Runs a compaction removed from the live set that a read still in
    /// progress holds. Each is closed, and its file deleted, when the last
    /// such read returns.
    #[must_use]
    pub const fn retired_runs(&self) -> usize {
        self.retired_runs
    }

    /// The heap the retired runs' indexes and filters hold.
    #[must_use]
    pub const fn retired_bytes(&self) -> usize {
        self.retired_bytes
    }

    /// The heap a running compaction holds: the filter and the run it is
    /// building. 0 when none runs.
    #[must_use]
    pub const fn compaction_bytes(&self) -> usize {
        self.compaction_bytes
    }

    /// The sum of the byte figures: the heap the engine holds, estimated.
    /// With a shared block cache it counts the whole cache.
    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.memtable_bytes
            + self.memtable_reserved_bytes
            + self.block_cache_bytes
            + self.run_index_bytes
            + self.run_filter_bytes
            + self.retired_bytes
            + self.compaction_bytes
    }
}

/// The value files of a store that separates values, from
/// [`Lsm::value_space`](crate::Lsm::value_space). Since 1.13.
///
/// All zero for a store that keeps its values in its runs.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ValueSpace {
    pub(crate) files: usize,
    pub(crate) bytes: u64,
    pub(crate) live_bytes: u64,
}

impl ValueSpace {
    /// The live value files.
    #[must_use]
    pub const fn files(&self) -> usize {
        self.files
    }

    /// The bytes of their records.
    #[must_use]
    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The bytes of the records the runs point to, as the last compaction
    /// counted them. The rest, `bytes - live_bytes`, is garbage a later
    /// compaction rewrites away; a record whose key was overwritten or
    /// deleted since the last compaction still counts as live until the
    /// next one.
    #[must_use]
    pub const fn live_bytes(&self) -> u64 {
        self.live_bytes
    }
}
