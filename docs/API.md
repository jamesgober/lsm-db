<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br><b>lsm-db</b><br>
    <sub><sup>API REFERENCE</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <span>API</span>
        <span>&nbsp;│&nbsp;</span>
        <a href="../CHANGELOG.md" title="Changelog"><b>CHANGELOG</b></a>
    </sup>
</div>
<br>

> Complete reference for every public item in `lsm-db`, with parameter notes and
> runnable examples.
>
> **Status: `1.11.0`, stable. API frozen until 2.0.** The surface below is frozen
> — no breaking change — over a multi-run engine with background compaction, a
> block cache, optional crash-safe writes (`durability`), and optional
> bloom-filtered point reads (`bloom`). The on-disk format is frozen for the 1.x
> series ([`docs/SSTABLE_FORMAT.md`](./SSTABLE_FORMAT.md)). Since 1.1 the format
> is also available as an in-memory codec, [`format`](#format), which builds
> without `std`.

<h4 id="example-pointers">Example Pointers</h4>

- Embedded KV: `examples/embedded_kv.rs` — open, put, get, overwrite, delete, flush.
- Range scan: `examples/range_scan.rs` — full, bounded, and prefix scans in key order.
- Batch writes: `examples/batch_writes.rs` — grouped atomic writes and reopen.
- Run codec: `examples/run_codec.rs` — read a flushed run file and build a run in memory with `format`.

<br>

## Table of Contents

- [Installation](#installation)
- [Overview](#overview)
- [Quick Start](#quick-start)
- [The three tiers](#the-three-tiers)
- [Public APIs](#public-apis)
  - [`Lsm`](#lsm)
    - [`Lsm::open`](#lsmopen)
    - [`Lsm::open_with`](#lsmopen_with)
    - [`Lsm::put`](#lsmput)
    - [`Lsm::get`](#lsmget)
    - [`Lsm::contains`](#lsmcontains)
    - [`Lsm::delete`](#lsmdelete)
    - [`Lsm::write`](#lsmwrite)
    - [`Lsm::scan`](#lsmscan)
    - [`Lsm::scan_prefix`](#lsmscan_prefix)
    - [`Lsm::scan_limit`](#lsmscan_limit)
    - [`Lsm::scan_keys`](#lsmscan_keys)
    - [`Lsm::scan_keys_limit`](#lsmscan_keys_limit)
    - [`Lsm::flush`](#lsmflush)
    - [`Lsm::compact`](#lsmcompact)
    - [`Lsm::close`](#lsmclose)
    - [`Lsm::rebuild_manifest`](#lsmrebuild_manifest)
    - [`Lsm::take_compaction_error`](#lsmtake_compaction_error)
    - [`Lsm::memory`](#lsmmemory)
    - [`Lsm::set_memtable_capacity`](#lsmset_memtable_capacity)
    - [`Lsm::set_compaction_rate`](#lsmset_compaction_rate)
    - [`Lsm::value_space`](#lsmvalue_space)
  - [`LsmConfig`](#lsmconfig)
    - [Value separation](#value-separation)
    - [Paced compaction](#paced-compaction)
  - [`BlockCache`](#blockcache)
  - [`DEFAULT_MEMTABLE_CAPACITY`](#default_memtable_capacity)
  - [`DEFAULT_COMPACTION_TRIGGER`](#default_compaction_trigger)
  - [`DEFAULT_BLOCK_CACHE_CAPACITY`](#default_block_cache_capacity)
  - [`DEFAULT_VALUE_FILE_REWRITE`](#default_value_file_rewrite)
  - [`Batch`](#batch)
  - [`Scan`](#scan)
  - [`ScanKeys`](#scankeys)
  - [`MemoryUsage`](#memoryusage)
  - [`ValueSpace`](#valuespace)
  - [`Error` & `Result`](#error--result)
  - [`prelude`](#prelude)
  - [`format`](#format)
    - [`RunWriter`](#runwriter)
    - [`RunReader`](#runreader)
    - [`Entry`](#entry)
    - [`crc32c`](#crc32c)
    - [`MAX_KEY_LEN` & `MAX_VALUE_LEN`](#max_key_len--max_value_len)
- [Concurrency](#concurrency)
- [Durability & persistence](#durability--persistence)
- [Feature flags](#feature-flags)
- [`no_std`](#no_std)

---

## Installation

```toml
[dependencies]
lsm-db = "1.4"
```

The engine requires the standard library, which is on by default. See
[Feature flags](#feature-flags) for the optional first-party integrations, and
[`no_std`](#no_std) for bare-metal targets.

---

## Overview

`lsm-db` is a log-structured merge-tree storage engine. Writes accumulate in a
sorted in-memory buffer (the *memtable*); when the buffer reaches its configured
capacity it is flushed to an immutable, sorted file on disk (a *sorted run*, or
SSTable); reads consult the buffer first and fall through to the run. Keys and
values are arbitrary byte strings, and keys are ordered lexicographically.

The common case is five calls — `open`, `put`, `get`, `delete`, `scan` — over
the [`Lsm`](#lsm) type.

---

## Quick Start

```rust
use lsm_db::Lsm;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let db = Lsm::open(dir.path())?;

    db.put(b"hello", b"world")?;
    assert_eq!(db.get(b"hello")?, Some(b"world".to_vec()));

    db.delete(b"hello")?;
    assert_eq!(db.get(b"hello")?, None);
    Ok(())
}
```

---

## The three tiers

`lsm-db` follows the portfolio's tiered-API convention:

- **Tier 1 — the common case.** [`Lsm::open`](#lsmopen) plus
  [`put`](#lsmput) / [`get`](#lsmget) / [`delete`](#lsmdelete) /
  [`scan`](#lsmscan). No builder, no generics to name.
- **Tier 2 — tuning.** [`LsmConfig`](#lsmconfig) passed to
  [`Lsm::open_with`](#lsmopen_with), and [`Batch`](#batch) for grouped writes.

There is no Tier-3 trait seam in the 1.0 surface: keys are ordered
lexicographically and the engine is concrete. A pluggable comparator was
considered and deliberately left out to keep the API simple (encode keys to sort
when you need a custom order, as with `sled` / `redb`).

---

## Public APIs

### `Lsm`

```rust
pub struct Lsm { /* ... */ }
```

The storage engine: a key-value store backed by a directory on disk. Construct
it with [`open`](#lsmopen) or [`open_with`](#lsmopen_with). Every method takes
`&self`, so a single engine can be shared — see [Concurrency](#concurrency).

`Lsm` is `Send + Sync` and `Debug`.

---

#### `Lsm::open`

```rust
pub fn open(dir: impl AsRef<Path>) -> Result<Lsm>
```

Open the database in `dir`, creating the directory if it does not exist, using
the [default configuration](#lsmconfig). Any sorted run left by a previous
session is reopened, so flushed data is visible immediately. A leftover
temporary file from a flush interrupted by a crash is discarded — the previous
run remains authoritative. On Unix every open also syncs the directory that
holds the store's own name (since 1.13.1), so a power loss does not take a new
store's directory with it.

The handle holds the directory (since 1.4): a `LOCK` file in it is locked
until the handle is dropped or closed, and a second open of the directory, in
this process or another, fails until then. Since 1.16 the handle unlocks the
file when it is dropped, before closing it, so a child process the program
started, which holds a copy of every open file until it runs its program,
does not keep the directory held. A directory without a `MANIFEST` is
a new store only when it is empty (a `LOCK` file, temporary files, and a
`wal.log` are allowed); any other content refuses the open, and nothing in the
directory is changed or removed. A store whose manifest was lost is refused,
with its runs kept, until [`rebuild_manifest`](#lsmrebuild_manifest) writes
one again.

A run file that the manifest does not name is removed at open as a leftover.
When one is whole, every block of the runs the manifest does name is read first
(since 1.13.2). If one of them is missing or damaged, the unnamed run may be the
only good copy of the data: the open is refused with
[`Error::Corruption`](#error--result), nothing is removed, and the error names the
files and the [steps to recover](#after-a-power-loss). Reading took about 0.2 s per
GB of runs with the files in the operating system's cache, in a local test; from a
disk it takes as long as the disk needs to read them. An open that finds no such
file does not do this.

**Parameters**

- `dir` — the database directory. Anything that is `AsRef<Path>` works: a
  `&str`, `String`, `Path`, or `PathBuf`.

**Returns** an [`Lsm`], or:

- [`Error::Io`](#error--result) if the directory or a file in it cannot be
  read or written. When another handle has the directory open, the source's
  kind is `std::io::ErrorKind::WouldBlock`.
- [`Error::Corruption`](#error--result) if the manifest is malformed, names a
  run that is missing or fails its checks, or is missing while run files
  exist, or (with `durability`) if the write-ahead log is damaged before its
  last record.
- [`Error::InvalidInput`](#error--result) if a directory without a manifest
  holds other files, or, in a build without `durability`, if the directory's
  `wal.log` is not empty: it holds writes a durable build logged, which this
  build cannot replay. Open the directory with the feature first.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::Lsm;
let dir = tempfile::tempdir()?;

// Open by path.
let db = Lsm::open(dir.path())?;
db.put(b"k", b"v")?;
drop(db); // dropping flushes the buffer (since 1.2.1)

// Reopen the same directory; the write is there.
let db = Lsm::open(dir.path())?;
assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
db.flush()?; // nothing buffered, no-op
# Ok(())
# }
```

---

#### `Lsm::open_with`

```rust
pub fn open_with(dir: impl AsRef<Path>, config: LsmConfig) -> Result<Lsm>
```

Open the database in `dir` with an explicit [`LsmConfig`](#lsmconfig). Identical
to [`open`](#lsmopen) except that it takes a configuration instead of using the
default.

**Parameters**

- `dir` — the database directory (`AsRef<Path>`).
- `config` — the tuning parameters; see [`LsmConfig`](#lsmconfig).

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::{Lsm, LsmConfig};
let dir = tempfile::tempdir()?;

// Flush after every 64 KiB of buffered key/value data.
let config = LsmConfig::new().memtable_capacity(64 * 1024);
let db = Lsm::open_with(dir.path(), config)?;
db.put(b"k", b"v")?;
# Ok(())
# }
```

---

#### `Lsm::put`

```rust
pub fn put(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()>
```

Set `key` to `value`, overwriting any previous value. The write lands in the
in-memory buffer and triggers a flush if the buffer has reached its configured
capacity.

**Parameters**

- `key` — the key bytes (`AsRef<[u8]>`: `&[u8]`, `Vec<u8>`, `&str`, …). Copied
  into the engine, so the caller's buffer is free to reuse.
- `value` — the value bytes (`AsRef<[u8]>`). Empty values are allowed.

**Errors** `Error::InvalidInput` if the key or value is longer than
[`MAX_KEY_LEN` / `MAX_VALUE_LEN`](#max_key_len--max_value_len) (1 GiB each);
nothing is written. `Error::Io` if logging the write or a resulting flush fails.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let dir = tempfile::tempdir()?;
# let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"byte-key", b"byte-value")?;
db.put("string-key", "string-value")?;     // &str works too
db.put(vec![1u8, 2, 3], vec![4u8, 5, 6])?; // owned Vec works too
db.put(b"empty", b"")?;                     // empty value
assert_eq!(db.get(b"empty")?, Some(Vec::new()));
# Ok(())
# }
```

---

#### `Lsm::get`

```rust
pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>>
```

Look up `key`, returning its value, or `None` if it is absent or deleted. The
buffer is checked first, then the on-disk run.

**Parameters**

- `key` — the key bytes (`AsRef<[u8]>`).

**Returns** `Some(value)` if the key is live, `None` if absent or tombstoned, or
an [`Error`](#error--result) on an I/O failure or a corrupt run.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let dir = tempfile::tempdir()?;
# let db = lsm_db::Lsm::open(dir.path())?;
assert_eq!(db.get(b"missing")?, None);
db.put(b"present", b"1")?;
assert_eq!(db.get(b"present")?, Some(b"1".to_vec()));
# Ok(())
# }
```

---

#### `Lsm::contains`

```rust
pub fn contains(&self, key: impl AsRef<[u8]>) -> Result<bool>
```

Since 1.14. Whether `key` has a value: `true` exactly when [`get`](#lsmget) would
return `Some`, without reading the value.

With [value separation](#value-separation) no value file is read, so the cost does not grow
with a separated value. A value kept in a run shares its block with the key: the
block is still read and checked, and only the copy of the value is saved.

There is one difference from `get`: a key whose value file is missing or damaged is
reported as present, where `get` returns an error.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"present", b"1")?;
assert!(db.contains(b"present")?);
assert!(!db.contains(b"missing")?);
# Ok(())
# }
```

---

#### `Lsm::delete`

```rust
pub fn delete(&self, key: impl AsRef<[u8]>) -> Result<()>
```

Delete `key`; a subsequent [`get`](#lsmget) returns `None`. Deleting a key that
is not present is not an error. Internally a delete records a tombstone that
masks any older on-disk value until a flush resolves it away.

**Parameters**

- `key` — the key bytes (`AsRef<[u8]>`).

**Errors** `Error::InvalidInput` if the key is longer than
[`MAX_KEY_LEN`](#max_key_len--max_value_len); nothing is written.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let dir = tempfile::tempdir()?;
# let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"k", b"v")?;
db.delete(b"k")?;
assert_eq!(db.get(b"k")?, None);

db.delete(b"never-existed")?; // not an error

// Delete then re-put revives the key.
db.put(b"k", b"again")?;
assert_eq!(db.get(b"k")?, Some(b"again".to_vec()));
# Ok(())
# }
```

---

#### `Lsm::write`

```rust
pub fn write(&self, batch: Batch) -> Result<()>
```

Apply a [`Batch`](#batch) of writes as one group. The whole batch is applied
under a single lock acquisition, so concurrent readers observe either none or
all of it. Operations within the batch take effect in call order, so a later
operation on a key overrides an earlier one.

**Parameters**

- `batch` — the [`Batch`](#batch) to apply; consumed by the call.

**Errors** `Error::InvalidInput` if any key or value in the batch is over
[the limit](#max_key_len--max_value_len); none of the batch is written.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::Batch;
# let dir = tempfile::tempdir()?;
# let db = lsm_db::Lsm::open(dir.path())?;
let mut batch = Batch::new();
batch.put(b"a", b"1");
batch.put(b"b", b"2");
batch.delete(b"c");
db.write(batch)?;

assert_eq!(db.get(b"a")?, Some(b"1".to_vec()));
assert_eq!(db.get(b"b")?, Some(b"2".to_vec()));
# Ok(())
# }
```

---

#### `Lsm::scan`

```rust
pub fn scan<R>(&self, range: R) -> Result<Scan>
where
    R: RangeBounds<Vec<u8>>,
```

Iterate the live `(key, value)` pairs whose key falls in `range`, in ascending
key order. Deleted keys are already resolved away. The returned
[`Scan`](#scan) is a consistent snapshot taken when `scan` is called; later
writes do not affect it.

**Parameters**

- `range` — any range over `Vec<u8>` bounds. All the usual syntaxes work:
  `..` (everything), `a..b` (half-open), `a..=b` (inclusive), `a..`, `..b`.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let dir = tempfile::tempdir()?;
# let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"a", b"1")?;
db.put(b"b", b"2")?;
db.put(b"c", b"3")?;

// Everything.
assert_eq!(db.scan(..)?.count(), 3);

// Half-open range [a, c).
let half: Vec<_> = db.scan(b"a".to_vec()..b"c".to_vec())?.collect();
assert_eq!(half, vec![(b"a".to_vec(), b"1".to_vec()), (b"b".to_vec(), b"2".to_vec())]);

// Inclusive range [a, b].
let incl: Vec<_> = db.scan(b"a".to_vec()..=b"b".to_vec())?.collect();
assert_eq!(incl.len(), 2);

// Prefix scan: everything under "b".
let prefix: Vec<_> = db.scan(b"b".to_vec()..b"c".to_vec())?.collect();
assert_eq!(prefix, vec![(b"b".to_vec(), b"2".to_vec())]);
# Ok(())
# }
```

---

#### `Lsm::flush`

```rust
pub fn flush(&self) -> Result<()>
```

Force the in-memory buffer to disk as a new sorted run. Flushing an empty
buffer is a no-op. After a successful flush every previously written key is
durable and will be read back on reopen.

A flush that fails returns its error and keeps every write in the buffer; the
next flush tries again. A write that fills the buffer flushes it, so `put`,
`delete`, and `write` can return a flush error for a write that was applied:
it is in the buffer (and, with `durability`, in the log) and reads see it.
Retrying a `put` or `delete` is harmless.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
{
    let db = lsm_db::Lsm::open(dir.path())?;
    db.put(b"k", b"v")?;
    db.flush()?;
}
// A fresh process opens the same directory and sees the flushed data.
let db = lsm_db::Lsm::open(dir.path())?;
assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
# Ok(())
# }
```

#### `Lsm::compact`

```rust
pub fn compact(&self) -> Result<()>
```

Since 1.12. Flush the write buffer, then merge every run into one now. The
output keeps only the newest version of each key and no deletion marker, so a
value deleted or overwritten before the call is in no live run after it. A
background compaction under way is waited for, then what it left is merged.
Writes made meanwhile stay in newer runs.

With [`secure_delete`](#lsmconfig) the replaced runs are overwritten with
zeros before this returns, except a run a read still holds, which the
compactor wipes as soon as the last such read lets go of it. Replaced runs the
compactor is wiping when this is called are waited for. Before 1.12.1 this
could return while the compactor was still wiping, and a released run waited
for the next flush, compaction, or close.

Cost: a compaction of the whole store; it reads every run and writes the live
data once (and the replaced runs' bytes again as zeros, with secure deletion).
Reads and writes go on meanwhile.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open_with(dir.path(), lsm_db::LsmConfig::new().secure_delete(true))?;
db.put(b"k", b"secret")?;
db.flush()?;
db.delete(b"k")?;
db.compact()?; // the run that held "secret" is zeroed and removed
assert_eq!(db.get(b"k")?, None);
# Ok(())
# }
```

**Returns** `Ok(())`, or [`Error::Io`](#error--result) when the flush or the
merge cannot write, or a replaced run cannot be wiped (it is tried again at the
next call, or as an orphan at the next open).

#### `Lsm::close`

```rust
pub fn close(self) -> Result<()>
```

Since 1.3. Stop the background compactor and flush the buffer, returning the
flush error. Dropping the handle does the same but cannot report an error, so
call `close` where the caller can act on one (a full disk, a failed sync).

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"k", b"v")?;
db.close()?;
let db = lsm_db::Lsm::open(dir.path())?;
assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
# Ok(())
# }
```

#### `Lsm::rebuild_manifest`

```rust
pub fn rebuild_manifest(dir: impl AsRef<Path>) -> Result<usize>
```

Since 1.4. Write a new manifest for the store in `dir` from the run files in
it, for a store whose manifest is lost or damaged, and return the number of
runs it names. [`open`](#lsmopen) refuses such a store and deletes nothing;
this is the explicit recovery.

Every `run-<seq>.sst` file is opened and checked, and the runs are recorded
newest first by sequence number, the order the engine gives them: a flush or
compaction takes the next number when it starts, and a compaction merges every
run that exists then. A damaged manifest is kept as `MANIFEST.old`. The
write-ahead log is left as it is; the next open replays it over the runs.

The directory may still hold run files that a flush or compaction left when it
failed before its commit (an open would have removed them); the rebuilt
manifest names them too. A compaction's leftover output only repeats its
inputs. A failed flush's leftover run holds writes the engine kept in memory
and wrote again later, so it is older than that later run; but a key in it
that was deleted afterwards and then dropped by a compaction reads back.
A power loss can also leave some of the runs a compaction replaced. They are
removed oldest first (since 1.13.1), so where the file system keeps removals
in order, a deleted value does not come back with them; where it does not, one
can. Check the data after a rebuild.

##### After a power loss

In 1.12.0 to 1.13.0 with `secure_delete`, a power loss could leave a store whose
manifest names runs that were being wiped. The data is mostly still there, in a run
that the manifest does not name. To get it back:

1. Copy the whole directory, before any build older than 1.13.2 opens it: that open
   can remove the good run. Work on the copy.
2. Open the copy. The error names the damaged files. Move them out.
3. Call `rebuild_manifest`, open the copy again, and read all of it.
4. Check that the data is complete before the copy replaces anything.

The last step matters because the files do not say where the unnamed run came from.
Left by a compaction, it has everything the damaged runs had. Left by a flush that
failed, it has only the writes of that flush, and what was in the damaged runs is
missing from the copy. Keep the original.

The steps were run on 65 damaged stores that simulated power cuts left of 1.12.1 on
ext4 and XFS, and brought every flushed write back. In all of them a run was
damaged at its start or its end. A run damaged only in the middle was tested on a
store built by hand.

While every file the manifest names is still there, `rebuild_manifest` returns
`InvalidInput`, so move the damaged files out first.

**Errors:** `InvalidInput` if the manifest reads and all its runs exist
(nothing to rebuild; a rebuild would bring back runs it dropped);
`Corruption` if a run fails its checks, in which case nothing is written and the
error names the file (since 1.13.2); `Io` otherwise, including when the directory is
open in another handle.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"k", b"v")?;
db.close()?;

std::fs::remove_file(dir.path().join("MANIFEST"))?;
assert!(lsm_db::Lsm::open(dir.path()).is_err()); // refused, runs kept

assert_eq!(lsm_db::Lsm::rebuild_manifest(dir.path())?, 1);
let db = lsm_db::Lsm::open(dir.path())?;
assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
# Ok(())
# }
```

#### `Lsm::take_compaction_error`

```rust
pub fn take_compaction_error(&self) -> Option<Error>
```

Since 1.4. Take the error from the most recent failed background compaction,
if one failed since the last call. Compaction runs on its own thread, so its
errors (a full disk, a damaged run, a panic inside the merge) reach no caller
directly. A failed compaction changes nothing: every run it read stays live,
the files it wrote are removed, and the next flush that reaches the trigger
tries again; reads and writes go on. Poll this to notice a compaction that
keeps failing while the run count, and so the cost of a read, grows.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
if let Some(err) = db.take_compaction_error() {
    eprintln!("background compaction failed: {err}");
}
# Ok(())
# }
```

#### `Lsm::scan_prefix`

```rust
pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Scan>
```

Since 1.3. Every key that starts with `prefix`, with its value, in ascending
key order, as one snapshot like [`scan`](#lsmscan). A prefix made only of
`0xFF` bytes, or an empty one, has no key after all its keys, so its scan runs
to the end of the key space. Like every scan since 1.3, it seeks to its start,
so its cost follows the keys it returns.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"user:1", b"ann")?;
db.put(b"user:2", b"bo")?;
db.put(b"users", b"not a user key")?;
let users: Vec<_> = db.scan_prefix(b"user:")?.map(|(k, _)| k).collect();
assert_eq!(users, vec![b"user:1".to_vec(), b"user:2".to_vec()]);
# Ok(())
# }
```

---

#### `Lsm::scan_limit`

```rust
pub fn scan_limit<R>(&self, range: R, limit: usize) -> Result<Scan>
where
    R: RangeBounds<Vec<u8>>,
```

Since 1.5. The first `limit` live `(key, value)` pairs whose key falls in
`range`, in ascending key order: what `scan(range)?.take(limit)` would yield at
the same moment, as a [`Scan`](#scan) of at most `limit` pairs.

The bounds and the snapshot are those of [`scan`](#lsmscan): the snapshot is
taken at the call, a [`write`](#lsmwrite) batch is wholly in it or wholly out
of it, and later writes, flushes, and compactions do not change it. Deleted and
overwritten keys do not count toward `limit`.

Unlike `scan`, the work follows `limit`, not the range: the result holds at
most `limit` pairs, and each run reads only the blocks up to its last pair in
the result (plus the deleted or overwritten entries before it). Memory also
holds the write buffer's deletions in the range up to that point. A `limit` of
0 reads nothing. Use it to page through a large range: start the next page
after the last key returned.

```rust
# use std::ops::Bound;
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
for k in [b"a", b"b", b"c", b"d"] {
    db.put(k, b"v")?;
}
db.delete(b"b")?;

let page: Vec<_> = db.scan_limit(.., 2)?.map(|(k, _)| k).collect();
assert_eq!(page, vec![b"a".to_vec(), b"c".to_vec()]);

// The next page starts after the last key of this one.
let after = (Bound::Excluded(b"c".to_vec()), Bound::Unbounded);
let next: Vec<_> = db.scan_limit(after, 2)?.map(|(k, _)| k).collect();
assert_eq!(next, vec![b"d".to_vec()]);
# Ok(())
# }
```

---

#### `Lsm::scan_keys`

```rust
pub fn scan_keys<R>(&self, range: R) -> Result<ScanKeys>
where
    R: RangeBounds<Vec<u8>>,
```

Since 1.14. The live keys in `range`, in ascending order: the keys of
[`scan`](#lsmscan) at the same moment, without their values. The bounds and the
snapshot are those of `scan`, and the returned [`ScanKeys`](#scankeys) holds the
keys alone.

With [value separation](#value-separation) no value file is read. Values kept in runs lie
in the same blocks as their keys: the blocks are still read and checked, and only
the copies of the values are saved. The large gain is for separated values; see
[the figures](./PERFORMANCE.md#reads-of-keys-alone).

There is one difference from `scan`: a key whose value file is missing or damaged is
in the result, where `scan` returns an error.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"a", b"1")?;
db.put(b"b", b"2")?;
db.put(b"c", b"3")?;

let keys: Vec<_> = db.scan_keys(b"a".to_vec()..b"c".to_vec())?.collect();
assert_eq!(keys, vec![b"a".to_vec(), b"b".to_vec()]);
# Ok(())
# }
```

---

#### `Lsm::scan_keys_limit`

```rust
pub fn scan_keys_limit<R>(&self, range: R, limit: usize) -> Result<ScanKeys>
where
    R: RangeBounds<Vec<u8>>,
```

Since 1.14. The first `limit` live keys in `range`, in ascending order: the keys of
[`scan_limit`](#lsmscan_limit) at the same moment. The work follows `limit`, as it
does there, and values are left alone as in [`scan_keys`](#lsmscan_keys).

```rust
# use std::ops::Bound;
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
for k in [b"a", b"b", b"c"] {
    db.put(k, b"v")?;
}

let page: Vec<_> = db.scan_keys_limit(.., 2)?.collect();
assert_eq!(page, vec![b"a".to_vec(), b"b".to_vec()]);

// The next page starts after the last key of this one.
let after = (Bound::Excluded(b"b".to_vec()), Bound::Unbounded);
let next: Vec<_> = db.scan_keys_limit(after, 2)?.collect();
assert_eq!(next, vec![b"c".to_vec()]);
# Ok(())
# }
```

---

#### `Lsm::memory`

```rust
pub fn memory(&self) -> MemoryUsage
```

Since 1.7. What the engine holds in memory now, as a [`MemoryUsage`](#memoryusage):
the write buffer, the block cache, the live runs' block indexes and bloom
filters, runs a read still holds after a compaction removed them, and the run a
compaction is building. It takes the engine's read lock briefly and each
block-cache shard's lock in turn, so a metrics loop can poll it.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"k", b"v")?;
assert_eq!(db.memory().memtable_entries(), 1);
db.flush()?;
let memory = db.memory();
assert_eq!(memory.memtable_bytes(), 0);
assert_eq!(memory.runs(), 1);
println!("engine heap: {} bytes", memory.total_bytes());
# Ok(())
# }
```

---

#### `Lsm::set_memtable_capacity`

```rust
pub fn set_memtable_capacity(&self, bytes: usize) -> Result<()>
```

Since 1.10. Change the write buffer's capacity while the engine runs. A write
that leaves the buffer at or over the capacity flushes it, as with
[`LsmConfig::memtable_capacity`](#lsmconfig); when the buffer already holds at
least `bytes`, this call flushes it before it returns. The new capacity is in
effect even when that flush fails, and the error is returned. A process that
splits one memory figure among several stores calls it to give each store its
part as stores open and close.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"key", vec![0u8; 100_000])?;
db.set_memtable_capacity(64 * 1024)?;
assert_eq!(db.memory().memtable_capacity(), 64 * 1024);
assert_eq!(db.memory().memtable_entries(), 0); // flushed
# Ok(())
# }
```

---

#### `Lsm::set_compaction_rate`

```rust
pub fn set_compaction_rate(&self, bytes_per_sec: u64)
pub fn compaction_rate(&self) -> u64
```

Since 1.15. Change the background compaction's rate while the engine runs, in
bytes per second; `0` stops pacing. A compaction running now takes the new rate
at its next check. `compaction_rate` reads it back. See
[Paced compaction](#paced-compaction).

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.set_compaction_rate(16 << 20); // 16 MiB/s
assert_eq!(db.compaction_rate(), 16 << 20);
# Ok(())
# }
```

---

#### `Lsm::value_space`

```rust
pub fn value_space(&self) -> ValueSpace
```

Since 1.13. The store's value files: how many, the bytes of their records, and
the bytes the runs point to, as a [`ValueSpace`](#valuespace). All zero for a
store that keeps its values in its runs. See
[Value separation](#value-separation).

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::{Lsm, LsmConfig};

let dir = tempfile::tempdir()?;
let db = Lsm::open_with(dir.path(), LsmConfig::new().value_separation(1024))?;
db.put(b"a", vec![1u8; 4096])?;
db.flush()?;
let space = db.value_space();
assert_eq!(space.files(), 1);
assert_eq!(space.bytes(), space.live_bytes());
# Ok(())
# }
```

---

### `LsmConfig`

```rust
pub struct LsmConfig { /* ... */ }
```

Tier-2 tuning parameters, passed to [`Lsm::open_with`](#lsmopen_with). Build with
[`new`](#lsmconfig) (or [`default`]) and refine with chained setters.

| Method | Description |
|--------|-------------|
| `LsmConfig::new() -> LsmConfig` | Start from the default configuration. |
| `LsmConfig::default() -> LsmConfig` | Same as `new`; default buffer and compaction trigger. |
| `.memtable_capacity(bytes: usize) -> LsmConfig` | Set the write-buffer size, in bytes of live key + value data. Consumes and returns `self`. |
| `.memtable_capacity_bytes(&self) -> usize` | Read the configured capacity. |
| `.compaction_trigger(runs: usize) -> LsmConfig` | Set the run count that triggers a background compaction. Values below `2` become `2`. Consumes and returns `self`. |
| `.compaction_trigger_runs(&self) -> usize` | Read the configured trigger. |
| `.block_cache_capacity(bytes: usize) -> LsmConfig` | Set the capacity of the engine's own block cache, in bytes of decoded blocks. `0` disables the cache. Undoes an earlier `.block_cache`. Consumes and returns `self`. |
| `.block_cache(cache: &BlockCache) -> LsmConfig` | Since 1.10. Use a [`BlockCache`](#blockcache) shared with other engines instead of a cache of the engine's own. Undoes an earlier `.block_cache_capacity`. Consumes and returns `self`. |
| `.shared_block_cache(&self) -> Option<&BlockCache>` | Since 1.10. The shared cache `.block_cache` named, if any. |
| `.block_cache_capacity_bytes(&self) -> usize` | Read the block-cache capacity: the shared cache's when one is named. |
| `.cache_index(on: bool) -> LsmConfig` | Since 1.11. Hold each run's block index in the block cache, in partitions of 64 handles, with a top level in memory, instead of whole for the run's life. Off by default; ignored with a zero-capacity cache. Consumes and returns `self`. |
| `.cache_index_enabled(&self) -> bool` | Since 1.11. Whether `.cache_index` is on. |
| `.secure_delete(on: bool) -> LsmConfig` | Since 1.12. Overwrite every file the store removes with zeros, and sync it, before unlinking it: replaced runs and their sidecars, failed outputs, orphans at open, and the `durability` log after a flush (renamed to `wal.log.tmp` first, since 1.13.1). Off by default. A compaction then writes about twice as much. Consumes and returns `self`. |
| `.secure_delete_enabled(&self) -> bool` | Since 1.12. Whether `.secure_delete` is on. |
| `.value_separation(min_bytes: usize) -> LsmConfig` | Since 1.13. Keep each value of at least `min_bytes` in a value file, with a pointer in the run. Off by default; `0` is taken as `1`. Opting in is one way for the store. See [Value separation](#value-separation). Consumes and returns `self`. |
| `.value_separation_bytes(&self) -> Option<usize>` | Since 1.13. The threshold, or `None` when values stay in the runs. |
| `.value_file_rewrite(percent: u8) -> LsmConfig` | Since 1.13. The share of a value file's bytes that may be garbage before a compaction rewrites it; default [`DEFAULT_VALUE_FILE_REWRITE`](#default_value_file_rewrite) (50), clamped to 1..=99. Consumes and returns `self`. |
| `.value_file_rewrite_percent(&self) -> u8` | Since 1.13. The rewrite bound, in percent. |
| `.compaction_rate(bytes_per_sec: u64) -> LsmConfig` | Since 1.15. Pace background compaction to at most `bytes_per_sec` bytes written per second; `0` (the default) leaves it unpaced. See [Paced compaction](#paced-compaction). Consumes and returns `self`. |
| `.compaction_rate_bytes(&self) -> u64` | Since 1.15. The rate, or `0` when compaction is not paced. |

The capacity counts key and value bytes only, not per-entry bookkeeping, so peak
resident memory is somewhat higher than the configured number. A capacity of `0`
flushes after every write — useful in tests, rarely otherwise.

The compaction trigger bounds read amplification: each flush adds a run, and a
point read may consult every run, so the engine merges the runs into one in the
background once there are this many. Smaller values keep reads fast at the cost
of more compaction work. Every compaction merges all the runs, so it rewrites
the whole store: for a store of S bytes, a memtable of M bytes, and a trigger of
T runs, the bytes written per byte stored come to about S / (2(T - 1)M) (an
estimate from the policy, not a measurement), and a compaction needs free space
equal to the store's size. There are no levels or size tiers yet; both are
planned.

The block cache (default 8 MiB) keeps recently-read decoded run blocks so a
repeat point lookup over a hot working set returns with no I/O, checksum, or
parse. It is shared across all of an engine's runs; set the capacity to `0` to
disable it. Since 1.4 the capacity bounds bytes: each block is charged the
memory its decoded form holds, and a block larger than a quarter of a cache
shard (128 KiB at the default capacity) is not cached. Before 1.4 the capacity
counted 4 KiB slots, so blocks of large values could hold many times the
configured bytes. Since 1.6 a block enters the cache on its second miss within
a window of recent misses (about one per 4 KiB of capacity): a lookup that
misses searches the block it read where it lies and copies out only the record
found, so a walk over a store larger than the cache does not decode every block
it reads, and blocks read again are cached as before. Since 1.7 a compaction
drops the blocks of the runs it removed from the cache as it finishes, rather
than leaving them to age out.
Since 1.9 a scan reads the first block it needs from each run through the
cache, admitted on its second miss like a point lookup's, so a short scan
repeated over a working set reads no file when its pairs lie in those blocks.
The blocks after the first are read from the file and not cached, so a long
scan does not push the working set out.
Since 1.10 several engines can share one cache: see [`BlockCache`](#blockcache).
Since 1.11 the cache can hold the runs' block indexes too
(`.cache_index(true)`). A run's index has a handle per 4 KiB data block (its
last key, place, and checksum), so held whole it grows with the data, at about
2 to 3% of the data's size for keys of a few dozen bytes. With the setting on,
a run keeps a top level of one entry per 64 handles (the last key, where the
64 records lie in the run file, and a CRC32C of them taken at open, when the
whole index is read and checked against the footer's checksum) and reads a
partition through the cache when a lookup or scan needs it. A partition read
from the file is checked against that CRC32C, so a byte changed since open is
an `Error::Corruption`. A partition is cached on its first read, not its
second, and survives three sweeps of the eviction hand to a data block's one,
so the data blocks a walk reads go first; the rest of a scan reads partitions
it does not find in the cache without caching them, as it does data blocks.
The run files are the same either way.

```rust
use lsm_db::LsmConfig;

// 1 MiB write buffer; compact once eight runs pile up; 32 MiB block cache.
let config = LsmConfig::new()
    .memtable_capacity(1 << 20)
    .compaction_trigger(8)
    .block_cache_capacity(32 << 20);
assert_eq!(config.memtable_capacity_bytes(), 1 << 20);
assert_eq!(config.compaction_trigger_runs(), 8);
assert_eq!(config.block_cache_capacity_bytes(), 32 << 20);

// The defaults.
assert_eq!(
    LsmConfig::default().memtable_capacity_bytes(),
    lsm_db::DEFAULT_MEMTABLE_CAPACITY,
);
assert_eq!(
    LsmConfig::default().compaction_trigger_runs(),
    lsm_db::DEFAULT_COMPACTION_TRIGGER,
);
```

#### Value separation

Since 1.13. Every compaction rewrites the runs it merges, and a value kept in a
run is rewritten with it, so a large value is written to disk many times over
its life. With `.value_separation(min_bytes)` a flush writes each value of at
least `min_bytes` to a value file (`val-<seq>.vlog`, synced before the run that
points into it) and puts a 20-byte pointer in the run instead. A compaction
moves the pointer and leaves the value where it is. Smaller values stay in the
runs as before.

- **Reads.** A separated value costs one more read: its record in the value
  file, whose CRC32C and key are checked. Smaller values read as before.
- **Garbage.** Each compaction counts, per value file, the bytes its output
  still points to. A file nothing points to is removed. A file whose garbage
  reaches the `.value_file_rewrite` bound (half its size by default) is
  rewritten by the next compaction: its live values move to a new file and the
  old one is removed. At bound `p` value files take at most `100 / (100 - p)`
  times their live bytes, and a rewrite writes at most `(100 - p) / p` bytes
  per byte it frees.
- **`compact`.** [`Lsm::compact`](#lsmcompact) finishes the rewrites it finds
  before it returns; with `.secure_delete(true)` it rewrites every value file
  that holds a deleted or overwritten value, and the old files are zeroed
  before they are removed.
- **Crashes.** A value file is durable before the manifest names the run that
  points into it, and a replaced file is removed only after the manifest that
  drops it is durable. A crash at any step leaves every acknowledged value and
  no pointer without its value.

**Opting in is one way.** The first open with the setting writes the manifest
as version 2, and the store stays version 2 whatever later opens configure. An
open without the setting still reads every separated value and still rewrites
value files as they fill with garbage; new large values just stay in the runs.
A store that never opts in is written exactly as 1.12 writes it.

Builds from 1.0 to 1.12 refuse a store that has opted in when they read its
manifest's first line, before they read any run, and change nothing. They
report it as `Error::Corruption` with the reason "manifest header missing or
unrecognised". **The store is not damaged: the fix is to upgrade lsm-db, not
to restore a backup.** From 1.13 on, a manifest of a later version than the
build knows is reported as [`Error::NewerFormat`](#error--result).

If a 1.12 build's `rebuild_manifest` is run over such a store, it writes a
version 1 manifest naming only the runs. The next 1.13 open finds the value
files, checks them, and writes version 2 again; no value is lost.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::{Lsm, LsmConfig};

let dir = tempfile::tempdir()?;
let db = Lsm::open_with(dir.path(), LsmConfig::new().value_separation(8 * 1024))?;
db.put(b"big", vec![7u8; 64 * 1024])?; // to a value file at the flush
db.put(b"small", b"stays in the run")?;
db.flush()?;
assert_eq!(db.value_space().files(), 1);
assert_eq!(db.get(b"big")?, Some(vec![7u8; 64 * 1024]));
# Ok(())
# }
```

#### Paced compaction

Since 1.15. A compaction merges every run into one, so it writes about as much
as the store holds, and with `.secure_delete` as much again to wipe the runs it
replaced. Unpaced, that burst competes for the disk with whatever else the
process writes and syncs, such as a database's commit log, whose syncs then wait
behind it. With `.compaction_rate(bytes_per_sec)` the background compactor
counts what it writes (runs, value files, and wipes) and sleeps whenever it is
ahead of the rate, so the same bytes are spread over a longer time.

Pacing gives way rather than let reads degrade:

- while the store has twice `.compaction_trigger` runs or more, the compactor
  runs unpaced until it is back under, so writes faster than the rate do not
  pile up runs for a read to visit;
- a compaction that [`Lsm::compact`](#lsmcompact) runs or waits for, one
  running when the store closes, and wipes that [`Lsm::flush`](#lsmflush) waits
  for run unpaced: a caller waits on them.

The compactor checks the rate at least every 64 KiB written and sleeps at most
20 ms at a time, so a change takes effect within that. Nothing on disk changes;
the setting only decides when the bytes are written, and every crash and power-cut
test runs paced as well as unpaced. [`Lsm::set_compaction_rate`](#lsmset_compaction_rate)
changes the rate while the store runs.

A paced compaction takes longer, so the runs it replaces, and the free space they
take, stay on disk longer. Pick a rate well above the store's sustained write
rate: a compaction that cannot keep up reaches the bound above and runs unpaced.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::{Lsm, LsmConfig};

let dir = tempfile::tempdir()?;
let config = LsmConfig::new().compaction_rate(32 << 20); // 32 MiB/s
let db = Lsm::open_with(dir.path(), config)?;
assert_eq!(db.compaction_rate(), 32 << 20);
# Ok(())
# }
```

---

### `DEFAULT_MEMTABLE_CAPACITY`

```rust
pub const DEFAULT_MEMTABLE_CAPACITY: usize = 4 * 1024 * 1024; // 4 MiB
```

The memtable capacity used by [`LsmConfig::default`] and [`Lsm::open`](#lsmopen).

```rust
assert_eq!(lsm_db::DEFAULT_MEMTABLE_CAPACITY, 4 * 1024 * 1024);
```

---

### `DEFAULT_COMPACTION_TRIGGER`

```rust
pub const DEFAULT_COMPACTION_TRIGGER: usize = 4; // runs
```

The run count that triggers a background compaction by default.

```rust
assert_eq!(lsm_db::DEFAULT_COMPACTION_TRIGGER, 4);
```

---

### `DEFAULT_VALUE_FILE_REWRITE`

```rust
pub const DEFAULT_VALUE_FILE_REWRITE: u8 = 50; // percent
```

Since 1.13. The share of a value file's bytes that may be garbage before a
compaction rewrites it, by default. See [Value separation](#value-separation).

```rust
assert_eq!(lsm_db::DEFAULT_VALUE_FILE_REWRITE, 50);
```

---

### `DEFAULT_BLOCK_CACHE_CAPACITY`

```rust
pub const DEFAULT_BLOCK_CACHE_CAPACITY: usize = 8 * 1024 * 1024; // 8 MiB
```

The block-cache capacity used by [`LsmConfig::default`].

```rust
assert_eq!(lsm_db::DEFAULT_BLOCK_CACHE_CAPACITY, 8 * 1024 * 1024);
```

---

### `Batch`

```rust
pub struct Batch { /* ... */ }
```

An ordered group of writes applied together by [`Lsm::write`](#lsmwrite).
Operations are replayed in call order, so a later operation on a key overrides
an earlier one.

| Method | Description |
|--------|-------------|
| `Batch::new() -> Batch` | Create an empty batch. |
| `.put(key: impl AsRef<[u8]>, value: impl AsRef<[u8]>)` | Queue a put. Both are copied in. |
| `.delete(key: impl AsRef<[u8]>)` | Queue a delete. |
| `.len(&self) -> usize` | Number of queued operations. |
| `.is_empty(&self) -> bool` | Whether the batch has no operations. |

`Batch` is `Clone`, `Debug`, and `Default`.

```rust
use lsm_db::Batch;

let mut batch = Batch::new();
batch.put(b"alpha", b"1");
batch.put(b"beta", b"2");
batch.delete(b"gamma");
assert_eq!(batch.len(), 3);
assert!(!batch.is_empty());
```

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::{Batch, Lsm};
# let dir = tempfile::tempdir()?;
let db = Lsm::open(dir.path())?;

// Load many keys in one grouped, atomic write.
let mut batch = Batch::new();
for i in 0..1_000u32 {
    batch.put(format!("k{i:04}").into_bytes(), b"v");
}
db.write(batch)?;
assert_eq!(db.scan(..)?.count(), 1_000);
# Ok(())
# }
```

---

### `Scan`

```rust
pub struct Scan { /* ... */ }
```

The ascending iterator returned by [`Lsm::scan`](#lsmscan). It yields
`(Vec<u8>, Vec<u8>)` `(key, value)` pairs in ascending key order and implements
[`Iterator`], [`ExactSizeIterator`], and [`DoubleEndedIterator`].

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let dir = tempfile::tempdir()?;
# let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"a", b"1")?;
db.put(b"b", b"2")?;
db.put(b"c", b"3")?;

let scan = db.scan(..)?;
assert_eq!(scan.len(), 3);                  // ExactSizeIterator

// Iterate forward.
let forward: Vec<_> = db.scan(..)?.map(|(k, _)| k).collect();
assert_eq!(forward, vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);

// Iterate in reverse (DoubleEndedIterator).
let reverse: Vec<_> = db.scan(..)?.rev().map(|(k, _)| k).collect();
assert_eq!(reverse, vec![b"c".to_vec(), b"b".to_vec(), b"a".to_vec()]);
# Ok(())
# }
```

---

### `ScanKeys`

```rust
pub struct ScanKeys { /* ... */ }
```

Since 1.14. The ascending iterator returned by [`Lsm::scan_keys`](#lsmscan_keys) and
[`Lsm::scan_keys_limit`](#lsmscan_keys_limit). It yields each key as a `Vec<u8>` and
implements [`Iterator`], [`ExactSizeIterator`], and [`DoubleEndedIterator`].

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
# let dir = tempfile::tempdir()?;
# let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"a", b"1")?;
db.put(b"b", b"2")?;

let mut keys = db.scan_keys(..)?;
assert_eq!(keys.len(), 2);
assert_eq!(keys.next_back(), Some(b"b".to_vec()));
assert_eq!(keys.next(), Some(b"a".to_vec()));
# Ok(())
# }
```

---

### `BlockCache`

```rust
#[derive(Clone)]
pub struct BlockCache { /* private fields */ }
```

Since 1.10. A block cache several engines share. By default each engine builds
a cache of its own, so a process with many stores holds one cache per store.
Build one `BlockCache` and pass it to each store's
[`LsmConfig::block_cache`](#lsmconfig): the stores' cached blocks together stay
within its capacity, and a busy store takes the room an idle one leaves. Run ids
are unique in the process, so stores never read each other's blocks, and a
store's blocks leave the cache when its runs close (when the store closes, or a
compaction removes them). Clones are the same cache; two handles are equal when
they are the same cache.

| Method | Description |
|---|---|
| `BlockCache::new(capacity_bytes: usize) -> BlockCache` | A cache of at most `capacity_bytes` of decoded blocks, charged as an engine's own cache charges them. `0` holds nothing. |
| `.capacity(&self) -> usize` | The capacity, in bytes. |
| `.bytes(&self) -> usize` | The bytes its blocks are charged now, over every store using it; never above the capacity. Takes each shard's lock in turn. |
| `.blocks(&self) -> usize` | The blocks it holds now, over every store using it. |

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use lsm_db::{BlockCache, Lsm, LsmConfig};

let cache = BlockCache::new(32 * 1024 * 1024);
let (a, b) = (tempfile::tempdir()?, tempfile::tempdir()?);
let accounts = Lsm::open_with(a.path(), LsmConfig::new().block_cache(&cache))?;
let content = Lsm::open_with(b.path(), LsmConfig::new().block_cache(&cache))?;
accounts.put(b"k", b"v")?;
content.put(b"k", b"w")?;
assert!(cache.bytes() <= cache.capacity());
assert!(accounts.memory().block_cache_shared());
# Ok(())
# }
```

---

### `MemoryUsage`

```rust
#[non_exhaustive]
pub struct MemoryUsage { /* private fields */ }
```

Since 1.7. What an engine holds in memory, from [`Lsm::memory`](#lsmmemory).
`Copy`, compared by value, and `Default` (all zero). Byte figures are heap
estimates: the keys, values, and bits a structure holds plus a fixed allowance
per entry for its container and the allocator. They count what the engine
holds, not what the allocator has taken from the system, which can be more.

| Method | What it reports |
|---|---|
| `memtable_entries()` | Records in the write buffer. |
| `memtable_bytes()` | The write buffer's heap: the chunks its keys and values are copied into (4 KiB at first, growing to 256 KiB; a key or value of 32 KiB or more has an allocation of its own), and 40 to 50 bytes per record for the sorted order. Falls to zero at each flush. |
| `memtable_capacity()` | The flush threshold, in key and value bytes. `memtable_bytes` can pass it by the chunks' unused ends, the per-record overhead, and the dead bytes overwrites leave until the buffer compacts them. |
| `memtable_reserved_bytes()` | Since 1.8. The heap the write buffer has allocated but not yet filled: unused room in its record vectors, and chunks left spare when it compacted overwritten values. Zero after a flush. |
| `block_cache_blocks()` | Decoded blocks in the block cache, with the index partitions it holds under `cache_index`. |
| `block_cache_bytes()` | The bytes the cache charges its blocks; never above its capacity. |
| `block_cache_capacity()` | The block cache's capacity. |
| `block_cache_shared()` | Since 1.10. Whether the block cache is a [`BlockCache`](#blockcache) shared with other engines. The three block-cache figures are then the whole cache's, the same in each engine sharing it: count them once when adding engines up. |
| `runs()` | Sorted runs in the live set. |
| `run_index_bytes()` | The live runs' block indexes: one entry per data block, with its last key. Since 1.11, with `cache_index`, the top levels only (one entry per 64 blocks); the partitions are counted in the block cache figures. |
| `run_filter_bytes()` | The live runs' bloom filters (`bloom`; 0 without it). |
| `retired_runs()` | Runs a compaction removed that a read in progress still holds. Each closes, and its file is deleted, when the last such read returns. |
| `retired_bytes()` | The retired runs' indexes and filters. |
| `compaction_bytes()` | A running compaction's filter and output buffers; 0 when none runs. |
| `total_bytes()` | The sum of the byte figures; with a shared block cache it counts the whole cache. |

The write-ahead log of the `durability` feature holds no buffer beyond one
record frame per writing thread, so it has no figure.

---

### `ValueSpace`

```rust
#[non_exhaustive]
pub struct ValueSpace { /* private fields */ }
```

Since 1.13. The value files of a store that separates values, from
[`Lsm::value_space`](#lsmvalue_space). `Copy`, compared by value, and `Default`
(all zero). All zero for a store that keeps its values in its runs.

| Method | What it reports |
|---|---|
| `files()` | The live value files. |
| `bytes()` | The bytes of their records. |
| `live_bytes()` | The bytes of the records the runs point to, as the last compaction counted them. The rest, `bytes() - live_bytes()`, is garbage a later compaction rewrites away. A value overwritten or deleted since the last compaction still counts as live until the next one. |

---

### `Error` & `Result`

```rust
pub type Result<T, E = Error> = core::result::Result<T, E>;

#[non_exhaustive]
pub enum Error {
    #[cfg(feature = "std")]
    Io { context: &'static str, source: std::io::Error },
    Corruption { reason: &'static str },
    InvalidInput { reason: &'static str },
    NewerFormat { what: &'static str, version: u64 },
}
```

The domain error type for every fallible operation. It is `#[non_exhaustive]`,
so a `match` over it must include a wildcard arm.

| Variant | Meaning | Caller action |
|---------|---------|---------------|
| `Io` | An underlying I/O operation failed. `context` names what was attempted; the original `io::Error` is the [`source`](https://doc.rust-lang.org/std/error/trait.Error.html#method.source). Only with `std`. | Inspect the OS error kind (disk full, permission denied) via the source. May be retryable. |
| `Corruption` | An on-disk file is not intact: a run (bad magic, implausible length, truncation, checksum mismatch, blocks out of order), the manifest, or (with `durability`) the write-ahead log before its last record. | Not retryable; the bytes on disk are damaged. Nothing was deleted. |
| `InvalidInput` | The caller passed something the format cannot store: a key or value over 1 GiB, keys out of order in a [`RunWriter`](#runwriter), or a batch whose log record would pass 2 GiB (with `durability`). Nothing was written. Also a directory that `open` will not use (see [`Lsm::open`](#lsmopen)). *(since 1.1)* | Fix the input and retry. |
| `NewerFormat` | A file of the store (`what`, such as `"manifest"`) is of a later format `version` than this build reads. Nothing past the file's version line was read, and nothing was changed. *(since 1.13)* Builds from 1.0 to 1.12 report such a store as `Corruption` with the reason "manifest header missing or unrecognised". | Upgrade lsm-db. Do not restore a backup: the store is not damaged. |

`Error` implements `core::error::Error` (the same trait as `std::error::Error`)
and `Display`. With `std` it also implements
[`error_forge::ForgeError`](https://docs.rs/error-forge) — `kind()` returns
`"Io"` / `"Corruption"` / `"InvalidInput"` / `"NewerFormat"`, `caption()` returns
`"lsm storage engine error"`, and `is_fatal()` is `true` only for `Corruption`
— and a bare `std::io::Error` converts into `Error::Io` via `From`, for `?`
ergonomics.

```rust
use lsm_db::Error;
use error_forge::ForgeError;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir().map_err(Error::from)?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"k", b"v")?;

// Errors carry actionable metadata.
fn classify(err: &Error) -> bool {
    err.is_fatal() // true only for corruption
}
# let _ = classify;
# Ok(())
# }
```

---

### `prelude`

```rust
pub mod prelude { /* re-exports */ }
```

Brings the common surface — `Lsm`, `LsmConfig`, `Batch`, `Scan`, `ScanKeys`, `Error`,
`Result` — into scope in one `use`.

```rust
use lsm_db::prelude::*;

fn main() -> Result<()> {
    let dir = tempfile::tempdir().map_err(Error::from)?;
    let db = Lsm::open(dir.path())?;
    db.put(b"k", b"v")?;
    Ok(())
}
```

---

### `format`

```rust
pub mod format { /* RunWriter, RunReader, RunIter, Entry, crc32c, MAX_KEY_LEN, MAX_VALUE_LEN */ }
```

The sorted-run format of
[`docs/SSTABLE_FORMAT.md`](./SSTABLE_FORMAT.md) as an in-memory codec, over
byte buffers instead of files. It is the part of the crate that works without
`std`: `crc32c`, `Entry`, and the limits need nothing; `RunWriter` and
`RunReader` need the `alloc` feature (implied by `std`). A run built with
`RunWriter` is byte-for-byte what the engine writes for the same entries, and
`RunReader` reads the run files the engine writes, so runs can move between a
host and a device in either direction. *(since 1.1)*

#### `RunWriter`

```rust
pub struct RunWriter { /* ... */ }

impl RunWriter {
    pub fn new() -> RunWriter;
    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()>;
    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> Result<()>;
    pub fn entry_count(&self) -> u64;
    pub fn finish(self) -> Vec<u8>;
}
```

Builds a run in memory. Add entries with `put` (a value) and `delete` (a
tombstone) in **strictly ascending** key order, then `finish` for the encoded
run. An out-of-order or duplicate key, or a key or value over the limit, returns
`Error::InvalidInput` and leaves the writer unchanged. `RunWriter` is also
`Default`, `Clone`, and `Debug`.

```rust
use lsm_db::format::{Entry, RunReader, RunWriter};

let mut writer = RunWriter::new();
writer.put(b"apple", b"red")?;
writer.delete(b"banana")?;
assert!(writer.put(b"aardvark", b"x").is_err()); // out of order
let bytes = writer.finish();

let run = RunReader::new(&bytes)?;
assert_eq!(run.get(b"banana")?, Some(Entry::Tombstone));
# Ok::<(), lsm_db::Error>(())
```

#### `RunReader`

```rust
pub struct RunReader<'a> { /* ... */ }

impl<'a> RunReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<RunReader<'a>>;
    pub fn entry_count(&self) -> u64;
    pub fn get(&self, key: &[u8]) -> Result<Option<Entry<'a>>>;
    pub fn iter(&self) -> RunIter<'a, '_>;
}
```

A validated run held in memory. `new` checks the header and footer magic, the
index extent, the index checksum, every index entry (order and block
extents), the footer checksum (runs written since 1.4), and that the footer's
entry count fits the blocks, returning `Error::Corruption` on any failure. `get` reads, verifies,
and scans the one block that could hold the key. `iter` (also `&RunReader:
IntoIterator`) yields `Result<(&'a [u8], Entry<'a>)>` in key order, verifying
each block's checksum as it reaches it, and also checks that keys keep
increasing across blocks and that each block ends with the key the index
records; it yields the first error and then ends. Keys and values borrow from
the buffer; nothing is copied. `entry_count` is the footer's count, checked
by `new` to fit the run's blocks.

```rust
use lsm_db::format::{RunReader, RunWriter};

let mut writer = RunWriter::new();
for i in 0..1_000u32 {
    writer.put(format!("k{i:04}"), i.to_le_bytes())?;
}
let bytes = writer.finish();

let run = RunReader::new(&bytes)?;
assert_eq!(run.entry_count(), 1_000);
assert_eq!(run.iter().filter(|r| r.is_ok()).count(), 1_000);
assert!(run.get(b"k9999")?.is_none());
# Ok::<(), lsm_db::Error>(())
```

#### `Entry`

```rust
pub enum Entry<'a> {
    Value(&'a [u8]),
    Tombstone,
}
```

What a key maps to in one run. A `Tombstone` records a deletion and must shadow
older runs. `value()` returns `Option<&'a [u8]>` and `is_tombstone()` tells the
two apart. `Copy`, `Eq`, `Hash`, and `Debug`.

#### `crc32c`

```rust
pub fn crc32c(data: &[u8]) -> u32
```

The CRC32C (Castagnoli) checksum the format uses, computed in the crate. With
`std` it picks the SSE4.2 or ARMv8 CRC instructions at run time (since 1.2;
before that it ran on the `crc32c` crate). Without `std` it uses those
instructions when the target enables them at compile
time (`-C target-feature=+sse4.2` on x86_64, `+crc` on aarch64), and
slicing-by-8 tables otherwise. Every path returns the same value.

```rust
assert_eq!(lsm_db::format::crc32c(b"123456789"), 0xE306_9283);
```

#### `MAX_KEY_LEN` & `MAX_VALUE_LEN`

```rust
pub const MAX_KEY_LEN: usize = 1 << 30;
pub const MAX_VALUE_LEN: usize = 1 << 30;
```

The longest key and value the format stores (1 GiB each). `Lsm::put`,
`Lsm::delete`, `Lsm::write`, and `RunWriter` reject anything longer with
`Error::InvalidInput`.

---

## Concurrency

`Lsm` is `Send + Sync` and every method takes `&self`, so one engine can be
wrapped in an [`Arc`](https://doc.rust-lang.org/std/sync/struct.Arc.html) and
used from many threads. Reads proceed in parallel with each other; writes are
serialized; [`scan`](#lsmscan) returns a consistent snapshot and never blocks
writers for the duration of iteration. A flush holds the engine's write lock
while it writes the memtable as a run, so every read and write waits for it,
for a time that grows with the memtable's size, and with `durability` every
write holds the lock across its `fsync`. Moving the flush off the lock
(an immutable memtable that reads still consult) is planned. A background
thread compacts runs as they accumulate;
its expensive merge runs with no lock held, taking the engine lock only to swap
the finished run in and write the manifest, so it does not block reads or
writes for the merge. Dropping
the `Lsm` stops and joins that thread, then flushes the buffer (since 1.2.1;
before that a drop discarded unflushed writes in a build without
`durability`). A flush error at drop cannot be reported; call
[`flush`](#lsmflush) first to see it.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use std::sync::Arc;
use std::thread;
use lsm_db::Lsm;

let dir = tempfile::tempdir()?;
let db = Arc::new(Lsm::open(dir.path())?);

let writer = {
    let db = Arc::clone(&db);
    thread::spawn(move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        for i in 0..100u32 {
            db.put(format!("k{i:03}").into_bytes(), b"v")?;
        }
        Ok(())
    })
};
writer.join().expect("writer thread")?;
assert_eq!(db.scan(..)?.count(), 100);
# Ok(())
# }
```

---

## Durability & persistence

Data becomes durable when it is flushed: [`flush`](#lsmflush), or an automatic
flush when the buffer reaches its [capacity](#lsmconfig). A flush writes a new
run to a temporary file, `fsync`s it, atomically renames it into place, and
records it in the manifest — also written atomically. Compaction installs its
merged run the same way. The manifest is the source of truth for the live run
set, so a crash mid-flush or mid-compaction recovers cleanly: on open, temporary
files and run files the manifest does not name are reclaimed as orphans (a whole
run only after every run the manifest names has been read, since 1.13.2). A
flush or compaction makes the manifest's new name durable before it returns or
removes anything: on Unix by syncing the directory, on Windows (since 1.13.1) by
flushing the renamed file. The byte-level format is frozen for 1.x and specified in
[`docs/SSTABLE_FORMAT.md`](./SSTABLE_FORMAT.md).

### Crash-safe writes (`durability` feature)

By default, writes are durable once flushed. Dropping or closing the handle
flushes (since 1.2.1), so a clean exit keeps every write; a write still
buffered when the process is killed or the machine loses power is lost. Enable
the `durability` feature to close that gap:

```toml
[dependencies]
lsm-db = { version = "1.4", features = ["durability"] }
```

With it on, every `put` / `delete` / `write` is appended to a `wal-db`
write-ahead log and `fsync`ed **before** it is acknowledged, and a batch is
logged as one atomic record. On open, the log is replayed into the memtable and
checkpointed to a run, so no acknowledged write is lost across a crash — even one
before the next flush. The log holds only the writes since the last flush; a
flush empties it. The public API is identical either way, so the same code runs
durably or not depending on the feature.

Since 1.4 the log is opened with wal-db's strict policy: a damaged final record
(a write a crash cut short, never acknowledged) is cut, but damage with intact
records after it refuses the open with `Error::Corruption` and leaves the log as
it is, because cutting there would drop acknowledged writes. A single write's
record can be as large as the format allows (two 1 GiB fields); a batch whose
record would pass that is refused with `Error::InvalidInput`.

Cargo unifies features, so a dependency can turn `durability` on or off without
the application's code changing. A build without the feature refuses a
directory whose `wal.log` is not empty (since 1.4); before, it ignored the log,
and the next durable open replayed its old writes over the data written in
between.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
{
    let db = lsm_db::Lsm::open(dir.path())?;
    db.put(b"k", b"v")?;   // logged + fsynced before returning (with `durability`)
    // ...process exits here without an explicit flush...
}
// Reopen: the write is recovered from the log.
let db = lsm_db::Lsm::open(dir.path())?;
assert_eq!(db.get(b"k")?, Some(b"v".to_vec()));
# Ok(())
# }
```

The durable write path is currently serial — each write holds the engine lock
across its `fsync` — so it trades throughput for the guarantee; batched group
commit is a later optimisation.

### What is tested

`tests/crash.rs` runs the engine and its log on the simulated disk of the
[`outage`](https://github.com/jamesgober/outage) crash-test kit and cuts the
power at every point of each workload: flushes, background and explicit
compaction, secure deletion, value separation and value-file rewrites, a rebuilt
manifest, failed writes, syncs, renames, and removals, and a second cut while the
open is recovering. With `durability` every acknowledged write must be there;
without it, every write a `flush`, `compact`, or `close` covered. The disk is a
model with written rules, not a real one, and where a point has many possible
states a sample of them is checked. A normal build does not contain any of it.

### Bloom-filtered reads (`bloom` feature)

A point lookup that misses the memtable has to consult the on-disk runs. Enable
the `bloom` feature to give each run a bloom filter over its keys, so a lookup
skips any run whose filter rejects the key — without reading a single data
block:

```toml
[dependencies]
lsm-db = { version = "1.4", features = ["bloom"] }
```

The win is on negative lookups across many runs: in a benchmark of misses over
16 runs this cut a lookup from ~280 µs to ~3 µs. Filters never produce false
negatives, so skipping a run they reject is always safe; a false positive merely
falls through to a normal, correct lookup. The public API is identical with or
without the feature.

Because the on-disk run format is frozen for the 1.x series, the filter is not
embedded in the run — it lives in a **sidecar** file (`<run>.sst.bloom`) written
when the run is created and loaded when it is reopened. A sidecar is a pure
acceleration hint: if it is missing or unreadable, the run is consulted directly
with identical results.

A sidecar's CRC32C detects damage; it is not authentication, since anyone who
can write the file can compute it. Since 1.4 the decoded filter's shape is
checked too (bit count, word count, and hash count agree and are in range), so a
crafted sidecar cannot make a lookup panic or hash without bound. Since 1.4.1 a
filter must also answer "maybe" for the last key of every block in its run's
index, which a filter built over other keys (or one bloom-lib 1.0 hashed on a
32-bit or big-endian host) almost surely does not; and a sidecar that fails any
check is rebuilt from its run at open, and written again. A filter forged to pass
the index check can still make point reads miss other keys the run holds (scans
are not affected). Keep the database directory writable only by its owner.

```rust
# fn main() -> Result<(), Box<dyn std::error::Error>> {
let dir = tempfile::tempdir()?;
let db = lsm_db::Lsm::open(dir.path())?;
db.put(b"present", b"1")?;
db.flush()?;
// With `bloom`, this miss is answered from the filter, touching no data block.
assert_eq!(db.get(b"absent")?, None);
# Ok(())
# }
```

---

## Feature flags

| Feature | Default | Description |
|---------|---------|-------------|
| `std` | yes | Standard library. The engine requires it. Implies `alloc`; adds `Error::Io`, the `error-forge` integration, and run-time CRC32C hardware detection. |
| `alloc` | via `std` | Heap allocation without `std`: [`RunWriter`](#runwriter) and [`RunReader`](#runreader). *(since 1.1)* |
| `durability` | no | Crash-safe writes via a `wal-db` write-ahead log. Implies `std`. See [above](#crash-safe-writes-durability-feature). |
| `bloom` | no | Per-run bloom filters that skip runs on point reads. Implies `std`. See [above](#bloom-filtered-reads-bloom-feature). |

All features are additive: enabling one never removes functionality.

---

## `no_std`

With `default-features = false` the crate builds on bare-metal targets (CI
builds `thumbv7em-none-eabihf`, `riscv32imac-unknown-none-elf`, and
`aarch64-unknown-none`). The engine needs a filesystem and stays behind `std`;
the [`format`](#format) codec does not.

```toml
[dependencies]
# Run codec, needs a global allocator.
lsm-db = { version = "1.4", default-features = false, features = ["alloc"] }
# Or only crc32c, Entry, the limits, and Error, with no allocator at all.
lsm-db = { version = "1.4", default-features = false }
```

The checksum is part of the format, so it is identical in every build. Without
`std` there is no run-time CPU detection, so build with the target feature to
get the hardware path:

```sh
RUSTFLAGS="-C target-feature=+crc" cargo build --target aarch64-unknown-none --no-default-features --features alloc
```

`unsafe` is forbidden in every build except a `no_std` one whose target enables
the CRC instructions, which calls those intrinsics in four one-line blocks in
`src/crc.rs`. Their only requirement is CPU support for the instruction, which
the compile-time target feature guarantees.

---

<sub>Copyright &copy; 2026 <strong>James Gober</strong>. All rights reserved.</sub>
