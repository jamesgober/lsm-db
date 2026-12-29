# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [Unreleased]

### Added

### Changed

### Fixed

### Security

---

## [1.16.0] - 2026-12-29

A store whose manifest was being replaced during a power cut on Windows now
opens, and a dropped handle lets go of its directory at once. No format change.

### Fixed

- **A crash while the manifest was replaced could leave a store that refused to
  open.** On NTFS and FAT a rename over an existing file is two steps: the old
  file is removed, then the new one renamed. A crash between them at a flush or
  compaction left no `MANIFEST` and the new manifest whole as `MANIFEST.tmp`.
  The next open refused the store ("MANIFEST is missing but run files exist");
  nothing was deleted. A store whose new manifest named no run and no value file
  was taken for a new one instead, and lost only its next sequence number. The
  manifest now goes through a free name: written to `MANIFEST.tmp`, flushed,
  renamed to `MANIFEST.next`, then over `MANIFEST`. An open that finds
  `MANIFEST.next` and no `MANIFEST` puts it in place, and a directory holding a
  `MANIFEST.next` is never taken for a new store. Present since 1.0.
  - **Cost:** one more rename at each flush and compaction commit; nothing per
    write.
  - **If it happened:** a store refused that way, with a `MANIFEST.tmp` and no
    `MANIFEST`, opens once `MANIFEST.tmp` is renamed to `MANIFEST`.
    `Lsm::rebuild_manifest` also works.
  - **Going back** to 1.15 or older works. An older version ignores a
    `MANIFEST.next` left beside `MANIFEST`. If it then writes a manifest and is
    cut inside its own rename, the newer manifest is in `MANIFEST.tmp`; 1.16
    does not take a `MANIFEST.next` with a `MANIFEST.tmp` beside it and no
    `MANIFEST`, and refuses the store as 1.15 would, deleting nothing.
- A failed rename over the manifest that had already removed the old one no
  longer removes the run or value files the new manifest names. It is tried once
  more; if it fails again the flush or compaction returns the error and keeps
  them, as after a failed directory sync, and the next install or open puts that
  manifest in place.
- A rename over the manifest that took place but still reported an error (a
  network drive can) no longer removes the run or value files the new manifest
  names. Present since 1.0.
- **A reopen right after a drop could be refused as held** while a child process
  the program had just started still held a copy of the lock file (on Unix, a
  child holds a copy of every open file until it runs its program). 1.4.1 waited
  up to 200 ms for that and then failed. The handle now unlocks the file before
  closing it, which lets go for every copy at once. Builds with Rust 1.89 or
  later; older compilers use the fallback lock, which is unchanged.

---

## [1.15.0] - 2026-12-21

Background compaction can be paced. Additions only: off by default, no format change, and nothing that was there moved.

### Added

- `LsmConfig::compaction_rate(bytes_per_sec)` and `LsmConfig::compaction_rate_bytes()`: the bytes per second background compaction writes at most, its merge output and its wipes (with `secure_delete`) together. `0`, the default, leaves it unpaced.
- `Lsm::set_compaction_rate(bytes_per_sec)` and `Lsm::compaction_rate()`: change and read the rate while the store runs.

Pacing gives way while the store has twice `compaction_trigger` runs or more, so writes faster than the rate keep the run count bounded, and for a compaction or wipe that `Lsm::compact`, `Lsm::flush`, or closing the store waits on. The crash and power-cut tests run with pacing on as well as off (`LSM_CRASH_COMPACTION_RATE`), and two new cases run paced background compaction, one with secure deletion and value files.

---

## [1.14.0] - 2026-12-16

Reads of keys without their values. Additions only: no format change, and nothing that was there moved.

### Added

- `Lsm::contains(key)`: whether a key has a value. It is `true` exactly when `get` would return `Some`.
- `Lsm::scan_keys(range)` and `Lsm::scan_keys_limit(range, limit)`: the keys that `scan` and `scan_limit` would return, as a `ScanKeys` iterator. `ScanKeys` is in the prelude.
- `benches/key_reads.rs`, with its figures in `docs/PERFORMANCE.md`.

None of the three reads a value file. For values that `LsmConfig::value_separation` keeps in value files the gain is large: on GitHub's Linux runner a `contains` took about 0.3 us where `get` took 41 us for a 256 KiB value, and a listing of 200 such keys took 28 us where `scan` took 34 ms. A value kept in a run lies in the same block as its key, so the block is still read and only the copy of the value is saved.

There is one difference from `get` and `scan`: a key whose value file is missing or damaged is reported as present, where those return an error.

---

## [1.13.2] - 2026-12-16

An open no longer removes a run that may be the only good copy of the data. No API or format change.

### Fixed

- **An open could remove the good copy of the data from a store that a power loss had damaged.** In 1.12.0 to 1.13.0 with `secure_delete`, a power loss could leave an older manifest whose runs were being wiped, with the compaction's finished output beside them and named by nothing. If a run had been wiped only in the middle, the open succeeded, removed that output as a leftover, and reads then failed. Now, when an open finds a whole run that the manifest does not name, it first reads every block of the runs the manifest does name. If one is missing or damaged, the open is refused and nothing is removed.
- A refused open no longer replaces a bloom filter that fails its checks. Filters are replaced after every file the manifest names has been accepted.

### Changed

- The error of such an open names the damaged files and the steps to recover. The steps are in the docs of `Lsm::rebuild_manifest`. If a power loss hit a store that ran 1.12.0 to 1.13.0 with `secure_delete`, copy its directory before any build older than 1.13.2 opens it.
- `Lsm::rebuild_manifest` names the run it stops at.

The extra read happens only when a whole run the manifest does not name is there. It took about 0.2 s per GB of runs with the files in the operating system's cache, in a local test. Any other open costs what it did.

---

## [1.13.1] - 2026-12-15

**If you use `secure_delete(true)`, update from 1.12.0, 1.12.1 or 1.13.0.** A power loss could cost you data in two ways:

- **With the `durability` feature on as well:** a power loss just after a flush can lose writes that were acknowledged. The store may open without an error, with some keys holding older values.
- **With `durability` or without:** when a process ends in the moment between replacing the manifest and syncing the directory, and the power goes while the next process opens the store, the store may not open any more. Data that was flushed long before can be lost with it.

If you cannot update yet, turn `secure_delete` off until you can. Updating does not bring back what is already lost.

Both happened on real ext4 and XFS file systems under a simulated power cut. For the second, the state that the ended process leaves was built by hand; no process was stopped at that moment. The other fixes are for cases seen only on a simulated disk that cuts the power at every point of a workload. No API or format change.

### Fixed

- **`durability` with `secure_delete`: a power loss just after a flush could lose acknowledged writes, or leave a store that did not open.** The flush zeroed the old log in place. The disk could get the later zeros and not the first ones, and the next open then replayed the oldest records of the log over newer data already in the runs: the store opened without an error and some keys held older values. The log is now renamed to `wal.log.tmp`, and the rename made durable, before it is zeroed; an open wipes a leftover one. Present in 1.12.0 to 1.13.0.
- **`secure_delete`: an open could wipe runs that an older manifest still named, and after a power loss the store did not open.** It took a process that ended, or whose directory sync failed, between renaming the manifest and making the rename durable. The next open wiped the replaced runs, and if the power went then, the older manifest came back and named files full of zeros. The open now makes the manifest durable before it removes anything. Present in 1.12.0 to 1.13.0, with `durability` or without.
- **Windows: a flush could be lost to a power loss after `flush` returned.** The manifest was renamed into place and nothing flushed the rename, so the old manifest could come back, and the next open then removed the new run. With `durability` the log still held the writes, unless `secure_delete` had already zeroed it: there acknowledged writes could be lost. The renamed manifest is now flushed before anything is removed or returned. Present since 0.3.0 (on Unix until 1.3.0). It costs one more sync per flush and per compaction on Windows, in a small local test about 10 ms on a 24 ms flush.
- **Unix: a power loss could take the whole directory of a new store,** when the open had created it. Nothing synced the directory that holds its name. Every open now syncs it, so a store made by an older version is covered too, and so are the parents an open creates.
- **A failed write to the log could make the next open refuse the store** (`durability`). Later writes went into the log after the failed one, so a crash could leave damage with intact records behind it. The log is now opened again after a failure, which cuts the failed record or makes it durable.
- **`rebuild_manifest` after a power loss during a compaction could bring back a deleted value,** because the run that held the deletion could be removed before the older run that held the value. Replaced runs are now removed oldest first, by a compaction and by an open.

### Added

- Crash tests (`tests/crash.rs`), built only with `RUSTFLAGS="--cfg outage"`: the engine and its `wal-db` log on the simulated disk of the `outage` kit, with a power cut at every point of each workload, failed writes, syncs, renames, and removals, and a second cut during recovery. CI runs them on Linux, macOS, and Windows, with `durability` and without. A normal build has no new dependency.

### Changed

- The `durability` feature requires `wal-db` 1.8.1. Older versions could refuse a log whose first record a power loss had cut short, and this engine starts a new log at every flush.
- A damaged log is reported as `write-ahead log damaged, and not by a write cut short; it was left as it is`. The old text said intact records followed the damage, which was not always so.

---

## [1.13.0] - 2026-12-12

Value separation: a store can keep its large values in value files that compaction does not rewrite. Opt-in per store. A store that does not opt in is written byte for byte as 1.12 writes it.

### Added

- `LsmConfig::value_separation(min_bytes)` and `value_separation_bytes`. A flush writes each value of at least `min_bytes` to a value file (`val-<seq>.vlog`) and puts a 20-byte pointer in the run; compaction moves the pointer and leaves the value alone. Before this, every compaction rewrote every value, so a large value was written to disk over and over: a 267 KiB value saved through nex-db cost 42 to 66 MB of writes. Each value file is synced before the run that points into it, and each record holds its key and a CRC32C, both checked on every read. Reading a separated value costs one more read. Measured (`benches/value_separation.rs`, three repeats each way in one process, Windows): with large values most of the data and a flush after each save, a 267 KiB save cost 5.77 MiB of disk writes with values in runs and 0.86 MiB separated at 8 KiB, 6.7 times less; with small values a quarter of the data, 1.9 times less, since compaction still rewrites them. Large reads were faster (21 to 35 µs median against 41 to 49), the extra read included. The cost: one more sync per flush that separates a value, and the update phase took about 1.4 times longer. Details in `docs/PERFORMANCE.md`.
- `LsmConfig::value_file_rewrite(percent)` and `DEFAULT_VALUE_FILE_REWRITE` (50). Each compaction counts the bytes each value file still has pointed to. A file nothing points to is removed; a file whose garbage reaches the bound is rewritten by the next compaction. At 50, value files take at most twice their live bytes, and a rewrite writes at most one byte per byte it frees.
- `Lsm::value_space()` and `ValueSpace`: the number of value files, their bytes, and the bytes the runs point to.
- `Error::NewerFormat { what, version }`, for a store written in a later format than the build reads. Open refuses it before reading past the manifest's first line and changes nothing.

### Changed

- `Lsm::compact` in a store that separates values finishes the value-file rewrites it finds before it returns. With `secure_delete` it rewrites every value file that holds a deleted or overwritten value, and wipes the old files, so the value is in no file afterwards.
- `Lsm::rebuild_manifest` names the value files it finds too, and leaves a manifest of a newer format alone.
- `Lsm::open` takes back value files sitting beside a version 1 manifest. That is what a 1.12 `rebuild_manifest` leaves behind over a store that has opted in; the open checks the files and writes version 2 again.

### Upgrading

Opting in is one way. The first open with `value_separation` writes the manifest as version 2 and the store stays version 2, whatever later opens configure.

**lsm-db 1.12 and older cannot open a store that has opted in, and they report it as corruption.** The error is `Corruption { reason: "manifest header missing or unrecognised" }`. The store is not damaged and those builds change nothing in it. The fix is to upgrade to 1.13 or later, not to restore a backup. Turn value separation on only once every build that may open the store is 1.13 or later.

---

## [1.12.1] - 2026-12-07

Two fixes to secure deletion. No API or format change.

### Fixed

- **`Lsm::compact` could return before the replaced runs were wiped.** When the background compactor had taken the queue of replaced runs and was still overwriting them, `compact` found the queue empty and returned at once, so a deleted value could still be on disk after the call. A wipe now holds a lock for its whole run, so a second call waits for the files the first one took, then wipes what is left. A file that could not be wiped is still returned as an error, by the call that failed or by the next one, which tries it again.
- **A run a read let go of after a compaction waited for the next flush, compaction, or close to be wiped,** which in a store taking no writes could be a long time. Releasing the last read of a replaced run now wakes the compactor, which wipes it then, still off the reader's thread.

### Security

- Cost: the thread that releases the last read of a replaced run takes one more short lock and wakes the compactor (once per replaced run, a few microseconds, estimated). `compact` may wait for a wipe the compactor has under way, which it needs to keep its promise.

---

## [1.12.0] - 2026-12-07

Secure deletion: a store can overwrite every file it removes with zeros before unlinking it, and `Lsm::compact` merges every run on demand. Off by default; the on-disk format is unchanged.

### Added

- `LsmConfig::secure_delete(bool)` and `secure_delete_enabled`. With it on, the runs a compaction replaces and their filter sidecars, the output of a failed flush or compaction, the orphans an open reclaims, and (with `durability`) the write-ahead log emptied after a flush are overwritten with zeros and synced before they are unlinked. A replaced run is wiped once the last read using it has finished, off that read's thread: by the compactor after each compaction, or at the next `flush`, `compact`, or close. A run that cannot be wiped stays queued, and is wiped as an orphan at the next open if the process ends first. Cost: a compaction writes the replaced runs' bytes a second time, as zeros, and syncs them; compacting four runs of about 1 MiB each took 48 ms against 38 ms without it. Reads and the write path are unchanged.
- `Lsm::compact()`: flush the write buffer and merge every run into one now, waiting for a background compaction under way and then merging what it left. A value deleted or overwritten before the call is in no live run after it; with `secure_delete` the replaced runs are wiped before it returns, except one a read still holds.

### Security

- What secure deletion cannot reach: a copy-on-write file system, a disk that remaps blocks (SSD wear levelling), or a snapshot may keep the old bytes. The manifest is still replaced by a rename; it names runs only.

---

## [1.11.0] - 2026-12-04

The runs' block indexes can be held in the block cache, in partitions, so the cache's capacity bounds them. Off by default; the on-disk format is unchanged.

### Added

- `LsmConfig::cache_index(bool)` and `cache_index_enabled`. With it on, each run keeps a top level of its index in memory (one entry per 64 block handles: the last key, where the 64 records lie in the run file, and a CRC32C of them taken at open) and reads a partition through the block cache when a lookup or scan needs it. A run's index has a handle per 4 KiB data block, so held whole it grows with the data; at 1,000,000 keys of 8 bytes it is 680 KiB whole and 10.6 KiB as a top level. A partition is cached on its first read and survives three sweeps of the eviction hand to a data block's one; the rest of a scan does not cache the partitions it reads. Ignored with a zero-capacity cache.

### Changed

- `MemoryUsage::run_index_bytes` counts the top levels only when `cache_index` is on; the cached partitions are in `block_cache_bytes` and `block_cache_blocks`.

### Security

- A partition read from the file is checked against the CRC32C taken at open, when the whole index block was read and checked against the footer, so a byte of the index changed since the run was opened is an `Error::Corruption` (it was caught before only when it made a data block's checksum or bounds fail).

---

## [1.10.0] - 2026-12-04

Several engines can share one block cache, and the write buffer's capacity can change while the engine runs. The on-disk format is unchanged.

### Added

- `BlockCache`: a block cache that several engines share, with `new`, `capacity`, `bytes`, and `blocks`. `LsmConfig::block_cache(&cache)` makes an engine use it instead of a cache of its own, and `LsmConfig::shared_block_cache` returns it. The stores' cached blocks together stay within its capacity. Run ids are unique in the process, so stores never read each other's blocks; a run's blocks leave a shared cache when the run closes, so a closed store leaves nothing behind.
- `Lsm::set_memtable_capacity(bytes)`: the write buffer's capacity at run time. It flushes the buffer before returning when the buffer already holds at least `bytes`.
- `MemoryUsage::block_cache_shared`: whether the block cache is shared, in which case its figures are the whole cache's.

### Changed

- `LsmConfig::block_cache_capacity` after `block_cache` builds a cache of the engine's own again, and `block_cache_capacity_bytes` reports a shared cache's capacity when one is named.
- Measured against 1.9.0 on the same machine, runs interleaved: a point read and a put into the buffer take the same time as before, within the run-to-run spread. Reads over four stores sharing one 64 MiB cache take 341 to 486 ns against 378 to 436 ns with a 16 MiB cache each.

### Tests

- Two stores sharing a cache read their own values for the same keys from it, report the whole cache's figures, and take their blocks out when they close (the test fails when a closing run leaves its blocks behind). Four stores sharing a 256 KiB cache stay within it, and a compaction drops its inputs' blocks.
- Lowering the write buffer's capacity below what it holds flushes it at once; later writes flush at the new bound, and raising it lets the buffer grow.

---

## [1.9.0] - 2026-12-04

A scan reads the first block it needs from each run through the block cache. The API and the on-disk format are unchanged.

### Changed

- A scan's first block in each run is read through the block cache as a point lookup's is: served when cached, admitted on its second miss. The scan starts inside that block at the first key in range instead of decoding and skipping the keys before it. The blocks after the first are read from the file and not cached, as before, so a long scan does not push the working set out.
- Measured against 1.8.0 on the same machine, runs interleaved: 20 pairs from a store of four runs, repeated, take 3.4 to 3.9 us instead of 40 us; 10 pairs of 1,000,000 keys take 1.2 to 1.3 us instead of 7.9 to 11.8 us; 100 pairs over eight runs take 21 us instead of 75 to 204 us. Short scans that miss the cache, full scans, and point reads take the same time as before, within the run-to-run spread.

### Tests

- A short scan reads no block from the file once its first block is admitted, and full scans of a run add at most one block to the cache.
- Scans and limited scans with every kind of bound give the same pairs with the block cache and without it, over four runs with deletes and buffered writes.

---

## [1.8.0] - 2026-12-04

The write buffer copies keys and values into large chunks instead of holding two allocations per record. The on-disk format is unchanged.

### Added

- `MemoryUsage::memtable_reserved_bytes`: the heap the write buffer has allocated but not yet filled (unused room in its vectors, spare chunks after it compacts overwritten values). Zero after a flush. `total_bytes` includes it.

### Changed

- The write buffer copies each key and value into chunks (4 KiB at first, growing to 256 KiB) and orders its records with a B+ tree whose records and nodes live in three vectors, each node keeping its keys' first eight bytes side by side. A key or value of 32 KiB or more has an allocation of its own. A buffer of any size is a few dozen allocations instead of two per record plus the map's nodes, and a flush frees them together.
- Overwriting a key with a value no longer than the old one writes it in place. A longer value leaves the old bytes dead until they pass half of the chunks' bytes, when the live records are copied to fresh chunks: the chunks stay within about twice the live bytes whatever the write pattern.
- A single put or delete no longer copies its key and value into new allocations before buffering them.
- `memtable_bytes` counts the chunks and about 40 to 50 bytes per record for the order.
- Measured against 1.7.0 on the same machine: 100,000 puts into an empty buffer take about half the time (27 ms before, 14 to 16 ms now); 20,000 rewrites of 4 KiB values over 64 keys take a third (3.2 ms before, 1.1 ms now); a read the buffer answers takes 190 to 270 ns instead of 290 ns; 120,000 puts through flushes take 71 ms instead of 82 ms; batched puts are about 9% faster. A store's first put after an open or a flush costs about 0.4 us more, for its first chunk. On Linux, a write loop through 3,659 flushes held 3 MB less resident memory on glibc (19.7 MB on average instead of 22.7 MB) and 1.2 MB less on musl (12.6 MB instead of 13.8 MB); neither version grew over the run.

### Tests

- A property test checks the buffer against a sorted map through puts, deletes, overwrites, compactions, and flushes: point reads of present and absent keys, the whole order, ranges with every kind of bound, and prefix scans, with keys that tie in their first eight bytes or are prefixes of one another.
- A fuzz target (`fuzz/fuzz_targets/write_buffer.rs`) runs the same comparison through the public API, with batches, limited scans, and flushes.
- A stress test has three readers look up keys while a writer rewrites them with values that move, compact, and cross the own-allocation length; every value read must be whole and no older than one read before.

---

## [1.7.0] - 2026-12-04

The engine reports what it holds in memory. The on-disk format is unchanged.

### Added

- `Lsm::memory` and `MemoryUsage`: what the engine holds in memory now, by structure. The write buffer's records and heap; the block cache's blocks, bytes, and capacity; the live runs and their index and filter bytes; runs a read still holds after a compaction removed them, with their bytes; and the heap of a running compaction. Byte figures are heap estimates (keys, values, and filter bits plus a fixed allowance per entry); they count what the engine holds, not what the allocator has taken from the system.

### Changed

- A compaction drops the cached blocks of the runs it removed when it finishes. They used to stay in the cache until eviction reached them, taking room from live blocks; no new read asks for them.
- A run's block index no longer keeps spare capacity from parsing.

---

## [1.6.0] - 2026-12-04

Point lookups that miss the block cache search the block they read where it
lies. The API and the on-disk format are unchanged.

### Changed

- A lookup whose block is not cached reads and checks the block as before, then searches it in place, copying out only the record found; it no longer decodes every entry of the block into owned keys and values. The block enters the cache, decoded, on its second miss within a window of recent misses (about one per 4 KiB of capacity, per cache shard). Blocks read again are cached as before; a walk over a store larger than the cache no longer decodes and evicts a block per lookup. On 1,000,000 keys read in a stride, a lookup takes about 3.5 µs against 10 to 16 µs before; with the cache off, about 3.3 µs against 8.2 µs (`benches/lsm_bench.rs`). Cache hits are unchanged.
- The in-place search validates bounds and key order as far as it parses, as decoding validates them for the whole block: a block damaged past the record found answers that lookup, and fails a lookup that reaches the damage.

### Added

- Benchmarks `get_uncached_100k` and `get_rotating_1m`.

---

## [1.5.0] - 2026-12-03

A range scan that stops after a given number of pairs. The API is additive
and the on-disk format is unchanged.

### Added

- `Lsm::scan_limit(range, limit)`: the first `limit` live pairs of `range`, as `scan(range)?.take(limit)` would yield them at the same moment, at a cost that follows `limit` instead of the range. The write buffer is copied only up to the `limit`-th live pair, the merge stops at `limit` pairs, and each run reads only the blocks up to its last pair in the result. On a 1,000,000-key store, 10 pairs take about 8 µs against about 240 ms for the whole scan (`benches/scan_range.rs`).

---

## [1.4.1] - 2026-11-12

bloom-lib 1.1 for the `bloom` feature, and sidecars that are checked against
their run and rebuilt when they fail. No change without `bloom`.

### Changed

- bloom-lib 1.1 (was pinned at 1.0.0): it hashes little-endian with 64-bit lengths on every target, and its decoding validates. On x86_64 and other 64-bit little-endian hosts its hashes and bytes are those of 1.0, so every existing sidecar stays valid; the golden sidecar test confirms identical bytes. The requirement is now `~1.1`, as bloom-lib promises fixed hashes and bytes for the rest of 1.x.

### Fixed

- **A well-formed sidecar built over other keys made point reads miss keys the run holds.** A sidecar bloom-lib 1.0 wrote on a 32-bit or big-endian host is one (its hashes differ), as is one copied from another run. At open a filter must now answer "maybe" for the last key of every block in its run's index; one that does not is dropped.
- **A sidecar that failed its checks left its run without a filter** until the run was compacted away. A dropped sidecar is now rebuilt from its run at open (one read of the run) and written again.
- **Reopening a store right after dropping it could fail as "held"** in a process that starts child processes: a child holds a copy of each open file until it runs its program, and the directory lock belongs to the open file, so the lock outlived the handle for that moment. An open now tries a held lock again for up to 200 ms before reporting it held.

---

## [1.4.0] - 2026-11-12

An open no longer loses or overwrites data
it cannot account for, and the run footer, the write-ahead log, and the bloom
sidecar are checked before they are trusted. The format version is unchanged:
1.0 to 1.3 read the runs 1.4 writes, and 1.4 opens every existing store.

### Added

- `Lsm::rebuild_manifest(dir)`: writes a manifest again for a store whose manifest is lost or damaged, from the run files present, newest first by sequence number. Every run is opened and checked first; a damaged manifest is kept as `MANIFEST.old`. It refuses a store whose manifest is intact.
- `Lsm::take_compaction_error()`: the error from the most recent failed background compaction, if any.
- A footer check in every run written from now on: 12 bytes (`LSMFCK01` and the CRC32C of the footer) between the last data block and the index, verified when present. No data block covers those bytes, so earlier readers read these runs, and runs without the check still open. See `docs/SSTABLE_FORMAT.md`.
- A build script detects whether the compiler has `File::try_lock` (Rust 1.89), for the directory lock.

### Changed

- `wal-db` 1.4. With `durability`, the log is opened with `OpenPolicy::Strict` and a record limit of two 1 GiB fields plus framing, instead of wal-db's 64 MiB default.
- The block cache's capacity counts bytes: each block is charged the memory its decoded form holds, and a block larger than a quarter of a cache shard (128 KiB at the default 8 MiB) is not cached. A small capacity uses fewer shards so a block still fits.
- The Cargo description, README, and docs no longer describe leveled SSTables or level sizing, which do not exist: compaction merges every run into one. Its cost (it rewrites the whole store each time) is described in the README and `docs/PERFORMANCE.md`; size-tiered and then leveled compaction are planned.
- The docs say that a flush holds the engine lock (reads wait for it), that a scan holds its whole range in memory, and that a bloom sidecar's checksum is not authentication; stale statements about the `crc32c` crate and a lost write at exit are corrected.

### Fixed

- **Two handles could open one directory** and overwrite each other's runs and manifest, losing flushed writes. An open now takes an exclusive lock on a `LOCK` file for the handle's life; a second open, in the same process or another, fails with `Error::Io` whose source kind is `WouldBlock`. Rust 1.89 and later lock with `File::try_lock`; older compilers open the lock file on Windows sharing only delete access, and use a process-id lock file on Unix.
- **A directory without a manifest was opened as a new store** whatever it held, and the files it took for orphans were removed. It is a new store now only when it is empty (a lock file, temporary files, and a `wal.log` are allowed); otherwise the open is refused and nothing is changed. Only a manifest that does not exist counts as missing: any other error reading it fails the open.
- **An unchecked footer count could abort the process.** The footer's entry count is checked against the run's blocks at open, so a damaged count (one bit flip) is corruption instead of the size of the bloom filter the next compaction allocates. Building a filter whose memory cannot be had now gives the run no filter.
- **A stale `wal.log` was replayed over newer data.** A build without `durability` ignored the log, so after Cargo features changed between builds, the next durable open replayed old writes over the newer ones. A build without the feature now refuses a directory whose log is not empty.
- **A failed background compaction was silent** and left its output on disk, and a panic in it ended compaction for the handle's life. Its files are removed on any error or panic, the inputs stay live, the error is kept for `take_compaction_error`, and the next trigger tries again.
- **Damage in the middle of the write-ahead log dropped later acknowledged writes**: the open cut the log at the damage. With intact records after the damage the open now fails with `Error::Corruption` and leaves the log as it is; a torn final record is still cut.
- **A crafted bloom sidecar with a valid checksum** could make a point read panic or hash without bound. The filter's shape is checked after decoding (bit count, word count, hash count) and an unsound filter is dropped.
- **A failed directory sync after a manifest install removed files the new manifest named.** Flush and compaction now keep those files and leave the live set in memory unchanged, so the next manifest written agrees with it again.
- A manifest naming a file outside the directory is corruption; it could make a compaction delete that file. A run file named with the largest sequence number is corruption instead of an overflow.
- A run whose header magic is wrong is refused at open, and a run whose blocks overlap is corruption when read instead of a stream of keys out of order. The run writer refuses keys out of order.
- With `durability`, a write over 64 MiB failed with `Error::Io`; it is logged now, up to the format's limits, and a batch whose record would pass that limit is `InvalidInput`. A log that cannot be removed at a flush is kept and reused instead of leaving the handle without a log.

### Security

- The fuzz target for bloom sidecars wraps its input in a valid envelope half of the time, so it reaches the filter decoder.

---

## [1.3.0] - 2026-11-11

Range scans cost their range, not their position in the key space; `close`
and `scan_prefix`; three durability fixes from issue #3. The on-disk format
and every checksum are unchanged.

### Added

- `Lsm::close(self)`: stops the compactor and flushes, returning the flush error that `Drop` cannot report.
- `Lsm::scan_prefix(prefix)`: every key that starts with `prefix`. A prefix made only of `0xFF` bytes (or an empty one) scans to the end of the key space.
- Benchmark `scan_range`: 100-key range scans over 100,000 keys in 8 runs, and over 50,000 keys in the memtable.

### Changed

- A range scan seeks to its start key: the memtable through `BTreeMap::range`, and each run from the first block whose last key reaches the start (found in the block index), instead of reading every key before the range. A scan now costs its range, not its position in the key space. Results are unchanged: a test compares 2,000 random ranges of every bound kind (including empty and inverted ones) with a model, over five runs and the memtable. Measured on Windows, x86_64, alternating with 1.2.1, three rounds: 100 keys at the end of 100,000 keys in 8 runs took 296 to 563 us, against 42 to 70 ms; at the end of a 50,000-key memtable, 18 to 44 us against 397 to 519 us; at the start of the key space, unchanged (154 to 468 us against 160 to 328 us).

### Fixed

- **A failed flush lost the memtable** (#3, item 2): `flush` took the buffer before writing the run, so on an error the writes were gone from the live handle. The buffer now stays until the manifest names the new run; a failed flush returns its error, every write stays readable, the files it made are removed, and the next flush tries again.
- **No directory sync** (#3, item 3): on Unix the directory is now synced after a flush or compaction installs its run and sidecar, after every manifest install, and after open removes orphans, so those names survive a power loss. Windows needs no directory sync for this.
- **A missing manifest deleted every run** (#3, part of item 1): a store now writes its manifest when it is created, and open refuses (`Error::Corruption`) run files without a manifest instead of removing them as orphans. A checksum over the manifest changes its format, so it waits for 2.0.
- Fault-injection tests drive each step of a flush (writing the run, installing it, syncing the directory, installing the manifest) through a failure, and check the directory syncs and the missing-manifest refusal.

---

## [1.2.1] - 2026-11-11

A drop no longer loses unflushed writes. The on-disk format and every
checksum are unchanged.

### Changed

- The bloom sidecar's dependencies are pinned: `bloom-lib` to `=1.0.0`, and `postcard` to 1.1 patch releases (`>=1.1.3, <1.2`). The sidecar bytes are frozen for 1.x, and bloom-lib does not yet promise a stable byte layout.

### Fixed

- **Dropping an `Lsm` lost writes that had not been flushed** in a build without the `durability` feature, the default: `Drop` stopped the compactor and discarded the memtable. `Drop` now stops the compactor and then flushes, so a clean exit keeps every write. An error from that flush cannot be reported from `Drop`; call `flush` before dropping to see it. With `durability` on, the writes were already in the log, and the flush only saves the replay at the next open. `tests/drop.rs` reproduces the loss on 1.2.0.

### Security

- A golden-file test (`tests/data/bloom-sidecar-v1.bin`, byte-identical to a sidecar written by lsm-db 1.2.0) checks that today's build decodes a 1.2.0 sidecar and encodes it, and a fresh filter over the same keys, to the same bytes. A dependency update that changes the layout fails the test instead of silently changing what runs on disk hold.

---

## [1.2.0] - 2026-11-10

No third-party crate in a default build. The on-disk format and every
checksum are unchanged.

### Changed

- CRC32C is computed in the crate (`src/crc.rs`) instead of by the `crc32c`
  crate, which is gone from `[dependencies]`. A `std` build asks the CPU at run
  time and uses the SSE4.2 `crc32` instruction on x86_64 or the ARMv8 CRC
  extension on aarch64, three streams at a time, and slicing-by-8 tables on
  other CPUs. These are the same hardware loop and tables a `no_std` build has
  used since 1.1. The values are byte-identical: the tests check every path
  against the published vectors and against the `crc32c` crate (now a
  dev-dependency only) on every length and alignment.
- `unsafe` code: a `std` build on x86_64 or aarch64 now compiles the hardware
  module (`deny(unsafe_code)` with that module allowed, each block commented);
  every other build still forbids it.
- `error-forge` 1.1 and `wal-db` 1.2, neither of which brings in a third-party
  crate. A default build's `cargo tree -e normal` is `lsm-db`, `error-forge`,
  and `error-forge-derive`.

Measured on the release machine (Windows, x86_64), alternating 1.1 and 1.2 in
one job: CRC32C of 4 KiB 150 ns against 163 ns, of 64 bytes 4.4 ns against
11 ns; flush of 20,000 values 26.2 and 23.7 ms against 37.9 and 23.7 ms; point
reads, scans, and opens unchanged within noise. A new benchmark,
`checksum_paths`, measures the paths that checksum every block (flush, open,
reads across runs).

---

## [1.1.0] - 2026-10-09

Real `no_std` support ([#2](https://github.com/jamesgober/lsm-db/issues/2)).
The crate declared `no_std` when `std` was off, but `crc32c` and `error-forge`
were unconditional dependencies and both need the standard library, so a
`default-features = false` build failed on bare-metal targets. That build now
compiles, and it carries the on-disk format as an in-memory codec. Nothing
changes for `std` users: the engine, its API, the on-disk format, and the
checksums it writes are the same.

### Added

- `format` module, available without `std`: `RunWriter` builds a sorted run in
  memory and `RunReader` validates one and serves point lookups and in-order
  iteration, borrowing keys and values from the buffer. `RunWriter` output is
  byte-for-byte what the engine writes for the same entries, so runs move
  between a host and a device in either direction. Also `format::crc32c`, the
  `format::Entry` type, and the `MAX_KEY_LEN` / `MAX_VALUE_LEN` limits (1 GiB,
  as the format already specified).
- `alloc` feature: heap allocation without `std`, enabling `RunWriter` and
  `RunReader`. `std` implies it.
- `Error::InvalidInput`, returned for a key or value over the format limit and
  for out-of-order keys given to `RunWriter`. `ForgeError::kind()` is
  `"InvalidInput"` and it is not fatal.
- A `no_std` CRC32C implementation in `src/crc.rs`. It uses the SSE4.2 or ARMv8
  CRC instructions when the target enables them at compile time
  (`-C target-feature=+sse4.2` / `+crc`), with the same three-stream scheme as
  the `crc32c` crate, and slicing-by-8 tables otherwise. Tests check every path
  against the `crc32c` crate and published check values (the CRC catalogue
  `123456789` value and the RFC 3720 vectors) across every length and
  alignment boundary.
- CI: a `no_std` job that builds for `thumbv7em-none-eabihf`,
  `riscv32imac-unknown-none-elf`, and `aarch64-unknown-none` (with `+crc`) on
  stable and 1.85, and runs the library tests without `std` on the table and
  hardware CRC paths.
- `benches/crc.rs` and `examples/run_codec.rs`.

### Changed

- `crc32c` and `error-forge` are now optional, pulled in by `std` (on by
  default). The `ForgeError` impl and `Error::Io` are only present with `std`.
  Builds that keep `std` see no difference.
- `durability` and `bloom` now imply `std`. Both need a filesystem and had no
  effect without it.
- The `std` build still forbids `unsafe` code. The one exception is a `no_std`
  build whose target enables the CRC instructions: it calls those intrinsics,
  four one-line `unsafe` blocks in `src/crc.rs`, each sound because the
  instruction is guaranteed by the compile-time target feature.

### Fixed

- `Lsm::put`, `Lsm::delete`, and `Lsm::write` accepted keys and values longer
  than 1 GiB. The format caps every length at 2^30, so the write succeeded and
  the run it was flushed into then failed to read back as corrupt, which could
  also stall compaction. They now return `Error::InvalidInput` before anything
  is logged or buffered; a batch with one oversized entry is rejected whole.
- Opening a run now rejects an index entry whose block lies outside the data
  region as `Error::Corruption`, as `docs/SSTABLE_FORMAT.md` requires. Before,
  such a block surfaced later as an I/O error when it was read.
- `docs/SSTABLE_FORMAT.md` defined the checksum as "as produced by the `crc32c`
  crate". It now gives the parameters and check value, so the format can be
  implemented without that crate.

---

## [1.0.0] - 2026-06-08

First stable release. The **public API is frozen until 2.0** and the on-disk
format (sorted-run layout, manifest, bloom sidecar, and the `durability` log) is
**frozen for the 1.x series**. The engine — memtable, multiple sorted runs,
background compaction, crash recovery, tombstone deletes, range scans, grouped
writes, the optional `durability` and `bloom` features, and the block cache — is
feature-complete, hardened against hostile input, soak-tested single- and
multi-threaded, and benchmarked.

### Removed

- The inert `framing` feature flag and its unused `pack-io` optional dependency.
  The flag gated no code (typed on-disk record framing was never implemented), so
  shipping it in the frozen 1.0 surface would have been dead weight that pulled a
  dependency for nothing. If typed framing lands later it returns as a new
  additive feature — a non-breaking change.

### Fixed

- Documentation accuracy, as part of the 1.0 definition-of-done audit: corrected
  the stated MSRV to **1.85** (the declared, CI-verified minimum) everywhere it
  had drifted to 1.87 in release notes; refreshed the stale `README` status
  blockquote (it still read "pre-1.0" and listed durability/bloom as upcoming);
  and dropped "(planned)" from the `bloom` feature in the crate-root and
  `docs/API.md` feature tables, since it shipped in 0.5.

---

## [0.9.5] - 2026-06-08

Release candidate. Documentation polish only — no behaviour, API, or test change.

### Fixed

- `docs/API.md`: corrected three stale install snippets (now `0.9`) and removed a
  "Tier 3 — extension traits / comparators _(planned)_" line that contradicted
  the recorded decision to leave a pluggable comparator out of the 1.0 surface.
  The tiered-API section now states plainly that there is no Tier-3 seam: keys are
  lexicographic and the engine is concrete.

---

## [0.9.0] - 2026-06-08

Beta. Broader concurrency testing and the benchmark baselines locked for the 1.0
line. No behaviour or API change.

### Added

- `tests/concurrency_soak.rs`: a multi-threaded soak — six writer threads (each
  over a disjoint key slice, put-then-delete so the final live set is exactly
  computable) and three reader threads scanning continuously, all over one shared
  engine with background compaction running throughout. Readers must observe only
  strictly-ascending, duplicate-free scans; after the writers finish, a full scan
  must equal the exact union of what they left, and survive a reopen. Runs with
  the write-ahead log and bloom filters under `--all-features`.

### Changed

- `docs/PERFORMANCE.md` records its numbers as the **locked benchmark baselines
  for the 1.0 line** (confirmed at this beta; hot paths unchanged since 0.6).

---

## [0.8.0] - 2026-06-08

Alpha. The engine is feature-complete, hardened, and API-frozen; this release
begins the soak toward 1.0 by broadening coverage to a sustained,
consumer-shaped workload across restarts. No behaviour or API change — only
additional tests.

### Added

- `tests/soak.rs`: a sustained mixed workload (tens of thousands of interleaved
  puts, overwrites, and deletes over a bounded key space, with a small buffer and
  low compaction trigger so flushes and background compactions run throughout),
  punctuated by close-and-reopen cycles, checked key-for-key and over a full scan
  against a `BTreeMap` reference model. Under `--all-features` it exercises the
  write-ahead log and bloom filters together; a companion test pins ranged scans
  to the model under churn.

---

## [0.7.0] - 2026-06-08

Hardening and the **API freeze**. The engine is run through adversarial,
hostile-input property tests and edge cases, a fuzz harness is added, and the
public API is frozen — no breaking change until 2.0. The on-disk format (frozen
since 0.3) is unchanged.

### Security

- **Fixed a panic on a corrupt bloom sidecar.** A sidecar containing arbitrary
  bytes could `postcard`-deserialize into an internally-inconsistent `bloom-lib`
  filter that panicked (out-of-bounds) when queried. The sidecar is now wrapped
  in a magic + CRC32C integrity envelope, so only bytes this crate actually wrote
  — which always encode a self-consistent filter — are ever deserialized. A
  corrupt or hostile sidecar is discarded and the run is consulted directly.
  (Found by the new adversarial tests.)

### Added

- `tests/adversarial.rs`: property tests that apply arbitrary corruption
  (bit-flips, truncation, garbage) to the run file, manifest, write-ahead log,
  and bloom sidecar, then reopen — asserting the engine returns a `Result` and
  never panics or over-allocates on hostile input.
- `tests/edge_cases.rs`: multi-megabyte values, 50 un-compacted runs, empty and
  64 KiB keys, empty values, and an I/O failure mid-flush surfacing as an `Error`
  rather than a panic.
- `fuzz/`: an isolated `cargo-fuzz` harness (`recover` and `sidecar` targets)
  over the public `Lsm::open` parse/recovery path. Run with
  `cargo +nightly fuzz run <target>`; not built by the normal CI.

### Changed

- **The public API is frozen as of 0.7.0** (until 2.0). The frozen surface is
  recorded in `dev/ROADMAP.md`. Remaining 0.x releases make only additive,
  non-breaking changes.

---

## [0.6.0] - 2026-06-08

Optimization. A block cache serves hot run blocks so repeat point reads do no
I/O, and a comparative benchmark against `sled` and `redb` is documented
honestly. The public API gains one additive config knob; nothing changes
behaviourally.

### Added

- **Block cache** (on by default, 8 MiB): a shared, sharded cache of decoded run
  blocks. A repeat point lookup over a hot working set returns its block from
  cache with no positioned read, no CRC32C check, and no parse. Sequential scans
  and compaction bypass it so they do not pollute it. Eviction is sharded CLOCK
  (the classic O(1) buffer-pool policy); no new runtime dependency.
- `LsmConfig::block_cache_capacity` / `block_cache_capacity_bytes`, and the
  `DEFAULT_BLOCK_CACHE_CAPACITY` constant (8 MiB). Set the capacity to `0` to
  disable the cache.
- `docs/PERFORMANCE.md`: reproducible micro-benchmark numbers, including a
  fair-shape comparison against `sled` 0.34 and `redb` 2.6 (lsm-db leads point
  reads and bulk inserts; redb's range scan is faster — see below).
- A `benches/comparison.rs` benchmark (dev-only) driving all three engines, and
  CI-enforced tests that a cached repeat lookup reads zero data blocks while a
  lookup with the cache disabled reads one.

### Notes

- **Range scan still materialises a snapshot.** The comparison shows `redb`'s
  in-place B-tree scan is faster than lsm-db's, which collects a consistent
  snapshot of the range before returning. Lazy, streaming scan would close the
  gap but requires a *fallible* `Scan` iterator (block I/O moves into iteration),
  which conflicts with the simplified-API mandate and the upcoming 0.7 API
  freeze. It is recorded as a post-1.0 (2.0) consideration in `dev/ROADMAP.md`.
- The cache only affects the point-read path (positively, for hot sets); the
  write and scan paths are unchanged, so there is no regression on them.

---

## [0.5.0] - 2026-06-07

Bloom filters and the feature freeze. Under the `bloom` feature, each sorted run
carries a bloom filter over its keys, so a point read can skip any run that
cannot contain the key — a negative lookup across many runs now reads no data
blocks at all. The engine is feature-complete; the remaining 0.x releases are
optimization (0.6) and hardening with the API frozen (0.7).

The public API is unchanged. The on-disk run format (frozen since 0.3) is
untouched: the filter lives in a sidecar file beside each run.

### Added

- `bloom` feature: a per-run bloom filter (`bloom-lib`) lets a point lookup skip
  any run whose filter rejects the key, with no false negatives. In a benchmark
  of negative lookups across 16 runs this cut a lookup from ~280 µs to ~3 µs.
- Bloom sidecar files (`<run>.sst.bloom`, encoded with `postcard`): the filter
  is written when a run is created and loaded when it is reopened, so the frozen
  run format is not touched. A sidecar is a pure acceleration hint — if it is
  missing or corrupt the run is consulted directly, with identical results.
  Sidecars are removed alongside the runs they describe during compaction.
- Tests: a deterministic, CI-enforced check that a negative lookup reads zero
  data blocks under the `bloom` feature; sidecar round-trip, missing-sidecar and
  corrupt-sidecar graceful-degradation, and sidecar/compaction lifecycle tests;
  a negative-lookup benchmark.
- Examples: `durable_store` (crash-safe writes via `durability`) and
  `bloom_point_reads` (bloom-skipped negative lookups).

### Changed

- `bloom-lib` is pulled (with `serde`) by the `bloom` feature, and `postcard` as
  its sidecar codec.

### Notes

- **Feature freeze declared.** With bloom filters in place the engine is
  feature-complete; only optimization and hardening remain before 1.0.
- **Pluggable comparator dropped from 1.0 scope.** It would require threading a
  generic comparator parameter through every public type (`Lsm<C>`, …), which
  conflicts with the simplified-API mandate; lexicographic byte ordering covers
  the common case (encode keys to sort), matching `sled` and `redb`. Recorded in
  `dev/ROADMAP.md`.

---

## [0.4.0] - 2026-06-07

Durability and crash recovery. Under the `durability` feature, every write is
appended to a `wal-db` write-ahead log and made durable before it is
acknowledged, and the log is replayed on open — so no acknowledged write is lost
across a crash, even one before the next flush. The feature is additive: with it
off, the engine behaves exactly as in 0.3 (durable on flush, fast for caches and
tests).

The public API is unchanged.

### Added

- `durability` feature: a `wal-db`-backed write-ahead log on the write path.
  Each `put` / `delete` / `write` is logged and `fsync`ed before it is applied
  and acknowledged; a batch is logged as one atomic record.
- Crash recovery: on open with the feature enabled, the log is replayed into the
  memtable and checkpointed to a run, so recovery only ever replays the writes
  since the most recent flush. The log is emptied (rotated) after each flush.
- Crash-recovery integration tests (under `--all-features`): un-flushed writes,
  overwrites, deletes, and batches all survive a drop-without-flush and reopen;
  recovery composes with mid-flush, orphan, and corruption handling from 0.3.

### Changed

- `wal-db` is now pulled (with default features off) by the `durability` feature.

### Notes

- `pack-io` record framing (the `framing` feature) is **deferred** — the
  transient, reset-every-flush log gains little from schema-evolution framing,
  and a feature-selected second on-disk codec is not cleanly covered by the
  default / `--all-features` CI matrix. The durable path ships with a single,
  fully-tested record codec. The `framing` flag remains declared as planned.
- Durable writes are serial: each holds the engine write lock across its `fsync`,
  so group commit gives no benefit yet. Batched group commit is an optimisation
  for a later release.

---

## [0.3.0] - 2026-06-06

The real engine: multiple on-disk runs, background compaction, and a frozen
on-disk format. Flushes now append a new sorted run rather than rewriting a
single one; a background thread merges runs into one when they accumulate, so
read amplification stays bounded; and reads merge across the memtable and every
run, newest first. A manifest records the live run set, so a crash mid-flush or
mid-compaction recovers to a consistent state.

The on-disk sorted-run format is **frozen for the 1.x series** and specified
byte-for-byte in `docs/SSTABLE_FORMAT.md`.

The public API is unchanged from 0.2 except for additive configuration.

### Added

- Multi-run storage: each flush writes a new immutable sorted run; reads and
  scans merge across the memtable and all runs with a newest-wins, tombstone-
  aware k-way merge.
- Background compaction: a dedicated thread merges the runs into one when their
  count reaches the configured trigger, concurrent with reads and writes, and
  reclaims superseded run files once no reader still holds them.
- `LsmConfig::compaction_trigger` / `compaction_trigger_runs`, and the
  `DEFAULT_COMPACTION_TRIGGER` constant (4 runs).
- Frozen, block-structured on-disk run format (v1): data blocks with a block
  index, per-block and per-index CRC32C integrity, and tombstones on disk.
  Specified in `docs/SSTABLE_FORMAT.md`.
- On-disk `MANIFEST` recording the live runs in recency order plus the next run
  sequence number; rewritten atomically on every flush and compaction.
- Crash recovery on open: the manifest is the source of truth; temporary files
  and run files it does not name are reclaimed as orphans.
- `crc32c` dependency for hardware-accelerated run checksums.
- Tests: property test of compaction against a model; concurrent-writer stress
  test with background compaction; crash-recovery tests (ungraceful exit, stale
  temp file, orphan run, missing run, corrupted block); `loom` model of the
  read-versus-compaction swap protocol.

### Changed

- Flush no longer merges into a single run; it appends a new run and lets
  compaction consolidate. The on-disk layout from 0.2 (which was explicitly not
  frozen) is replaced by the v1 format; 0.2 data directories are not read.

---

## [0.2.0] - 2026-06-06

The foundation release: a working single-run storage engine with the Tier-1 API
locked in. Writes buffer in a sorted in-memory memtable and flush to an
immutable, `fsync`ed sorted run on disk; reads check the buffer and fall through
to the run; deletes are tombstones that resolve on flush. Flushed data survives
reopening.

The on-disk format is **not** frozen yet — it is finalised with the multi-level
engine in 0.3. Durability of un-flushed writes (write-ahead logging) and bloom
filters are also still ahead on the roadmap.

### Added

- `Lsm` — the Tier-1 engine: `open`, `open_with`, `put`, `get`, `delete`,
  `scan`, `write`, and `flush`. Every method takes `&self`; the type is
  `Send + Sync` for sharing behind an `Arc`.
- `LsmConfig` — Tier-2 tuning for the memtable capacity, plus the
  `DEFAULT_MEMTABLE_CAPACITY` constant (4 MiB).
- `Batch` — grouped writes applied atomically with respect to concurrent
  readers via `Lsm::write`.
- `Scan` — an ascending `(key, value)` iterator returned by `Lsm::scan`, taken
  as a consistent point-in-time snapshot of the requested range.
- `Error` and `Result` — the domain error type, integrated with `error-forge`
  (`ForgeError`) and exposing the underlying `io::Error` as its source.
- `prelude` module re-exporting the common surface.
- Sorted in-memory memtable with approximate size accounting and tombstones.
- On-disk sorted-run writer and reader: atomic flush (temp file, `fsync`,
  rename), an in-memory key index, and cross-platform positioned reads
  (`pread` on Unix, `seek_read` on Windows) so concurrent readers share one
  handle. Length prefixes are bounded to reject corrupt or hostile runs.
- Property tests (`proptest`) checking `get`/`scan` against a `BTreeMap` model
  across memtable sizes, plus flush-and-reopen and sub-range coverage.
- Integration tests for multi-flush workloads, reopen, atomic batches, and
  concurrent readers with a writer.
- `criterion` benchmarks for point write, point read (hit and miss), and scan.
- Examples: `embedded_kv`, `range_scan`, `batch_writes`.

### Changed

- Bumped first-party dependency requirements to their published `1.0` releases
  (`error-forge`, `wal-db`, `bloom-lib`, `pack-io`) and added `error-forge` as a
  direct dependency for the error type.

---

## [0.1.0] - 2026-05-30

Initial scaffold and repository bootstrap. No lsm-db logic yet &mdash; this release establishes the structure, tooling, and quality gates the implementation will be built on.

### Added

- `Cargo.toml` with full crate metadata, Rust 2024 edition, MSRV 1.85, dual `Apache-2.0 OR MIT` license, `docs.rs` configuration, perf-tuned release profile.
- Feature flags and first-party dependency wiring (see `Cargo.toml`).
- Dev-dependencies for the test stack: `criterion`, `proptest`, and `loom` under `cfg(loom)`.
- `README.md` &mdash; overview, positioning, install, and "where it fits".
- `docs/API.md` reference skeleton.
- `REPS.md` compliance baseline at the repository root.
- `.github/workflows/ci.yml` &mdash; Linux/macOS/Windows CI matrix on stable and MSRV, plus loom and audit/deny jobs.
- `deny.toml`, `clippy.toml`, `rustfmt.toml`, `.gitattributes`, `.gitignore`.

[Unreleased]: https://github.com/jamesgober/lsm-db/compare/v1.16.0...HEAD
[1.16.0]: https://github.com/jamesgober/lsm-db/compare/v1.15.0...v1.16.0
[1.15.0]: https://github.com/jamesgober/lsm-db/compare/v1.14.0...v1.15.0
[1.14.0]: https://github.com/jamesgober/lsm-db/compare/v1.13.2...v1.14.0
[1.13.2]: https://github.com/jamesgober/lsm-db/compare/v1.13.1...v1.13.2
[1.13.1]: https://github.com/jamesgober/lsm-db/compare/v1.13.0...v1.13.1
[1.13.0]: https://github.com/jamesgober/lsm-db/compare/v1.12.1...v1.13.0
[1.12.1]: https://github.com/jamesgober/lsm-db/compare/v1.12.0...v1.12.1
[1.12.0]: https://github.com/jamesgober/lsm-db/compare/v1.11.0...v1.12.0
[1.11.0]: https://github.com/jamesgober/lsm-db/compare/v1.10.0...v1.11.0
[1.10.0]: https://github.com/jamesgober/lsm-db/compare/v1.9.0...v1.10.0
[1.9.0]: https://github.com/jamesgober/lsm-db/compare/v1.8.0...v1.9.0
[1.8.0]: https://github.com/jamesgober/lsm-db/compare/v1.7.0...v1.8.0
[1.7.0]: https://github.com/jamesgober/lsm-db/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/jamesgober/lsm-db/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/jamesgober/lsm-db/compare/v1.4.1...v1.5.0
[1.4.1]: https://github.com/jamesgober/lsm-db/compare/v1.4.0...v1.4.1
[1.4.0]: https://github.com/jamesgober/lsm-db/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/jamesgober/lsm-db/compare/v1.2.1...v1.3.0
[1.2.1]: https://github.com/jamesgober/lsm-db/compare/v1.2.0...v1.2.1
[1.2.0]: https://github.com/jamesgober/lsm-db/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/jamesgober/lsm-db/compare/v1.0.0...v1.1.0
[1.0.0]: https://github.com/jamesgober/lsm-db/compare/v0.9.5...v1.0.0
[0.9.5]: https://github.com/jamesgober/lsm-db/compare/v0.9.0...v0.9.5
[0.9.0]: https://github.com/jamesgober/lsm-db/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/jamesgober/lsm-db/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/jamesgober/lsm-db/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/jamesgober/lsm-db/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/jamesgober/lsm-db/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/jamesgober/lsm-db/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/jamesgober/lsm-db/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/jamesgober/lsm-db/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/jamesgober/lsm-db/releases/tag/v0.1.0
