//! Criterion benchmarks for the hot paths: point write, point read (hit and
//! miss), full scan, and flush. Run with `cargo bench`; baselines are tracked
//! over time so a regression beyond the project threshold blocks a merge.

use std::hint::black_box;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use lsm_db::{Lsm, LsmConfig};

/// Build a database pre-loaded with `n` flushed keys, returning the temp dir
/// (kept alive) and the engine.
fn loaded(n: u32) -> (tempfile::TempDir, Lsm) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Lsm::open_with(dir.path(), LsmConfig::new().memtable_capacity(1 << 20)).expect("open");
    for i in 0..n {
        db.put(key(i), b"value-payload-of-modest-size")
            .expect("put");
    }
    db.flush().expect("flush");
    (dir, db)
}

#[inline]
fn key(i: u32) -> [u8; 8] {
    let mut k = *b"key00000";
    let digits = i.to_le_bytes();
    k[4..8].copy_from_slice(&digits);
    k
}

fn bench_put(c: &mut Criterion) {
    c.bench_function("put_into_memtable", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir().expect("tempdir");
                // Large buffer so the timed put never triggers a flush.
                let db = Lsm::open_with(dir.path(), LsmConfig::new().memtable_capacity(1 << 30))
                    .expect("open");
                (dir, db, 0u32)
            },
            |(dir, db, mut i)| {
                i = i.wrapping_add(1);
                db.put(key(black_box(i)), black_box(b"value")).expect("put");
                (dir, db, i)
            },
            BatchSize::SmallInput,
        );
    });
}

fn bench_get_hit(c: &mut Criterion) {
    let (_dir, db) = loaded(10_000);
    c.bench_function("get_hit_from_run", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 1) % 10_000;
            black_box(db.get(black_box(key(i))).expect("get"));
        });
    });
}

fn bench_get_miss(c: &mut Criterion) {
    let (_dir, db) = loaded(10_000);
    c.bench_function("get_miss_from_run", |b| {
        b.iter(|| {
            black_box(db.get(black_box(b"absent-key-not-present")).expect("get"));
        });
    });
}

fn bench_scan(c: &mut Criterion) {
    let (_dir, db) = loaded(10_000);
    c.bench_function("scan_full_10k", |b| {
        b.iter(|| {
            let n = db.scan(black_box(..)).expect("scan").count();
            black_box(n);
        });
    });
}

/// Negative lookups across many runs. This is where bloom filters pay off:
/// without the `bloom` feature each run costs a candidate-block read; with it,
/// every run is skipped. Run `cargo bench --bench lsm_bench negative_lookup`
/// with and without `--features bloom` to see the difference.
fn bench_negative_lookup_many_runs(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("tempdir");
    // A high trigger keeps the flushed runs separate so the lookup must consult
    // all of them (absent the filter).
    let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(64)).expect("open");
    for run in 0..16u32 {
        for i in 0..2_000u32 {
            // Even keys present in every run; odd keys never present.
            db.put(key(i * 2), b"v").expect("put");
        }
        let _ = run;
        db.flush().expect("flush");
    }
    c.bench_function("negative_lookup_16_runs", |b| {
        let mut i = 1u32;
        b.iter(|| {
            i = (i + 2) % 4_000; // odd keys: always absent
            black_box(db.get(black_box(key(i))).expect("get"));
        });
    });
}

/// Flush a memtable of 10,000 entries (about 360 KiB of keys and values) to
/// a new run in an empty store: the run write, its `fsync`, the directory
/// sync, and the manifest install.
fn bench_flush(c: &mut Criterion) {
    c.bench_function("flush_10k_entries", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir().expect("tempdir");
                let db = Lsm::open_with(
                    dir.path(),
                    LsmConfig::new()
                        .memtable_capacity(1 << 30)
                        .compaction_trigger(usize::MAX),
                )
                .expect("open");
                for i in 0..10_000u32 {
                    db.put(key(i), b"value-payload-of-modest-size")
                        .expect("put");
                }
                (dir, db)
            },
            |(dir, db)| {
                db.flush().expect("flush");
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
}

/// One run of `n` keys written in batches and flushed once.
fn one_run(n: u32, config: LsmConfig) -> (tempfile::TempDir, Lsm) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Lsm::open_with(dir.path(), config.memtable_capacity(1 << 30)).expect("open");
    let mut i = 0;
    while i < n {
        let mut batch = lsm_db::Batch::new();
        for k in i..(i + 10_000).min(n) {
            batch.put(key(k), b"value-payload-of-modest-size");
        }
        db.write(batch).expect("write");
        i += 10_000;
    }
    db.flush().expect("flush");
    (dir, db)
}

/// Point reads that each read their block from the file: no block cache.
fn bench_get_uncached(c: &mut Criterion) {
    let n = 100_000;
    let (_dir, db) = one_run(n, LsmConfig::new().block_cache_capacity(0));
    c.bench_function("get_uncached_100k", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 7_919) % n;
            black_box(db.get(black_box(key(i))).expect("get"));
        });
    });
}

/// Point reads over 1,000,000 keys in a stride, with the default block
/// cache: the store is several times the cache, so most reads miss it.
fn bench_get_rotating(c: &mut Criterion) {
    let n = 1_000_000;
    let (_dir, db) = one_run(n, LsmConfig::new());
    c.bench_function("get_rotating_1m", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 7_919) % n;
            black_box(db.get(black_box(key(i))).expect("get"));
        });
    });
}

/// Point reads with the run's index read through the block cache in
/// partitions (`LsmConfig::cache_index`): a hot read
/// (`get_hit_cached_index`, against `get_hit_from_run`), a stride over
/// 1,000,000 keys with the default cache (`get_rotating_1m_cached_index`,
/// against `get_rotating_1m`), and the same stride with a 256 KiB cache, a
/// fraction of the index, with the index held whole and paged
/// (`get_rotating_1m_cache_256k`, `get_rotating_1m_cache_256k_cached_index`).
fn bench_get_cached_index(c: &mut Criterion) {
    let n = 10_000;
    let (_dir, db) = one_run(n, LsmConfig::new().cache_index(true));
    c.bench_function("get_hit_cached_index", |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 1) % n;
            black_box(db.get(black_box(key(i))).expect("get"));
        });
    });
    drop(db);
    let n = 1_000_000;
    for (name, config) in [
        (
            "get_rotating_1m_cached_index",
            LsmConfig::new().cache_index(true),
        ),
        (
            "get_rotating_1m_cache_256k",
            LsmConfig::new().block_cache_capacity(256 << 10),
        ),
        (
            "get_rotating_1m_cache_256k_cached_index",
            LsmConfig::new()
                .block_cache_capacity(256 << 10)
                .cache_index(true),
        ),
    ] {
        let (_dir, db) = one_run(n, config);
        c.bench_function(name, |b| {
            let mut i = 0u32;
            b.iter(|| {
                i = (i + 7_919) % n;
                black_box(db.get(black_box(key(i))).expect("get"));
            });
        });
    }
}

/// Point reads spread over four stores sharing one block cache that holds
/// them all (`get_shared_cache_4_stores`), and over four stores with a
/// cache each of a quarter the size (`get_own_caches_4_stores`): every read
/// is a cache hit either way.
fn bench_get_shared_cache(c: &mut Criterion) {
    let cache = lsm_db::BlockCache::new(64 << 20);
    get_over_stores(c, "get_shared_cache_4_stores", || {
        LsmConfig::new().block_cache(&cache)
    });
    get_over_stores(c, "get_own_caches_4_stores", || {
        LsmConfig::new().block_cache_capacity(16 << 20)
    });
}

fn get_over_stores(c: &mut Criterion, name: &str, config: impl Fn() -> LsmConfig) {
    let n = 50_000;
    let stores: Vec<_> = (0..4).map(|_| one_run(n, config())).collect();
    // Twice over every key, so every block is admitted.
    for _ in 0..2 {
        for (_, db) in &stores {
            for i in 0..n {
                let _ = db.get(key(i)).expect("get");
            }
        }
    }
    c.bench_function(name, |b| {
        let mut i = 0u32;
        b.iter(|| {
            i = (i + 7_919) % n;
            let (_, db) = &stores[(i & 3) as usize];
            black_box(db.get(black_box(key(i))).expect("get"));
        });
    });
}

/// `Lsm::compact` over four runs of 25,000 entries (about 4 MiB in all),
/// with and without secure deletion: the cost of zeroing the replaced runs.
fn bench_compact(c: &mut Criterion) {
    for (name, secure) in [("compact_4_runs", false), ("compact_4_runs_secure", true)] {
        c.bench_function(name, |b| {
            b.iter_batched(
                || {
                    let dir = tempfile::tempdir().expect("tempdir");
                    let db = Lsm::open_with(
                        dir.path(),
                        LsmConfig::new()
                            .memtable_capacity(1 << 30)
                            .compaction_trigger(usize::MAX)
                            .secure_delete(secure),
                    )
                    .expect("open");
                    for run in 0..4u32 {
                        for i in 0..25_000u32 {
                            db.put(key(i * 4 + run), [run as u8; 32]).expect("put");
                        }
                        db.flush().expect("flush");
                    }
                    (dir, db)
                },
                |(dir, db)| {
                    db.compact().expect("compact");
                    (dir, db)
                },
                BatchSize::PerIteration,
            );
        });
    }
}

criterion_group!(
    benches,
    bench_put,
    bench_get_hit,
    bench_get_miss,
    bench_get_uncached,
    bench_get_rotating,
    bench_get_shared_cache,
    bench_get_cached_index,
    bench_scan,
    bench_negative_lookup_many_runs,
    bench_flush,
    bench_compact
);
criterion_main!(benches);
