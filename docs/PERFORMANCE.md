<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br><b>lsm-db</b><br>
    <sub><sup>PERFORMANCE</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./API.md" title="API Reference"><b>API</b></a>
        <span>&nbsp;│&nbsp;</span>
        <span>PERFORMANCE</span>
    </sup>
</div>
<br>

> Honest, reproducible numbers. Every figure here comes from a `criterion`
> benchmark in [`benches/`](../benches); run `cargo bench` to reproduce them on
> your own hardware. These are micro-benchmarks — they characterise specific
> operations, not a full application — and absolute numbers vary by machine.
>
> **These are the locked benchmark baselines for the 1.0 line** (confirmed at the
> `0.9.0` beta). The engine's hot paths are unchanged since the block cache
> landed in `0.6`; a regression beyond 5% on any tracked metric blocks a release.

## Reproducing

```sh
cargo bench --bench lsm_bench                          # lsm-db hot paths
cargo bench --bench lsm_bench --features bloom         # with bloom filters
cargo bench --bench comparison                         # vs sled and redb
cargo bench --bench crc                                # CRC32C, std build
cargo bench --bench value_separation                   # value separation A/B
cargo bench --bench key_reads                          # reads of keys alone
cargo bench --bench crc --no-default-features --features alloc   # no_std table path
RUSTFLAGS="-C target-feature=+sse4.2" cargo bench --bench crc --no-default-features --features alloc
```

The numbers below were taken on Windows 11 (x86_64), Rust stable, release
profile, over a 10,000-key working set with 8-byte keys and a ~40-byte value.
They will differ on your hardware; the **ratios** are the durable signal.

---

## What these numbers do not show

A 10,000-key working set never compacts and its flushes are small, so none of
the figures here measure the costs that grow with a store:

- **Compaction rewrites the whole store.** Each compaction merges every run
  into one. For S bytes of data, a memtable of M bytes, and a trigger of T
  runs, the bytes written per byte stored come to about S / (2(T - 1)M): about
  40 at 1 GiB and about 400 at 10 GiB with the defaults (an estimate from the
  policy, not a measurement). A compaction also needs free space equal to the
  store's size. A size-tiered policy, then a leveled one, are planned.
- **A flush blocks reads.** A flush holds the engine's write lock while it
  writes the memtable, so reads and writes wait for it, for a time that grows
  with the memtable's size. With `durability`, every write holds the lock
  across its `fsync`. Moving the flush off the lock is planned.
- **A scan holds its whole range in memory** before it returns. Since 1.5,
  `scan_limit(range, n)` holds at most `n` pairs and reads only the blocks they
  come from: 10 pairs of a 1,000,000-key store take about 8 µs, against about
  240 ms for `scan` of the whole store (`benches/scan_range.rs`).

---

## Reads of keys alone

Since 1.14, `contains` answers whether a key has a value and `scan_keys` lists a
range's keys. Neither reads a value file. `benches/key_reads.rs` runs each next to
the call it replaces, on the same store, in one process:

- 100,000 keys with 64 B values, 2,000 with 16 KiB, and 400 with 256 KiB, each store
  compacted to one run; separated values use a threshold of 8 KiB;
- `get` and `contains` over the same 1,000 lookups, `scan` and `scan_keys` over the
  same ranges of 200 keys;
- nine batches of each call, alternating. A figure is the mean of a batch, and the
  table has the median batch with the lowest and highest beside it.

Taken on GitHub's `ubuntu-latest` runner, Rust stable, 2026-12-16. The files are in
the operating system's cache, so a value read from a disk costs more than here.

| values | with the value | key alone | ratio |
|---|---|---|---|
| 64 B, in runs: `get`, `contains` | 0.51 us (0.51 to 0.64) | 0.48 us (0.48 to 0.49) | 1.1x |
| 64 B, in runs: `scan`, `scan_keys` | 42.15 us (41.47 to 43.30) | 30.20 us (29.33 to 31.17) | 1.4x |
| 16 KiB, in runs: `get`, `contains` | 3.36 us (2.79 to 4.86) | 3.08 us (2.38 to 4.72) | 1.1x |
| 16 KiB, in runs: `scan`, `scan_keys` | 926.59 us (915.13 to 950.37) | 760.10 us (745.84 to 762.73) | 1.2x |
| 16 KiB, separated: `get`, `contains` | 3.65 us (3.57 to 3.88) | 0.34 us (0.33 to 0.37) | 10.6x |
| 16 KiB, separated: `scan`, `scan_keys` | 714.16 us (708.32 to 728.71) | 27.06 us (26.91 to 46.56) | 26.4x |
| 256 KiB, in runs: `get`, `contains` | 41.17 us (40.49 to 45.01) | 33.84 us (33.56 to 38.16) | 1.2x |
| 256 KiB, in runs: `scan`, `scan_keys` | 34318.08 us (33770.16 to 34564.58) | 6852.50 us (6774.31 to 6907.81) | 5.0x |
| 256 KiB, separated: `get`, `contains` | 41.19 us (40.95 to 41.87) | 0.30 us (0.29 to 0.30) | 139.4x |
| 256 KiB, separated: `scan`, `scan_keys` | 33972.80 us (33889.91 to 34480.84) | 28.08 us (27.34 to 31.06) | 1209.7x |

What the numbers show:

- **Separated values are where the gain is.** The cost of a key no longer depends on
  how large its value is.
- **A value kept in a run still costs its block.** The block is read and checked to
  reach the key, so `contains` gains little there, and `scan_keys` gains the copies
  and the memory that `scan` spends on the values.

---

## Value separation

Since 1.13, `LsmConfig::value_separation(min_bytes)` keeps values of at least
`min_bytes` in value files, and compaction moves only pointers to them.
`benches/value_separation.rs` runs the same writes against a store that keeps
its values in its runs (every build before 1.13) and one that separates values
of 8 KiB and up (what nex-db sets), alternating in one process, three times
each:

- 120 large keys of 267 KiB, written once, then 300 overwrites of random large
  keys, each among 20 writes of random small keys (200 bytes);
- the update phase ends with `Lsm::compact` in both stores, so the writes of
  any compaction under way are counted;
- write amplification is the bytes the process wrote to disk during the update
  phase (the OS's I/O counters: `GetProcessIoCounters` here, `/proc/self/io`
  on Linux) over the bytes of the keys and values put; it counts runs, value
  files, filter sidecars, and manifests;
- point reads, 2,000 of large values and 2,000 of small ones, from the
  compacted store;
- default settings otherwise: 4 MiB write buffer, compaction at 4 runs, 8 MiB
  block cache, value files rewritten at 50% garbage.

Taken on Windows 11 (x86_64), Rust stable, release profile, 2026-12-12, on a
machine running other builds at the same time; the range beside each median
is the lowest and highest of the three repeats.

**1. a flush after each save, 5,000 small keys**

| median of 3 (range) | values in runs | separated at 8 KiB | before / after |
|---|---|---|---|
| write amplification | 21.78 x (21.37 to 21.78) | 3.26 x (3.21 to 3.30) | 6.67x |
| disk MiB per 267 KiB save | 5.77 MiB (5.66 to 5.77) | 0.86 MiB (0.85 to 0.87) | 6.67x |
| update phase time (with the compaction) | 9.40 s (9.29 to 9.48) | 12.99 s (12.52 to 32.70) | 0.72x |
| large read p50 | 48.70 us (40.50 to 55.70) | 20.80 us (19.90 to 23.50) | 2.34x |
| large read p99 | 161.90 us (161.30 to 213.70) | 112.60 us (86.50 to 565.50) | 1.44x |
| small read p50 | 0.40 us (0.40 to 0.50) | 0.30 us (0.30 to 0.40) | 1.33x |
| small read p99 | 12.30 us (10.10 to 17.30) | 10.60 us (10.60 to 12.00) | 1.16x |
| space at the end of the updates | 34.75 MiB (34.22 to 35.01) | 34.24 MiB (34.24 to 34.50) | 1.01x |
| space after compact | 32.36 MiB (32.36 to 32.36) | 32.37 MiB (32.37 to 32.63) | 1.00x |

live data: 32.3 MiB

**2. a flush after each save, 50,000 small keys**

| median of 3 (range) | values in runs | separated at 8 KiB | before / after |
|---|---|---|---|
| write amplification | 20.02 x (17.91 to 20.02) | 10.60 x (10.03 to 11.01) | 1.89x |
| disk MiB per 267 KiB save | 5.30 MiB (4.74 to 5.30) | 2.81 MiB (2.66 to 2.92) | 1.89x |
| update phase time (with the compaction) | 9.53 s (9.34 to 13.53) | 12.88 s (10.82 to 18.05) | 0.74x |
| large read p50 | 40.90 us (38.30 to 80.80) | 23.00 us (18.10 to 23.90) | 1.78x |
| large read p99 | 101.20 us (96.90 to 748.00) | 66.60 us (65.50 to 260.10) | 1.52x |
| small read p50 | 5.10 us (5.00 to 6.90) | 5.90 us (4.00 to 7.90) | 0.86x |
| small read p99 | 22.30 us (21.20 to 34.00) | 33.40 us (19.70 to 46.50) | 0.67x |
| space at the end of the updates | 46.74 MiB (45.15 to 87.90) | 43.56 MiB (43.56 to 54.50) | 1.07x |
| space after compact | 41.96 MiB (41.96 to 41.96) | 41.97 MiB (41.97 to 42.23) | 1.00x |

live data: 41.4 MiB

**3. saves buffered, 50,000 small keys**

| median of 3 (range) | values in runs | separated at 8 KiB | before / after |
|---|---|---|---|
| write amplification | 3.05 x (3.05 to 3.05) | 2.20 x (2.16 to 2.51) | 1.38x |
| disk MiB per 267 KiB save | 0.81 MiB (0.81 to 0.81) | 0.58 MiB (0.57 to 0.66) | 1.38x |
| update phase time (with the compaction) | 1.09 s (1.06 to 1.15) | 1.56 s (1.24 to 2.20) | 0.70x |
| large read p50 | 44.20 us (42.10 to 46.30) | 35.20 us (29.00 to 35.80) | 1.26x |
| large read p99 | 142.70 us (101.30 to 170.10) | 92.80 us (85.90 to 103.00) | 1.54x |
| small read p50 | 4.80 us (4.20 to 5.20) | 5.00 us (4.90 to 5.10) | 0.96x |
| small read p99 | 24.20 us (19.40 to 29.50) | 26.60 us (22.50 to 27.80) | 0.91x |
| space at the end of the updates | 78.05 MiB (78.05 to 82.29) | 69.43 MiB (67.45 to 86.11) | 1.12x |
| space after compact | 41.96 MiB (41.96 to 41.96) | 50.83 MiB (48.22 to 52.14) | 0.83x |

live data: 41.4 MiB

What the numbers show:

- **Large values most of the data (1, nex-db's case).** Each 267 KiB save
  cost 5.77 MiB of disk writes with the values in the runs and 0.86 MiB
  separated, 6.7 times less. The 0.86 MiB is the value itself plus the small
  values and pointers compaction still rewrites, the value files rewritten as
  they fill with garbage, and manifests. This store holds 32 MiB. With the
  values in the runs the cost per save grows with the store, which is how
  nex-db reached 42 to 66 MB per save; a separated value is written once
  whatever the store's size.
- **Small values a quarter of the data (2).** 1.9 times less, 5.30 MiB to
  2.81 MiB per save. The 10 MiB of small values are still rewritten by every
  compaction.
- **Saves buffered (3).** 1.4 times less, 3.05x to 2.20x. With few flushes
  there are few compactions, so there was less to save.
- **Reads.** Large values read in 21 to 35 µs at the median separated, against
  41 to 49 µs in a run, though a separated value costs one more read: the run
  holding the pointers is small, so its blocks stay in the block cache, and
  the value is one read of its record. Small reads differ by under 1 µs at
  the median; at p99 the separated store was slower in 2 and 3 (33 against
  22 µs, 27 against 24 µs), within the spread of the repeats.
- **Space.** After `compact` the separated store was the same size where every
  overwrite emptied a whole value file (1 and 2), and 1.2 times larger with
  buffered saves (3), whose value files hold several values each: a file
  under the bound (half garbage) is kept as it is. The bound caps it at 2
  times.
- **Time.** The update phase took 1.35 to 1.43 times longer separated, in all
  three scenarios. Two costs are in it, not measured apart: each flush that
  separates a value syncs one more file (the value file) before its run, and
  the closing `compact` runs a second merge when the first finds value files
  past the bound, to rewrite them before it returns.

Every compaction still merges every run, so the small values are rewritten as
before; separation takes only the large ones out of that. A size-tiered
compaction policy, still planned, is what lowers the rest.

Reproduce: `cargo bench --bench value_separation` (`LSM_AB_LARGE`,
`LSM_AB_UPDATES`, and `LSM_AB_REPEATS` set the sizes).

---

## Bloom filters cut negative lookups

A point lookup that misses must consult each on-disk run. A per-run bloom filter
(the [`bloom`](./API.md#bloom-filtered-reads-bloom-feature) feature) lets a miss
skip a run with no data-block read. Over a key absent from 16 runs, **with the
block cache disabled** to isolate the filter's effect:

| | negative lookup | speedup |
|---|---|---|
| without `bloom` | ~280 µs | — |
| with `bloom` | ~3 µs | **~90×** |

A CI-enforced test additionally asserts that such a lookup reads **zero** data
blocks. (With the block cache on — the default — repeat negative lookups are
already fast because their candidate blocks are cached; the filter's full value
shows on cold lookups and working sets larger than the cache.)

---

## The block cache cuts repeat reads

The block cache (on by default, 8 MiB) keeps decoded run blocks so a repeat point
lookup over a hot working set does no I/O, checksum, or parse. A CI-enforced test
asserts that a repeat lookup of the same key reads **zero** data blocks, while a
lookup with the cache disabled reads one. The cache is shared across runs and
uses sharded CLOCK eviction.

Since 1.6 a lookup that misses the cache searches the block it read in place
and copies out only the record found; the block is decoded into the cache on
its second miss within a window of recent misses. On 1,000,000 keys read in a
stride (several times the default cache), a lookup takes about 3.5 µs against
10 to 16 µs before, and about 3.3 µs against 8.2 µs with the cache off
(`benches/lsm_bench.rs`: `get_rotating_1m`, `get_uncached_100k`). A hit is
unchanged at about 0.2 µs. The CI test now asserts zero block reads on the
third lookup of a key.

---

## Versus `sled` and `redb`

A fair-shape comparison — identical keys, values, and counts — against two mature
pure-Rust embedded key-value stores. Each engine makes different durability and
structural tradeoffs, so this is a characterisation, not a verdict.

| Operation | `lsm-db` | `sled` 0.34 | `redb` 2.6 |
|-----------|---------:|------------:|-----------:|
| Point read (hit) | **125 ns** | 215 ns | 156 ns |
| Bulk insert (10k) | **11.0 ms** | 24.9 ms | 22.9 ms |
| Full scan (10k) | 1.80 ms | 1.61 ms | **0.39 ms** |

Reading the table honestly:

- **Point reads:** `lsm-db` is fastest. The lookup hits the in-memory block index,
  serves the block from cache, and (with `bloom`) skips runs that cannot hold the
  key.
- **Bulk insert:** `lsm-db` is roughly 2× faster. Writes land in the sorted
  memtable and flush as one sequential run — the LSM write path's whole point —
  versus the B-tree page updates `sled` and `redb` perform.
- **Full scan:** `redb` is markedly faster, and `lsm-db` is currently the
  slowest. `lsm-db`'s `scan` materialises a consistent snapshot of the range into
  a `Vec` before returning; `redb` streams its B-tree in place. Lazy,
  non-materialising scan streaming is the optimisation that closes this gap and
  is tracked for a future release — the snapshot semantics it provides will not
  change.

The takeaway matches the design: an LSM tree is built for write-heavy and
point-read workloads, which is exactly where `lsm-db` leads; ordered range scans
are a B-tree's home turf.

---

## CRC32C in every build

Every data block, index block, footer (since 1.4) and bloom sidecar carries a
CRC32C, so the checksum runs on every block read and write. Since 1.2 every
build computes it in `src/crc.rs`: a `std` build asks the CPU at run time and
uses the SSE4.2 or ARMv8 CRC instructions when present (before 1.2 it ran on
the `crc32c` crate). A `no_std` build has no run-time CPU detection, so it uses
the instructions when the target enables them at compile time and
slicing-by-8 tables otherwise. From `benches/crc.rs`, measured at 1.1 for the
`no_std` paths:

| Build | 64 B | 4 KiB | 64 KiB |
|-------|------|-------|--------|
| `no_std`, `-C target-feature=+sse4.2` | 39 GiB/s | 38.7 GiB/s | 36.5 GiB/s |
| `no_std`, table | 3.1 GiB/s | 2.6 GiB/s | 2.5 GiB/s |

The hardware path runs three independent CRC streams to hide the
instruction's latency, the same scheme as the `crc32c` crate, and matches that
crate's throughput when both are built with the target feature. All paths
produce identical checksums; the tests check them against the `crc32c` crate
and the published check values.

---

<sub>Copyright &copy; 2026 <strong>James Gober</strong>. All rights reserved.</sub>
