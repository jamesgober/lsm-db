//! The storage engine.
//!
//! [`Lsm`] ties the in-memory memtable and the on-disk runs into the
//! log-structured merge write path. Writes accumulate in the memtable; when it
//! fills it is flushed to a new sorted run; a background thread compacts the runs
//! into one when they grow too numerous. Reads consult the memtable, then each
//! run newest first, merging where a range is requested.
//!
//! ## Concurrency
//!
//! Engine state — the memtable and the ordered list of runs — lives behind a
//! single [`RwLock`]. Reads snapshot what they need (a value, or the run handles
//! and a memtable slice) under the read lock, then do their file I/O without
//! holding it. Writes take the write lock. A flush holds the write lock while
//! it writes the memtable as a run and installs it, so reads and writes wait
//! for a flush (its time grows with the memtable's size), and with the
//! `durability` feature every write holds it across its log `fsync`.
//! Compaction does its expensive merge with no lock held and takes the write
//! lock only to swap the finished run in and write the manifest (one small
//! file and its `fsync`). A run removed by
//! compaction is reference counted: its file is deleted only when the last reader
//! still holding it has finished (see [`SsTable`]'s `Drop`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};
use std::thread::JoinHandle;

use crate::batch::{Batch, Op};
use crate::bloom::{self, RunFilter};
use crate::cache::BlockCache;
use crate::config::LsmConfig;
use crate::disk as fs;
use crate::durability::Durability;
use crate::error::{Error, Result};
use crate::format::{self, Stored, ValuePtr};
use crate::lock::{DirLock, LOCK_FILE};
use crate::manifest::{self, Installed, Manifest, ValueMeta};
use crate::memory::{MemoryUsage, ValueSpace};
use crate::memtable::MemTable;
use crate::merge::Merge;
use crate::record::Record;
use crate::scan::{Scan, ScanKeys};
use crate::sstable::{SsTable, SsTableWriter, Values};
use crate::vlog::{self, ValueFile, ValueWriter};

/// A live value file, and the bytes of its records that runs point to as
/// the last compaction counted them.
#[derive(Debug, Clone)]
struct LiveValues {
    file: Arc<ValueFile>,
    live: u64,
}

/// The live value files by sequence number. Replaced whole when it changes,
/// so a read that takes it with the runs holds every file they point into
/// until it returns.
type ValueSet = BTreeMap<u64, LiveValues>;

/// Read the value `ptr` points to for `key`.
fn resolve(values: &ValueSet, ptr: ValuePtr, key: &[u8]) -> Result<Vec<u8>> {
    match values.get(&ptr.file) {
        Some(live) => live.file.read(ptr, key),
        None => Err(Error::corruption(
            "a run points into a value file the manifest does not name",
        )),
    }
}

/// The value files in `dir`, by sequence number.
fn value_files_in(dir: &Path) -> Result<Vec<u64>> {
    let mut seqs = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| Error::io("scan database directory", e))? {
        let entry = entry.map_err(|e| Error::io("read directory entry", e))?;
        if let Some(seq) = vlog::seq_of(&entry.file_name().to_string_lossy()) {
            seqs.push(seq);
        }
    }
    seqs.sort_unstable();
    Ok(seqs)
}

/// Whether `dir` holds a run file that is not in `live` and is whole: its
/// header, footer, and index are right.
fn has_whole_orphan(dir: &Path, live: &HashSet<&str>) -> Result<bool> {
    for entry in fs::read_dir(dir).map_err(|e| Error::io("scan database directory", e))? {
        let entry = entry.map_err(|e| Error::io("read directory entry", e))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if manifest::seq_of(&name).is_some()
            && !live.contains(&*name)
            && SsTable::open_with(&entry.path(), true).is_ok()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The refusal of a store whose named runs are `broken` while another run
/// file may hold the same data.
fn recoverable(broken: &[(&str, Error)]) -> Error {
    let names: Vec<&str> = broken.iter().map(|&(name, _)| name).collect();
    Error::corruption(kept(format!(
        "{} missing or damaged, and the directory holds a run file that the manifest does not \
         name and that may have the same data; nothing was removed. To recover, copy the \
         directory, move the damaged files out of the copy, and run Lsm::rebuild_manifest on it. \
         Keep the original, and check that the copy is complete before replacing anything",
        names.join(", ")
    )))
}

/// `text` for the rest of the process: the reason of a corruption error is a
/// `&'static str`. Each text is kept once, so an open tried again and again
/// keeps one.
fn kept(text: String) -> &'static str {
    static TEXTS: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    let mut texts = TEXTS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(text) = texts.get(text.as_str()) {
        return text;
    }
    let text: &'static str = Box::leak(text.into_boxed_str());
    let _ = texts.insert(text);
    text
}

/// Open the value files `metas` names in `dir`, checking each against the
/// size the manifest records.
fn open_values(
    dir: &Path,
    metas: &[ValueMeta],
    graveyard: Option<&Arc<crate::wipe::Graveyard>>,
) -> Result<ValueSet> {
    let mut values = ValueSet::new();
    for meta in metas {
        let path = dir.join(vlog::file_name(meta.seq));
        let mut file = match ValueFile::open(&path) {
            Ok(file) => file,
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::corruption(
                    "manifest references a missing value file",
                ));
            }
            Err(err) => return Err(err),
        };
        if file.size() != meta.size {
            return Err(Error::corruption(
                "a value file's size differs from the manifest",
            ));
        }
        file.attach_graveyard(graveyard.cloned());
        let _ = values.insert(
            meta.seq,
            LiveValues {
                file: Arc::new(file),
                live: meta.live,
            },
        );
    }
    Ok(values)
}

/// The manifest entries of the value files `metas` names, each counted as
/// wholly live: what a store takes back when its manifest no longer records
/// them. The next compaction counts what is live.
fn adopt_values(dir: &Path, seqs: &[u64]) -> Result<Vec<ValueMeta>> {
    seqs.iter()
        .map(|&seq| {
            let size = ValueFile::open(&dir.join(vlog::file_name(seq)))?.size();
            Ok(ValueMeta {
                seq,
                size,
                live: size,
            })
        })
        .collect()
}

/// Mutable engine state guarded by one lock.
#[derive(Debug)]
struct Inner {
    memtable: MemTable,
    /// Live runs, newest first.
    runs: Vec<Arc<SsTable>>,
    /// Live value files (a store that separates values).
    values: Arc<ValueSet>,
    /// Write-ahead log (a no-op unless the `durability` feature is enabled).
    durability: Durability,
}

/// Coordination state for the background compactor.
#[derive(Debug, Default)]
struct CompactionState {
    /// A compaction has been requested and not yet started.
    pending: bool,
    /// A compaction is currently running.
    running: bool,
    /// A replaced run was queued to be wiped since the compactor last
    /// looked (secure deletion).
    wipe: bool,
    /// The engine is shutting down; the compactor should exit.
    shutdown: bool,
    /// Bumped after every completed compaction attempt, so waiters can observe
    /// progress.
    generation: u64,
}

/// Shared engine internals, owned jointly by the handle and the compactor thread.
#[derive(Debug)]
struct Engine {
    dir: PathBuf,
    config: LsmConfig,
    inner: RwLock<Inner>,
    /// Next run sequence number to allocate. Atomic so a compaction can reserve
    /// its output name without holding the engine lock.
    next_seq: AtomicU64,
    /// Guards against two compactions overlapping.
    compacting: AtomicBool,
    compaction: Mutex<CompactionState>,
    cond: Condvar,
    /// The last error a background compaction produced, if any.
    last_error: Mutex<Option<Error>>,
    /// Shared cache of decoded data blocks, consulted by point lookups across
    /// every run: the engine's own, or one shared with other engines.
    cache: Arc<BlockCache>,
    /// Runs keep a top level of their index and read the partitions
    /// through `cache` (`LsmConfig::cache_index` with a cache that holds
    /// something).
    paged_index: bool,
    /// The write buffer's bound: the configured capacity until
    /// [`Lsm::set_memtable_capacity`] changes it.
    memtable_capacity: AtomicUsize,
    /// Runs compaction removed from the live set, for [`Lsm::memory`] to
    /// count those a read still holds. Pruned of the closed ones at each
    /// compaction and each report.
    retired: Mutex<Vec<Weak<SsTable>>>,
    /// The heap a running compaction holds; 0 when none runs.
    compaction_bytes: AtomicUsize,
    /// Replaced runs waiting to be wiped, when the store deletes securely
    /// ([`LsmConfig::secure_delete`]).
    graveyard: Option<Arc<crate::wipe::Graveyard>>,
    /// Held by [`Lsm::compact`], so two calls merge one after the other.
    manual: Mutex<()>,
    /// The background compactor's pace ([`LsmConfig::compaction_rate`]).
    gauge: crate::pace::Gauge,
    /// The store keeps value files: its manifest is version 2. Set at the
    /// open that turns value separation on, and kept from then on.
    separated: bool,
    /// Make the next compaction of this engine panic. Test-only.
    #[cfg(test)]
    inject_panic: AtomicBool,
}

/// A log-structured merge-tree key-value store backed by a directory on disk.
///
/// `Lsm` is the Tier-1 entry point: [`open`](Lsm::open), [`put`](Lsm::put),
/// [`get`](Lsm::get), [`delete`](Lsm::delete), and [`scan`](Lsm::scan) cover the
/// whole common case. Keys and values are arbitrary byte strings; keys are
/// ordered lexicographically.
///
/// The handle is cheap to share: every method takes `&self`, and the type is
/// [`Send`] + [`Sync`], so one engine can be wrapped in an
/// [`Arc`](std::sync::Arc) and used from many threads.
///
/// A background thread compacts runs as they accumulate. Dropping the `Lsm`
/// signals that thread to stop and joins it, so no work outlives the handle.
///
/// # Durability
///
/// Flushed runs are `fsync`ed and recorded in a manifest, so flushed data
/// survives reopening and a crash mid-flush or mid-compaction recovers to a
/// consistent run set. Dropping the handle, or [`close`](Lsm::close), flushes
/// the in-memory buffer, so a clean exit keeps every write. A crash (the
/// process killed, the machine losing power) before a flush loses the writes
/// still buffered, unless the `durability` feature is on: it logs each write
/// before acknowledging it and replays the log on open. Call
/// [`flush`](Lsm::flush) to force the buffer to disk on demand.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let dir = tempfile::tempdir()?;
/// let db = lsm_db::Lsm::open(dir.path())?;
///
/// db.put(b"hello", b"world")?;
/// assert_eq!(db.get(b"hello")?, Some(b"world".to_vec()));
///
/// db.delete(b"hello")?;
/// assert_eq!(db.get(b"hello")?, None);
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Lsm {
    engine: Arc<Engine>,
    compactor: Option<JoinHandle<()>>,
    /// Held for the handle's life; dropped last, after the final flush.
    _lock: DirLock,
}

/// Where [`Lsm::rebuild_manifest`] keeps a manifest it replaces.
const MANIFEST_OLD: &str = "MANIFEST.old";

/// Name of the write-ahead log file (`durability`), which a store that never
/// flushed may hold without a manifest.
const WAL_FILE: &str = "wal.log";

/// Check that `dir`, which has no manifest, holds no store: nothing but the
/// lock file, temporary files, and a write-ahead log (a store from before
/// 1.3, which wrote its manifest at the first flush, may have only a log).
fn check_new_store(dir: &Path) -> Result<()> {
    let mut foreign = false;
    for entry in fs::read_dir(dir).map_err(|e| Error::io("scan database directory", e))? {
        let entry = entry.map_err(|e| Error::io("read directory entry", e))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == manifest::MANIFEST_NEXT {
            // Read in place of a missing MANIFEST, except beside a
            // MANIFEST.tmp, which an older version left with the newer one.
            return Err(Error::corruption(
                "MANIFEST is missing, and MANIFEST.next is not taken beside MANIFEST.tmp, which an \
                 older version wrote last; rename MANIFEST.tmp to MANIFEST, or rebuild it with \
                 Lsm::rebuild_manifest",
            ));
        }
        if manifest::seq_of(&name).is_some() || vlog::seq_of(&name).is_some() {
            return Err(Error::corruption(
                "MANIFEST is missing but run files exist; restore it from a backup or rebuild it \
                 with Lsm::rebuild_manifest",
            ));
        }
        if !(name == LOCK_FILE || name == WAL_FILE || name.ends_with(".tmp")) {
            foreign = true;
        }
    }
    if foreign {
        return Err(Error::invalid_input(
            "the directory has no MANIFEST and is not empty; a new store needs an empty \
             directory",
        ));
    }
    Ok(())
}

impl Lsm {
    /// Open the database in `dir`, creating the directory if it does not exist,
    /// using the default [`LsmConfig`].
    ///
    /// The run set recorded in the manifest is reopened, so flushed data is
    /// visible immediately. Temporary files and run files orphaned by a crash
    /// mid-flush or mid-compaction are reclaimed. Before a whole run that the
    /// manifest does not name is removed, every block of the runs it does name
    /// is read (since 1.13.2); if one is damaged the open is refused and
    /// nothing is removed. The error then names the files and the steps of
    /// [`rebuild_manifest`](Lsm::rebuild_manifest).
    ///
    /// The handle holds the directory: a `LOCK` file in it is locked until the
    /// handle is dropped or [`close`](Lsm::close)d, and a second open of the
    /// directory, in this process or another, fails until then. A directory
    /// without a `MANIFEST` is a new store only when it is empty (a `LOCK`
    /// file, temporary files, and a `wal.log` are allowed); otherwise the open
    /// is refused and nothing in the directory is changed or removed.
    ///
    /// # Errors
    ///
    /// - [`Error::Io`] whose source has kind
    ///   [`WouldBlock`](std::io::ErrorKind::WouldBlock) when another handle
    ///   has the directory open; [`Error::Io`] when the directory or a file
    ///   in it cannot be read or written.
    /// - [`Error::Corruption`] when the manifest is malformed, names a run
    ///   or value file that is missing or fails its checks, or is missing
    ///   while run files exist (see [`rebuild_manifest`](Lsm::rebuild_manifest)),
    ///   and, with `durability`, when the write-ahead log is damaged before
    ///   its last record.
    /// - [`Error::NewerFormat`] when the manifest is of a later format version
    ///   than this build reads (since 1.13). Nothing in the directory is
    ///   read past the manifest's first line, or changed.
    /// - [`Error::InvalidInput`] when a directory without a manifest holds
    ///   other files, and, in a build without `durability`, when the
    ///   directory holds a non-empty `wal.log`: writes logged by a durable
    ///   build that this build cannot replay. Open it with the `durability`
    ///   feature first.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"k", b"v")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(dir, LsmConfig::default())
    }

    /// Open the database in `dir` with an explicit [`LsmConfig`].
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use lsm_db::{Lsm, LsmConfig};
    /// let dir = tempfile::tempdir()?;
    /// let db = Lsm::open_with(dir.path(), LsmConfig::new().memtable_capacity(64 * 1024))?;
    /// db.put(b"k", b"v")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn open_with(dir: impl AsRef<Path>, config: LsmConfig) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        // The checks that can refuse a directory run first, reading only, so
        // a refused directory is left as it was. They run again below with
        // the lock held, which is what makes them hold.
        Durability::check(&dir)?;
        let is_new = Manifest::load(&dir)?.is_none();
        crate::fault::create_dir_durably(&dir)?;
        if is_new {
            check_new_store(&dir)?;
        }

        // One handle per directory: a second one would hand out the same run
        // names and overwrite this one's runs and manifest.
        let lock = DirLock::acquire(&dir)?;

        // Without the `durability` feature, a log this build cannot replay
        // refuses the open.
        Durability::check(&dir)?;
        // A crash between the two renames of a manifest install, where a
        // rename over a file is two steps, left the manifest as
        // `MANIFEST.next` only. It is put in place before anything else
        // changes, so the orphan sweep below and every later install find it
        // under its name.
        Manifest::put_next_in_place(&dir)?;
        let manifest = Manifest::load(&dir)?;
        if manifest.is_none() {
            // Every store writes its manifest when it is created, so a
            // directory without one is a new store only when it is empty.
            check_new_store(&dir)?;
        }
        // Open the write-ahead log before anything in the directory changes,
        // so a damaged log refuses the open with nothing removed.
        let secure = config.secure_delete_enabled();
        let graveyard = secure.then(|| Arc::new(crate::wipe::Graveyard::default()));
        let mut durability = Durability::open(&dir, secure)?;
        let (run_names, manifest_seq, value_metas) = match manifest {
            Some(m) => (m.runs, m.next_seq, m.values),
            None => {
                // A new store that separates values is version 2 from the
                // start.
                let values = config.value_separation_bytes().map(|_| Vec::new());
                Manifest::store(&dir, 0, &[], values.as_deref())?;
                (Vec::new(), 0, values)
            }
        };
        let live: HashSet<&str> = run_names.iter().map(String::as_str).collect();
        if live.len() != run_names.len() {
            return Err(Error::corruption("manifest names a run twice"));
        }

        // The block cache: one shared with other engines, or the engine's own
        // sized from the config.
        let cache = match config.shared_block_cache() {
            Some(shared) => Arc::clone(shared.inner()),
            None => BlockCache::new(config.block_cache_capacity_bytes()),
        };
        let paged_index = config.cache_index_enabled() && cache.capacity() > 0;

        // Open the live runs in recency order. One that is missing or fails its
        // checks refuses the open, below: what to say about it depends on what
        // else is in the directory.
        let mut tables = Vec::with_capacity(run_names.len());
        let mut broken: Vec<(&str, Error)> = Vec::new();
        for name in &run_names {
            match SsTable::open_with(&dir.join(name), paged_index) {
                Ok(table) => tables.push((name.as_str(), table)),
                Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                    broken.push((name, Error::corruption("manifest references a missing run")));
                }
                Err(err @ Error::Corruption { .. }) => broken.push((name, err)),
                Err(err) => return Err(err),
            }
        }

        // A whole run that the manifest does not name is mostly a leftover.
        // After a power loss it can also be the output of a compaction whose
        // manifest is gone, while the runs it replaced, which this manifest
        // names, were being wiped: the only good copy. So it goes only once
        // every block of every named run has been read and is right. A run
        // cut short is no copy of anything, and what a stopped compaction
        // leaves is a temporary file: neither costs anything here.
        //
        // The value files are not read: a compaction's leftovers are wiped
        // run by run and the value files after them, each one synced, so a
        // wiped value file comes with a wiped or missing run.
        if has_whole_orphan(&dir, &live)? {
            for (name, table) in &tables {
                match table.verify() {
                    Ok(()) => {}
                    Err(err @ Error::Corruption { .. }) => broken.push((name, err)),
                    Err(err) => return Err(err),
                }
            }
            if !broken.is_empty() {
                return Err(recoverable(&broken));
            }
        }
        if let Some((_, err)) = broken.into_iter().next() {
            return Err(err);
        }

        // The value files. A version 1 manifest with value files beside it
        // was written over a store that separates values by a build before
        // 1.13 (its `rebuild_manifest` writes version 1): the files are
        // taken back and the manifest is version 2 again. A version 1 store
        // opened with value separation for the first time becomes version 2
        // here. Either way before anything is removed below, so the value
        // files are never taken for orphans.
        let (separated, value_metas, upgrade) = match value_metas {
            Some(metas) => (true, metas, false),
            None => {
                let found = value_files_in(&dir)?;
                if found.is_empty() && config.value_separation_bytes().is_none() {
                    (false, Vec::new(), false)
                } else {
                    (true, adopt_values(&dir, &found)?, true)
                }
            }
        };
        let values = open_values(&dir, &value_metas, graveyard.as_ref())?;
        if upgrade {
            Manifest::store(&dir, manifest_seq, &run_names, Some(&value_metas))?;
        }

        // Every file the manifest names is accepted. Attach each run's bloom
        // filter from its sidecar (a no-op without the `bloom` feature, and a
        // tolerated miss if a sidecar is absent: the run is then simply
        // consulted directly) and the shared block cache.
        let mut runs = Vec::with_capacity(tables.len());
        for (name, mut table) in tables {
            let path = dir.join(name);
            // A filter that fails its checks, or answers "absent" for a key
            // the run's index names (a sidecar hashed another way), is
            // dropped and rebuilt from the run.
            let filter = match RunFilter::load(&path)? {
                bloom::Sidecar::Loaded(filter) if table.filter_covers_index(&filter) => {
                    Some(filter)
                }
                bloom::Sidecar::Loaded(_) | bloom::Sidecar::Rejected => {
                    let _ = fs::remove_file(bloom::sidecar_path(&path));
                    let rebuilt = table.rebuild_filter();
                    if let Some(filter) = &rebuilt {
                        // A sidecar that cannot be written is rebuilt again
                        // at the next open; the filter in memory serves now.
                        let _ = filter.write_sidecar(&path);
                    }
                    rebuilt
                }
                bloom::Sidecar::Absent => None,
            };
            table.attach_filter(filter);
            table.attach_cache(Arc::clone(&cache));
            table.attach_graveyard(graveyard.clone());
            runs.push(Arc::new(table));
        }

        // Reclaim orphans (temporaries and runs no longer in the manifest) and
        // make sure the next sequence number is past every file on disk. The
        // manifest was read and every run it names accepted, so a run file it
        // does not name is not live.
        let mut next_seq = manifest_seq;
        let mut orphans = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|e| Error::io("scan database directory", e))? {
            let entry = entry.map_err(|e| Error::io("read directory entry", e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".tmp") {
                orphans.push(((0, 0), entry.path(), "remove temporary file"));
            } else if let Some(run) = name.strip_suffix(".bloom") {
                // A bloom sidecar whose run is not live is an orphan (e.g. from a
                // compaction that crashed before its manifest commit).
                if !live.contains(run) {
                    orphans.push(((0, 0), entry.path(), "remove orphan bloom sidecar"));
                }
            } else if let Some(seq) = manifest::seq_of(&name) {
                let after = seq
                    .checked_add(1)
                    .ok_or_else(|| Error::corruption("run sequence number at its maximum"))?;
                next_seq = next_seq.max(after);
                if !live.contains(name.as_str()) {
                    orphans.push(((1, seq), entry.path(), "remove orphan run"));
                }
            } else if let Some(seq) = vlog::seq_of(&name) {
                // A value file the manifest does not name: from a flush or
                // compaction that failed before its commit, or one a
                // compaction replaced.
                let after = seq
                    .checked_add(1)
                    .ok_or_else(|| Error::corruption("run sequence number at its maximum"))?;
                next_seq = next_seq.max(after);
                if !values.contains_key(&seq) {
                    orphans.push(((2, seq), entry.path(), "remove orphan value file"));
                }
            }
        }
        if !orphans.is_empty() {
            // The manifest read above can be one whose rename never reached
            // the disk: the process that wrote it ended, or its sync failed.
            // The files it leaves out are all the older manifest has, so it
            // is made durable before any of them goes.
            crate::fault::sync_name(&dir, manifest::MANIFEST)?;
            // Oldest run first, then the value files, as a compaction does.
            orphans.sort();
            for (_, path, context) in orphans {
                crate::wipe::remove(&path, secure).map_err(|e| Error::io(context, e))?;
            }
            crate::fault::sync_dir(&dir)?;
        }

        // Replay any writes not yet flushed into a fresh memtable. With the
        // `durability` feature off this is a no-op.
        let mut memtable = MemTable::new();
        durability.replay(&mut memtable)?;

        let memtable_capacity = config.memtable_capacity_bytes();
        let gauge = crate::pace::Gauge::new(config.compaction_rate_bytes(), runs.len());
        let engine = Arc::new(Engine {
            dir,
            config,
            inner: RwLock::new(Inner {
                memtable,
                runs,
                values: Arc::new(values),
                durability,
            }),
            next_seq: AtomicU64::new(next_seq),
            compacting: AtomicBool::new(false),
            compaction: Mutex::new(CompactionState::default()),
            cond: Condvar::new(),
            last_error: Mutex::new(None),
            cache,
            paged_index,
            memtable_capacity: AtomicUsize::new(memtable_capacity),
            retired: Mutex::new(Vec::new()),
            compaction_bytes: AtomicUsize::new(0),
            graveyard,
            manual: Mutex::new(()),
            gauge,
            separated,
            #[cfg(test)]
            inject_panic: AtomicBool::new(false),
        });

        // A replaced run the last read lets go of is wiped by the compactor
        // straight away, not at the next flush, compaction, or close.
        if let Some(graveyard) = &engine.graveyard {
            let weak = Arc::downgrade(&engine);
            graveyard.set_waker(move || {
                if let Some(engine) = weak.upgrade() {
                    engine.request_wipe();
                }
            });
        }

        // Checkpoint recovered writes: persist them as a run and empty the log,
        // so recovery only ever replays the writes since the most recent flush.
        engine.flush()?;

        let compactor = {
            let engine = Arc::clone(&engine);
            std::thread::Builder::new()
                .name("lsm-compactor".to_owned())
                .spawn(move || compactor_loop(&engine))
                .map_err(|e| Error::io("spawn compaction thread", e))?
        };

        Ok(Lsm {
            engine,
            compactor: Some(compactor),
            _lock: lock,
        })
    }

    /// Write a new manifest for the store in `dir` from the run files in it,
    /// for a store whose manifest is lost or damaged. Returns the number of
    /// runs the new manifest names.
    ///
    /// [`open`](Lsm::open) refuses a directory that holds run files but no
    /// manifest, and deletes nothing. This is the explicit recovery: every
    /// `run-<seq>.sst` file is opened and checked, and the runs are recorded
    /// newest first by their sequence number. That is the order the engine
    /// gives them: a flush or compaction takes the next number when it
    /// starts, and a compaction merges every run that exists at that moment.
    /// A damaged manifest is kept as `MANIFEST.old`. The write-ahead log
    /// (`durability`) is left as it is; the next open replays it over the
    /// runs.
    ///
    /// In a store that separates values (since 1.13) the value files present
    /// are checked and named too, in a version 2 manifest, each counted as
    /// wholly live; the next compaction counts what is. A manifest of a newer
    /// format is not replaced. A store whose manifest a build before 1.13
    /// rebuilt (that build writes version 1 and leaves the value files) needs
    /// no rebuild here: [`open`](Lsm::open) takes the value files back.
    ///
    /// The directory may still hold run files that a flush or compaction
    /// left when it failed before its commit; an open would have removed
    /// them, and the rebuilt manifest names them too. A compaction's leftover
    /// output only repeats its inputs. A failed flush's leftover run holds
    /// writes that the engine kept in memory and wrote again in a later run,
    /// so the leftover is older than that run; but a key in it that was
    /// deleted later and dropped by a compaction since then reads back.
    /// A power loss can also leave some of the runs a compaction replaced.
    /// They are removed oldest first (since 1.13.1), so where the file system
    /// keeps removals in order, a deleted value does not come back with them;
    /// where it does not, one can. Check the data after a rebuild.
    ///
    /// # After a power loss
    ///
    /// In 1.12.0 to 1.13.0 with
    /// [`secure_delete`](crate::LsmConfig::secure_delete), a power loss could
    /// leave a store whose manifest names runs that were being wiped. The data
    /// is mostly still there, in a run that the manifest does not name. To
    /// get it back:
    ///
    /// 1. Copy the whole directory, before any build older than 1.13.2 opens
    ///    it: that open can remove the good run. Work on the copy.
    /// 2. Open the copy. The error names the damaged files. Move them out.
    /// 3. Call this function, open the copy again, and read all of it.
    /// 4. Check that the data is complete before the copy replaces anything.
    ///
    /// The last step matters because the files do not say where the unnamed
    /// run came from. Left by a compaction, it has everything the damaged runs
    /// had. Left by a flush that failed, it has only the writes of that flush,
    /// and what was in the damaged runs is missing from the copy. Keep the
    /// original.
    ///
    /// The steps were run on 65 damaged stores that simulated power cuts left
    /// of 1.12.1 on ext4 and XFS, and brought every flushed write back.
    /// In all of them a run was damaged at its start or its end. A run damaged
    /// only in the middle was tested on a store built by hand.
    ///
    /// On a copy that still has every file the manifest names, this function
    /// returns `InvalidInput`: move the damaged files out first.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidInput`] if `dir` has a manifest that reads and whose
    ///   runs all exist: there is nothing to rebuild, and a rebuild would
    ///   bring back run files that the manifest dropped. A `MANIFEST.next`
    ///   that a crash left in place of a missing `MANIFEST` is the manifest:
    ///   it is put in place first, as an open does, and counts here.
    /// - [`Error::Corruption`] if a run file fails its checks; the error names
    ///   it (since 1.13.2). Nothing is written, so the file can be moved aside
    ///   and the rebuild run again.
    /// - [`Error::Io`] if the directory or an existing manifest cannot be read
    ///   (an unreadable manifest is not replaced) or the new manifest cannot be
    ///   written, and the error [`open`](Lsm::open) returns when another
    ///   handle has the directory open.
    /// - [`Error::NewerFormat`] if the manifest is of a later format version
    ///   (since 1.13); it is left as it is.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"k", b"v")?;
    /// db.close()?;
    ///
    /// std::fs::remove_file(dir.path().join("MANIFEST"))?;
    /// assert!(lsm_db::Lsm::open(dir.path()).is_err());
    ///
    /// assert_eq!(lsm_db::Lsm::rebuild_manifest(dir.path())?, 1);
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    pub fn rebuild_manifest(dir: impl AsRef<Path>) -> Result<usize> {
        let dir = dir.as_ref();
        let _lock = DirLock::acquire(dir)?;
        Manifest::put_next_in_place(dir)?;

        let mut was_separated = false;
        match Manifest::load(dir) {
            Ok(Some(manifest)) => {
                let mut names: Vec<String> = manifest.runs.clone();
                if let Some(values) = &manifest.values {
                    was_separated = true;
                    names.extend(values.iter().map(|v| vlog::file_name(v.seq)));
                }
                let mut all_present = true;
                for name in &names {
                    match fs::metadata(dir.join(name)) {
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => all_present = false,
                        Err(e) => return Err(Error::io("stat run file", e)),
                    }
                }
                if all_present {
                    return Err(Error::invalid_input(
                        "the manifest is intact; there is nothing to rebuild",
                    ));
                }
            }
            // Missing or damaged: rebuild.
            Ok(None) | Err(Error::Corruption { .. }) => {}
            // A manifest that could not be read, or one of a newer format,
            // is not replaced.
            Err(err) => return Err(err),
        }

        let mut seqs = Vec::new();
        let mut value_seqs = Vec::new();
        for entry in fs::read_dir(dir).map_err(|e| Error::io("scan database directory", e))? {
            let entry = entry.map_err(|e| Error::io("read directory entry", e))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(seq) = manifest::seq_of(&name) {
                seqs.push(seq);
            } else if let Some(seq) = vlog::seq_of(&name) {
                value_seqs.push(seq);
            }
        }
        // Newest first.
        seqs.sort_unstable_by(|a, b| b.cmp(a));
        value_seqs.sort_unstable();
        let newest = seqs.first().copied().max(value_seqs.last().copied());
        let next_seq = match newest {
            Some(newest) => newest
                .checked_add(1)
                .ok_or_else(|| Error::corruption("run sequence number at its maximum"))?,
            None => 0,
        };
        let names: Vec<String> = seqs
            .iter()
            .map(|&seq| manifest::run_filename(seq))
            .collect();
        for name in &names {
            // The footer and index checks every open makes; each block is
            // checked when it is read.
            let _ = SsTable::open_with(&dir.join(name), true).map_err(|err| match err {
                Error::Corruption { reason } => Error::corruption(kept(format!(
                    "{name}: {reason}; nothing was written. Move the file out of the directory \
                     and run the rebuild again"
                ))),
                other => other,
            })?;
        }
        // Value files are checked the same way, and named again with every
        // byte counted live; the next compaction counts what is.
        let values = if was_separated || !value_seqs.is_empty() {
            Some(adopt_values(dir, &value_seqs)?)
        } else {
            None
        };

        // A `MANIFEST.next` still here is stale (it was not put in place
        // above): it goes, durably, before `MANIFEST` is moved away, which
        // would leave it alone for the next open to take.
        manifest::remove_stale_next(dir)?;
        let current = dir.join(manifest::MANIFEST);
        match fs::metadata(&current) {
            Ok(_) => {
                fs::rename(&current, dir.join(MANIFEST_OLD))
                    .map_err(|e| Error::io("keep the old manifest", e))?;
                crate::fault::check("move the old manifest away")?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("stat manifest", e)),
        }
        Manifest::store(dir, next_seq, &names, values.as_deref())?;
        Ok(names.len())
    }

    /// Take the error the most recent failed background compaction returned,
    /// if one failed since the last call; `None` when none has.
    ///
    /// Compaction runs on its own thread, so its errors (a full disk, a
    /// damaged run, a panic inside the merge) reach no caller directly. A
    /// failed compaction changes nothing: every run it read stays live, the
    /// files it wrote are removed, and the next flush that reaches the
    /// trigger tries again. Reads and writes go on working. Poll this to
    /// notice a compaction that keeps failing, for example while the number
    /// of runs, and so the cost of a read, grows.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// assert!(db.take_compaction_error().is_none());
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn take_compaction_error(&self) -> Option<Error> {
        self.engine
            .last_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Set `key` to `value`, overwriting any previous value.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `key` is longer than
    /// [`MAX_KEY_LEN`](crate::format::MAX_KEY_LEN) or `value` is longer than
    /// [`MAX_VALUE_LEN`](crate::format::MAX_VALUE_LEN) (both 1 GiB); nothing is
    /// written. [`Error::Io`] if logging the write (with `durability`) or a
    /// resulting flush fails.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"key", b"value")?;
    /// assert_eq!(db.get(b"key")?, Some(b"value".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    pub fn put(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.engine.put(key.as_ref(), value.as_ref())
    }

    /// Delete `key`. A subsequent [`get`](Lsm::get) returns `None`.
    ///
    /// Deleting a key that is not present is not an error.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if `key` is longer than
    /// [`MAX_KEY_LEN`](crate::format::MAX_KEY_LEN); nothing is written.
    /// [`Error::Io`] if logging the delete (with `durability`) or a resulting
    /// flush fails.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"key", b"value")?;
    /// db.delete(b"key")?;
    /// assert_eq!(db.get(b"key")?, None);
    /// db.delete(b"never-existed")?; // not an error
    /// # Ok(())
    /// # }
    /// ```
    pub fn delete(&self, key: impl AsRef<[u8]>) -> Result<()> {
        self.engine.delete(key.as_ref())
    }

    /// Apply a [`Batch`] of writes as one group.
    ///
    /// The whole batch is applied under a single lock acquisition, so concurrent
    /// readers observe either none or all of it.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] if any key or value in the batch exceeds
    /// [`MAX_KEY_LEN`](crate::format::MAX_KEY_LEN) /
    /// [`MAX_VALUE_LEN`](crate::format::MAX_VALUE_LEN); none of the batch is
    /// written. [`Error::Io`] if logging the batch (with `durability`) or a
    /// resulting flush fails.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use lsm_db::Batch;
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    ///
    /// let mut batch = Batch::new();
    /// batch.put(b"a", b"1");
    /// batch.put(b"b", b"2");
    /// batch.delete(b"c");
    /// db.write(batch)?;
    ///
    /// assert_eq!(db.get(b"a")?, Some(b"1".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    pub fn write(&self, batch: Batch) -> Result<()> {
        self.engine.write(batch)
    }

    /// Look up `key`, returning its value, or `None` if it is absent or deleted.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// assert_eq!(db.get(b"missing")?, None);
    /// db.put(b"present", b"1")?;
    /// assert_eq!(db.get(b"present")?, Some(b"1".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        self.engine.get(key.as_ref())
    }

    /// Whether `key` has a value: `true` exactly when [`get`](Self::get)
    /// would return `Some`, without reading the value.
    ///
    /// With [value separation](crate::LsmConfig::value_separation) no value
    /// file is read, so the cost does not grow with a separated value. A value
    /// kept in a run shares its block with the key: the block is still read
    /// and checked, and only the copy of the value is saved.
    ///
    /// There is one difference from `get`. A key whose value file is missing
    /// or damaged is reported as present, where `get` returns an error.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"present", b"1")?;
    /// assert!(db.contains(b"present")?);
    /// assert!(!db.contains(b"missing")?);
    /// db.delete(b"present")?;
    /// assert!(!db.contains(b"present")?);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Io`] or [`Error::Corruption`] when a run cannot be read or
    /// fails its checks.
    pub fn contains(&self, key: impl AsRef<[u8]>) -> Result<bool> {
        self.engine.contains(key.as_ref())
    }

    /// Iterate the live `(key, value)` pairs whose key falls in `range`, in
    /// ascending key order.
    ///
    /// The range is taken over `Vec<u8>` bounds, so the usual syntaxes all work:
    /// `..`, `a..b`, `a..=b`, `a..`, `..b`. The returned [`Scan`] is a consistent
    /// snapshot taken when `scan` is called; later writes do not affect it.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"a", b"1")?;
    /// db.put(b"b", b"2")?;
    /// db.put(b"c", b"3")?;
    ///
    /// let mid: Vec<_> = db.scan(b"a".to_vec()..b"c".to_vec())?.collect();
    /// assert_eq!(mid, vec![(b"a".to_vec(), b"1".to_vec()), (b"b".to_vec(), b"2".to_vec())]);
    /// assert_eq!(db.scan(..)?.count(), 3);
    /// # Ok(())
    /// # }
    /// ```
    pub fn scan<R>(&self, range: R) -> Result<Scan>
    where
        R: RangeBounds<Vec<u8>>,
    {
        self.engine.scan(range, usize::MAX)
    }

    /// The first `limit` live `(key, value)` pairs whose key falls in
    /// `range`, in ascending key order: what `self.scan(range)?.take(limit)`
    /// would yield at the same moment, as a [`Scan`] of at most `limit`
    /// pairs.
    ///
    /// The bounds are those of [`scan`](Self::scan), and so is the snapshot:
    /// it is taken at the call, a [`write`](Self::write) batch is wholly in
    /// it or wholly out of it, and later writes, flushes, and compactions do
    /// not change it. Deleted and overwritten keys do not count toward
    /// `limit`.
    ///
    /// Unlike `scan`, the work follows `limit`, not the range: the result
    /// holds at most `limit` pairs, and each run reads only the blocks up to
    /// its last pair in the result (plus the deleted or overwritten entries
    /// before it). Memory also holds the buffer's deletions in the range up
    /// to that point. A `limit` of 0 reads nothing. Use it to page through a
    /// large range: start the next page after the last key returned.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::ops::Bound;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// for k in [b"a", b"b", b"c", b"d"] {
    ///     db.put(k, b"v")?;
    /// }
    /// db.delete(b"b")?;
    ///
    /// let page: Vec<_> = db.scan_limit(.., 2)?.map(|(k, _)| k).collect();
    /// assert_eq!(page, vec![b"a".to_vec(), b"c".to_vec()]);
    ///
    /// // The next page starts after the last key of this one.
    /// let after = (Bound::Excluded(b"c".to_vec()), Bound::Unbounded);
    /// let next: Vec<_> = db.scan_limit(after, 2)?.map(|(k, _)| k).collect();
    /// assert_eq!(next, vec![b"d".to_vec()]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`scan`](Self::scan).
    pub fn scan_limit<R>(&self, range: R, limit: usize) -> Result<Scan>
    where
        R: RangeBounds<Vec<u8>>,
    {
        self.engine.scan(range, limit)
    }

    /// The live keys in `range`, in ascending order: the keys of
    /// [`scan`](Self::scan) at the same moment, without their values.
    ///
    /// The bounds and the snapshot are those of `scan`. The result holds the
    /// keys alone. With
    /// [value separation](crate::LsmConfig::value_separation) no value file
    /// is read. Values kept in runs lie in the same blocks as their keys: the
    /// blocks are still read and checked, and only the copies of the values
    /// are saved.
    ///
    /// There is one difference from `scan`. A key whose value file is missing
    /// or damaged is in the result, where `scan` returns an error.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"a", b"1")?;
    /// db.put(b"b", b"2")?;
    /// db.put(b"c", b"3")?;
    ///
    /// let keys: Vec<_> = db.scan_keys(b"a".to_vec()..b"c".to_vec())?.collect();
    /// assert_eq!(keys, vec![b"a".to_vec(), b"b".to_vec()]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Io`] or [`Error::Corruption`] when a run cannot be read or
    /// fails its checks.
    pub fn scan_keys<R>(&self, range: R) -> Result<ScanKeys>
    where
        R: RangeBounds<Vec<u8>>,
    {
        self.engine.scan_keys(range, usize::MAX)
    }

    /// The first `limit` live keys in `range`, in ascending order: the keys of
    /// [`scan_limit`](Self::scan_limit) at the same moment, without their
    /// values.
    ///
    /// The work follows `limit`, as it does for `scan_limit`, and values are
    /// left alone as in [`scan_keys`](Self::scan_keys). To page through a large
    /// range, start the next page after the last key returned.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::ops::Bound;
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// for k in [b"a", b"b", b"c"] {
    ///     db.put(k, b"v")?;
    /// }
    ///
    /// let page: Vec<_> = db.scan_keys_limit(.., 2)?.collect();
    /// assert_eq!(page, vec![b"a".to_vec(), b"b".to_vec()]);
    ///
    /// let after = (Bound::Excluded(b"b".to_vec()), Bound::Unbounded);
    /// let next: Vec<_> = db.scan_keys_limit(after, 2)?.collect();
    /// assert_eq!(next, vec![b"c".to_vec()]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`scan_keys`](Self::scan_keys).
    pub fn scan_keys_limit<R>(&self, range: R, limit: usize) -> Result<ScanKeys>
    where
        R: RangeBounds<Vec<u8>>,
    {
        self.engine.scan_keys(range, limit)
    }

    /// Force the in-memory buffer to disk as a new run.
    ///
    /// Flushing an empty buffer is a no-op. After a successful flush every
    /// previously written key is durable and will be read back on reopen.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"k", b"v")?;
    /// db.flush()?;
    ///
    /// drop(db);
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    pub fn flush(&self) -> Result<()> {
        self.engine.flush()?;
        self.engine.wipe_replaced()
    }

    /// Merge every run into one now, after flushing the write buffer: the
    /// output keeps only the newest version of each key and no deletion
    /// marker, so a value deleted or overwritten before the call is in no
    /// live run after it. Waits for a background compaction under way, then
    /// merges what is left. Writes made meanwhile stay in newer runs.
    ///
    /// With [`LsmConfig::secure_delete`] the replaced runs are wiped before
    /// this returns, except one a read still holds, which the compactor
    /// wipes as soon as the last such read lets go of it. Replaced runs the
    /// compactor is wiping when this is called are waited for. Since 1.12;
    /// before 1.12.1 this could return while the compactor was still wiping
    /// runs, and a run a read let go of was wiped only at the next flush,
    /// compaction, or close.
    ///
    /// In a store that separates values ([`LsmConfig::value_separation`]),
    /// the merge carries pointers and leaves the values in their files, and
    /// counts what each file still holds. A value file it finds past the
    /// [`value_file_rewrite`](LsmConfig::value_file_rewrite) bound is
    /// rewritten before this returns; with secure deletion every value file
    /// holding a deleted or overwritten value is, so that value is in no
    /// file afterwards. Since 1.13.
    ///
    /// Cost: one compaction of the whole store: it reads every run and
    /// writes the live data once (twice, counting the zeros, with secure
    /// deletion). Reads and writes go on meanwhile. A separated value is not
    /// written again unless its file is rewritten.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"a", b"1")?;
    /// db.flush()?;
    /// db.put(b"a", b"2")?;
    /// db.compact()?;
    /// assert_eq!(db.get(b"a")?, Some(b"2".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`flush`](Self::flush), and [`Error::Io`] when the merge cannot
    /// write its run or a replaced run cannot be wiped (it is wiped again at
    /// the next call, or as an orphan at the next open).
    pub fn compact(&self) -> Result<()> {
        // A paced background compaction this call waits for runs unpaced.
        let _urgent = crate::pace::Urgent::new(&self.engine.gauge);
        let _one = self.engine.manual.lock().unwrap_or_else(|p| p.into_inner());
        self.engine.flush()?;
        // In a store that separates values, the value files the merge finds
        // past the bound are rewritten before this returns; with secure
        // deletion, every one that holds a deleted or overwritten value. The
        // merge is what finds them, so that takes a second pass. Two are
        // enough: the second rewrites every file the first found, and what
        // it writes is live at the time. More passes could run without end
        // while other threads keep overwriting.
        let purge = self.engine.graveyard.is_some();
        for pass in 0..2 {
            while !self.engine.compact_once(purge)? {
                // The background compactor is merging: wait for it to end,
                // then merge what it did not take.
                let mut state = self
                    .engine
                    .compaction
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                while state.running {
                    state = self
                        .engine
                        .cond
                        .wait(state)
                        .unwrap_or_else(|p| p.into_inner());
                }
            }
            if pass == 1
                || self
                    .engine
                    .to_rewrite(&self.engine.read_guard().values, purge)
                    .is_empty()
            {
                break;
            }
        }
        self.engine.wipe_replaced()
    }

    /// Every key that starts with `prefix`, with its value, in ascending key
    /// order: the scan of `prefix..` up to the first key that does not start
    /// with it. A prefix of only `0xFF` bytes (or an empty one) has no upper
    /// key, so its scan runs to the end of the key space.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"user:1", b"ann")?;
    /// db.put(b"user:2", b"bo")?;
    /// db.put(b"users", b"not a user key")?;
    /// let users: Vec<_> = db.scan_prefix(b"user:")?.map(|(k, _)| k).collect();
    /// assert_eq!(users, vec![b"user:1".to_vec(), b"user:2".to_vec()]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`scan`](Self::scan).
    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Scan> {
        self.engine.scan(
            (Bound::Included(prefix.to_vec()), prefix_end(prefix)),
            usize::MAX,
        )
    }

    /// What the engine holds in memory now: the write buffer, the block
    /// cache, the live runs' indexes and filters, runs a read still holds
    /// after compaction removed them, and a running compaction.
    ///
    /// Cheap enough to poll from a metrics loop: it takes the engine's read
    /// lock briefly and each block-cache shard's lock in turn.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"k", b"v")?;
    /// let memory = db.memory();
    /// assert_eq!(memory.memtable_entries(), 1);
    /// assert!(memory.memtable_bytes() >= 2);
    /// db.flush()?;
    /// assert_eq!(db.memory().memtable_bytes(), 0);
    /// assert_eq!(db.memory().runs(), 1);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn memory(&self) -> MemoryUsage {
        self.engine.memory()
    }

    /// The store's value files: how many, their bytes, and the bytes runs
    /// point to. All zero for a store that keeps its values in its runs.
    /// Since 1.13.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// use lsm_db::{Lsm, LsmConfig};
    ///
    /// let dir = tempfile::tempdir()?;
    /// let db = Lsm::open_with(dir.path(), LsmConfig::new().value_separation(1024))?;
    /// db.put(b"a", vec![1u8; 4096])?;
    /// db.flush()?;
    /// let space = db.value_space();
    /// assert_eq!(space.files(), 1);
    /// assert_eq!(space.bytes(), space.live_bytes());
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn value_space(&self) -> ValueSpace {
        let inner = self.engine.read_guard();
        let mut space = ValueSpace::default();
        for live in inner.values.values() {
            space.files += 1;
            space.bytes += live.file.size();
            space.live_bytes += live.live;
        }
        space
    }

    /// Change the write buffer's capacity while the engine runs. Since 1.10.
    ///
    /// The buffer is flushed to a run whenever a write leaves it at or over
    /// `bytes`, as with [`LsmConfig::memtable_capacity`]; if it is already at
    /// or over `bytes`, this call flushes it before returning. A process that
    /// shares one memory figure among several stores calls this to give each
    /// its part as stores open and close.
    ///
    /// # Errors
    ///
    /// The errors of [`flush`](Self::flush), when it flushes. The new
    /// capacity is in effect either way.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"key", vec![0u8; 100_000])?;
    /// db.set_memtable_capacity(64 * 1024)?;
    /// assert_eq!(db.memory().memtable_capacity(), 64 * 1024);
    /// assert_eq!(db.memory().memtable_entries(), 0, "flushed");
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_memtable_capacity(&self, bytes: usize) -> Result<()> {
        self.engine
            .memtable_capacity
            .store(bytes, Ordering::Relaxed);
        let mut inner = self.engine.write_guard();
        self.engine.maybe_flush(&mut inner)
    }

    /// Change the background compaction's rate while the engine runs, in
    /// bytes per second; `0` stops pacing. Since 1.15.
    ///
    /// As [`LsmConfig::compaction_rate`]; a compaction running now takes
    /// the new rate at its next check.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.set_compaction_rate(16 << 20);
    /// assert_eq!(db.compaction_rate(), 16 << 20);
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_compaction_rate(&self, bytes_per_sec: u64) {
        self.engine
            .gauge
            .rate
            .store(bytes_per_sec, Ordering::Relaxed);
    }

    /// The background compaction's rate in bytes per second; `0` when it
    /// is not paced. Since 1.15.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let config = lsm_db::LsmConfig::new().compaction_rate(1 << 20);
    /// let db = lsm_db::Lsm::open_with(dir.path(), config)?;
    /// assert_eq!(db.compaction_rate(), 1 << 20);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn compaction_rate(&self) -> u64 {
        self.engine.gauge.rate.load(Ordering::Relaxed)
    }

    /// Close the database: stop the background compactor and flush the
    /// in-memory buffer, returning any error the flush hits.
    ///
    /// Dropping the handle does the same, but has nowhere to report an
    /// error, so call `close` when the caller can act on one (a full disk,
    /// a failed sync). After `close` returns `Ok`, every write is in a run
    /// on disk and is read back on reopen.
    ///
    /// # Examples
    ///
    /// ```
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// db.put(b"k", b"v")?;
    /// db.close()?;
    ///
    /// let db = lsm_db::Lsm::open(dir.path())?;
    /// assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`flush`](Self::flush).
    pub fn close(mut self) -> Result<()> {
        self.shut_down()
    }

    /// Stop the compactor, then flush the buffer. Safe to call twice: the
    /// second call finds no compactor and an empty buffer.
    fn shut_down(&mut self) -> Result<()> {
        // A paced compaction still running finishes unpaced. Never undone:
        // the store is closing.
        let _ = self.engine.gauge.urgent.fetch_add(1, Ordering::AcqRel);
        {
            let mut state = self
                .engine
                .compaction
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            state.shutdown = true;
        }
        self.engine.cond.notify_all();
        if let Some(handle) = self.compactor.take() {
            let _ = handle.join();
        }
        self.engine.flush()?;
        self.engine.wipe_replaced()
    }

    /// Run one compaction synchronously. Test-only; production compaction is the
    /// background thread.
    #[cfg(test)]
    pub(crate) fn compact_now(&self) -> Result<()> {
        self.engine.compact_once(false).map(|_| ())
    }

    /// The number of live on-disk runs. Test-only.
    #[cfg(test)]
    pub(crate) fn run_count(&self) -> usize {
        self.engine.read_guard().runs.len()
    }

    /// Block until the background compactor is idle (nothing pending or running).
    /// Test-only.
    #[cfg(test)]
    pub(crate) fn wait_for_idle(&self) {
        let mut state = self
            .engine
            .compaction
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        while state.pending || state.wipe || state.running {
            state = self
                .engine
                .cond
                .wait(state)
                .unwrap_or_else(|p| p.into_inner());
        }
    }
}

/// Dropping the handle stops the compactor and flushes the buffer, so a
/// write is not lost because nobody called [`Lsm::flush`]. An error from
/// that flush cannot be reported here; [`Lsm::close`] returns it.
impl Drop for Lsm {
    fn drop(&mut self) {
        let _ = self.shut_down();
    }
}

impl Engine {
    fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        // Reject what the run format cannot store before anything is logged
        // or buffered; otherwise the write would succeed and the flushed run
        // would later read back as corrupt.
        let entry = format::Entry::Value(value);
        format::check_lengths(key, entry)?;
        let mut inner = self.write_guard();
        // Durably log the write before it is acknowledged, then buffer it.
        inner.durability.log_one(key, entry)?;
        inner.memtable.apply(key, entry);
        self.maybe_flush(&mut inner)
    }

    fn delete(&self, key: &[u8]) -> Result<()> {
        let entry = format::Entry::Tombstone;
        format::check_lengths(key, entry)?;
        let mut inner = self.write_guard();
        inner.durability.log_one(key, entry)?;
        inner.memtable.apply(key, entry);
        self.maybe_flush(&mut inner)
    }

    fn write(&self, batch: Batch) -> Result<()> {
        let ops: Vec<(Vec<u8>, Op)> = batch.into_ops();
        for (key, op) in &ops {
            format::check_lengths(key, op.as_entry())?;
        }

        let mut inner = self.write_guard();
        // The whole batch is logged as one record, so it is recovered atomically.
        inner.durability.log_batch(&ops)?;
        for (key, op) in &ops {
            inner.memtable.apply(key, op.as_entry());
        }
        self.maybe_flush(&mut inner)
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let (runs, values) = {
            let inner = self.read_guard();
            match inner.memtable.get(key) {
                Some(format::Entry::Value(value)) => return Ok(Some(value.to_vec())),
                Some(format::Entry::Tombstone) => return Ok(None),
                None => (inner.runs.clone(), Arc::clone(&inner.values)),
            }
        };
        // Runs are searched newest first, with no lock held. The bloom filter
        // lets a definite miss skip the run without reading any block.
        for run in &runs {
            if !run.might_contain(key) {
                continue;
            }
            match run.lookup(key)? {
                Some(Record::Value(value)) => return Ok(Some(value)),
                Some(Record::Pointer(ptr)) => return resolve(&values, ptr, key).map(Some),
                Some(Record::Tombstone) => return Ok(None),
                None => {}
            }
        }
        Ok(None)
    }

    /// Whether `key` is live: [`get`](Self::get) without its value.
    fn contains(&self, key: &[u8]) -> Result<bool> {
        let runs = {
            let inner = self.read_guard();
            match inner.memtable.get(key) {
                Some(entry) => return Ok(!entry.is_tombstone()),
                None => inner.runs.clone(),
            }
        };
        for run in &runs {
            if run.might_contain(key) {
                if let Some(live) = run.lookup_live(key)? {
                    return Ok(live);
                }
            }
        }
        Ok(false)
    }

    /// The first `limit` live pairs in `range` (`usize::MAX`: all of them).
    fn scan<R>(&self, range: R, limit: usize) -> Result<Scan>
    where
        R: RangeBounds<Vec<u8>>,
    {
        let mut out = Vec::new();
        self.walk(range, limit, Values::Kept, |values, key, record| {
            let value = match record {
                Record::Value(value) => value,
                Record::Pointer(ptr) => resolve(values, ptr, &key)?,
                Record::Tombstone => return Ok(()), // a merge emits none
            };
            out.push((key, value));
            Ok(())
        })?;
        Ok(Scan::new(out))
    }

    /// The first `limit` live keys in `range` (`usize::MAX`: all of them).
    fn scan_keys<R>(&self, range: R, limit: usize) -> Result<ScanKeys>
    where
        R: RangeBounds<Vec<u8>>,
    {
        let mut out = Vec::new();
        self.walk(range, limit, Values::Skipped, |_, key, _| {
            out.push(key);
            Ok(())
        })?;
        Ok(ScanKeys::new(out))
    }

    /// Give `each` the first `limit` live entries in `range`, in ascending
    /// key order, with the value files their pointers lead to. With
    /// [`Values::Skipped`] the values that are not pointers are empty.
    fn walk<R>(
        &self,
        range: R,
        limit: usize,
        wanted: Values,
        mut each: impl FnMut(&ValueSet, Vec<u8>, Record) -> Result<()>,
    ) -> Result<()>
    where
        R: RangeBounds<Vec<u8>>,
    {
        if limit == 0 {
            return Ok(());
        }
        let start = range.start_bound().map(Vec::as_slice);
        let end = range.end_bound().map(Vec::as_slice);
        let (mem, runs, values) = {
            let inner = self.read_guard();
            // The buffer's values are live, so its first `limit` values
            // bound the result: every pair returned is at or below the last
            // of them, and the buffer entries after it are not needed.
            let mut mem: Vec<(Vec<u8>, Record)> = Vec::new();
            let mut live = 0;
            for (key, entry) in inner.memtable.range(start, end) {
                let record = match wanted {
                    Values::Kept => Record::from(entry),
                    Values::Skipped => Record::without_value(entry.into()),
                };
                mem.push((key.to_vec(), record));
                if !entry.is_tombstone() {
                    live += 1;
                    if live == limit {
                        break;
                    }
                }
            }
            (mem, inner.runs.clone(), Arc::clone(&inner.values))
        };

        // Each run starts at the block that can hold the range's start, so
        // a scan costs its range, not every key before it; and each run
        // reads a block only when the merge reaches it, so a limited scan
        // stops reading at its last pair.
        let cursors = runs.iter().map(|r| r.cursor_from(start, wanted)).collect();
        let mut taken = 0;
        for item in Merge::new(mem, cursors) {
            let (key, record) = item?;
            match position(&range, &key) {
                Pos::Below => {}
                Pos::In => {
                    each(&values, key, record)?;
                    taken += 1;
                    if taken == limit {
                        break;
                    }
                }
                Pos::Above => break, // ascending stream: nothing further qualifies
            }
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        let mut inner = self.write_guard();
        if inner.memtable.is_empty() {
            return Ok(());
        }
        self.flush_locked(&mut inner)
    }

    /// Flush if the buffer has reached the configured capacity.
    fn maybe_flush(&self, inner: &mut Inner) -> Result<()> {
        if !inner.memtable.is_empty()
            && inner.memtable.approx_size() >= self.memtable_capacity.load(Ordering::Relaxed)
        {
            self.flush_locked(inner)?;
        }
        Ok(())
    }

    /// Write the memtable to a new run and install it, newest first.
    fn flush_locked(&self, inner: &mut Inner) -> Result<()> {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let name = manifest::run_filename(seq);
        let tmp = self.dir.join(format!("{name}.tmp"));
        let final_path = self.dir.join(&name);
        // Until the manifest names the run, every file this flush makes is
        // removed on an error.
        let mut cleanup = self.cleanup(seq, &tmp, &final_path);

        // The memtable stays as it is until the manifest names the new run:
        // a flush that fails anywhere before leaves every write readable,
        // and the next flush tries again.
        let (table, value_file) = self.write_run(&inner.memtable, seq, &tmp, &final_path)?;
        let run = Arc::new(table);
        let mut new_runs = Vec::with_capacity(inner.runs.len() + 1);
        new_runs.push(run);
        new_runs.extend(inner.runs.iter().cloned());
        let mut new_values = (*inner.values).clone();
        if let Some(file) = value_file {
            let live = file.size();
            let _ = new_values.insert(
                seq,
                LiveValues {
                    file: Arc::new(file),
                    live,
                },
            );
        }
        match self.install_manifest(&new_runs, &new_values) {
            Ok(()) => {}
            Err(Installed::No(err)) => return Err(err),
            // The new manifest may be the one on disk (as `MANIFEST.next`):
            // the run stays, as after a failed directory sync below.
            Err(Installed::Unsure(err)) => {
                cleanup.disarm();
                return Err(err);
            }
        }
        // The manifest on disk names the run now, so its files stay whatever
        // happens next. If the directory sync fails the flush still fails and
        // the memtable is kept: the next flush writes it again and its
        // manifest leaves this run out, so the run is an orphan that the next
        // open removes. A crash before that finds either manifest, each
        // consistent with the files on disk.
        cleanup.disarm();
        crate::fault::check("sync manifest directory")?;
        crate::fault::sync_name(&self.dir, manifest::MANIFEST)?;
        inner.runs = new_runs;
        self.gauge.runs.store(inner.runs.len(), Ordering::Relaxed);
        inner.values = Arc::new(new_values);
        inner.memtable.clear();

        // The flushed writes are now durable in the run, so the log that held
        // them can be emptied; recovery replays only writes since this flush.
        inner.durability.rotate()?;

        if inner.runs.len() >= self.config.compaction_trigger_runs() {
            self.signal_compaction();
        }
        Ok(())
    }

    /// Write `memtable` as the run at `final_path` (through `tmp`), with its
    /// bloom sidecar and its value file (values at or above the store's
    /// threshold), and open them: everything a flush does before the
    /// manifest commit.
    fn write_run(
        &self,
        memtable: &MemTable,
        seq: u64,
        tmp: &Path,
        final_path: &Path,
    ) -> Result<(SsTable, Option<ValueFile>)> {
        let mut writer = SsTableWriter::create(tmp)?;
        let mut values = ValueOut::new(self, seq, "write value file", "install value file");
        let mut filter = bloom::builder(memtable.len());
        for (key, entry) in memtable.iter() {
            match entry {
                format::Entry::Value(value) if self.separates(value) => {
                    let ptr = values.append(key, value)?;
                    writer.push(key, Stored::Pointer(ptr))?;
                }
                _ => writer.push(key, entry)?,
            }
            filter.add(key);
        }
        // The value file is synced and in place before the run that points
        // into it is finished.
        let value_file = values.finish()?;
        crate::fault::check("write flushed run")?;
        writer.finish()?;
        crate::fault::check("install flushed run")?;
        fs::rename(tmp, final_path).map_err(|e| Error::io("install flushed run", e))?;

        // Write the bloom sidecar before the manifest commit. It is not
        // synced: a sidecar lost or torn by a power loss fails its checksum
        // and the run is read without a filter.
        let filter = filter.finish();
        if let Some(filter) = &filter {
            filter.write_sidecar(final_path)?;
        }
        // The run's name (and its sidecar's) must be durable before the
        // manifest names it.
        crate::fault::sync_dir(&self.dir)?;
        let mut table = SsTable::open_with(final_path, self.paged_index)?;
        table.attach_filter(filter);
        table.attach_cache(Arc::clone(&self.cache));
        table.attach_graveyard(self.graveyard.clone());
        Ok((table, value_file))
    }

    /// The files a flush or compaction with sequence number `seq` makes,
    /// removed on an error until the manifest names them.
    fn cleanup(&self, seq: u64, tmp: &Path, final_path: &Path) -> Cleanup {
        let value_path = self.dir.join(vlog::file_name(seq));
        Cleanup::new(
            vec![
                tmp.to_path_buf(),
                final_path.to_path_buf(),
                bloom::sidecar_path(final_path),
                bloom::sidecar_tmp_path(final_path),
                value_tmp(&value_path),
                value_path,
            ],
            self.graveyard.is_some(),
        )
    }

    /// Whether a flush or compaction puts `value` in a value file.
    fn separates(&self, value: &[u8]) -> bool {
        self.separated
            && self
                .config
                .value_separation_bytes()
                .is_some_and(|min| value.len() >= min)
    }

    /// Install a manifest naming `runs` and, in a store that separates
    /// values, `values`.
    fn install_manifest(
        &self,
        runs: &[Arc<SsTable>],
        values: &ValueSet,
    ) -> std::result::Result<(), Installed> {
        let names: Vec<String> = runs.iter().map(|r| r.file_name()).collect();
        let metas: Option<Vec<ValueMeta>> = self.separated.then(|| {
            values
                .iter()
                .map(|(&seq, live)| ValueMeta {
                    seq,
                    size: live.file.size(),
                    live: live.live,
                })
                .collect()
        });
        Manifest::install(
            &self.dir,
            self.next_seq.load(Ordering::SeqCst),
            &names,
            metas.as_deref(),
        )
    }

    /// The value files a compaction rewrites: those whose garbage has reached
    /// the store's bound, or with `purge` every one that holds any.
    fn to_rewrite(&self, values: &ValueSet, purge: bool) -> BTreeSet<u64> {
        let bound = u64::from(self.config.value_file_rewrite_percent());
        values
            .iter()
            .filter(|(_, live)| {
                let size = live.file.size();
                let garbage = size.saturating_sub(live.live);
                garbage > 0 && (purge || garbage.saturating_mul(100) >= size.saturating_mul(bound))
            })
            .map(|(&seq, _)| seq)
            .collect()
    }

    /// Merge every current run into a single new run, then swap it in.
    ///
    /// The merge runs with no lock held; only the final swap and manifest write
    /// take the write lock. Concurrency safety rests on the snapshot taken up
    /// front and on reference-counted run files (see module docs).
    fn memory(&self) -> MemoryUsage {
        let mut usage = MemoryUsage {
            memtable_capacity: self.memtable_capacity.load(Ordering::Relaxed),
            block_cache_capacity: self.cache.capacity(),
            block_cache_shared: self.cache.is_shared(),
            ..MemoryUsage::default()
        };
        {
            let inner = self.read_guard();
            usage.memtable_entries = inner.memtable.len();
            usage.memtable_bytes = inner.memtable.heap_bytes();
            usage.memtable_reserved_bytes = inner.memtable.reserved_bytes();
            usage.runs = inner.runs.len();
            for run in &inner.runs {
                usage.run_index_bytes += run.index_bytes();
                usage.run_filter_bytes += run.filter_bytes();
            }
        }
        (usage.block_cache_bytes, usage.block_cache_blocks) = self.cache.usage();
        // Count the retired runs from strong references taken one at a time,
        // so a run closing meanwhile is not held open by this report. If the
        // last read lets go while it is counted, the run closes here.
        let retired: Vec<Weak<SsTable>> = {
            let mut retired = self.retired.lock().unwrap_or_else(|p| p.into_inner());
            retired.retain(|run| run.strong_count() > 0);
            retired.clone()
        };
        for run in retired.iter().filter_map(Weak::upgrade) {
            usage.retired_runs += 1;
            usage.retired_bytes += run.index_bytes() + run.filter_bytes();
        }
        usage.compaction_bytes = self.compaction_bytes.load(Ordering::Relaxed);
        usage
    }

    /// Run one compaction; `Ok(false)` when another is already running.
    /// With `purge`, every value file holding garbage is rewritten.
    fn compact_once(&self, purge: bool) -> Result<bool> {
        self.compact_paced(purge, false)
    }

    /// As [`compact_once`](Self::compact_once), at the configured rate when
    /// `paced` ([`LsmConfig::compaction_rate`]).
    fn compact_paced(&self, purge: bool, paced: bool) -> Result<bool> {
        if self.compacting.swap(true, Ordering::AcqRel) {
            return Ok(false); // another compaction is already running
        }
        // Cleared however the compaction ends, a panic included.
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let running = Running(&self.compacting);
        // The compaction's heap figure falls back to 0 however it ends.
        struct Holding<'a>(&'a AtomicUsize);
        impl Drop for Holding<'_> {
            fn drop(&mut self) {
                self.0.store(0, Ordering::Relaxed);
            }
        }
        let _holding = Holding(&self.compaction_bytes);
        let more = self.compact_inner(purge, paced)?;
        // Ask for the rewrite only once this compaction no longer counts as
        // running: the compactor could otherwise wake, find it running, and
        // drop the request.
        drop(running);
        if more {
            self.signal_compaction();
        }
        Ok(true)
    }

    /// Wipe the replaced runs no read holds any longer (secure deletion).
    /// A caller waits here ([`Lsm::flush`], [`Lsm::compact`], a close), so
    /// a paced wipe the background compactor is running finishes unpaced.
    fn wipe_replaced(&self) -> Result<()> {
        let _urgent = crate::pace::Urgent::new(&self.gauge);
        self.wipe_paced(&mut crate::pace::Pace::off())
    }

    /// As [`wipe_replaced`](Self::wipe_replaced), counting the zeros written
    /// to `pace`.
    fn wipe_paced(&self, pace: &mut crate::pace::Pace<'_>) -> Result<()> {
        match &self.graveyard {
            Some(graveyard) => graveyard
                .wipe(pace)
                .map_err(|e| Error::io("wipe a replaced run", e)),
            None => Ok(()),
        }
    }

    /// The pace of a background compaction: the configured rate, given up
    /// while the store holds twice the compaction trigger in runs or more.
    fn pace(&self) -> crate::pace::Pace<'_> {
        let bound = self.config.compaction_trigger_runs().saturating_mul(2);
        crate::pace::Pace::new(&self.gauge, bound)
    }

    /// Merge, and report whether the merge found a value file past the
    /// bound, which the next compaction is to rewrite.
    fn compact_inner(&self, purge: bool, paced: bool) -> Result<bool> {
        // Snapshot the runs to merge and the value files they point into.
        // Anything flushed after this stays newer than the output and is
        // preserved by the swap; its value file is its own, so it is not in
        // the snapshot either.
        let (mut inputs, values, rewrite) = {
            let inner = self.read_guard();
            let rewrite = self.to_rewrite(&inner.values, purge);
            // One run is merged again only to rewrite value files.
            if inner.runs.is_empty() || (inner.runs.len() < 2 && rewrite.is_empty()) {
                return Ok(false);
            }
            (inner.runs.clone(), Arc::clone(&inner.values), rewrite)
        };

        // Size the output filter from the sum of input entry counts: an upper
        // bound (dedup only lowers the real count), so the filter is never
        // under-sized. Each count was checked against its run's size at open,
        // so the sum is bounded by the bytes the inputs hold.
        let capacity: usize = inputs
            .iter()
            .map(|r| usize::try_from(r.entry_count()).unwrap_or(usize::MAX))
            .fold(0usize, |acc, n| acc.saturating_add(n));

        // Merge into a new run with no lock held.
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let name = manifest::run_filename(seq);
        let tmp = self.dir.join(format!("{name}.tmp"));
        let final_path = self.dir.join(&name);
        // Every file this compaction makes is removed unless the manifest
        // names the output, on an error and on a panic alike.
        let mut cleanup = self.cleanup(seq, &tmp, &final_path);
        let mut pace = if paced {
            self.pace()
        } else {
            crate::pace::Pace::off()
        };
        let mut filter = bloom::builder(capacity);
        // The bytes each value file in the snapshot still holds for the
        // output: what the next manifest records as live. A file the output
        // no longer points into goes.
        let mut kept: BTreeMap<u64, u64> = BTreeMap::new();
        let value_file = {
            let mut writer = SsTableWriter::create(&tmp)?;
            let mut out_values = ValueOut::new(
                self,
                seq,
                "write compacted values",
                "install compacted values",
            );
            let cursors = inputs.iter().map(|r| r.cursor()).collect();
            // Merging every run, so this output is the only level — tombstones
            // have nothing left to mask and are dropped.
            let filter_bytes = filter.heap_bytes();
            self.compaction_bytes
                .store(filter_bytes + writer.heap_bytes(), Ordering::Relaxed);
            let mut since = 0u32;
            for item in Merge::new(Vec::new(), cursors) {
                let (key, record) = item?;
                match record {
                    // A large value still in a run: from before the store
                    // separated values, or a flush without the setting.
                    Record::Value(value) if self.separates(&value) => {
                        let ptr = out_values.append(&key, &value)?;
                        writer.push(&key, Stored::Pointer(ptr))?;
                        pace.wrote(key.len() + value.len());
                    }
                    Record::Value(value) => {
                        writer.push(&key, Stored::Value(&value))?;
                        pace.wrote(key.len() + value.len());
                    }
                    // The live values of a file being rewritten move to this
                    // compaction's value file.
                    Record::Pointer(ptr) if rewrite.contains(&ptr.file) => {
                        let value = resolve(&values, ptr, &key)?;
                        let ptr = out_values.append(&key, &value)?;
                        writer.push(&key, Stored::Pointer(ptr))?;
                        pace.wrote(key.len() + value.len());
                    }
                    // Any other pointer is carried as it is; its value is
                    // not read.
                    Record::Pointer(ptr) => {
                        if !values.contains_key(&ptr.file) {
                            return Err(Error::corruption(
                                "a run points into a value file the manifest does not name",
                            ));
                        }
                        let live = kept.entry(ptr.file).or_insert(0);
                        *live = live.saturating_add(u64::from(ptr.len));
                        writer.push(&key, Stored::Pointer(ptr))?;
                        pace.wrote(key.len());
                    }
                    Record::Tombstone => continue,
                }
                filter.add(&key);
                since += 1;
                if since == 1024 {
                    since = 0;
                    self.compaction_bytes.store(
                        filter_bytes + writer.heap_bytes() + out_values.heap_bytes(),
                        Ordering::Relaxed,
                    );
                }
            }
            #[cfg(test)]
            if self.inject_panic.swap(false, Ordering::SeqCst) {
                panic!("injected compaction panic");
            }
            // The value file is synced and in place before the run that
            // points into it is finished.
            let value_file = out_values.finish()?;
            crate::fault::check("write compacted run")?;
            writer.finish()?;
            value_file
        };
        crate::fault::check("install compacted run")?;
        fs::rename(&tmp, &final_path).map_err(|e| Error::io("install compacted run", e))?;

        let filter = filter.finish();
        if let Some(filter) = &filter {
            filter.write_sidecar(&final_path)?;
        }
        crate::fault::sync_dir(&self.dir)?;
        let mut output = SsTable::open_with(&final_path, self.paged_index)?;
        output.attach_filter(filter);
        output.attach_cache(Arc::clone(&self.cache));
        output.attach_graveyard(self.graveyard.clone());
        let output = Arc::new(output);

        // Swap: drop the inputs, keep any runs flushed during the merge, append
        // the output as the oldest run.
        let more = {
            let mut inner = self.write_guard();
            let mut new_runs: Vec<Arc<SsTable>> = inner
                .runs
                .iter()
                .filter(|r| !inputs.iter().any(|i| Arc::ptr_eq(i, r)))
                .cloned()
                .collect();
            new_runs.push(Arc::clone(&output));

            // The value files: those of runs flushed during the merge stay as
            // they are; of the snapshot's, those the output points into stay
            // with what it holds of them, and the rest go.
            let mut new_values = ValueSet::new();
            let mut dropped = Vec::new();
            for (&file_seq, live) in inner.values.iter() {
                if !values.contains_key(&file_seq) {
                    let _ = new_values.insert(file_seq, live.clone());
                    continue;
                }
                match kept.get(&file_seq) {
                    Some(&bytes) => {
                        let _ = new_values.insert(
                            file_seq,
                            LiveValues {
                                file: Arc::clone(&live.file),
                                live: bytes,
                            },
                        );
                    }
                    None => dropped.push(Arc::clone(&live.file)),
                }
            }
            if let Some(file) = value_file {
                let live = file.size();
                let _ = new_values.insert(
                    seq,
                    LiveValues {
                        file: Arc::new(file),
                        live,
                    },
                );
            }

            // The manifest rename is the commit point. If it fails the output
            // is removed and the live set is unchanged.
            match self.install_manifest(&new_runs, &new_values) {
                Ok(()) => {}
                Err(Installed::No(err)) => return Err(err),
                // The new manifest may be the one on disk: the output stays,
                // as after a failed directory sync below.
                Err(Installed::Unsure(err)) => {
                    cleanup.disarm();
                    return Err(err);
                }
            }
            // From here the manifest on disk names the output, so it stays.
            // A failed directory sync leaves the live set unchanged in memory:
            // the inputs stay live, and the next manifest written names them
            // again, which leaves the output an orphan for the next open. A
            // crash before that finds either manifest, each one complete.
            cleanup.disarm();
            crate::fault::check("sync manifest directory")?;
            crate::fault::sync_name(&self.dir, manifest::MANIFEST)?;
            for input in &inputs {
                input.mark_obsolete();
            }
            for file in &dropped {
                file.mark_obsolete();
            }
            inner.runs = new_runs;
            self.gauge.runs.store(inner.runs.len(), Ordering::Relaxed);
            // A file the merge found mostly garbage is rewritten by the next
            // compaction, which runs at once.
            let more = !self.to_rewrite(&new_values, false).is_empty();
            inner.values = Arc::new(new_values);
            more
        };
        // No new read reaches the inputs, so their cached blocks only take
        // the room of live ones: drop them now rather than wait for eviction.
        for input in &inputs {
            self.cache.forget_run(input.run_id());
        }
        {
            let mut retired = self.retired.lock().unwrap_or_else(|p| p.into_inner());
            retired.retain(|run| run.strong_count() > 0);
            retired.extend(inputs.iter().map(Arc::downgrade));
        }
        // Drop the snapshot; obsolete files are removed once no reader holds
        // them. The oldest run goes first and the value files last: if a
        // power loss stops the removal part way, what is left of a deleted or
        // overwritten value still has the newer run that says so beside it,
        // which `rebuild_manifest` depends on.
        while let Some(input) = inputs.pop() {
            drop(input);
        }
        drop(values);
        Ok(more)
    }

    /// Ask the background compactor to wipe the queued runs.
    fn request_wipe(&self) {
        let mut state = self.compaction.lock().unwrap_or_else(|p| p.into_inner());
        state.wipe = true;
        self.cond.notify_all();
    }

    /// Ask the background compactor to run.
    fn signal_compaction(&self) {
        let mut state = self.compaction.lock().unwrap_or_else(|p| p.into_inner());
        state.pending = true;
        self.cond.notify_all();
    }

    fn read_guard(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write_guard(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|p| p.into_inner())
    }
}

/// The temporary name a value file is written under.
fn value_tmp(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

/// The value file a flush or compaction writes, created at its first value.
struct ValueOut<'a> {
    engine: &'a Engine,
    seq: u64,
    writer: Option<ValueWriter>,
    /// The fault points before the sync and before the rename.
    write_point: &'static str,
    install_point: &'static str,
}

impl<'a> ValueOut<'a> {
    fn new(
        engine: &'a Engine,
        seq: u64,
        write_point: &'static str,
        install_point: &'static str,
    ) -> Self {
        ValueOut {
            engine,
            seq,
            writer: None,
            write_point,
            install_point,
        }
    }

    fn path(&self) -> PathBuf {
        self.engine.dir.join(vlog::file_name(self.seq))
    }

    /// Append `key` and `value` and return the pointer to put in the run.
    fn append(&mut self, key: &[u8], value: &[u8]) -> Result<ValuePtr> {
        let writer = match &mut self.writer {
            Some(writer) => writer,
            None => self
                .writer
                .insert(ValueWriter::create(&value_tmp(&self.path()), self.seq)?),
        };
        writer.append(key, value)
    }

    fn heap_bytes(&self) -> usize {
        self.writer.as_ref().map_or(0, ValueWriter::heap_bytes)
    }

    /// Sync the file and rename it into place, if a value was written, and
    /// open it. The directory sync before the manifest commit makes the name
    /// durable.
    fn finish(self) -> Result<Option<ValueFile>> {
        let path = self.path();
        let Some(writer) = self.writer else {
            return Ok(None);
        };
        crate::fault::check(self.write_point)?;
        writer.finish()?;
        crate::fault::check(self.install_point)?;
        fs::rename(value_tmp(&path), &path).map_err(|e| Error::io("install value file", e))?;
        let mut file = ValueFile::open(&path)?;
        file.attach_graveyard(self.engine.graveyard.clone());
        Ok(Some(file))
    }
}

/// Files a flush or compaction made, removed on drop unless the manifest
/// came to name them.
struct Cleanup {
    paths: Vec<PathBuf>,
    armed: bool,
    /// Wipe the files rather than unlink them.
    secure: bool,
}

impl Cleanup {
    fn new(paths: Vec<PathBuf>, secure: bool) -> Self {
        Cleanup {
            paths,
            armed: true,
            secure,
        }
    }

    /// Keep the files: the manifest names them.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.armed {
            // Best effort: what stays behind is an orphan the next open
            // removes.
            for path in &self.paths {
                let _ = crate::wipe::remove(path, self.secure);
            }
        }
    }
}

/// The background compaction loop: wait for work, compact, repeat until shutdown.
fn compactor_loop(engine: &Engine) {
    loop {
        let compact;
        {
            let mut state = engine.compaction.lock().unwrap_or_else(|p| p.into_inner());
            while !state.pending && !state.wipe && !state.shutdown {
                state = engine.cond.wait(state).unwrap_or_else(|p| p.into_inner());
            }
            if state.shutdown {
                return;
            }
            compact = std::mem::take(&mut state.pending);
            state.wipe = false;
            state.running = true;
        }

        // A panic inside the merge (a bug, or a run crafted to cause one)
        // ends this attempt, not the thread: it is reported like an error
        // and the next trigger tries again.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if compact {
                let _ran = engine.compact_paced(false, true)?;
            }
            // What a read still holds is queued when it lets go, which wakes
            // this loop again.
            engine.wipe_paced(&mut engine.pace())
        }))
        .unwrap_or_else(|_| {
            Err(Error::io(
                "run background compaction",
                std::io::Error::other("the compaction panicked"),
            ))
        });

        {
            let mut state = engine.compaction.lock().unwrap_or_else(|p| p.into_inner());
            state.running = false;
            state.generation += 1;
            if let Err(err) = result {
                *engine.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some(err);
            }
            engine.cond.notify_all();
        }
    }
}

// Where a key sits relative to a range.
enum Pos {
    Below,
    In,
    Above,
}

/// The exclusive end of the keys that start with `prefix`: the prefix with
/// its last byte below `0xFF` raised by one and the bytes after it dropped.
/// A prefix of only `0xFF` bytes, or an empty one, has no such key: every key
/// after it starts with it, so the end is unbounded.
fn prefix_end(prefix: &[u8]) -> Bound<Vec<u8>> {
    match prefix.iter().rposition(|&b| b < u8::MAX) {
        Some(last) => {
            let mut end = prefix[..=last].to_vec();
            end[last] += 1;
            Bound::Excluded(end)
        }
        None => Bound::Unbounded,
    }
}

/// Classify `key` against `range`.
fn position<R: RangeBounds<Vec<u8>>>(range: &R, key: &[u8]) -> Pos {
    let below = match range.start_bound() {
        Bound::Included(s) => key < s.as_slice(),
        Bound::Excluded(s) => key <= s.as_slice(),
        Bound::Unbounded => false,
    };
    if below {
        return Pos::Below;
    }
    let above = match range.end_bound() {
        Bound::Included(e) => key > e.as_slice(),
        Bound::Excluded(e) => key >= e.as_slice(),
        Bound::Unbounded => false,
    };
    if above { Pos::Above } else { Pos::In }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Open with compaction effectively disabled, for deterministic tests.
    fn db_no_autocompact() -> (tempfile::TempDir, Lsm) {
        let dir = tempfile::tempdir().unwrap();
        let db =
            Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(usize::MAX)).unwrap();
        (dir, db)
    }

    fn db() -> (tempfile::TempDir, Lsm) {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open(dir.path()).unwrap();
        (dir, db)
    }

    /// A store with two flushed runs, its manifest moved to `MANIFEST.next`
    /// and no `MANIFEST`: what a crash in the rename over the manifest
    /// leaves where that rename is two steps.
    fn manifest_name_lost() -> tempfile::TempDir {
        let (dir, db) = db_no_autocompact();
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"b", b"2").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::rename(
            dir.path().join(manifest::MANIFEST),
            dir.path().join(manifest::MANIFEST_NEXT),
        )
        .unwrap();
        dir
    }

    fn names_but_lock(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != LOCK_FILE)
            .collect();
        names.sort();
        names
    }

    #[test]
    fn test_a_lost_manifest_name_is_taken_from_manifest_next() {
        let dir = manifest_name_lost();
        let runs: Vec<String> = names_but_lock(dir.path())
            .into_iter()
            .filter(|n| manifest::seq_of(n).is_some())
            .collect();
        assert_eq!(runs.len(), 2);

        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
        assert!(dir.path().join(manifest::MANIFEST).exists());
        assert!(!dir.path().join(manifest::MANIFEST_NEXT).exists());
        // Nothing was swept: both runs are still there.
        for run in &runs {
            assert!(dir.path().join(run).exists(), "{run}");
        }
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    }

    /// No `MANIFEST`, and a `MANIFEST.next` that is damaged or cut inside a
    /// line (a crash never leaves one: it is renamed there only once
    /// written and synced). The open refuses and removes no run; a rebuild
    /// rebuilds (it does not answer that the manifest is intact) and brings
    /// back every record.
    #[test]
    fn test_a_damaged_manifest_next_alone_is_refused_and_rebuilt() {
        let whole = {
            let dir = manifest_name_lost();
            fs::read_to_string(dir.path().join(manifest::MANIFEST_NEXT)).unwrap()
        };
        let cut = whole.trim_end_matches('\n');
        let cut = &cut[..cut.len() - 3];
        for (case, text) in [("garbage", "garbage\n"), ("cut", cut)] {
            let dir = manifest_name_lost();
            fs::write(dir.path().join(manifest::MANIFEST_NEXT), text).unwrap();
            let runs: Vec<String> = names_but_lock(dir.path())
                .into_iter()
                .filter(|n| manifest::seq_of(n).is_some())
                .collect();
            assert_eq!(runs.len(), 2, "{case}");
            assert!(
                matches!(Lsm::open(dir.path()), Err(Error::Corruption { .. })),
                "{case}"
            );
            for run in &runs {
                assert!(dir.path().join(run).exists(), "{case}: {run}");
            }
            assert_eq!(Lsm::rebuild_manifest(dir.path()).unwrap(), 2, "{case}");
            let db = Lsm::open(dir.path()).unwrap();
            assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()), "{case}");
            assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()), "{case}");
        }
    }

    /// Before 1.16 the same crash left the manifest as `MANIFEST.tmp`. It is
    /// not taken: the open refuses, and nothing is deleted.
    #[test]
    fn test_a_lost_manifest_name_beside_manifest_tmp_alone_is_refused_and_kept() {
        let dir = manifest_name_lost();
        fs::rename(
            dir.path().join(manifest::MANIFEST_NEXT),
            dir.path().join("MANIFEST.tmp"),
        )
        .unwrap();
        let before = names_but_lock(dir.path());
        assert!(matches!(
            Lsm::open(dir.path()),
            Err(Error::Corruption { .. })
        ));
        assert_eq!(names_but_lock(dir.path()), before);
    }

    /// A manifest naming no run (a compaction to nothing) left as
    /// `MANIFEST.next`: the open takes it, `next_seq` included, so run names
    /// are not handed out again.
    #[test]
    fn test_a_lost_manifest_name_with_no_runs_keeps_the_sequence() {
        let dir = tempfile::tempdir().unwrap();
        drop(Lsm::open(dir.path()).unwrap());
        Manifest::store(dir.path(), 7, &[], None).unwrap();
        fs::rename(
            dir.path().join(manifest::MANIFEST),
            dir.path().join(manifest::MANIFEST_NEXT),
        )
        .unwrap();
        // With no run or value file the directory would pass as a new store.
        assert!(matches!(
            check_new_store(dir.path()),
            Err(Error::Corruption { .. })
        ));
        drop(Lsm::open(dir.path()).unwrap());
        assert_eq!(Manifest::load(dir.path()).unwrap().unwrap().next_seq, 7);
        assert!(!dir.path().join(manifest::MANIFEST_NEXT).exists());
    }

    /// A `MANIFEST.next` beside `MANIFEST` is from an install that did not
    /// finish: `MANIFEST` is the manifest, and the next install removes the
    /// leftover.
    #[test]
    fn test_a_manifest_next_beside_manifest_is_from_an_unfinished_install() {
        let (dir, db) = db_no_autocompact();
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::write(
            dir.path().join(manifest::MANIFEST_NEXT),
            Manifest::render(99, &[], None),
        )
        .unwrap();

        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        db.put(b"b", b"2").unwrap();
        db.flush().unwrap();
        assert!(!dir.path().join(manifest::MANIFEST_NEXT).exists());
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    }

    /// An install stopped between its renames (`MANIFEST` and a
    /// `MANIFEST.next`), then a version before 1.16, which ignores
    /// `MANIFEST.next`, wrote a newer manifest through `MANIFEST.tmp` and was
    /// cut inside its rename over `MANIFEST`. The stale `MANIFEST.next` is
    /// not taken: the store is refused as that version refused it, and
    /// nothing is deleted, `MANIFEST.tmp` included.
    #[test]
    fn test_a_stale_manifest_next_beside_manifest_tmp_is_not_taken() {
        let dir = manifest_name_lost();
        // The newer manifest, as the older version wrote it, in MANIFEST.tmp;
        // the stale one names no run.
        fs::rename(
            dir.path().join(manifest::MANIFEST_NEXT),
            dir.path().join("MANIFEST.tmp"),
        )
        .unwrap();
        fs::write(
            dir.path().join(manifest::MANIFEST_NEXT),
            Manifest::render(1, &[], None),
        )
        .unwrap();
        let before = names_but_lock(dir.path());
        assert!(Manifest::load(dir.path()).unwrap().is_none());
        assert!(matches!(
            Lsm::open(dir.path()),
            Err(Error::Corruption { .. })
        ));
        assert_eq!(names_but_lock(dir.path()), before);

        // With no run file either, it is not taken for a new store.
        let empty = tempfile::tempdir().unwrap();
        fs::write(
            empty.path().join(manifest::MANIFEST_NEXT),
            Manifest::render(5, &[], None),
        )
        .unwrap();
        fs::write(
            empty.path().join("MANIFEST.tmp"),
            Manifest::render(9, &[], None),
        )
        .unwrap();
        let before = names_but_lock(empty.path());
        assert!(matches!(
            Lsm::open(empty.path()),
            Err(Error::Corruption { .. })
        ));
        assert_eq!(names_but_lock(empty.path()), before);
    }

    /// A store with three flushed runs (keys a, b, c) and a stale
    /// `MANIFEST.next` naming only the oldest, from an install that stopped
    /// between its renames. Returns the run file names.
    fn store_with_a_stale_manifest_next(dir: &Path) -> Vec<String> {
        let db = Lsm::open_with(dir, LsmConfig::new().compaction_trigger(usize::MAX)).unwrap();
        for key in [b"a", b"b", b"c"] {
            db.put(key, b"v").unwrap();
            db.flush().unwrap();
        }
        drop(db);
        let mut runs: Vec<String> = names_but_lock(dir)
            .into_iter()
            .filter(|n| manifest::seq_of(n).is_some())
            .collect();
        runs.sort();
        assert_eq!(runs.len(), 3);
        fs::write(
            dir.join(manifest::MANIFEST_NEXT),
            Manifest::render(1, &runs[..1], None),
        )
        .unwrap();
        runs
    }

    /// State A: a damaged `MANIFEST` beside the stale `MANIFEST.next`.
    fn state_a(dir: &Path) -> Vec<String> {
        let runs = store_with_a_stale_manifest_next(dir);
        fs::write(dir.join(manifest::MANIFEST), "garbage\n").unwrap();
        runs
    }

    /// State B: no `MANIFEST`, the stale `MANIFEST.next`, and a newer
    /// manifest in `MANIFEST.tmp`, as an older version leaves it.
    fn state_b(dir: &Path) -> Vec<String> {
        let runs = store_with_a_stale_manifest_next(dir);
        fs::rename(dir.join(manifest::MANIFEST), dir.join("MANIFEST.tmp")).unwrap();
        runs
    }

    /// After a failed rebuild: every run is still there, the open refuses,
    /// and a second rebuild brings back every record.
    fn check_after_a_failed_rebuild(dir: &Path, runs: &[String], case: &str) {
        for run in runs {
            assert!(dir.join(run).exists(), "{case}: {run} removed");
        }
        let opened = Lsm::open(dir);
        assert!(opened.is_err(), "{case}: the open took a stale manifest");
        drop(opened);
        for run in runs {
            assert!(dir.join(run).exists(), "{case}: {run} removed at the open");
        }
        assert_eq!(Lsm::rebuild_manifest(dir).unwrap(), 3, "{case}");
        let db = Lsm::open(dir).unwrap();
        for key in [b"a", b"b", b"c"] {
            assert_eq!(db.get(key).unwrap(), Some(b"v".to_vec()), "{case}");
        }
    }

    /// A rebuild of state A cut just after it moved `MANIFEST` away: the
    /// stale `MANIFEST.next` must not be left alone for the open to take.
    #[test]
    fn test_a_rebuild_cut_after_moving_the_manifest_leaves_no_stale_next_alone() {
        let dir = tempfile::tempdir().unwrap();
        let runs = state_a(dir.path());
        crate::fault::arm("move the old manifest away");
        assert!(Lsm::rebuild_manifest(dir.path()).is_err());
        check_after_a_failed_rebuild(dir.path(), &runs, "A, cut after the move");
    }

    /// A rebuild of state A whose temporary manifest cannot be written.
    #[test]
    fn test_a_rebuild_of_a_damaged_manifest_that_fails_to_write_takes_no_stale_next() {
        let dir = tempfile::tempdir().unwrap();
        let runs = state_a(dir.path());
        crate::fault::arm("write manifest");
        assert!(Lsm::rebuild_manifest(dir.path()).is_err());
        check_after_a_failed_rebuild(dir.path(), &runs, "A, failed write");
    }

    /// A rebuild of state B whose temporary manifest cannot be written.
    #[test]
    fn test_a_rebuild_beside_manifest_tmp_that_fails_to_write_takes_no_stale_next() {
        let dir = tempfile::tempdir().unwrap();
        let runs = state_b(dir.path());
        crate::fault::arm("write manifest");
        assert!(Lsm::rebuild_manifest(dir.path()).is_err());
        check_after_a_failed_rebuild(dir.path(), &runs, "B, failed write");
    }

    /// Both rebuilds without a fault bring back every record and leave no
    /// `MANIFEST.next`.
    #[test]
    fn test_rebuilds_beside_a_stale_manifest_next_bring_back_every_record() {
        for (case, state) in [("A", state_a as fn(&Path) -> Vec<String>), ("B", state_b)] {
            let dir = tempfile::tempdir().unwrap();
            let _ = state(dir.path());
            assert_eq!(Lsm::rebuild_manifest(dir.path()).unwrap(), 3, "{case}");
            assert!(!dir.path().join(manifest::MANIFEST_NEXT).exists(), "{case}");
            let db = Lsm::open(dir.path()).unwrap();
            for key in [b"a", b"b", b"c"] {
                assert_eq!(db.get(key).unwrap(), Some(b"v".to_vec()), "{case}");
            }
        }
    }

    /// A rename over the manifest that took place and then reported an
    /// error (a network drive can): the new manifest is in place, so the
    /// run it names must stay.
    #[test]
    fn test_a_rename_over_the_manifest_that_reports_an_error_after_it_happened_keeps_the_run() {
        let (dir, db) = db_no_autocompact();
        db.put(b"a", b"1").unwrap();
        manifest::rename_then_fail();
        assert!(db.flush().is_err());
        let named = Manifest::load(dir.path()).unwrap().unwrap().runs;
        assert_eq!(named.len(), 1);
        assert!(dir.path().join(&named[0]).exists());
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    }

    /// A rename over the manifest that removed the old one and then failed:
    /// tried once more, and the flush succeeds.
    #[test]
    fn test_a_rename_over_the_manifest_stopped_halfway_is_tried_again() {
        let (dir, db) = db_no_autocompact();
        db.put(b"a", b"1").unwrap();
        manifest::cut_renames(1);
        db.flush().unwrap();
        assert!(dir.path().join(manifest::MANIFEST).exists());
        assert!(!dir.path().join(manifest::MANIFEST_NEXT).exists());
        drop(db);
        assert_eq!(
            Lsm::open(dir.path()).unwrap().get(b"a").unwrap(),
            Some(b"1".to_vec())
        );
    }

    /// The same, failing again: the flush fails, but the run the new
    /// manifest names is kept, and the next flush (or a reopen) puts that
    /// manifest in place first.
    #[test]
    fn test_a_failed_rename_that_lost_the_manifest_keeps_the_run() {
        let (dir, db) = db_no_autocompact();
        db.put(b"a", b"1").unwrap();
        manifest::cut_renames(2);
        assert!(db.flush().is_err());
        assert!(!dir.path().join(manifest::MANIFEST).exists());
        assert!(dir.path().join(manifest::MANIFEST_NEXT).exists());
        let named = Manifest::load(dir.path()).unwrap().unwrap().runs;
        assert_eq!(named.len(), 1);
        assert!(dir.path().join(&named[0]).exists());
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));

        db.put(b"b", b"2").unwrap();
        db.flush().unwrap();
        assert!(dir.path().join(manifest::MANIFEST).exists());
        assert!(!dir.path().join(manifest::MANIFEST_NEXT).exists());
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    }

    /// Stopped in the same place and the process ended: the reopen takes
    /// `MANIFEST.next`, which names the run.
    #[test]
    fn test_a_failed_rename_that_lost_the_manifest_is_put_in_place_at_open() {
        let (dir, db) = db_no_autocompact();
        db.put(b"a", b"1").unwrap();
        manifest::cut_renames(2);
        assert!(db.flush().is_err());
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert!(dir.path().join(manifest::MANIFEST).exists());
        assert!(!dir.path().join(manifest::MANIFEST_NEXT).exists());
    }

    /// Every step of a flush before the manifest commit, failed once: the
    /// flush returns the error, every write stays readable from the live
    /// handle, the next flush succeeds, and a reopen finds the data. Each
    /// point is armed on this thread only, so the failure is deterministic.
    #[test]
    fn test_a_failed_flush_keeps_the_memtable() {
        for point in [
            "write flushed run",
            "install flushed run",
            "sync directory",
            "write manifest",
            "install manifest",
            "rename manifest over the old one",
        ] {
            let (dir, db) = db_no_autocompact();
            db.put(b"before", b"1").unwrap();
            db.flush().unwrap();
            db.put(b"a", b"2").unwrap();
            db.delete(b"before").unwrap();
            crate::fault::arm(point);
            assert!(db.flush().is_err(), "{point}: the flush should fail");
            assert_eq!(db.get(b"a").unwrap(), Some(b"2".to_vec()), "{point}");
            assert_eq!(db.get(b"before").unwrap(), None, "{point}");
            assert_eq!(db.run_count(), 1, "{point}: no run installed");
            // No file left that a later open would read as a run.
            let leftovers: Vec<String> = fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".tmp") || manifest::seq_of(n) == Some(1))
                .collect();
            assert!(leftovers.is_empty(), "{point}: {leftovers:?}");
            db.flush().unwrap();
            assert_eq!(db.run_count(), 2);
            drop(db);
            let db = Lsm::open(dir.path()).unwrap();
            assert_eq!(db.get(b"a").unwrap(), Some(b"2".to_vec()), "{point}");
            assert_eq!(db.get(b"before").unwrap(), None, "{point}");
        }
    }

    /// The directory is synced after a flush installs its run and again
    /// after the manifest names it, and after orphans are removed at open
    /// (a no-op sync on Windows, counted all the same).
    #[test]
    fn test_flushes_and_opens_sync_the_directory() {
        let (dir, db) = db_no_autocompact();
        db.put(b"k", b"v").unwrap();
        let before = crate::fault::dir_syncs();
        db.flush().unwrap();
        assert_eq!(crate::fault::dir_syncs() - before, 2);
        drop(db);
        fs::write(dir.path().join("run-0000000099.sst.tmp"), b"half a run").unwrap();
        let before = crate::fault::dir_syncs();
        let _db = Lsm::open(dir.path()).unwrap();
        assert!(crate::fault::dir_syncs() > before);
        assert!(!dir.path().join("run-0000000099.sst.tmp").exists());
    }

    /// A store writes its manifest when it is created; afterwards run files
    /// without a manifest refuse to open and are left as they are.
    #[test]
    fn test_a_missing_manifest_with_runs_refuses_to_open() {
        let dir = tempfile::tempdir().unwrap();
        drop(Lsm::open(dir.path()).unwrap());
        assert!(dir.path().join("MANIFEST").exists());
        let db = Lsm::open(dir.path()).unwrap();
        db.put(b"k", b"v").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::remove_file(dir.path().join("MANIFEST")).unwrap();
        let runs = || {
            fs::read_dir(dir.path())
                .unwrap()
                .filter(|e| {
                    manifest::seq_of(&e.as_ref().unwrap().file_name().to_string_lossy()).is_some()
                })
                .count()
        };
        assert_eq!(runs(), 1);
        assert!(matches!(
            Lsm::open(dir.path()),
            Err(Error::Corruption { .. })
        ));
        assert_eq!(runs(), 1, "the run must not be deleted");
    }

    /// The names of the files in `dir`.
    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A secret no other test writes, so a scan of the files finds only it.
    const SECRET: &[u8] = b"a value only the secure deletion tests store, 3b9e";

    /// True when a file in `dir` holds `needle` (the lock file aside).
    fn holds(dir: &Path, needle: &[u8]) -> bool {
        fs::read_dir(dir).unwrap().any(|e| {
            let path = e.unwrap().path();
            path.file_name().is_some_and(|n| n != "LOCK")
                && path.is_file()
                && fs::read(&path)
                    .unwrap()
                    .windows(needle.len())
                    .any(|w| w == needle)
        })
    }

    /// A second name for every run file in `dir`, in `links`: after the
    /// store removes a run, its link shows what the removal left in the
    /// run's blocks.
    fn link_runs(dir: &Path, links: &Path) -> Vec<PathBuf> {
        fs::create_dir_all(links).unwrap();
        let mut made = Vec::new();
        for name in file_names(dir) {
            if manifest::seq_of(&name).is_some() {
                let link = links.join(&name);
                fs::hard_link(dir.join(&name), &link).unwrap();
                made.push(link);
            }
        }
        made
    }

    fn secure_db(dir: &Path) -> Lsm {
        Lsm::open_with(
            dir,
            LsmConfig::new()
                .compaction_trigger(usize::MAX)
                .secure_delete(true),
        )
        .unwrap()
    }

    #[test]
    fn test_compact_wipes_a_deleted_value_from_every_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("db");
        let db = secure_db(&dir);
        db.put(b"gone", SECRET).unwrap();
        db.put(b"kept", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"other", b"2").unwrap();
        db.flush().unwrap();
        let links = link_runs(&dir, &root.path().join("links"));
        assert_eq!(links.len(), 2);
        assert!(holds(&dir, SECRET));
        db.delete(b"gone").unwrap();
        db.compact().unwrap();
        assert_eq!(db.run_count(), 1);
        assert!(!holds(&dir, SECRET));
        // The replaced runs were zeroed, not only unlinked.
        for link in &links {
            let left = fs::read(link).unwrap();
            assert!(!left.is_empty());
            assert!(left.iter().all(|&b| b == 0), "{link:?} not zeroed");
        }
        assert_eq!(db.get(b"gone").unwrap(), None);
        assert_eq!(db.get(b"kept").unwrap(), Some(b"1".to_vec()));
        drop(db);
        let db = secure_db(&dir);
        assert_eq!(db.get(b"gone").unwrap(), None);
        assert_eq!(db.get(b"other").unwrap(), Some(b"2".to_vec()));
    }

    #[test]
    fn test_a_run_a_read_holds_is_wiped_once_released() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("db");
        let db = secure_db(&dir);
        db.put(b"a", SECRET).unwrap();
        db.flush().unwrap();
        db.put(b"a", b"new").unwrap();
        db.flush().unwrap();
        let links = link_runs(&dir, &root.path().join("links"));
        // A read in flight keeps the older run, and its file, open across
        // the merge.
        let held = db.engine.read_guard().runs.last().cloned().unwrap();
        db.compact().unwrap();
        db.wait_for_idle();
        let graveyard = db.engine.graveyard.as_ref().unwrap();
        assert_eq!(graveyard.len(), 0, "nothing queued while the read holds it");
        assert!(holds(&dir, SECRET), "the read still sees its bytes");
        // Letting go queues the run and wakes the compactor: it is wiped
        // with no flush, compaction, or close after it.
        drop(held);
        db.wait_for_idle();
        assert_eq!(graveyard.len(), 0);
        assert!(!holds(&dir, SECRET));
        assert!(
            links
                .iter()
                .all(|l| fs::read(l).unwrap().iter().all(|&b| b == 0))
        );
    }

    #[test]
    fn test_compact_waits_for_the_background_merge_and_takes_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(
            dir.path(),
            LsmConfig::new().compaction_trigger(2).secure_delete(true),
        )
        .unwrap();
        for i in 0..20u32 {
            db.put(i.to_be_bytes(), [7u8; 512]).unwrap();
            db.flush().unwrap();
            if i % 3 == 0 {
                db.delete((i / 2).to_be_bytes()).unwrap();
            }
        }
        db.compact().unwrap();
        assert_eq!(db.run_count(), 1);
        // Key k is deleted at step 2k or 2k + 1, after its put.
        let deleted = [0u32, 1, 3, 4, 6, 7, 9];
        for i in 0..20u32 {
            let got = db.get(i.to_be_bytes()).unwrap();
            assert_eq!(got.is_none(), deleted.contains(&i), "key {i}");
        }
        assert!(db.take_compaction_error().is_none());
        drop(db);
        // Only the live run, its sidecar, the manifest, and the lock remain.
        let names = file_names(dir.path());
        assert!(
            names
                .iter()
                .filter(|n| manifest::seq_of(n).is_some())
                .count()
                == 1,
            "{names:?}"
        );
    }

    #[test]
    fn test_an_orphan_is_wiped_at_open() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("db");
        drop(secure_db(&dir));
        let orphan = dir.join(manifest::run_filename(9_999));
        fs::write(&orphan, SECRET).unwrap();
        let link = root.path().join("link");
        fs::hard_link(&orphan, &link).unwrap();
        drop(secure_db(&dir));
        assert!(!orphan.exists());
        assert!(fs::read(&link).unwrap().iter().all(|&b| b == 0));
    }

    #[test]
    fn test_without_secure_delete_a_compaction_only_unlinks() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("db");
        let db = Lsm::open_with(&dir, LsmConfig::new().compaction_trigger(usize::MAX)).unwrap();
        db.put(b"gone", SECRET).unwrap();
        db.flush().unwrap();
        db.delete(b"gone").unwrap();
        db.flush().unwrap();
        let links = link_runs(&dir, &root.path().join("links"));
        db.compact().unwrap();
        assert!(!holds(&dir, SECRET));
        // The control: the removed run's blocks still hold the value.
        assert!(links.iter().any(|l| {
            fs::read(l)
                .unwrap()
                .windows(SECRET.len())
                .any(|w| w == SECRET)
        }));
    }

    /// Every run the manifest on disk names exists.
    fn manifest_runs_exist(dir: &Path) -> bool {
        Manifest::load(dir)
            .unwrap()
            .unwrap()
            .runs
            .iter()
            .all(|r| dir.join(r).exists())
    }

    /// A compaction that fails before its commit removes every file it made
    /// and leaves the live set as it was; the next one succeeds.
    #[test]
    fn test_a_failed_compaction_removes_its_files() {
        for point in ["write compacted run", "install compacted run"] {
            let (dir, db) = db_no_autocompact();
            for i in 0..3u32 {
                db.put(format!("k{i}"), b"v").unwrap();
                db.flush().unwrap();
            }
            let before = file_names(dir.path());
            crate::fault::arm(point);
            assert!(db.compact_now().is_err(), "{point}");
            assert_eq!(file_names(dir.path()), before, "{point}");
            assert_eq!(db.run_count(), 3);
            assert_eq!(db.scan(..).unwrap().count(), 3);
            db.compact_now().unwrap();
            assert_eq!(db.run_count(), 1);
        }
    }

    /// A directory sync that fails after the new manifest is in place: the
    /// operation fails, but no file the manifest on disk names is removed,
    /// and the live set in memory is unchanged, so the next manifest
    /// written agrees with it again. Before 1.4 a flush removed the run the
    /// new manifest named, and a crash then left a store that would not
    /// open.
    #[test]
    fn test_a_failed_sync_after_the_manifest_keeps_what_it_names() {
        let (dir, db) = db_no_autocompact();
        db.put(b"a", b"1").unwrap();
        db.flush().unwrap();
        db.put(b"b", b"2").unwrap();
        crate::fault::arm("sync manifest directory");
        assert!(db.flush().is_err());
        assert!(manifest_runs_exist(dir.path()));
        assert_eq!(db.run_count(), 1);
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));

        db.flush().unwrap();
        assert!(manifest_runs_exist(dir.path()));
        crate::fault::arm("sync manifest directory");
        assert!(db.compact_now().is_err());
        assert!(manifest_runs_exist(dir.path()));
        assert_eq!(db.run_count(), 2);
        db.compact_now().unwrap();
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    }

    /// A panic inside a background compaction is caught and reported; the
    /// compactor goes on, and the next compaction succeeds. Before 1.4 the
    /// thread died and no compaction ran again for the handle's life.
    #[test]
    fn test_a_compaction_panic_is_reported_and_the_compactor_survives() {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(2)).unwrap();
        db.engine.inject_panic.store(true, Ordering::SeqCst);
        for i in 0..2u32 {
            db.put(format!("k{i}"), b"v").unwrap();
            db.flush().unwrap();
        }
        db.wait_for_idle();
        let err = db.take_compaction_error().expect("the panic is reported");
        assert!(err.to_string().contains("panicked"), "{err}");
        assert!(!db.engine.compacting.load(Ordering::Acquire));
        assert_eq!(db.run_count(), 2);
        assert!(file_names(dir.path()).iter().all(|n| !n.ends_with(".tmp")));

        db.put(b"k2", b"v").unwrap();
        db.flush().unwrap();
        db.wait_for_idle();
        assert!(db.take_compaction_error().is_none());
        assert_eq!(db.run_count(), 1);
        assert_eq!(db.scan(..).unwrap().count(), 3);
    }

    #[test]
    fn test_put_get_roundtrip() {
        let (_d, db) = db();
        db.put(b"k", b"v").unwrap();
        assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()));
    }

    #[test]
    fn test_get_absent_is_none() {
        let (_d, db) = db();
        assert_eq!(db.get(b"absent").unwrap(), None);
    }

    #[test]
    fn test_overwrite_across_runs() {
        let (_d, db) = db_no_autocompact();
        db.put(b"k", b"old").unwrap();
        db.flush().unwrap();
        db.put(b"k", b"new").unwrap();
        db.flush().unwrap();
        assert_eq!(db.run_count(), 2);
        assert_eq!(db.get(b"k").unwrap(), Some(b"new".to_vec()));
    }

    #[test]
    fn test_delete_masks_value_across_runs() {
        let (_d, db) = db_no_autocompact();
        db.put(b"k", b"v").unwrap();
        db.flush().unwrap();
        db.delete(b"k").unwrap();
        db.flush().unwrap();
        assert_eq!(db.get(b"k").unwrap(), None);
    }

    #[test]
    fn test_compaction_merges_to_single_run() {
        let (_d, db) = db_no_autocompact();
        for i in 0..5u32 {
            db.put(format!("k{i}").into_bytes(), format!("v{i}").into_bytes())
                .unwrap();
            db.flush().unwrap();
        }
        assert_eq!(db.run_count(), 5);
        db.compact_now().unwrap();
        assert_eq!(db.run_count(), 1);
        for i in 0..5u32 {
            assert_eq!(
                db.get(format!("k{i}").into_bytes()).unwrap(),
                Some(format!("v{i}").into_bytes())
            );
        }
    }

    #[test]
    fn test_compaction_drops_tombstones_and_keeps_latest() {
        let (_d, db) = db_no_autocompact();
        db.put(b"keep", b"1").unwrap();
        db.put(b"gone", b"x").unwrap();
        db.flush().unwrap();
        db.put(b"keep", b"2").unwrap(); // newer value
        db.delete(b"gone").unwrap(); // tombstone
        db.flush().unwrap();
        db.compact_now().unwrap();

        assert_eq!(db.run_count(), 1);
        assert_eq!(db.get(b"keep").unwrap(), Some(b"2".to_vec()));
        assert_eq!(db.get(b"gone").unwrap(), None);
        // The compacted run holds exactly one live entry.
        assert_eq!(db.scan(..).unwrap().count(), 1);
    }

    #[test]
    fn test_reopen_reads_all_runs() {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(usize::MAX))
                .unwrap();
            db.put(b"a", b"1").unwrap();
            db.flush().unwrap();
            db.put(b"b", b"2").unwrap();
            db.flush().unwrap();
            db.put(b"a", b"updated").unwrap();
            db.flush().unwrap();
        }
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.get(b"a").unwrap(), Some(b"updated".to_vec()));
        assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    }

    #[test]
    fn test_reopen_after_compaction() {
        let dir = tempfile::tempdir().unwrap();
        {
            let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(usize::MAX))
                .unwrap();
            for i in 0..4u32 {
                db.put(format!("k{i}").into_bytes(), b"v").unwrap();
                db.flush().unwrap();
            }
            db.compact_now().unwrap();
            assert_eq!(db.run_count(), 1);
        }
        let db = Lsm::open(dir.path()).unwrap();
        assert_eq!(db.run_count(), 1);
        assert_eq!(db.scan(..).unwrap().count(), 4);
    }

    #[test]
    fn test_background_compaction_triggers() {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(3)).unwrap();
        for i in 0..10u32 {
            db.put(format!("k{i:02}").into_bytes(), b"v").unwrap();
            db.flush().unwrap();
        }
        db.wait_for_idle();
        // Compaction should have collapsed the runs well below the flush count.
        assert!(db.run_count() <= 3, "run count was {}", db.run_count());
        for i in 0..10u32 {
            assert_eq!(
                db.get(format!("k{i:02}").into_bytes()).unwrap(),
                Some(b"v".to_vec())
            );
        }
    }

    #[test]
    fn test_scan_merges_across_runs() {
        let (_d, db) = db_no_autocompact();
        db.put(b"a", b"old-a").unwrap();
        db.put(b"c", b"3").unwrap();
        db.flush().unwrap();
        db.put(b"a", b"new-a").unwrap();
        db.put(b"b", b"2").unwrap();
        db.delete(b"c").unwrap();
        db.flush().unwrap();
        let got: Vec<_> = db.scan(..).unwrap().collect();
        assert_eq!(
            got,
            vec![
                (b"a".to_vec(), b"new-a".to_vec()),
                (b"b".to_vec(), b"2".to_vec())
            ]
        );
    }

    #[test]
    fn test_scan_bounded_range() {
        let (_d, db) = db();
        for (k, v) in [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")] {
            db.put(k.as_bytes(), v.as_bytes()).unwrap();
        }
        let got: Vec<_> = db.scan(b"b".to_vec()..b"d".to_vec()).unwrap().collect();
        assert_eq!(
            got,
            vec![
                (b"b".to_vec(), b"2".to_vec()),
                (b"c".to_vec(), b"3".to_vec())
            ]
        );
    }

    #[test]
    fn test_empty_value_roundtrips_through_flush() {
        let (_d, db) = db_no_autocompact();
        db.put(b"k", b"").unwrap();
        db.flush().unwrap();
        assert_eq!(db.get(b"k").unwrap(), Some(Vec::new()));
        db.compact_now().unwrap();
        assert_eq!(db.get(b"k").unwrap(), Some(Vec::new()));
    }

    #[test]
    fn test_engine_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Lsm>();
    }

    /// The bloom-filter contract (`bloom` feature): a negative point lookup
    /// reads no data blocks, because every run's filter rejects the absent key,
    /// while a positive lookup still reads a block. This is the deterministic,
    /// CI-enforced form of the 0.5 exit criterion.
    #[cfg(feature = "bloom")]
    #[test]
    fn test_bloom_skips_blocks_on_negative_lookup() {
        use crate::sstable::block_reads;

        let (_d, db) = db_no_autocompact();
        // Several runs, each covering an overlapping key range, so an absent key
        // would otherwise force one candidate-block read per run.
        for run in 0..6u32 {
            for i in 0..50u32 {
                let key = format!("k{:04}", i * 2); // even keys only
                db.put(key.as_bytes(), format!("r{run}").as_bytes())
                    .unwrap();
            }
            db.flush().unwrap();
        }
        assert_eq!(db.run_count(), 6);

        // Negative lookup for an odd key that sorts *inside* every run's range.
        block_reads::reset();
        assert_eq!(db.get(b"k0051").unwrap(), None);
        assert_eq!(
            block_reads::count(),
            0,
            "bloom filters must let a negative lookup skip every run with no block read"
        );

        // A positive lookup does read a block (the counter is wired correctly).
        block_reads::reset();
        assert!(db.get(b"k0010").unwrap().is_some());
        assert!(
            block_reads::count() >= 1,
            "a hit must read at least one block"
        );
    }

    /// A limited scan reads the blocks up to its last pair, not the range:
    /// a limit of 0 reads none, and a small limit over a large run reads a
    /// block or two where the full scan reads them all.
    #[cfg(feature = "bloom")]
    #[test]
    fn test_scan_limit_reads_only_the_blocks_it_returns() {
        use crate::sstable::block_reads;

        let (_d, db) = db_no_autocompact();
        // One batch: a put each would sync 20,000 times with `durability`.
        let mut batch = Batch::new();
        for i in 0..20_000u32 {
            batch.put(
                format!("k{i:06}").as_bytes(),
                b"value-payload-of-modest-size",
            );
        }
        db.write(batch).unwrap();
        db.flush().unwrap();

        block_reads::reset();
        assert_eq!(db.scan_limit(.., 0).unwrap().len(), 0);
        assert_eq!(block_reads::count(), 0, "a limit of 0 reads nothing");

        block_reads::reset();
        let all = db.scan(..).unwrap().len();
        let full = block_reads::count();
        assert_eq!(all, 20_000);
        assert!(full > 20, "the store spans many blocks ({full})");

        block_reads::reset();
        let page: Vec<_> = db.scan_limit(.., 10).unwrap().collect();
        assert_eq!(page.len(), 10);
        assert_eq!(page[0].0, b"k000000".to_vec());
        assert!(block_reads::count() <= 2, "{}", block_reads::count());

        block_reads::reset();
        let from = (Bound::Excluded(b"k010000".to_vec()), Bound::Unbounded);
        let page: Vec<_> = db.scan_limit(from, 10).unwrap().collect();
        assert_eq!(page[0].0, b"k010001".to_vec());
        assert!(block_reads::count() <= 2, "{}", block_reads::count());
    }

    /// Compaction installs a sidecar for its output and removes the obsoleted
    /// inputs' sidecars, leaving exactly one sidecar per live run.
    #[cfg(feature = "bloom")]
    #[test]
    fn test_bloom_sidecars_track_runs_through_compaction() {
        let count = |dir: &std::path::Path, suffix: &str| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .ends_with(suffix)
                })
                .count()
        };

        let (dir, db) = db_no_autocompact();
        for i in 0..5u32 {
            db.put(format!("k{i}").into_bytes(), b"v").unwrap();
            db.flush().unwrap();
        }
        assert_eq!(count(dir.path(), ".sst.bloom"), 5);

        db.compact_now().unwrap();
        assert_eq!(db.run_count(), 1);
        // Exactly one run and one sidecar; the obsoleted inputs' sidecars are
        // gone (dropped alongside their runs).
        assert_eq!(count(dir.path(), ".sst"), 1);
        assert_eq!(count(dir.path(), ".sst.bloom"), 1);
        for i in 0..5u32 {
            assert_eq!(
                db.get(format!("k{i}").into_bytes()).unwrap(),
                Some(b"v".to_vec())
            );
        }
    }

    /// With the block cache on (the default), a repeat lookup of the same key
    /// serves its block from cache and reads no data block.
    #[cfg(feature = "bloom")]
    #[test]
    fn test_block_cache_serves_repeat_lookup() {
        use crate::sstable::block_reads;

        let (_d, db) = db(); // default config: 8 MiB block cache
        db.put(b"k", b"v").unwrap();
        db.flush().unwrap();

        // A block enters the cache on its second miss: the first lookup
        // reads it, the second reads it and caches it.
        for _ in 0..2 {
            block_reads::reset();
            assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()));
            assert!(block_reads::count() >= 1, "a cold lookup reads its block");
        }

        block_reads::reset();
        assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()));
        assert_eq!(
            block_reads::count(),
            0,
            "a repeat lookup must be served from the block cache"
        );
    }

    /// The memory report follows the write buffer, the runs, the cache, and
    /// compaction: a compaction drops the removed runs' cached blocks, and a
    /// removed run a read still holds is counted until it is let go.
    #[test]
    fn test_memory_report_follows_compaction() {
        let (_d, db) = db_no_autocompact();
        let empty = db.memory();
        assert_eq!(empty.memtable_entries(), 0);
        assert_eq!(empty.total_bytes(), 0);
        assert_eq!(empty.memtable_capacity(), crate::DEFAULT_MEMTABLE_CAPACITY);
        assert_eq!(
            empty.block_cache_capacity(),
            crate::DEFAULT_BLOCK_CACHE_CAPACITY
        );

        for run in 0..3u32 {
            for i in 0..200u32 {
                db.put(format!("k{run}-{i:04}"), [7u8; 100]).unwrap();
            }
            if run == 0 {
                let before = db.memory();
                assert_eq!(before.memtable_entries(), 200);
                assert!(before.memtable_bytes() > 200 * 107, "{before:?}");
            }
            db.flush().unwrap();
        }
        // Twice each: a block is cached on its second miss.
        for _ in 0..2 {
            for run in 0..3u32 {
                let _ = db.get(format!("k{run}-0000")).unwrap();
            }
        }
        let flushed = db.memory();
        assert_eq!(flushed.memtable_bytes(), 0);
        assert_eq!(flushed.memtable_reserved_bytes(), 0);
        assert_eq!(flushed.runs(), 3);
        assert!(flushed.run_index_bytes() > 0);
        assert_eq!(flushed.block_cache_blocks(), 3, "{flushed:?}");
        assert!(flushed.block_cache_bytes() > 0);

        // A read holding the runs across the compaction.
        let held = db.engine.read_guard().runs.clone();
        db.compact_now().unwrap();
        let compacted = db.memory();
        assert_eq!(compacted.runs(), 1);
        assert_eq!(compacted.retired_runs(), 3);
        assert!(compacted.retired_bytes() > 0);
        assert_eq!(
            compacted.block_cache_blocks(),
            0,
            "the removed runs' blocks leave the cache"
        );
        assert_eq!(compacted.compaction_bytes(), 0);

        drop(held);
        let released = db.memory();
        assert_eq!(released.retired_runs(), 0);
        assert_eq!(released.retired_bytes(), 0);
        assert_eq!(
            released.total_bytes(),
            released.run_index_bytes()
                + released.run_filter_bytes()
                + released.memtable_reserved_bytes()
        );
    }

    /// Two stores sharing one block cache: each reads its own values for the
    /// same keys once their blocks are cached, the cache holds both stores'
    /// blocks within its capacity, and closing a store takes its blocks out.
    #[cfg(feature = "bloom")]
    #[test]
    fn test_stores_share_a_block_cache() {
        use crate::sstable::block_reads;

        let cache = crate::BlockCache::new(1 << 20);
        let config = || LsmConfig::new().block_cache(&cache);
        let dirs = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = Lsm::open_with(dirs.0.path(), config()).unwrap();
        let b = Lsm::open_with(dirs.1.path(), config()).unwrap();
        for i in 0..2_000u32 {
            a.put(format!("k{i:05}"), format!("a{i}")).unwrap();
            b.put(format!("k{i:05}"), format!("b{i}")).unwrap();
        }
        a.flush().unwrap();
        b.flush().unwrap();
        for _ in 0..3 {
            for i in (0..2_000u32).step_by(97) {
                let key = format!("k{i:05}");
                assert_eq!(a.get(&key).unwrap().unwrap(), format!("a{i}").into_bytes());
                assert_eq!(b.get(&key).unwrap().unwrap(), format!("b{i}").into_bytes());
            }
        }
        block_reads::reset();
        for i in (0..2_000u32).step_by(97) {
            let key = format!("k{i:05}");
            assert_eq!(a.get(&key).unwrap().unwrap(), format!("a{i}").into_bytes());
            assert_eq!(b.get(&key).unwrap().unwrap(), format!("b{i}").into_bytes());
        }
        assert_eq!(block_reads::count(), 0, "both stores read from the cache");

        let (both, blocks) = (cache.bytes(), cache.blocks());
        assert!(both > 0 && both <= cache.capacity());
        for memory in [a.memory(), b.memory()] {
            assert!(memory.block_cache_shared());
            assert_eq!(memory.block_cache_capacity(), 1 << 20);
            assert_eq!(
                memory.block_cache_blocks(),
                blocks,
                "the whole cache's figures"
            );
        }
        drop(a);
        assert!(
            cache.blocks() > 0 && cache.blocks() < blocks,
            "a's blocks left"
        );
        for i in (0..2_000u32).step_by(97) {
            let key = format!("k{i:05}");
            assert_eq!(b.get(&key).unwrap().unwrap(), format!("b{i}").into_bytes());
        }
        drop(b);
        assert_eq!((cache.bytes(), cache.blocks()), (0, 0));

        // A store of its own does not report a shared cache.
        let (_d, own) = db();
        assert!(!own.memory().block_cache_shared());
    }

    /// Many stores sharing a small cache never hold more than its capacity
    /// together, and a compaction drops its inputs' blocks from it.
    #[test]
    fn test_a_shared_cache_bounds_every_store() {
        let cache = crate::BlockCache::new(256 * 1024);
        let dirs: Vec<_> = (0..4).map(|_| tempfile::tempdir().unwrap()).collect();
        let stores: Vec<_> = dirs
            .iter()
            .map(|d| {
                Lsm::open_with(
                    d.path(),
                    LsmConfig::new()
                        .block_cache(&cache)
                        .compaction_trigger(usize::MAX),
                )
                .unwrap()
            })
            .collect();
        for (n, store) in stores.iter().enumerate() {
            for run in 0..2u32 {
                let mut batch = Batch::new();
                for i in 0..5_000u32 {
                    batch.put(format!("k{i:06}"), format!("{n}-{run}-{i}"));
                }
                store.write(batch).unwrap();
                store.flush().unwrap();
            }
        }
        for _ in 0..2 {
            for (n, store) in stores.iter().enumerate() {
                for i in (0..5_000u32).step_by(7) {
                    let got = store.get(format!("k{i:06}")).unwrap().unwrap();
                    assert_eq!(got, format!("{n}-1-{i}").into_bytes());
                }
                assert!(cache.bytes() <= cache.capacity());
            }
        }
        // Store 0's blocks read last, so the cache holds them now.
        for _ in 0..2 {
            for i in (0..5_000u32).step_by(7) {
                let _ = stores[0].get(format!("k{i:06}")).unwrap();
            }
        }
        let before = cache.blocks();
        assert!(before > 0);
        stores[0].compact_now().unwrap();
        assert!(cache.blocks() < before, "the inputs' blocks left the cache");
        assert!(cache.bytes() <= cache.capacity());
    }

    /// The write buffer's capacity changes at run time: lowering it below
    /// what the buffer holds flushes now, and later writes flush at the new
    /// bound.
    #[test]
    fn test_set_memtable_capacity_flushes_at_the_new_bound() {
        let (_d, db) = db_no_autocompact();
        for i in 0..1_000u32 {
            db.put(format!("k{i:05}"), [0u8; 100]).unwrap();
        }
        assert_eq!(db.memory().memtable_entries(), 1_000);
        assert_eq!(db.run_count(), 0);

        db.set_memtable_capacity(16 * 1024).unwrap();
        assert_eq!(db.memory().memtable_capacity(), 16 * 1024);
        assert_eq!(db.memory().memtable_entries(), 0);
        assert_eq!(db.run_count(), 1);

        for i in 0..1_000u32 {
            db.put(format!("j{i:05}"), [0u8; 100]).unwrap();
            assert!(db.memory().memtable_bytes() < 64 * 1024);
        }
        assert!(db.run_count() >= 5, "{}", db.run_count());

        // Raising it lets the buffer grow; nothing is flushed by the call.
        db.flush().unwrap();
        db.set_memtable_capacity(1 << 20).unwrap();
        let runs = db.run_count();
        for i in 0..1_000u32 {
            db.put(format!("m{i:05}"), [0u8; 100]).unwrap();
        }
        assert_eq!(db.run_count(), runs);
        assert_eq!(db.memory().memtable_entries(), 1_000);
        for i in (0..1_000u32).step_by(50) {
            assert!(db.get(format!("k{i:05}")).unwrap().is_some());
            assert!(db.get(format!("j{i:05}")).unwrap().is_some());
            assert!(db.get(format!("m{i:05}")).unwrap().is_some());
        }
    }

    /// A scan reads the first block of each run through the block cache:
    /// once it is cached, a repeat scan that stays in that block reads no
    /// data block. A long scan caches at most its first block per run.
    #[cfg(feature = "bloom")]
    #[test]
    fn test_short_scans_start_from_the_block_cache() {
        use crate::sstable::block_reads;

        let (_d, db) = db(); // default config: 8 MiB block cache
        for i in 0..2_000u32 {
            db.put(format!("k{i:05}"), b"value").unwrap();
        }
        db.flush().unwrap();
        let from = || (Bound::Included(b"k01000".to_vec()), Bound::Unbounded);
        // Admitted on its second miss, as a point lookup's block.
        for _ in 0..2 {
            block_reads::reset();
            assert_eq!(db.scan_limit(from(), 1).unwrap().len(), 1);
            assert_eq!(block_reads::count(), 1);
        }
        block_reads::reset();
        let keys: Vec<_> = db.scan_limit(from(), 1).unwrap().map(|(k, _)| k).collect();
        assert_eq!(keys, vec![b"k01000".to_vec()]);
        assert_eq!(block_reads::count(), 0, "served from the block cache");

        let before = db.memory().block_cache_blocks();
        for _ in 0..3 {
            assert_eq!(db.scan(..).unwrap().len(), 2_000);
        }
        assert!(db.memory().block_cache_blocks() <= before + 1);
    }

    /// Scans give the pairs a sorted map holds, whether their first blocks
    /// come from the block cache or are read for the scan alone: every kind
    /// of bound, keys present and absent, overwrites and deletions across
    /// runs, each scan repeated so its blocks are cached.
    #[test]
    fn test_scans_match_with_and_without_the_block_cache() {
        use std::collections::BTreeMap;

        let dirs = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let cached = Lsm::open(dirs.0.path()).unwrap();
        let plain =
            Lsm::open_with(dirs.1.path(), LsmConfig::new().block_cache_capacity(0)).unwrap();
        // The index read through the cache, in partitions of four handles
        // (tests), with room for everything and with a cache so small that
        // partitions are read again.
        let paged = Lsm::open_with(dirs.2.path(), LsmConfig::new().cache_index(true)).unwrap();
        let tight = Lsm::open_with(
            dirs.3.path(),
            LsmConfig::new()
                .cache_index(true)
                .block_cache_capacity(16 * 1024),
        )
        .unwrap();
        let all = [&cached, &plain, &paged, &tight];
        let key = |i: u32| format!("k{i:05}").into_bytes();
        let mut model = BTreeMap::new();
        for run in 0..4u32 {
            for i in (run..3_000).step_by(3) {
                let _ = model.insert(key(i), format!("v{run}-{i}").into_bytes());
            }
            for i in (run * 7..3_000).step_by(29) {
                let _ = model.remove(&key(i));
            }
        }
        for i in (0..3_000).step_by(11) {
            let _ = model.insert(key(i), b"in the buffer".to_vec());
        }
        for db in all {
            for run in 0..4u32 {
                for i in (run..3_000).step_by(3) {
                    db.put(key(i), format!("v{run}-{i}")).unwrap();
                }
                for i in (run * 7..3_000).step_by(29) {
                    db.delete(key(i)).unwrap();
                }
                db.flush().unwrap();
            }
            for i in (0..3_000).step_by(11) {
                db.put(key(i), b"in the buffer").unwrap();
            }
        }
        let points = [0, 1, 7, 500, 1_001, 1_500, 2_999, 3_000, 9_999];
        let bound = |kind: u8, i: u32| match kind {
            0 => Bound::Included(key(i)),
            1 => Bound::Excluded(key(i)),
            _ => Bound::Unbounded,
        };
        for _ in 0..3 {
            for &lo in &points {
                for &hi in &points {
                    for lk in 0..3 {
                        for hk in 0..3 {
                            let range = (bound(lk, lo), bound(hk, hi));
                            let valid = match (&range.0, &range.1) {
                                (Bound::Unbounded, _) | (_, Bound::Unbounded) => true,
                                (Bound::Excluded(a), Bound::Excluded(b)) => a < b,
                                (
                                    Bound::Included(a) | Bound::Excluded(a),
                                    Bound::Included(b) | Bound::Excluded(b),
                                ) => a <= b,
                            };
                            let want: Vec<_> = if valid {
                                model
                                    .range(range.clone())
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            for db in all {
                                let got: Vec<_> = db.scan(range.clone()).unwrap().collect();
                                assert_eq!(got, want, "{range:?}");
                                let got: Vec<_> =
                                    db.scan_limit(range.clone(), 7).unwrap().collect();
                                assert_eq!(got[..], want[..want.len().min(7)], "{range:?}");
                            }
                        }
                    }
                }
            }
        }
        for i in 0..3_001 {
            let want = model.get(&key(i)).cloned();
            for db in all {
                assert_eq!(db.get(key(i)).unwrap(), want, "{i}");
            }
        }
        assert!(cached.memory().block_cache_blocks() > 0);
        assert_eq!(plain.memory().block_cache_blocks(), 0);
        // A paged index keeps a quarter of the handles (partitions of four).
        let (whole, top) = (cached.memory(), paged.memory());
        assert!(
            top.run_index_bytes() * 3 < whole.run_index_bytes(),
            "{} of {}",
            top.run_index_bytes(),
            whole.run_index_bytes()
        );
        assert!(tight.memory().block_cache_bytes() <= 16 * 1024);
    }

    /// With the block cache disabled, every lookup reads its block.
    #[cfg(feature = "bloom")]
    #[test]
    fn test_block_cache_disabled_always_reads() {
        use crate::sstable::block_reads;

        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(dir.path(), LsmConfig::new().block_cache_capacity(0)).unwrap();
        db.put(b"k", b"v").unwrap();
        db.flush().unwrap();

        for _ in 0..2 {
            block_reads::reset();
            assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()));
            assert!(
                block_reads::count() >= 1,
                "with the cache off, every lookup reads its block"
            );
        }
    }
}

#[cfg(test)]
#[path = "vsep_tests.rs"]
mod vsep_tests;

#[cfg(test)]
#[path = "pace_tests.rs"]
mod pace_tests;
