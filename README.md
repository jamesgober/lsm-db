<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>lsm-db</b>
    <br>
    <sub><sup>LSM-TREE STORAGE ENGINE</sup></sub>
</h1>

<div align="center">
    <a href="https://crates.io/crates/lsm-db"><img alt="Crates.io" src="https://img.shields.io/crates/v/lsm-db"></a>
    <a href="https://crates.io/crates/lsm-db" alt="Download lsm-db"><img alt="Crates.io Downloads" src="https://img.shields.io/crates/d/lsm-db?color=%230099ff"></a>
    <a href="https://docs.rs/lsm-db" title="lsm-db Documentation"><img alt="docs.rs" src="https://docs.rs/lsm-db/badge.svg"></a>
    <a href="https://github.com/jamesgober/lsm-db/actions"><img alt="GitHub CI" src="https://github.com/jamesgober/lsm-db/actions/workflows/ci.yml/badge.svg"></a>
    <a href="#license"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg"></a>
    <a href="https://github.com/rust-lang/rfcs/blob/master/text/2495-min-rust-version.md" title="MSRV"><img alt="MSRV" src="https://img.shields.io/badge/MSRV-1.85%2B-blue"></a>
</div>

<br>

<div align="left">
    <p>
        <strong>lsm-db</strong> is a <b>log-structured merge-tree</b> storage engine: the write path that powers RocksDB, LevelDB, Cassandra, and ScyllaDB, packaged as a Rust library. Writes go to an in-memory memtable (logged to a write-ahead log first with the <code>durability</code> feature); when the memtable fills it is flushed to an immutable sorted run on disk; a background compaction merges the runs into one when they reach a configured count, to keep reads fast and space bounded.
    </p>
    <p>
        It is built from the portfolio's own primitives rather than re-deriving them: durability comes from <code>wal-db</code> and point-read filtering from <code>bloom-lib</code>. That keeps the engine small and lets each primitive be audited and benchmarked once.
    </p>
    <p>
        The common case is <code>open</code> / <code>put</code> / <code>get</code> / <code>scan</code>. The write-buffer size, the run count that triggers a compaction, and the block-cache size live behind a builder.
    </p>
    <br>
    <hr>
    <p>
        <strong>MSRV is 1.85+</strong> (Rust 2024 edition). Durable writes via wal-db. Background compaction. Bloom-filtered reads.
    </p>
    <blockquote>
        <strong>Status: 1.16 &mdash; stable.</strong> The public API is frozen until 2.0, and the on-disk run format is frozen for the 1.x series (since <code>0.3.0</code>; see <a href="./docs/SSTABLE_FORMAT.md"><code>docs/SSTABLE_FORMAT.md</code></a>). Crash-safe writes (<code>durability</code>) and bloom-filtered reads (<code>bloom</code>) ship as opt-in features, and the run format builds without <code>std</code>. See <a href="./CHANGELOG.md"><code>CHANGELOG.md</code></a> for detail.
    </blockquote>
</div>

<hr>
<br>

<h2>What it does</h2>

- **Memtable** &mdash; in-memory sorted write buffer; flushes to an immutable sorted run when full
- **Multiple sorted runs** &mdash; each flush appends a run; reads merge across all of them, newest first
- **Background compaction** &mdash; a dedicated thread merges every run into one when they reach the configured count, to bound read amplification, concurrent with reads and writes (see [Compaction](#compaction) for its cost)
- **Frozen on-disk format** &mdash; block-structured runs with per-block CRC32C integrity; specified in [`docs/SSTABLE_FORMAT.md`](./docs/SSTABLE_FORMAT.md)
- **Crash recovery** &mdash; a manifest records the live runs; a crash mid-flush or mid-compaction recovers to a consistent state, and a lost manifest can be rebuilt from the runs (`Lsm::rebuild_manifest`)
- **One handle per directory** &mdash; a `LOCK` file is held while the store is open, so a second open, in the same process or another, is refused
- **Tombstone deletes** &mdash; deletes mask older values and resolve away during compaction
- **Value separation** &mdash; opt-in per store (since 1.13): large values go to value files at the flush and compaction moves only pointers to them, so a large value is written once instead of at every compaction (see [Value separation](#value-separation))
- **Range scans** &mdash; merge the buffer and every run into one sorted stream
- **Grouped writes** &mdash; apply a batch atomically with respect to concurrent readers
- **Crash-safe writes** &mdash; under the `durability` feature, every write hits a `wal-db` log before acknowledgment and is replayed on open (no acknowledged write lost across a crash)
- **Bloom-filtered reads** &mdash; under the `bloom` feature, a per-run filter lets a point read skip any run that can't contain the key (negative lookups read no data blocks)
- **Block cache** &mdash; a shared cache of decoded run blocks; a repeat point read over a hot working set does no I/O, checksum, or parse
- **Shared, thread-safe handle** &mdash; one engine, many threads, behind an `Arc`
- **`no_std` run codec** &mdash; `format::RunWriter` / `format::RunReader` write and read the same run bytes in memory, on bare-metal targets too (see [`no_std`](#no_std))


<br>

## Installation

```toml
[dependencies]
lsm-db = "1.16"

# Crash-safe writes (write-ahead log) and/or bloom-filtered point reads:
lsm-db = { version = "1.16", features = ["durability", "bloom"] }
```

### `no_std`

The engine needs a filesystem, so it stays behind the default `std` feature. With `default-features = false` the crate builds on bare-metal targets and provides the run format as an in-memory codec: `format::RunWriter` and `format::RunReader` with the `alloc` feature, and `format::crc32c` and the error type without it. A run built on a device reads on a host and the other way round.

```toml
lsm-db = { version = "1.16", default-features = false, features = ["alloc"] }
```

CRC32C is computed identically in every build. Without `std` it uses the SSE4.2 or ARMv8 CRC instructions when the target enables them at compile time (`-C target-feature=+sse4.2` / `+crc`) and a slicing-by-8 table otherwise. See [`docs/API.md`](./docs/API.md#no_std).

<br>

## Quick Start

```rust
use lsm_db::Lsm;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Open (or create) a database backed by a directory.
    let db = Lsm::open("my-db")?;

    // Keys and values are arbitrary bytes.
    db.put(b"user:1", b"alice")?;
    db.put(b"user:2", b"bob")?;

    // Point reads return owned values.
    assert_eq!(db.get(b"user:1")?, Some(b"alice".to_vec()));

    // Deletes mask the key.
    db.delete(b"user:1")?;
    assert_eq!(db.get(b"user:1")?, None);

    // Range scans walk keys in sorted order.
    db.put(b"user:1", b"alice")?;
    for (key, value) in db.scan(b"user:".to_vec()..b"user;".to_vec())? {
        println!("{} = {}", String::from_utf8_lossy(&key), String::from_utf8_lossy(&value));
    }

    // Every key with a prefix.
    let users: Vec<_> = db.scan_prefix(b"user:")?.collect();
    assert_eq!(users.len(), 2);

    // Flush and stop. Dropping `db` does the same, so a clean exit keeps
    // every write; `close` is where a disk error is reported.
    db.close()?;
    Ok(())
}
```

Tuning lives behind [`LsmConfig`](./docs/API.md#lsmconfig); grouped writes behind [`Batch`](./docs/API.md#batch). See [`docs/API.md`](./docs/API.md) for the full reference and the [`examples/`](./examples) directory for runnable programs.

<br>

## Status

This is <code>v1.16.0</code>. The **public API is frozen until 2.0** and the on-disk format is **frozen for the 1.x series**; 1.1 added real <code>no_std</code> support through the <code>format</code> run codec, and 1.2 brings no third-party crate into a default build; 1.3 makes a range scan cost its range; 1.4 locks the directory, checks the run footer, refuses a damaged log or a lost manifest instead of losing data, and reports failed compactions; 1.5 adds <code>scan_limit</code>, a scan whose cost follows the number of pairs it returns; 1.6 searches a block read for a point lookup where it lies; 1.7 reports what the engine holds in memory (<code>Lsm::memory</code>); 1.8 copies the write buffer's keys and values into large chunks instead of two allocations per record; 1.9 reads the first block a scan needs from each run through the block cache; 1.10 lets several engines share one block cache (<code>BlockCache</code>) and changes the write buffer's capacity at run time; 1.11 can hold the runs' block indexes in the block cache in partitions (<code>LsmConfig::cache_index</code>), so the cache's capacity bounds them; 1.12 can overwrite every file it removes with zeros before unlinking it (<code>LsmConfig::secure_delete</code>) and merges every run on demand (<code>Lsm::compact</code>); 1.13 can keep large values in value files that compaction does not rewrite (<code>LsmConfig::value_separation</code>), opt-in per store; 1.13.1 fixes what a power loss could do to a store, found with the power cut at every point on a simulated disk, and 1.13.2 never removes a run that may be the only good copy of the data; 1.14 reads keys without their values (<code>Lsm::contains</code>, <code>Lsm::scan_keys</code>, <code>Lsm::scan_keys_limit</code>); 1.15 can pace background compaction (<code>LsmConfig::compaction_rate</code>). 1.16 opens a store whose manifest was being replaced during a power cut on Windows, and lets go of the directory lock as soon as the handle is dropped. The engine is soak-tested single- and multi-threaded: multiple on-disk runs, background compaction, crash recovery, crash-safe writes (<code>durability</code>), bloom-filtered point reads (<code>bloom</code>), and a block cache, behind the Tier-1 API (<code>open</code>/<code>put</code>/<code>get</code>/<code>delete</code>/<code>scan</code>). Corrupted and hostile run files, logs, manifests, and sidecars are checked by the adversarial tests; the threat model is a file damaged on disk or written by someone else, and it assumes the directory itself is writable only by its owner. See <a href="./docs/API.md"><code>docs/API.md</code></a> and <a href="./docs/PERFORMANCE.md"><code>docs/PERFORMANCE.md</code></a>.

### Compaction

Compaction merges **every** live run into one, each time the run count reaches the trigger (4 by default). There are no levels and no size tiers yet. With a memtable of M bytes and a trigger of T runs, each compaction rewrites the whole store, so for S bytes of data the bytes written per byte stored grow with S, at about S / (2(T - 1)M): about 40 for 1 GiB at the defaults and about 400 for 10 GiB (an estimate from the policy, not a measurement). A compaction also needs free space equal to the store's size. A size-tiered policy, and later a leveled one, are planned. Raising `memtable_capacity` and `compaction_trigger` lowers the cost, at the price of more memory and more runs for a read to visit. Value separation (below) takes large values out of that cost. Since 1.15, `LsmConfig::compaction_rate(bytes_per_sec)` spreads a compaction's writes over time, for a process whose other writes and syncs share the disk; it gives way while the store has twice the trigger in runs or more, and when a caller waits on the compaction (see [`docs/API.md`](./docs/API.md#paced-compaction)).

### Value separation

Since 1.13, `LsmConfig::value_separation(min_bytes)` keeps each value of at least `min_bytes` in a value file, with a 20-byte pointer in the run. A compaction moves the pointer and leaves the value where it is, so a large value is written once at its flush instead of at every compaction. A value file is rewritten once half its bytes are garbage (`value_file_rewrite` sets the share), so separated values take at most about twice their live size on disk. Reading a separated value costs one more read. Measured figures are in [`docs/PERFORMANCE.md`](./docs/PERFORMANCE.md#value-separation).

```rust
use lsm_db::{Lsm, LsmConfig};

let db = Lsm::open_with(dir, LsmConfig::new().value_separation(8 * 1024))?;
```

Opting in is one way: the store's manifest becomes version 2 and stays so. A store that does not opt in is written byte for byte as 1.12 writes it.

**If an older build refuses your store:** lsm-db 1.12 and older report a store that has opted in as `Error::Corruption` with the reason "manifest header missing or unrecognised". The store is not damaged, and those builds change nothing in it. The fix is to upgrade lsm-db to 1.13 or later, not to restore a backup. From 1.13 on, a store of a later format than the build reads is reported as `Error::NewerFormat`.

<hr>
<br>

## Where It Fits

`lsm-db` is a storage engine. It builds on:

- [`wal-db`](https://github.com/jamesgober/wal-db) &mdash; memtable durability and crash recovery
- [`bloom-lib`](https://github.com/jamesgober/bloom-lib) &mdash; SSTable point-read filtering

It stays foreign-compatible: usable standalone as an embedded key-value store.

<br>

## Cross-Platform Support

**Tier 1 Support:**
- Linux (x86_64, aarch64)
- macOS (x86_64, Apple Silicon)
- Windows (x86_64)

Behavior is verified on each target by the CI matrix.

<br>

## Contributing

Before opening a PR, `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo test --all-features` must be clean. Hot-path changes require a `criterion` benchmark; correctness-critical paths require property and/or `loom` tests.


<br>

<div id="license">
    <h2>License</h2>
    <p>Licensed under either of</p>
    <ul>
        <li><b>Apache License, Version 2.0</b> &mdash; see <a href="./LICENSE-APACHE">LICENSE-APACHE</a></li>
        <li><b>MIT License</b> &mdash; see <a href="./LICENSE-MIT">LICENSE-MIT</a></li>
    </ul>
    <p>at your option.</p>
</div>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>JAMES GOBER.</strong></sup>
</div>
