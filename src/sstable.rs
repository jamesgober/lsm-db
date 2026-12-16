//! On-disk immutable sorted runs.
//!
//! A *sorted run* (SSTable) is an immutable file holding a contiguous, sorted
//! slice of the key space, each key paired with a [`Record`] (a value or a
//! tombstone). Runs are produced by flushing the memtable and by compaction, and
//! never modified once written.
//!
//! ## On-disk format (v1, frozen for 1.x)
//!
//! The byte layout is normative and specified in `docs/SSTABLE_FORMAT.md`. In
//! summary:
//!
//! ```text
//! ┌──────────────────────┐
//! │ magic "LSMTBL01" (8) │
//! ├──────────────────────┤
//! │ data block 0         │  entries: key_len u32 · key · tag u8 · val_len u32 · val
//! │ data block 1         │  each block holds a sorted run of entries (~4 KiB)
//! │ …                    │
//! ├──────────────────────┤
//! │ footer check (12)    │  "LSMFCK01" · crc u32 of the footer (since 1.4)
//! ├──────────────────────┤
//! │ index block          │  one record per data block:
//! │                      │    last_key_len u32 · last_key · offset u64 · len u32 · crc u32
//! ├──────────────────────┤
//! │ footer (36 bytes)    │  entry_count u64 · index_offset u64 · index_len u64
//! │                      │  · index_crc u32 · magic (8)
//! └──────────────────────┘
//! ```
//!
//! Every data block carries a CRC32C in the index, so a block is integrity
//! checked when it is read; the index block carries its own CRC32C in the
//! footer, and the footer its own in the footer check (runs written before
//! 1.4 have none, and their footer's entry count is checked against the
//! blocks instead). Opening a run reads only the header, footer, and index:
//! values stay on disk and are read one block at a time, with a single positioned read (`pread` on
//! Unix, `seek_read` on Windows) so concurrent readers share one file handle.

use std::io::{BufWriter, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::bloom::{self, RunFilter};
use crate::cache::{BlockCache, BlockKey, DecodedBlock, IndexPart};
use crate::crc::crc32c;
use crate::disk::{File, OpenOptions};
use crate::error::{Error, Result};
use crate::format::{
    self, BlockEntries, FOOTER_CHECK_LEN, FOOTER_LEN, Footer, IndexEntries, MAGIC, Stored,
    TARGET_BLOCK_SIZE,
};
use crate::record::Record;

/// Process-wide source of unique per-run cache ids. Each opened run gets a fresh
/// id, so block-cache keys never collide across runs within an engine's life.
static NEXT_RUN_ID: AtomicU64 = AtomicU64::new(0);

/// Footer size as a file offset.
const FOOTER_SIZE: u64 = FOOTER_LEN as u64;

/// Per-thread data-block read counter, compiled only for the bloom tests. It
/// lets a test assert that a bloom filter actually cuts the number of blocks
/// read on a negative lookup. Thread-local so parallel tests do not interfere.
#[cfg(all(test, feature = "bloom"))]
pub(crate) mod block_reads {
    use std::cell::Cell;

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    /// Record one data-block read on the current thread.
    pub(crate) fn record() {
        COUNT.with(|c| c.set(c.get() + 1));
    }

    /// Reset the current thread's counter to zero.
    pub(crate) fn reset() {
        COUNT.with(|c| c.set(0));
    }

    /// The current thread's data-block read count.
    pub(crate) fn count() -> u64 {
        COUNT.with(Cell::get)
    }
}

/// One index record: the last key of a data block and where the block lives.
#[derive(Debug, Clone)]
pub(crate) struct BlockHandle {
    pub(crate) last_key: Vec<u8>,
    offset: u64,
    len: u32,
    crc: u32,
}

/// Block handles per index partition when a run's index is read through
/// the block cache (`LsmConfig::cache_index`). 64 handles of a few dozen
/// key bytes are a few KiB, and name 256 KiB of data blocks. Tests use 4,
/// so small runs cross partitions.
pub(crate) const INDEX_PARTITION: usize = if cfg!(test) { 4 } else { 64 };

/// A run's block index, as held in memory.
#[derive(Debug)]
enum Index {
    /// Every handle, for the run's life.
    Whole(Vec<BlockHandle>),
    /// One entry per partition of [`INDEX_PARTITION`] handles; the
    /// partitions are read through the block cache.
    Paged(Paged),
}

/// The top level of a paged index.
#[derive(Debug)]
struct Paged {
    parts: Vec<PartHandle>,
    /// Data blocks in the run.
    blocks: usize,
    /// Where the data blocks end: what a partition's handles are checked
    /// against, as at open.
    data_end: u64,
}

/// Where one index partition's records lie in the run file.
#[derive(Debug)]
struct PartHandle {
    /// The last key of the partition's last block.
    last_key: Vec<u8>,
    offset: u64,
    len: u32,
    /// The records' CRC32C, computed at open from the index block whose
    /// checksum the footer holds: a byte changed in the file since is caught
    /// when the partition is read.
    crc: u32,
}

impl Paged {
    /// Read and check partition `p` from `file`.
    fn read(&self, file: &File, p: usize) -> Result<IndexPart> {
        let handle = &self.parts[p];
        let mut buf = vec![0u8; handle.len as usize];
        pread_exact(file, &mut buf, handle.offset)
            .map_err(|e| Error::io("read index partition", e))?;
        if crc32c(&buf) != handle.crc {
            return Err(Error::corruption("index partition checksum mismatch"));
        }
        let mut part = parse_index(&buf, self.data_end)?;
        let expected = (self.blocks - p * INDEX_PARTITION).min(INDEX_PARTITION);
        if part.len() != expected
            || part.last().map(|h| h.last_key.as_slice()) != Some(handle.last_key.as_slice())
        {
            return Err(Error::corruption(
                "index partition does not match the run's index",
            ));
        }
        part.shrink_to_fit();
        Ok(part)
    }

    /// The heap the top level holds.
    fn heap(&self) -> usize {
        self.parts
            .iter()
            .fold(std::mem::size_of_val(self.parts.as_slice()), |sum, part| {
                sum + part.last_key.capacity() + 16
            })
    }
}

/// The handles around a block: the whole index, or the partition that
/// holds it, which starts at block `base`.
#[derive(Debug, Clone)]
enum Handles<'a> {
    Whole(&'a [BlockHandle]),
    Part { part: Arc<IndexPart>, base: usize },
}

impl Handles<'_> {
    /// The handle of block `i`, if these handles hold it.
    fn get(&self, i: usize) -> Option<&BlockHandle> {
        match self {
            Handles::Whole(handles) => handles.get(i),
            Handles::Part { part, base } => i.checked_sub(*base).and_then(|j| part.get(j)),
        }
    }
}

/// An open, immutable on-disk sorted run.
///
/// Holds the file handle and the parsed block index; data blocks are read on
/// demand. When dropped while marked [obsolete](SsTable::mark_obsolete), the
/// backing file is removed — so a run superseded by compaction is deleted only
/// once the last reader still using it has finished.
#[derive(Debug)]
pub(crate) struct SsTable {
    file: File,
    path: PathBuf,
    index: Index,
    /// Number of entries (values + tombstones), read from the footer and
    /// checked against the blocks' size at open. Used to size the bloom
    /// filter built during compaction.
    entry_count: u64,
    /// Optional per-run bloom filter, attached after open; lets a point read
    /// skip this run when the key is definitely absent.
    filter: Option<RunFilter>,
    /// Shared block cache, attached after open; point lookups serve decoded
    /// blocks from it. `None` means no caching (every lookup decodes directly).
    cache: Option<Arc<BlockCache>>,
    /// Unique id for this run, used as the high half of its block-cache keys.
    run_id: u64,
    obsolete: AtomicBool,
    /// Where the files go when obsolete, to be wiped: set when the store
    /// deletes securely.
    graveyard: Option<Arc<crate::wipe::Graveyard>>,
    /// The heap `index` holds, estimated once at open: see [`index_heap`]
    /// (for a paged index, its top level).
    index_heap: usize,
}

/// The heap an index holds, estimated: its handles, and each handle's last
/// key with 16 bytes for the allocator's own overhead.
fn index_heap(index: &[BlockHandle]) -> usize {
    index
        .iter()
        .fold(std::mem::size_of_val(index), |sum, handle| {
            sum + handle.last_key.capacity() + 16
        })
}

impl SsTable {
    /// Open the run at `path`, reading and validating its footer and index.
    ///
    /// Returns [`Error::Corruption`] if either magic is wrong, the footer or
    /// index is inconsistent, the index or footer checksum does not match, or
    /// the footer's entry count does not fit the blocks.
    #[cfg(test)]
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, false)
    }

    /// Open the run at `path`, as [`open`](Self::open). With `paged`, only
    /// a top level of the index is kept, one entry per [`INDEX_PARTITION`]
    /// handles, and the partitions are read through the block cache.
    pub(crate) fn open_with(path: &Path, paged: bool) -> Result<Self> {
        let file = File::open(path).map_err(|e| Error::io("open sorted run", e))?;
        let file_len = file
            .metadata()
            .map_err(|e| Error::io("stat sorted run", e))?
            .len();

        if file_len < MAGIC.len() as u64 + FOOTER_SIZE {
            return Err(Error::corruption("file shorter than header and footer"));
        }

        let mut header = [0u8; MAGIC.len()];
        pread_exact(&file, &mut header, 0).map_err(|e| Error::io("read run header", e))?;
        if &header != MAGIC {
            return Err(Error::corruption("bad magic; not an lsm-db sorted run"));
        }

        // Footer, read from the end.
        let mut footer_bytes = [0u8; FOOTER_LEN];
        pread_exact(&file, &mut footer_bytes, file_len - FOOTER_SIZE)
            .map_err(|e| Error::io("read run footer", e))?;
        let footer = Footer::parse(&footer_bytes, file_len)?;

        // Index block, with the bytes before it that hold the footer check
        // when the run has one: one read.
        let lead = footer
            .index_offset
            .saturating_sub(MAGIC.len() as u64)
            .min(FOOTER_CHECK_LEN as u64);
        let read_from = footer.index_offset - lead;
        let mut bytes = vec![0u8; usize_of(footer.index_len + lead)?];
        pread_exact(&file, &mut bytes, read_from).map_err(|e| Error::io("read run index", e))?;
        let (before_index, index_bytes) = bytes.split_at(usize_of(lead)?);
        if crc32c(index_bytes) != footer.index_crc {
            return Err(Error::corruption("index checksum mismatch"));
        }

        let (index, index_heap) = if paged {
            let paged = page_index(index_bytes, footer.index_offset)?;
            footer.verify(
                &footer_bytes,
                IndexEntries::new(index_bytes, footer.index_offset)
                    .map_while(Result::ok)
                    .map(|e| (e.offset, e.len)),
                before_index,
            )?;
            let heap = paged.heap();
            (Index::Paged(paged), heap)
        } else {
            let mut index = parse_index(index_bytes, footer.index_offset)?;
            footer.verify(
                &footer_bytes,
                index.iter().map(|h| (h.offset, h.len)),
                before_index,
            )?;
            index.shrink_to_fit();
            let heap = index_heap(&index);
            (Index::Whole(index), heap)
        };
        let entry_count = footer.entry_count;
        Ok(SsTable {
            file,
            path: path.to_path_buf(),
            index_heap,
            index,
            entry_count,
            filter: None,
            cache: None,
            run_id: NEXT_RUN_ID.fetch_add(1, Ordering::Relaxed),
            obsolete: AtomicBool::new(false),
            graveyard: None,
        })
    }

    /// The run's file name within the database directory (e.g. `run-…​.sst`).
    pub(crate) fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// The number of entries (values + tombstones) recorded in the run.
    #[inline]
    pub(crate) fn entry_count(&self) -> u64 {
        self.entry_count
    }

    /// Attach a bloom filter to this run (built at write time, or loaded from
    /// the sidecar on reopen). A `None` leaves the run with no filter, so every
    /// lookup consults it directly.
    #[inline]
    pub(crate) fn attach_filter(&mut self, filter: Option<RunFilter>) {
        self.filter = filter;
    }

    /// Attach the engine's shared block cache so point lookups can serve decoded
    /// blocks from it.
    #[inline]
    pub(crate) fn attach_cache(&mut self, cache: Arc<BlockCache>) {
        self.cache = Some(cache);
    }

    /// Hand the run's files to `graveyard` when it becomes obsolete, to be
    /// wiped rather than unlinked.
    pub(crate) fn attach_graveyard(&mut self, graveyard: Option<Arc<crate::wipe::Graveyard>>) {
        self.graveyard = graveyard;
    }

    /// Whether `filter` answers "maybe" for the last key of every block this
    /// run's index names: a filter built over other keys, or hashed another
    /// way, almost surely does not. One pass over the index, no I/O.
    pub(crate) fn filter_covers_index(&self, filter: &RunFilter) -> bool {
        match &self.index {
            Index::Whole(index) => index
                .iter()
                .all(|block| filter.might_contain(&block.last_key)),
            // Each partition read once from the file; a partition that cannot
            // be read rejects the filter, which is then rebuilt from the run.
            Index::Paged(paged) => (0..paged.parts.len()).all(|p| {
                paged.read(&self.file, p).is_ok_and(|part| {
                    part.iter()
                        .all(|block| filter.might_contain(&block.last_key))
                })
            }),
        }
    }

    /// A filter rebuilt from this run's keys, read once: for a run whose
    /// sidecar was rejected. `None` when the run cannot be read whole or the
    /// filter cannot be sized (the run is then consulted directly).
    pub(crate) fn rebuild_filter(&self) -> Option<RunFilter> {
        let capacity = usize::try_from(self.entry_count()).ok()?;
        let mut builder = bloom::builder(capacity);
        let mut cursor = self.cursor();
        while let Some((key, _)) = cursor.next_entry() {
            builder.add(&key);
        }
        if cursor.take_error().is_some() {
            return None;
        }
        builder.finish()
    }

    /// Whether this run might contain `key`, per its bloom filter. Returns
    /// `true` (consult the run) when there is no filter.
    #[inline]
    pub(crate) fn might_contain(&self, key: &[u8]) -> bool {
        self.filter.as_ref().is_none_or(|f| f.might_contain(key))
    }

    /// The heap the run's index holds, estimated (see [`index_heap`]); for a
    /// paged index its top level, the partitions being in the block cache.
    #[inline]
    pub(crate) fn index_bytes(&self) -> usize {
        self.index_heap
    }

    /// The heap the run's bloom filter holds; 0 when it has none.
    #[inline]
    pub(crate) fn filter_bytes(&self) -> usize {
        self.filter.as_ref().map_or(0, RunFilter::heap_bytes)
    }

    /// The run's id: the high half of its block-cache keys.
    #[inline]
    pub(crate) fn run_id(&self) -> u64 {
        self.run_id
    }

    /// Mark the run as superseded; its file is removed when the last [`SsTable`]
    /// handle to it is dropped.
    pub(crate) fn mark_obsolete(&self) {
        self.obsolete.store(true, Ordering::Release);
    }

    /// Look up `key`, returning its [`Record`] if this run contains it.
    ///
    /// The single candidate block is served from the shared block cache when
    /// it is there, so a repeat lookup over a hot block does no I/O, checksum,
    /// or parse. Otherwise the block is read and checked, and searched where it
    /// lies: only the entry found is copied out. The block enters the cache,
    /// decoded, when it misses a second time within the cache's admission
    /// window (see [`BlockCache::admit`](crate::cache::BlockCache::admit)), so
    /// a walk over many blocks read once does not pay for decoding them all.
    pub(crate) fn lookup(&self, key: &[u8]) -> Result<Option<Record>> {
        self.lookup_with(key, |entry| Record::from(entry))
    }

    /// Whether the run holds `key` live, or deleted, or not at all: the same
    /// search as [`lookup`](Self::lookup), without copying the value.
    pub(crate) fn lookup_live(&self, key: &[u8]) -> Result<Option<bool>> {
        self.lookup_with(key, |entry| !matches!(entry, Stored::Tombstone))
    }

    /// What `take` makes of the entry of `key`, if the run has one.
    fn lookup_with<T>(&self, key: &[u8], take: impl Fn(Stored<'_>) -> T) -> Result<Option<T>> {
        let Some((block_idx, handles)) = self.find_block(key)? else {
            return Ok(None);
        };
        let handle = handle_of(&handles, block_idx)?;
        let Some(cache) = &self.cache else {
            return search_in_place(&self.read_checked(handle)?, key, take);
        };
        let cache_key = BlockKey::data(self.run_id, block_idx as u32);
        if let Some(block) = cache.get(cache_key) {
            return Ok(search_decoded(&block, key, take));
        }
        let bytes = self.read_checked(handle)?;
        if !cache.admit(cache_key) {
            return search_in_place(&bytes, key, take);
        }
        let block = Arc::new(decode_block(&bytes)?);
        let found = search_decoded(&block, key, take);
        let charge = crate::cache::charge_of(&block);
        cache.insert(cache_key, block, charge);
        Ok(found)
    }

    /// The data blocks in the run.
    pub(crate) fn block_count(&self) -> usize {
        match &self.index {
            Index::Whole(index) => index.len(),
            Index::Paged(paged) => paged.blocks,
        }
    }

    /// The block that holds `key` if any block does, and the handles around
    /// it. A paged index reads the partition through the cache, and caches
    /// it when it was not.
    fn find_block(&self, key: &[u8]) -> Result<Option<(usize, Handles<'_>)>> {
        match &self.index {
            Index::Whole(index) => {
                let i = index.partition_point(|h| h.last_key.as_slice() < key);
                Ok((i < index.len()).then_some((i, Handles::Whole(index))))
            }
            Index::Paged(paged) => {
                let p = paged.parts.partition_point(|h| h.last_key.as_slice() < key);
                if p >= paged.parts.len() {
                    return Ok(None);
                }
                let part = self.partition(paged, p, true)?;
                // The partition's last key is at or past `key` (checked when
                // it was read), so a block in it holds the key if any does.
                let j = part.partition_point(|h| h.last_key.as_slice() < key);
                let base = p * INDEX_PARTITION;
                Ok(Some((base + j, Handles::Part { part, base })))
            }
        }
    }

    /// The handles around block `i`: the whole index, or its partition read
    /// through the cache (and cached, with `populate`).
    fn handles_at(&self, i: usize, populate: bool) -> Result<Handles<'_>> {
        match &self.index {
            Index::Whole(index) => Ok(Handles::Whole(index)),
            Index::Paged(paged) => {
                let p = i / INDEX_PARTITION;
                let part = self.partition(paged, p, populate)?;
                Ok(Handles::Part {
                    part,
                    base: p * INDEX_PARTITION,
                })
            }
        }
    }

    /// The last key of the block before block `i`, if there is one.
    fn last_key_before<'h>(&'h self, handles: &'h Handles<'_>, i: usize) -> Option<&'h [u8]> {
        let prev = i.checked_sub(1)?;
        if let Some(handle) = handles.get(prev) {
            return Some(&handle.last_key);
        }
        match &self.index {
            Index::Whole(index) => index.get(prev).map(|h| h.last_key.as_slice()),
            // The block before a partition's first is the previous
            // partition's last.
            Index::Paged(paged) => paged
                .parts
                .get(prev / INDEX_PARTITION)
                .map(|p| p.last_key.as_slice()),
        }
    }

    /// Index partition `p`: from the cache, or read from the file and
    /// checked, then cached with `populate`. A partition is cached on its
    /// first read: it serves the lookups of every block it names.
    fn partition(&self, paged: &Paged, p: usize, populate: bool) -> Result<Arc<IndexPart>> {
        let key = BlockKey::index(self.run_id, p as u32);
        if let Some(part) = self.cache.as_ref().and_then(|cache| cache.get_index(key)) {
            return Ok(part);
        }
        let part = Arc::new(paged.read(&self.file, p)?);
        if populate {
            if let Some(cache) = &self.cache {
                cache.insert_index(key, Arc::clone(&part));
            }
        }
        Ok(part)
    }

    /// Read and decode the data block `handle` names, verifying its
    /// checksum. This is the uncached read; the sequential cursor uses it
    /// directly so a scan or compaction does not pollute the cache.
    fn read_block(&self, handle: &BlockHandle, values: Values) -> Result<DecodedBlock> {
        decode_block_for(&self.read_checked(handle)?, values)
    }

    /// Read every data block and check it against the index, without keeping
    /// any. Blocks that lie side by side are read together.
    pub(crate) fn verify(&self) -> Result<()> {
        /// Bytes read at a time, unless one block is longer.
        const SPAN: u64 = 1 << 20;
        let mut buf = Vec::new();
        let mut next = 0;
        while next < self.block_count() {
            let handles = self.handles_at(next, false)?;
            let first = handle_of(&handles, next)?;
            let start = first.offset;
            let mut end = start;
            let mut last = next;
            while let Some(handle) = handles.get(last) {
                let reach = handle.offset + u64::from(handle.len);
                if handle.offset != end || (last > next && reach - start > SPAN) {
                    break;
                }
                end = reach;
                last += 1;
            }
            buf.resize(usize_of(end - start)?, 0);
            pread_exact(&self.file, &mut buf, start)
                .map_err(|e| Error::io("read data block", e))?;
            for i in next..last {
                let handle = handle_of(&handles, i)?;
                let from = usize_of(handle.offset - start)?;
                if crc32c(&buf[from..from + handle.len as usize]) != handle.crc {
                    return Err(Error::corruption("data block checksum mismatch"));
                }
            }
            next = last;
        }
        Ok(())
    }

    /// The raw positioned read of the block `handle` names, its checksum
    /// verified.
    fn read_checked(&self, handle: &BlockHandle) -> Result<Vec<u8>> {
        #[cfg(all(test, feature = "bloom"))]
        block_reads::record();
        let mut buf = vec![0u8; handle.len as usize];
        pread_exact(&self.file, &mut buf, handle.offset)
            .map_err(|e| Error::io("read data block", e))?;
        if crc32c(&buf) != handle.crc {
            return Err(Error::corruption("data block checksum mismatch"));
        }
        Ok(buf)
    }

    /// A cursor over every entry in the run, in ascending key order.
    pub(crate) fn cursor(&self) -> RunCursor<'_> {
        RunCursor::new(self, Values::Kept)
    }

    /// A cursor that starts at the first block that can hold a key at or
    /// after `start`, found in the block index. That first block is read
    /// through the shared block cache as a point lookup's is (served when
    /// cached, admitted on a second miss), and the cursor starts inside it at
    /// the first key not below `start`; the blocks after it are read
    /// uncached, so a long scan does not push hot blocks out. An entry equal
    /// to an excluded `start` still comes out; the caller skips it. Without a
    /// cache, the first block is read when the cursor is first used, and its
    /// entries below `start` come out first. With [`Values::Skipped`] each
    /// value a block holds comes out empty.
    pub(crate) fn cursor_from(&self, start: Bound<&[u8]>, values: Values) -> RunCursor<'_> {
        let mut cursor = RunCursor::new(self, values);
        let key = match start {
            Bound::Included(key) | Bound::Excluded(key) => Some(key),
            Bound::Unbounded => None,
        };
        let found = match key {
            Some(key) => self.find_block(key),
            None if self.block_count() == 0 => Ok(None),
            None => self.handles_at(0, true).map(|handles| Some((0, handles))),
        };
        let (first, handles) = match found {
            Ok(Some(found)) => found,
            Ok(None) => {
                cursor.next_block = self.block_count();
                return cursor;
            }
            Err(e) => {
                cursor.error = Some(e);
                return cursor;
            }
        };
        cursor.next_block = first;
        cursor.handles = Some(handles);
        let Some(cache) = &self.cache else {
            return cursor;
        };
        let block = self
            .first_block(cache, first, cursor.handles.as_ref(), values)
            .and_then(|block| {
                cursor.check_block(block.as_ref())?;
                Ok(block)
            });
        match block {
            Ok(block) => {
                let at = key.map_or(0, |key| {
                    block.as_ref().partition_point(|(k, _)| k.as_slice() < key)
                });
                cursor.block = match block {
                    FirstBlock::Shared(block) => Entries::Shared(block, at, values),
                    FirstBlock::Read(mut entries) => {
                        drop(entries.drain(..at));
                        Entries::Owned(entries.into_iter())
                    }
                };
                cursor.next_block = first + 1;
            }
            Err(e) => cursor.error = Some(e),
        }
        cursor
    }

    /// Block `i` for the start of a scan: from the cache, or read and then
    /// cached when it misses a second time (as [`lookup`](Self::lookup)).
    fn first_block(
        &self,
        cache: &BlockCache,
        i: usize,
        handles: Option<&Handles<'_>>,
        values: Values,
    ) -> Result<FirstBlock> {
        let cache_key = BlockKey::data(self.run_id, i as u32);
        if let Some(block) = cache.get(cache_key) {
            return Ok(FirstBlock::Shared(block));
        }
        let handle = handles
            .and_then(|handles| handles.get(i))
            .ok_or_else(|| Error::corruption("block outside the run's index"))?;
        let bytes = self.read_checked(handle)?;
        if !cache.admit(cache_key) {
            return Ok(FirstBlock::Read(decode_block_for(&bytes, values)?));
        }
        // The cache serves every kind of read, so what it holds is whole.
        let block = Arc::new(decode_block(&bytes)?);
        let charge = crate::cache::charge_of(&block);
        cache.insert(cache_key, Arc::clone(&block), charge);
        Ok(FirstBlock::Shared(block))
    }
}

impl Drop for SsTable {
    fn drop(&mut self) {
        // A cache shared with other engines outlives this one: take this
        // run's blocks out of it. An engine's own cache goes with the engine.
        if let Some(cache) = self.cache.as_ref().filter(|cache| cache.is_shared()) {
            cache.forget_run(self.run_id);
        }
        if self.obsolete.load(Ordering::Acquire) {
            // Best effort: the run is already out of the live set, so a failed
            // unlink only leaves a file that the next open will reclaim as an
            // orphan. The handle is still open here (`file` drops after this
            // runs); the removal works on Windows because the standard library
            // opens files with delete sharing. The bloom sidecar is removed
            // alongside the run it describes. A store that deletes securely
            // queues both to be wiped off this (perhaps a reader's) thread.
            if let Some(graveyard) = &self.graveyard {
                graveyard.bury(self.path.clone());
                graveyard.bury(bloom::sidecar_path(&self.path));
                return;
            }
            let _ = crate::disk::remove_file(&self.path);
            let _ = crate::disk::remove_file(bloom::sidecar_path(&self.path));
        }
    }
}

/// The first block of a scan: shared with the block cache, or read for the
/// scan alone.
enum FirstBlock {
    Shared(Arc<DecodedBlock>),
    Read(DecodedBlock),
}

impl AsRef<DecodedBlock> for FirstBlock {
    fn as_ref(&self) -> &DecodedBlock {
        match self {
            FirstBlock::Shared(block) => block,
            FirstBlock::Read(block) => block,
        }
    }
}

/// The entries a cursor takes from its current block.
#[derive(Debug)]
enum Entries {
    /// A block read for this cursor alone.
    Owned(std::vec::IntoIter<(Vec<u8>, Record)>),
    /// A block the cache holds, from the entry at the index on; each entry
    /// taken is copied out.
    Shared(Arc<DecodedBlock>, usize, Values),
}

/// Whether a read wants the values its runs hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Values {
    Kept,
    /// Only the keys: a value is not copied, and reads as empty.
    Skipped,
}

impl Entries {
    fn next(&mut self) -> Option<(Vec<u8>, Record)> {
        match self {
            Entries::Owned(entries) => entries.next(),
            Entries::Shared(block, at, values) => {
                let (key, record) = block.get(*at)?;
                *at += 1;
                let record = match values {
                    Values::Kept => record.clone(),
                    Values::Skipped => Record::without_value(record.as_stored()),
                };
                Some((key.clone(), record))
            }
        }
    }
}

/// A peeking cursor over a run's entries, reading one block at a time.
///
/// Block read or decode errors are captured and surfaced through
/// [`error`](RunCursor::error); once an error occurs the cursor reports no more
/// entries, so a merge can drain every cursor and then check them all.
#[derive(Debug)]
pub(crate) struct RunCursor<'a> {
    table: &'a SsTable,
    /// The handles around `next_block` (a paged index's partition), read
    /// when the cursor reaches a block they do not hold.
    handles: Option<Handles<'a>>,
    next_block: usize,
    block: Entries,
    peeked: Option<(Vec<u8>, Record)>,
    error: Option<Error>,
    values: Values,
}

impl<'a> RunCursor<'a> {
    fn new(table: &'a SsTable, values: Values) -> Self {
        RunCursor {
            table,
            handles: None,
            next_block: 0,
            block: Entries::Owned(Vec::new().into_iter()),
            peeked: None,
            error: None,
            values,
        }
    }

    /// Ensure `peeked` holds the next entry, loading blocks as needed.
    fn fill(&mut self) {
        if self.peeked.is_some() || self.error.is_some() {
            return;
        }
        loop {
            if let Some(entry) = self.block.next() {
                self.peeked = Some(entry);
                return;
            }
            if self.next_block >= self.table.block_count() {
                return; // exhausted
            }
            if self
                .handles
                .as_ref()
                .is_none_or(|handles| handles.get(self.next_block).is_none())
            {
                // The rest of a scan does not cache what it reads.
                match self.table.handles_at(self.next_block, false) {
                    Ok(handles) => self.handles = Some(handles),
                    Err(e) => {
                        self.error = Some(e);
                        return;
                    }
                }
            }
            let read = handle_of(self.handles.as_ref(), self.next_block)
                .and_then(|handle| self.table.read_block(handle, self.values))
                .and_then(|entries| {
                    self.check_block(&entries)?;
                    Ok(entries)
                });
            match read {
                Ok(entries) => {
                    self.next_block += 1;
                    self.block = Entries::Owned(entries.into_iter());
                }
                Err(e) => {
                    self.error = Some(e);
                    return;
                }
            }
        }
    }

    /// Check that the block about to be read keeps the run in order: its
    /// last key is the one the index records for it, and its first key is
    /// above the previous block's. The block's own decode checked the order
    /// inside it. A merge relies on every source being in order; without
    /// this a run whose blocks overlap (each with a valid checksum) would
    /// make it emit keys out of order.
    fn check_block(&self, entries: &DecodedBlock) -> Result<()> {
        let i = self.next_block;
        let handles = self
            .handles
            .as_ref()
            .ok_or_else(|| Error::corruption("block outside the run's index"))?;
        let last = entries.last().map(|(k, _)| k.as_slice());
        if last != Some(handle_of(Some(handles), i)?.last_key.as_slice()) {
            return Err(Error::corruption(
                "block's last key does not match the index",
            ));
        }
        if let (Some(prev), Some((first, _))) =
            (self.table.last_key_before(handles, i), entries.first())
        {
            if first.as_slice() <= prev {
                return Err(Error::corruption(
                    "keys not strictly increasing across blocks",
                ));
            }
        }
        Ok(())
    }

    /// The key of the next entry, or `None` if exhausted or errored.
    pub(crate) fn peek_key(&mut self) -> Option<&[u8]> {
        self.fill();
        self.peeked.as_ref().map(|(k, _)| k.as_slice())
    }

    /// Take the next entry, advancing the cursor.
    pub(crate) fn next_entry(&mut self) -> Option<(Vec<u8>, Record)> {
        self.fill();
        self.peeked.take()
    }

    /// The error that stopped the cursor, if any.
    #[cfg(test)]
    pub(crate) fn error(&self) -> Option<&Error> {
        self.error.as_ref()
    }

    /// Take the error that stopped the cursor, if any, leaving it cleared.
    pub(crate) fn take_error(&mut self) -> Option<Error> {
        self.error.take()
    }
}

/// Streaming writer for a sorted run. Entries must be supplied in strictly
/// ascending key order; [`push`](SsTableWriter::push) refuses any other.
pub(crate) struct SsTableWriter {
    out: BufWriter<File>,
    offset: u64,
    block_buf: Vec<u8>,
    block_last_key: Vec<u8>,
    index: Vec<BlockHandle>,
    /// The heap `index` holds so far, as [`index_heap`] counts it.
    index_heap: usize,
    entry_count: u64,
}

impl SsTableWriter {
    /// Create a new run file at `path`, truncating any existing file, and write
    /// the header.
    pub(crate) fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| Error::io("create sorted run", e))?;
        let mut out = BufWriter::new(file);
        out.write_all(MAGIC)
            .map_err(|e| Error::io("write run magic", e))?;
        Ok(SsTableWriter {
            out,
            offset: MAGIC.len() as u64,
            block_buf: Vec::with_capacity(TARGET_BLOCK_SIZE + 256),
            block_last_key: Vec::new(),
            index: Vec::new(),
            index_heap: 0,
            entry_count: 0,
        })
    }

    /// The heap the writer holds now: its output buffer, the block being
    /// built, and the index so far.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.out.capacity()
            + self.block_buf.capacity()
            + self.block_last_key.capacity()
            + self.index_heap
    }

    /// Append one entry. Keys must arrive in strictly ascending order.
    ///
    /// # Errors
    ///
    /// [`Error::Corruption`] when `key` is not above the previous key: the
    /// source feeding the writer (a merge of runs) is out of order, and the
    /// run would fail its own checks when read.
    pub(crate) fn push<'e>(&mut self, key: &[u8], entry: impl Into<Stored<'e>>) -> Result<()> {
        let entry = entry.into();
        // The engine's write methods already enforce these limits; checking
        // again here guarantees a run is never written that a reader rejects.
        format::check_stored(key, entry)?;
        if self.entry_count > 0 && key <= self.block_last_key.as_slice() {
            return Err(Error::corruption(
                "a run was given keys out of order to write",
            ));
        }
        format::encode_stored(&mut self.block_buf, key, entry);
        self.block_last_key.clear();
        self.block_last_key.extend_from_slice(key);
        self.entry_count += 1;

        if self.block_buf.len() >= TARGET_BLOCK_SIZE {
            self.flush_block()?;
        }
        Ok(())
    }

    /// Write the current block to disk and record its index handle.
    fn flush_block(&mut self) -> Result<()> {
        if self.block_buf.is_empty() {
            return Ok(());
        }
        let crc = crc32c(&self.block_buf);
        let len = u32::try_from(self.block_buf.len())
            .map_err(|_| Error::corruption("data block larger than u32"))?;
        self.out
            .write_all(&self.block_buf)
            .map_err(|e| Error::io("write data block", e))?;
        self.index_heap += std::mem::size_of::<BlockHandle>() + self.block_last_key.len() + 16;
        self.index.push(BlockHandle {
            // Kept in `block_last_key` too: the next push compares with it.
            last_key: self.block_last_key.clone(),
            offset: self.offset,
            len,
            crc,
        });
        self.offset += u64::from(len);
        self.block_buf.clear();
        Ok(())
    }

    /// Flush the final block, write the footer check, the index, and the
    /// footer, and `fsync`.
    pub(crate) fn finish(mut self) -> Result<()> {
        self.flush_block()?;

        let index_offset = self.offset + FOOTER_CHECK_LEN as u64;
        let mut index_bytes = Vec::new();
        for handle in &self.index {
            format::encode_index_entry(
                &mut index_bytes,
                &handle.last_key,
                handle.offset,
                handle.len,
                handle.crc,
            );
        }
        let index_crc = crc32c(&index_bytes);
        let index_len = index_bytes.len() as u64;
        let footer = format::encode_footer(self.entry_count, index_offset, index_len, index_crc);
        self.out
            .write_all(&format::encode_footer_check(&footer))
            .map_err(|e| Error::io("write run footer check", e))?;
        self.out
            .write_all(&index_bytes)
            .map_err(|e| Error::io("write run index", e))?;

        self.out
            .write_all(&footer)
            .map_err(|e| Error::io("write run footer", e))?;

        let file = self
            .out
            .into_inner()
            .map_err(|e| Error::io("flush run buffer", e.into_error()))?;
        file.sync_all()
            .map_err(|e| Error::io("flush run to stable storage", e))?;
        Ok(())
    }
}

/// Decode an index block into block handles, validating bounds, ordering, and
/// that every block lies inside the data region `[8, data_end)`.
fn parse_index(bytes: &[u8], data_end: u64) -> Result<Vec<BlockHandle>> {
    IndexEntries::new(bytes, data_end)
        .map(|entry| {
            entry.map(|e| BlockHandle {
                last_key: e.last_key.to_vec(),
                offset: e.offset,
                len: e.len,
                crc: e.crc,
            })
        })
        .collect()
}

/// The top level of a paged index over the index block `bytes`: one entry
/// per [`INDEX_PARTITION`] records, with the records' place in the file and
/// their CRC32C. Validates every record as [`parse_index`] does, without
/// keeping them.
fn page_index(bytes: &[u8], data_end: u64) -> Result<Paged> {
    let mut entries = IndexEntries::new(bytes, data_end);
    let mut parts = Vec::new();
    let (mut start, mut in_part, mut blocks) = (0usize, 0usize, 0usize);
    let mut last: &[u8] = &[];
    let close =
        |start: usize, end: usize, last: &[u8], parts: &mut Vec<PartHandle>| -> Result<()> {
            parts.push(PartHandle {
                last_key: last.to_vec(),
                offset: data_end + start as u64,
                len: u32::try_from(end - start)
                    .map_err(|_| Error::corruption("index partition too large"))?,
                crc: crc32c(&bytes[start..end]),
            });
            Ok(())
        };
    while let Some(entry) = entries.next() {
        last = entry?.last_key;
        blocks += 1;
        in_part += 1;
        if in_part == INDEX_PARTITION {
            let end = entries.position();
            close(start, end, last, &mut parts)?;
            (start, in_part) = (end, 0);
        }
    }
    if in_part > 0 {
        close(start, bytes.len(), last, &mut parts)?;
    }
    parts.shrink_to_fit();
    Ok(Paged {
        parts,
        blocks,
        data_end,
    })
}

/// The handle of block `i` in `handles`.
fn handle_of<'h>(handles: impl Into<Option<&'h Handles<'h>>>, i: usize) -> Result<&'h BlockHandle> {
    handles
        .into()
        .and_then(|handles| handles.get(i))
        .ok_or_else(|| Error::corruption("block outside the run's index"))
}

/// What `take` makes of the record of `key` in a decoded block.
fn search_decoded<T>(
    block: &DecodedBlock,
    key: &[u8],
    take: impl Fn(Stored<'_>) -> T,
) -> Option<T> {
    block
        .iter()
        .find(|(k, _)| k.as_slice() == key)
        .map(|(_, r)| take(r.as_stored()))
}

/// What `take` makes of the record of `key` in the checked data block
/// `bytes`, parsed in place up to the first key at or past it: nothing is
/// copied but what `take` copies.
/// Bounds and key order are validated as far as the parse goes, as
/// [`decode_block`] validates them for the whole block.
fn search_in_place<T>(
    bytes: &[u8],
    key: &[u8],
    take: impl Fn(Stored<'_>) -> T,
) -> Result<Option<T>> {
    for item in BlockEntries::new(bytes) {
        let (k, entry) = item?;
        match k.cmp(key) {
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Equal => return Ok(Some(take(entry))),
            std::cmp::Ordering::Greater => return Ok(None),
        }
    }
    Ok(None)
}

/// Decode a data block into its entries, validating bounds and ordering.
fn decode_block(bytes: &[u8]) -> Result<DecodedBlock> {
    decode_block_for(bytes, Values::Kept)
}

/// [`decode_block`] for a read that may not want the values.
fn decode_block_for(bytes: &[u8], values: Values) -> Result<DecodedBlock> {
    let mut entries = Vec::new();
    for item in BlockEntries::new(bytes) {
        let (key, entry) = item?;
        let record = match values {
            Values::Kept => Record::from(entry),
            Values::Skipped => Record::without_value(entry),
        };
        entries.push((key.to_vec(), record));
    }
    Ok(entries)
}

/// Convert an on-disk `u64` length to `usize`, rejecting values too large for
/// the platform rather than truncating.
fn usize_of(len: u64) -> Result<usize> {
    usize::try_from(len).map_err(|_| Error::corruption("length exceeds platform usize"))
}

/// Positioned read of exactly `buf.len()` bytes at `offset` (Unix `pread`).
#[cfg(unix)]
pub(crate) fn pread_exact(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

/// Positioned read of exactly `buf.len()` bytes at `offset` (Windows
/// `seek_read`, looped to fill the buffer).
#[cfg(windows)]
pub(crate) fn pread_exact(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut read = 0usize;
    while read < buf.len() {
        let n = file.seek_read(&mut buf[read..], offset + read as u64)?;
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        read += n;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn write_run(path: &Path, entries: &[(&[u8], Record)]) {
        let mut w = SsTableWriter::create(path).unwrap();
        for (k, r) in entries {
            w.push(k, r.as_stored()).unwrap();
        }
        w.finish().unwrap();
    }

    fn val(v: &[u8]) -> Record {
        Record::Value(v.to_vec())
    }

    fn count(t: &SsTable) -> usize {
        let mut cur = t.cursor();
        let mut n = 0;
        while cur.next_entry().is_some() {
            n += 1;
        }
        n
    }

    #[test]
    fn test_roundtrip_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        write_run(&path, &[(b"key", val(b"value"))]);
        let t = SsTable::open(&path).unwrap();
        assert_eq!(count(&t), 1);
        assert_eq!(t.lookup(b"key").unwrap(), Some(val(b"value")));
    }

    /// The in-place search answers what the decoded block answers, for
    /// every key in it, between its keys, and before and after them.
    #[test]
    fn test_in_place_search_matches_the_decoded_block() {
        let mut entries: Vec<(Vec<u8>, Record)> = Vec::new();
        for i in 0..200u32 {
            let key = format!("k{:05}", i * 2).into_bytes();
            let record = if i % 9 == 0 {
                Record::Tombstone
            } else {
                Record::Value(vec![i as u8; (i % 17) as usize])
            };
            entries.push((key, record));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        let refs: Vec<(&[u8], Record)> = entries
            .iter()
            .map(|(k, r)| (k.as_slice(), r.clone()))
            .collect();
        write_run(&path, &refs);
        let t = SsTable::open(&path).unwrap();
        for i in 0..t.block_count() {
            let handles = t.handles_at(i, false).unwrap();
            let bytes = t.read_checked(handle_of(&handles, i).unwrap()).unwrap();
            let block = decode_block(&bytes).unwrap();
            let mut probes: Vec<Vec<u8>> = vec![Vec::new(), b"k".to_vec(), b"z".to_vec()];
            for (key, _) in &block {
                probes.push(key.clone());
                let mut after = key.clone();
                after.push(0);
                probes.push(after);
            }
            for probe in probes {
                assert_eq!(
                    search_in_place(&bytes, &probe, |e| Record::from(e)).unwrap(),
                    search_decoded(&block, &probe, |e| Record::from(e)),
                    "{probe:?}"
                );
            }
        }
    }

    /// A block whose keys are out of order fails the in-place search when
    /// the search reaches the bad pair, as decoding it fails.
    #[test]
    fn test_in_place_search_refuses_unordered_keys() {
        let mut bytes = Vec::new();
        for key in [&b"b"[..], b"a"] {
            bytes.extend_from_slice(&(key.len() as u32).to_le_bytes());
            bytes.extend_from_slice(key);
            bytes.push(0); // a value record
            bytes.extend_from_slice(&1u32.to_le_bytes());
            bytes.push(b'v');
        }
        assert!(decode_block(&bytes).is_err());
        // Stops at "b", before the bad pair.
        assert_eq!(
            search_in_place(&bytes, b"a", |e| Record::from(e)).unwrap(),
            None
        );
        // Passes "b" and reaches "a" after it.
        assert!(search_in_place(&bytes, b"c", |e| Record::from(e)).is_err());
        assert_eq!(
            search_in_place(&bytes, b"b", |e| Record::from(e)).unwrap(),
            Some(Record::Value(b"v".to_vec()))
        );
    }

    #[test]
    fn test_roundtrip_tombstone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        write_run(&path, &[(b"gone", Record::Tombstone)]);
        let t = SsTable::open(&path).unwrap();
        assert_eq!(t.lookup(b"gone").unwrap(), Some(Record::Tombstone));
    }

    #[test]
    fn test_lookup_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        write_run(&path, &[(b"a", val(b"1")), (b"c", val(b"3"))]);
        let t = SsTable::open(&path).unwrap();
        assert_eq!(t.lookup(b"b").unwrap(), None);
        assert_eq!(t.lookup(b"z").unwrap(), None);
        assert_eq!(t.lookup(b"").unwrap(), None);
    }

    #[test]
    fn test_empty_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        write_run(&path, &[]);
        let t = SsTable::open(&path).unwrap();
        assert_eq!(count(&t), 0);
        assert_eq!(t.lookup(b"anything").unwrap(), None);
        assert!(t.cursor().peek_key().is_none());
    }

    #[test]
    fn test_multi_block_roundtrip_and_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        // Each value ~200 bytes; thousands of entries force many blocks.
        let mut entries = Vec::new();
        for i in 0..5_000u32 {
            entries.push((format!("key{i:06}").into_bytes(), val(&[b'x'; 200])));
        }
        let refs: Vec<(&[u8], Record)> = entries
            .iter()
            .map(|(k, r)| (k.as_slice(), r.clone()))
            .collect();
        write_run(&path, &refs);

        let t = SsTable::open(&path).unwrap();
        assert!(t.block_count() > 1, "expected multiple blocks");
        assert_eq!(count(&t), 5_000);

        // Random lookups.
        assert_eq!(t.lookup(b"key000000").unwrap(), Some(val(&[b'x'; 200])));
        assert_eq!(t.lookup(b"key004999").unwrap(), Some(val(&[b'x'; 200])));
        assert_eq!(t.lookup(b"key005000").unwrap(), None);

        // Cursor yields all entries in order.
        let mut cur = t.cursor();
        let mut count = 0u32;
        let mut last: Option<Vec<u8>> = None;
        while let Some((k, _)) = cur.next_entry() {
            if let Some(p) = last {
                assert!(p < k);
            }
            last = Some(k);
            count += 1;
        }
        assert!(cur.error().is_none());
        assert_eq!(count, 5_000);
    }

    #[test]
    fn test_large_value_single_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        let big = vec![0xABu8; 100_000];
        write_run(&path, &[(b"k", val(&big))]);
        let t = SsTable::open(&path).unwrap();
        assert_eq!(t.lookup(b"k").unwrap(), Some(val(&big)));
    }

    #[test]
    fn test_bad_magic_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        std::fs::write(&path, vec![0u8; 64]).unwrap();
        assert!(SsTable::open(&path).is_err());
    }

    #[test]
    fn test_corrupted_block_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        write_run(&path, &[(b"a", val(b"hello")), (b"b", val(b"world"))]);
        // Flip a byte in the first data block (just past the magic).
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[10] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let t = SsTable::open(&path).unwrap(); // index still valid
        assert!(matches!(t.lookup(b"a"), Err(Error::Corruption { .. })));
    }

    /// A run of `n` keys of 200-byte values: many blocks, so several index
    /// partitions.
    fn many_blocks(path: &Path, n: u32) -> Vec<Vec<u8>> {
        let keys: Vec<Vec<u8>> = (0..n).map(|i| format!("key{i:06}").into_bytes()).collect();
        let refs: Vec<(&[u8], Record)> = keys
            .iter()
            .map(|k| (k.as_slice(), val(&[b'x'; 200])))
            .collect();
        write_run(path, &refs);
        keys
    }

    /// A paged index answers as the whole one does, holds a fraction of it,
    /// and caches each partition it reads.
    #[test]
    fn test_paged_index_matches_the_whole_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        let keys = many_blocks(&path, 2_000);
        let whole = SsTable::open(&path).unwrap();
        let mut paged = SsTable::open_with(&path, true).unwrap();
        let cache = BlockCache::new(1 << 20);
        paged.attach_cache(Arc::clone(&cache));
        assert_eq!(paged.block_count(), whole.block_count());
        assert!(whole.block_count() > 8 * INDEX_PARTITION);
        assert!(paged.index_bytes() * 3 < whole.index_bytes());

        for key in &keys {
            assert_eq!(paged.lookup(key).unwrap(), whole.lookup(key).unwrap());
            let mut absent = key.clone();
            absent.push(0);
            assert_eq!(paged.lookup(&absent).unwrap(), None);
        }
        assert_eq!(paged.lookup(b"a").unwrap(), None);
        assert_eq!(paged.lookup(b"z").unwrap(), None);
        let partitions = whole.block_count().div_ceil(INDEX_PARTITION);
        assert!(cache.usage().1 >= partitions, "every partition is cached");

        // Scans from every block boundary and between them.
        for start in keys.iter().step_by(7) {
            let read = |t: &SsTable| {
                let mut cursor = t.cursor_from(Bound::Included(start.as_slice()), Values::Kept);
                let mut out = Vec::new();
                while let Some((k, _)) = cursor.next_entry() {
                    // Without a cache the first block's keys below the start
                    // come out too; the caller skips them.
                    if k >= *start {
                        out.push(k);
                    }
                }
                assert!(cursor.take_error().is_none());
                out
            };
            assert_eq!(read(&paged), read(&whole));
        }
        assert_eq!(count(&paged), 2_000);
    }

    /// A byte of the index changed in the file after the run was opened is
    /// caught when its partition is read, as a data block's would be.
    #[test]
    fn test_paged_index_catches_a_changed_partition() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        let keys = many_blocks(&path, 2_000);
        let paged = SsTable::open_with(&path, true).unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        let footer = &bytes[bytes.len() - FOOTER_LEN..];
        let index_offset = u64::from_le_bytes(footer[8..16].try_into().unwrap()) as usize;
        // The fourth byte of the first record's key: in partition 0.
        bytes[index_offset + 7] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();

        let checksum = "index partition checksum mismatch";
        assert!(matches!(
            paged.lookup(&keys[0]),
            Err(Error::Corruption { reason }) if reason == checksum
        ));
        let mut cursor = paged.cursor();
        while cursor.next_entry().is_some() {}
        assert!(matches!(
            cursor.take_error(),
            Some(Error::Corruption { reason }) if reason == checksum
        ));
        // The other partitions still serve.
        assert!(paged.lookup(keys.last().unwrap()).unwrap().is_some());
        // Opened again, the run is refused as before.
        assert!(SsTable::open_with(&path, true).is_err());
    }

    #[test]
    fn test_obsolete_drop_removes_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        write_run(&path, &[(b"k", val(b"v"))]);
        let t = SsTable::open(&path).unwrap();
        t.mark_obsolete();
        drop(t);
        assert!(!path.exists());
    }

    #[test]
    fn test_non_obsolete_drop_keeps_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        write_run(&path, &[(b"k", val(b"v"))]);
        let t = SsTable::open(&path).unwrap();
        drop(t);
        assert!(path.exists());
    }

    /// The in-memory `RunWriter` and the engine's file writer must produce the
    /// same bytes, and each side must read what the other wrote.
    #[test]
    fn test_file_writer_and_run_writer_are_byte_identical() {
        use crate::format::{Entry, RunReader, RunWriter};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        let mut entries = Vec::new();
        for i in 0..3_000u32 {
            let key = format!("key{i:06}").into_bytes();
            let rec = if i % 7 == 0 {
                Record::Tombstone
            } else {
                val(&vec![b'v'; (i % 300) as usize])
            };
            entries.push((key, rec));
        }
        let refs: Vec<(&[u8], Record)> = entries
            .iter()
            .map(|(k, r)| (k.as_slice(), r.clone()))
            .collect();
        write_run(&path, &refs);

        let mut w = RunWriter::new();
        for (k, r) in &entries {
            match r {
                Record::Value(v) => w.put(k, v).unwrap(),
                Record::Tombstone => w.delete(k).unwrap(),
                Record::Pointer(_) => panic!("no pointers in this run"),
            }
        }
        let in_memory = w.finish();
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(in_memory, on_disk);

        // RunReader reads the engine's file ...
        let run = RunReader::new(&on_disk).unwrap();
        assert_eq!(run.entry_count(), 3_000);
        let read: Vec<(Vec<u8>, Record)> = run
            .iter()
            .map(|r| {
                let (k, e) = r.unwrap();
                (k.to_vec(), Record::from(e))
            })
            .collect();
        assert_eq!(read, entries);
        assert_eq!(run.get(b"key000007").unwrap(), Some(Entry::Tombstone));

        // ... and the engine opens the RunWriter's output.
        let path2 = dir.path().join("run2.sst");
        std::fs::write(&path2, &in_memory).unwrap();
        let t = SsTable::open(&path2).unwrap();
        assert_eq!(count(&t), 3_000);
        assert_eq!(t.lookup(b"key000001").unwrap(), Some(val(b"v")));
        assert_eq!(t.lookup(b"key000007").unwrap(), Some(Record::Tombstone));
    }

    #[test]
    fn test_index_pointing_outside_data_region_is_corruption() {
        use crate::format::{Entry, encode_entry, encode_footer, encode_index_entry};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sst");
        let mut out = MAGIC.to_vec();
        let mut block = Vec::new();
        encode_entry(&mut block, b"k", Entry::Value(b"v"));
        out.extend_from_slice(&block);
        let index_offset = out.len() as u64;
        let mut index = Vec::new();
        // Claims the block runs into the index.
        encode_index_entry(&mut index, b"k", 8, block.len() as u32 + 4, crc32c(&block));
        out.extend_from_slice(&index);
        out.extend_from_slice(&encode_footer(
            1,
            index_offset,
            index.len() as u64,
            crc32c(&index),
        ));
        std::fs::write(&path, &out).unwrap();
        assert!(matches!(
            SsTable::open(&path),
            Err(Error::Corruption { .. })
        ));
    }
}
