//! Criterion benchmarks for the write buffer: filling it with distinct keys,
//! overwriting a few keys many times, reading from it, and writing through
//! several flushes at the default capacity. Run with
//! `cargo bench --bench write_buffer`.

use std::hint::black_box;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use lsm_db::{Batch, Lsm, LsmConfig};

/// Keys in a scattered order, so inserts land all over the buffer rather
/// than always at its end.
#[inline]
fn key(i: u32) -> [u8; 12] {
    let mut k = *b"user:0000000";
    k[4..8].copy_from_slice(&i.wrapping_mul(2_654_435_761).to_be_bytes());
    k[8..12].copy_from_slice(&i.to_be_bytes());
    k
}

/// A store whose buffer never flushes during the measurement.
fn unbounded() -> (tempfile::TempDir, Lsm) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Lsm::open_with(
        dir.path(),
        LsmConfig::new()
            .memtable_capacity(1 << 30)
            .compaction_trigger(usize::MAX),
    )
    .expect("open");
    (dir, db)
}

/// 100,000 puts of 12-byte keys and 100-byte values into an empty buffer.
fn bench_fill(c: &mut Criterion) {
    let value = [7u8; 100];
    let mut g = c.benchmark_group("write_buffer");
    g.throughput(Throughput::Elements(100_000));
    g.sample_size(20);
    g.bench_function("put_100k", |b| {
        b.iter_batched(
            unbounded,
            |(dir, db)| {
                for i in 0..100_000u32 {
                    db.put(key(i), black_box(&value)).expect("put");
                }
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
    g.bench_function("batch_100k_in_100s", |b| {
        b.iter_batched(
            unbounded,
            |(dir, db)| {
                for chunk in 0..1_000u32 {
                    let mut batch = Batch::new();
                    for i in chunk * 100..chunk * 100 + 100 {
                        batch.put(key(i), value);
                    }
                    db.write(batch).expect("write");
                }
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
    g.finish();
}

/// 20,000 puts of 4 KiB values over 64 keys: the buffer holds 64 records
/// throughout while 80 MB passes through it.
fn bench_overwrite(c: &mut Criterion) {
    let value = vec![9u8; 4096];
    let mut g = c.benchmark_group("write_buffer");
    g.throughput(Throughput::Elements(20_000));
    g.sample_size(20);
    g.bench_function("overwrite_64_keys_4k", |b| {
        b.iter_batched(
            unbounded,
            |(dir, db)| {
                for i in 0..20_000u32 {
                    db.put(key(i % 64), black_box(&value)).expect("put");
                }
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
    g.finish();
}

/// A point read that the buffer answers, among 50,000 buffered keys.
fn bench_get(c: &mut Criterion) {
    let (_dir, db) = unbounded();
    for i in 0..50_000u32 {
        db.put(key(i), [7u8; 100]).expect("put");
    }
    let mut i = 0u32;
    c.bench_function("write_buffer/get_hit_50k", |b| {
        b.iter(|| {
            i = (i + 7_919) % 50_000;
            black_box(db.get(black_box(key(i))).expect("get"));
        });
    });
}

/// 120,000 puts of 100-byte values at the default capacity: about three
/// flushes, each writing a run and syncing it.
fn bench_through_flushes(c: &mut Criterion) {
    let value = [7u8; 100];
    let mut g = c.benchmark_group("write_buffer");
    g.throughput(Throughput::Elements(120_000));
    g.sample_size(10);
    g.bench_function("put_120k_with_flushes", |b| {
        b.iter_batched(
            || {
                let dir = tempfile::tempdir().expect("tempdir");
                let db =
                    Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(usize::MAX))
                        .expect("open");
                (dir, db)
            },
            |(dir, db)| {
                for i in 0..120_000u32 {
                    db.put(key(i), black_box(&value)).expect("put");
                }
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
    g.finish();
}

criterion_group!(
    benches,
    bench_fill,
    bench_overwrite,
    bench_get,
    bench_through_flushes
);
criterion_main!(benches);
