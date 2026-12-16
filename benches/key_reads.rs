//! Reads of keys alone (1.14) next to the reads they replace, in one process
//! on the same store: `get` against `contains`, and `scan` against
//! `scan_keys` over 200 keys.
//!
//! Five stores, each compacted to one run: 64 B values in runs, and 16 KiB
//! and 256 KiB values both in runs and in value files. Every figure is the
//! mean of a batch of calls. The batches of the two calls alternate, and the
//! table has the median, lowest, and highest batch.
//!
//! The files are in the operating system's cache, which the load leaves them
//! in, and the block cache has its default size. So the figures are the work
//! of the call without a disk's; a value read from a disk costs more.
//!
//! Run: `cargo bench --bench key_reads`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::hint::black_box;
use std::ops::Range;
use std::time::Instant;

use lsm_db::{Lsm, LsmConfig};

/// Batches of each call.
const BATCHES: usize = 9;
/// The keys of one listing.
const LISTED: usize = 200;

fn key(i: usize) -> Vec<u8> {
    format!("object/{i:08}").into_bytes()
}

/// A value whose bytes differ by key, so no layer can share them.
fn value(len: usize, key: usize) -> Vec<u8> {
    let mut x = (key as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Mean microseconds of `calls` calls of `f`.
fn batch(calls: usize, mut f: impl FnMut()) -> f64 {
    let start = Instant::now();
    for _ in 0..calls {
        f();
    }
    start.elapsed().as_secs_f64() * 1e6 / calls as f64
}

/// The two calls in alternating batches, as a table row.
fn compare(name: &str, calls: usize, mut with: impl FnMut(), mut without: impl FnMut()) {
    // One batch of each to warm the caches.
    let _ = (batch(calls, &mut with), batch(calls, &mut without));
    let (mut a, mut b) = (Vec::new(), Vec::new());
    for _ in 0..BATCHES {
        a.push(batch(calls, &mut with));
        b.push(batch(calls, &mut without));
    }
    a.sort_by(f64::total_cmp);
    b.sort_by(f64::total_cmp);
    let show = |v: &[f64]| {
        format!(
            "{:.2} us ({:.2} to {:.2})",
            v[BATCHES / 2],
            v[0],
            v[BATCHES - 1]
        )
    };
    println!(
        "| {name} | {} | {} | {:.1}x |",
        show(&a),
        show(&b),
        a[BATCHES / 2] / b[BATCHES / 2]
    );
}

fn main() {
    println!("| values | with the value | key alone | ratio |");
    println!("|---|---|---|---|");
    for (name, len, keys, separate) in [
        ("64 B, in runs", 64, 100_000, false),
        ("16 KiB, in runs", 16 << 10, 2_000, false),
        ("16 KiB, separated", 16 << 10, 2_000, true),
        ("256 KiB, in runs", 256 << 10, 400, false),
        ("256 KiB, separated", 256 << 10, 400, true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = LsmConfig::new();
        if separate {
            config = config.value_separation(8 << 10);
        }
        let db = Lsm::open_with(dir.path(), config).unwrap();
        for i in 0..keys {
            db.put(key(i), value(len, i)).unwrap();
        }
        db.compact().unwrap();

        // The same keys and ranges for both calls, in an order that jumps.
        let order: Vec<Vec<u8>> = (0..1_000).map(|i| key(i * 7_919 % keys)).collect();
        let ranges: Vec<Range<Vec<u8>>> = (0..16)
            .map(|i| i * 4_001 % (keys - LISTED + 1))
            .map(|at| key(at)..key(at + LISTED))
            .collect();
        let (mut i, mut j) = (0, 0);
        compare(
            &format!("{name}: `get`, `contains`"),
            order.len(),
            || {
                assert!(black_box(db.get(&order[i % order.len()]).unwrap()).is_some());
                i += 1;
            },
            || {
                assert!(black_box(db.contains(&order[j % order.len()]).unwrap()));
                j += 1;
            },
        );
        let (mut i, mut j) = (0, 0);
        compare(
            &format!("{name}: `scan`, `scan_keys`"),
            ranges.len(),
            || {
                let range = ranges[i % ranges.len()].clone();
                assert_eq!(black_box(db.scan(range).unwrap()).len(), LISTED);
                i += 1;
            },
            || {
                let range = ranges[j % ranges.len()].clone();
                assert_eq!(black_box(db.scan_keys(range).unwrap()).len(), LISTED);
                j += 1;
            },
        );
    }
}
