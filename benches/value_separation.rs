//! Value separation (1.13), before and after, in one process: the same
//! writes against a store that keeps its values in its runs (what every
//! build before 1.13 does) and one that separates values of 8 KiB and up
//! (what nex-db sets), alternating, three times each.
//!
//! The workload is nex-db's shape: large values (267 KiB each) overwritten
//! among small ones (200 bytes, 20 small writes per large one), in three
//! scenarios:
//!
//! 1. each save followed by a flush, as a store that commits each
//!    transaction to a run does, with 5,000 small keys, so large values are
//!    most of the data (nex-db's case);
//! 2. the same with 50,000 small keys, so small values are a quarter of the
//!    data;
//! 3. 50,000 small keys, with saves left in the write buffer until it fills.
//!
//! Every compaction merges every run, so it rewrites every value kept in a
//! run. Separation takes the large ones out of that; the small ones are
//! still rewritten, which is why scenario 2 gains less than 1. It reports
//!
//! - **write amplification**: the bytes the process wrote to disk during the
//!   update phase over the bytes of the keys and values it put, and the disk
//!   bytes per large value saved;
//! - **read latency**: point reads of large and of small values, p50 and p99,
//!   from the compacted store;
//! - **space**: the store's bytes on disk at the end of the update phase,
//!   and after the `Lsm::compact` that closes it.
//!
//! The update phase ends with one `Lsm::compact` in both stores, so the
//! writes of any background compaction under way are counted.
//!
//! Disk bytes come from the operating system's I/O counters for the process
//! (`/proc/self/io` `wchar` on Linux, `GetProcessIoCounters` on Windows), so
//! they count everything lsm-db wrote: runs, value files, filter sidecars,
//! manifests. Elsewhere the write figures are left out.
//!
//! Run: `cargo bench --bench value_separation`. Sizes can be set with
//! `LSM_AB_LARGE` (large keys, 120), `LSM_AB_UPDATES` (large overwrites,
//! 300), and `LSM_AB_REPEATS` (3).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

use std::path::Path;
use std::time::Instant;

use lsm_db::{Lsm, LsmConfig};

const LARGE: usize = 267 * 1024;
const SMALL: usize = 200;
const THRESHOLD: usize = 8 * 1024;

fn env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Bytes this process has written through the OS, where it can tell.
#[cfg(target_os = "linux")]
fn written() -> Option<u64> {
    let io = std::fs::read_to_string("/proc/self/io").ok()?;
    io.lines()
        .find_map(|l| l.strip_prefix("wchar: "))
        .and_then(|n| n.trim().parse().ok())
}

#[cfg(windows)]
fn written() -> Option<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_ops: u64,
        write_ops: u64,
        other_ops: u64,
        read_bytes: u64,
        write_bytes: u64,
        other_bytes: u64,
    }
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessIoCounters(process: isize, counters: *mut IoCounters) -> i32;
    }
    let mut counters = IoCounters::default();
    // SAFETY: both are kernel32 functions; the pseudo-handle needs no
    // closing, and `counters` is a valid IO_COUNTERS to write.
    let ok = unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut counters) };
    (ok != 0).then_some(counters.write_bytes)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn written() -> Option<u64> {
    None
}

/// A value whose bytes differ by key and version, so no layer can share
/// them.
fn value(len: usize, key: usize, version: usize) -> Vec<u8> {
    let mut x = (key as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(version as u64);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum()
}

struct Rng(u64);

impl Rng {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

#[derive(Debug, Clone, Copy)]
struct Run {
    amplification: f64,
    per_large: f64,
    large_p50: f64,
    large_p99: f64,
    small_p50: f64,
    small_p99: f64,
    space: u64,
    space_compacted: u64,
    live: u64,
    seconds: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn read_latency(db: &Lsm, key: impl Fn(usize) -> Vec<u8>, n: usize, rng: &mut Rng) -> (f64, f64) {
    let mut times: Vec<f64> = (0..2000)
        .map(|_| {
            let k = key(rng.next(n));
            let start = Instant::now();
            let v = db.get(&k).unwrap();
            let t = start.elapsed().as_secs_f64() * 1e6;
            assert!(v.is_some());
            t
        })
        .collect();
    times.sort_by(f64::total_cmp);
    (percentile(&times, 0.5), percentile(&times, 0.99))
}

fn run(separate: bool, commit: bool, large: usize, small: usize, updates: usize) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let mut config = LsmConfig::new();
    if separate {
        config = config.value_separation(THRESHOLD);
    }
    let db = Lsm::open_with(dir.path(), config).unwrap();
    let large_key = |i: usize| format!("blob/{i:06}").into_bytes();
    let small_key = |i: usize| format!("meta/{i:08}").into_bytes();

    // Load: every key once.
    for i in 0..small {
        db.put(small_key(i), value(SMALL, i, 0)).unwrap();
    }
    for i in 0..large {
        db.put(large_key(i), value(LARGE, i, 0)).unwrap();
    }
    db.flush().unwrap();
    db.compact().unwrap();

    // Update: large overwrites, each among small writes.
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let before = written();
    let start = Instant::now();
    let mut logical = 0u64;
    for u in 0..updates {
        let k = large_key(rng.next(large));
        let v = value(LARGE, u, u + 1);
        logical += (k.len() + v.len()) as u64;
        db.put(&k, &v).unwrap();
        for _ in 0..20 {
            let i = rng.next(small);
            let k = small_key(i);
            let v = value(SMALL, i, u + 1);
            logical += (k.len() + v.len()) as u64;
            db.put(&k, &v).unwrap();
        }
        if commit {
            db.flush().unwrap();
        }
    }
    db.flush().unwrap();
    let space = dir_bytes(dir.path());
    // One full compaction closes the phase for both stores, so the writes of
    // a background compaction under way are counted, and no store is left
    // with merging owed.
    db.compact().unwrap();
    let seconds = start.elapsed().as_secs_f64();
    let written_bytes = match (before, written()) {
        (Some(a), Some(b)) => b - a,
        _ => 0,
    };
    let amplification = written_bytes as f64 / logical as f64;
    let per_large = written_bytes as f64 / updates as f64;
    let space_compacted = dir_bytes(dir.path());

    // Reads from the compacted store: one run, so the figures differ only
    // by where the values are.
    let (large_p50, large_p99) = read_latency(&db, large_key, large, &mut rng);
    let (small_p50, small_p99) = read_latency(&db, small_key, small, &mut rng);

    let live = (large * (LARGE + 11) + small * (SMALL + 13)) as u64;
    Run {
        amplification,
        per_large,
        large_p50,
        large_p99,
        small_p50,
        small_p99,
        space,
        space_compacted,
        live,
        seconds,
    }
}

fn median(runs: &[Run], f: impl Fn(&Run) -> f64) -> (f64, f64, f64) {
    let mut v: Vec<f64> = runs.iter().map(f).collect();
    v.sort_by(f64::total_cmp);
    (v[v.len() / 2], v[0], v[v.len() - 1])
}

fn main() {
    let large = env("LSM_AB_LARGE", 120);
    let updates = env("LSM_AB_UPDATES", 300);
    let repeats = env("LSM_AB_REPEATS", 3);
    let writes_known = written().is_some();
    println!(
        "value separation A/B: {large} large keys of {} KiB, small keys of {SMALL} B, \
         {updates} large overwrites each among 20 small writes; {repeats} repeats, alternating",
        LARGE / 1024
    );
    for (commit, small, title) in [
        (true, 5_000, "1. a flush after each save, 5,000 small keys"),
        (
            true,
            50_000,
            "2. a flush after each save, 50,000 small keys",
        ),
        (false, 50_000, "3. saves buffered, 50,000 small keys"),
    ] {
        let mut before = Vec::new();
        let mut after = Vec::new();
        for r in 0..repeats {
            let a = run(false, commit, large, small, updates);
            println!("  {title}, repeat {r}, before: {a:?}");
            before.push(a);
            let b = run(true, commit, large, small, updates);
            println!("  {title}, repeat {r}, after:  {b:?}");
            after.push(b);
        }
        let row = |name: &str, f: &dyn Fn(&Run) -> f64, unit: &str| {
            let (a, a_lo, a_hi) = median(&before, f);
            let (b, b_lo, b_hi) = median(&after, f);
            println!(
                "| {name} | {a:.2} {unit} ({a_lo:.2} to {a_hi:.2}) | {b:.2} {unit} ({b_lo:.2} to {b_hi:.2}) | {:.2}x |",
                a / b
            );
        };
        println!();
        println!("{title}:");
        println!();
        println!(
            "| median of {repeats} (range) | values in runs | separated at 8 KiB | before / after |"
        );
        println!("|---|---|---|---|");
        if writes_known {
            row("write amplification", &|r| r.amplification, "x");
            row(
                "disk MiB per 267 KiB save",
                &|r| r.per_large / 1048576.0,
                "MiB",
            );
        }
        row(
            "update phase time (with the compaction)",
            &|r| r.seconds,
            "s",
        );
        row("large read p50", &|r| r.large_p50, "us");
        row("large read p99", &|r| r.large_p99, "us");
        row("small read p50", &|r| r.small_p50, "us");
        row("small read p99", &|r| r.small_p99, "us");
        row(
            "space at the end of the updates",
            &|r| r.space as f64 / 1048576.0,
            "MiB",
        );
        row(
            "space after compact",
            &|r| r.space_compacted as f64 / 1048576.0,
            "MiB",
        );
        println!();
        println!("live data: {:.1} MiB", after[0].live as f64 / 1048576.0);
        println!();
    }
}
