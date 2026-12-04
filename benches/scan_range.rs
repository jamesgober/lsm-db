//! Range scans that cover a small part of the key space: the cost should
//! follow the range, not the keys before it. 100,000 keys in 8 runs, and
//! 50,000 in the memtable alone; each scan returns 100 keys. Then limited
//! scans: a page of 10 from 1,000,000 keys should cost the page, not the
//! range.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use lsm_db::{Lsm, LsmConfig};

fn key(i: u32) -> Vec<u8> {
    format!("k{i:06}").into_bytes()
}

fn bench_scan_range(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Lsm::open_with(
        dir.path(),
        LsmConfig::new()
            .memtable_capacity(1 << 30)
            .compaction_trigger(usize::MAX),
    )
    .expect("open");
    for run in 0..8u32 {
        for i in 0..12_500u32 {
            db.put(key(i * 8 + run), b"value-payload-of-modest-size")
                .expect("put");
        }
        db.flush().expect("flush");
    }
    let mut g = c.benchmark_group("scan_range");
    g.bench_function("100_of_100k_in_8_runs_at_start", |b| {
        b.iter(|| black_box(db.scan(key(0)..key(100)).expect("scan").count()));
    });
    g.bench_function("100_of_100k_in_8_runs_at_end", |b| {
        b.iter(|| black_box(db.scan(key(99_800)..key(99_900)).expect("scan").count()));
    });

    let mem_dir = tempfile::tempdir().expect("tempdir");
    let mem =
        Lsm::open_with(mem_dir.path(), LsmConfig::new().memtable_capacity(1 << 30)).expect("open");
    for i in 0..50_000u32 {
        mem.put(key(i), b"value-payload-of-modest-size")
            .expect("put");
    }
    g.bench_function("100_of_50k_in_memtable_at_end", |b| {
        b.iter(|| black_box(mem.scan(key(49_800)..key(49_900)).expect("scan").count()));
    });
    g.finish();
}

/// A page of 10 from a range of 1,000,000 keys in one run, against
/// materializing the whole range: `scan_limit` should cost the page.
fn bench_scan_limit(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Lsm::open_with(
        dir.path(),
        LsmConfig::new()
            .memtable_capacity(1 << 30)
            .compaction_trigger(usize::MAX),
    )
    .expect("open");
    for i in 0..1_000_000u32 {
        db.put(format!("k{i:07}"), b"value-payload-of-modest-size")
            .expect("put");
    }
    db.flush().expect("flush");
    let mut g = c.benchmark_group("scan_limit");
    g.bench_function("10_of_1m", |b| {
        b.iter(|| black_box(db.scan_limit(.., 10).expect("scan").count()));
    });
    g.bench_function("10_of_1m_from_middle", |b| {
        let from = (
            std::ops::Bound::Excluded(b"k0500000".to_vec()),
            std::ops::Bound::Unbounded,
        );
        b.iter(|| black_box(db.scan_limit(from.clone(), 10).expect("scan").count()));
    });
    g.finish();
    let mut g = c.benchmark_group("scan");
    g.sample_size(10);
    g.bench_function("1m", |b| {
        b.iter(|| black_box(db.scan(..).expect("scan").count()));
    });
    g.finish();
}

/// Short scans of 20 keys over four runs of 100,000 keys each, every scan
/// touching all four: one range again and again (its blocks stay hot), and a
/// different range each time, a stride apart (more blocks than the default
/// 8 MiB block cache holds).
fn bench_scan_short(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Lsm::open_with(
        dir.path(),
        LsmConfig::new()
            .memtable_capacity(1 << 30)
            .compaction_trigger(usize::MAX),
    )
    .expect("open");
    const KEYS: u32 = 400_000;
    for run in 0..4u32 {
        for i in (run..KEYS).step_by(4) {
            db.put(format!("k{i:07}"), b"value-payload-of-modest-size")
                .expect("put");
        }
        db.flush().expect("flush");
    }
    let from = |i: u32| {
        (
            std::ops::Bound::Included(format!("k{i:07}").into_bytes()),
            std::ops::Bound::Unbounded,
        )
    };
    let mut g = c.benchmark_group("scan_short");
    g.bench_function("20_in_4_runs_same", |b| {
        b.iter(|| black_box(db.scan_limit(from(200_000), 20).expect("scan").count()));
    });
    let mut n = 0u32;
    g.bench_function("20_in_4_runs_rotating", |b| {
        b.iter(|| {
            n = (n + 7_919) % (KEYS - 20);
            black_box(db.scan_limit(from(n), 20).expect("scan").count())
        });
    });
    g.finish();
}

criterion_group!(
    benches,
    bench_scan_range,
    bench_scan_limit,
    bench_scan_short
);
criterion_main!(benches);
