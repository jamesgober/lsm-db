//! Paced background compaction ([`LsmConfig::compaction_rate`]): the
//! engine's own tests.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use super::*;

fn value(i: usize) -> Vec<u8> {
    (0..1024).map(|j| (i + j) as u8).collect()
}

fn key(i: usize) -> Vec<u8> {
    format!("key-{i:08}").into_bytes()
}

/// Write `n` keys of 1 KiB from `from`, flushing every `per_run`.
fn fill(db: &Lsm, from: usize, n: usize, per_run: usize) {
    for i in from..from + n {
        db.put(key(i), value(i)).unwrap();
        if (i + 1 - from) % per_run == 0 {
            db.flush().unwrap();
        }
    }
    db.flush().unwrap();
}

fn check(db: &Lsm, n: usize) {
    for i in 0..n {
        assert_eq!(db.get(key(i)).unwrap(), Some(value(i)), "key {i}");
    }
}

#[test]
fn test_a_paced_compaction_takes_the_time_its_rate_gives() {
    let dir = tempfile::tempdir().unwrap();
    let config = LsmConfig::new()
        .compaction_trigger(2)
        .compaction_rate(512 << 10);
    let db = Lsm::open_with(dir.path(), config).unwrap();
    // Two runs of 256 KiB: the merge writes about 512 KiB, a second at
    // 512 KiB/s.
    let began = Instant::now();
    fill(&db, 0, 512, 256);
    db.wait_for_idle();
    let took = began.elapsed();
    assert_eq!(db.run_count(), 1);
    assert!(took >= Duration::from_millis(700), "{took:?}");
    check(&db, 512);
}

/// Writes far faster than the paced rate, though not faster than an
/// unpaced compactor merges: the runs stay bounded, because pacing gives
/// way at twice the trigger, and every read finds its value.
#[test]
fn test_writes_faster_than_the_rate_keep_the_runs_bounded() {
    let dir = tempfile::tempdir().unwrap();
    // 4 KiB/s against 16 KiB written every 20 ms (800 KiB/s): paced all
    // the way, the last merges would take minutes each, and the 64 runs
    // flushed meanwhile would all wait for them.
    let config = LsmConfig::new()
        .compaction_trigger(2)
        .compaction_rate(4 << 10);
    let db = Lsm::open_with(dir.path(), config).unwrap();
    let mut most = 0;
    for i in 0..1024 {
        db.put(key(i), value(i)).unwrap();
        if (i + 1) % 16 == 0 {
            db.flush().unwrap();
            most = most.max(db.run_count());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    db.flush().unwrap();
    // The pace lifts at 4 runs; a merge started then may see a few more
    // flushed before it installs.
    assert!(most <= 12, "{most} runs at once");
    check(&db, 1024);
    db.close().unwrap();
}

#[test]
fn test_a_close_does_not_wait_for_the_pace() {
    let dir = tempfile::tempdir().unwrap();
    // 1 KiB/s: paced, this merge of 1 MiB would take about 17 minutes.
    let config = LsmConfig::new()
        .compaction_trigger(2)
        .compaction_rate(1 << 10);
    let db = Lsm::open_with(dir.path(), config.clone()).unwrap();
    fill(&db, 0, 1024, 512);
    // The compactor is in the merge now.
    std::thread::sleep(Duration::from_millis(100));
    let began = Instant::now();
    db.close().unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    let db = Lsm::open_with(dir.path(), config).unwrap();
    check(&db, 1024);
}

#[test]
fn test_a_manual_compaction_does_not_wait_for_the_pace() {
    let dir = tempfile::tempdir().unwrap();
    let config = LsmConfig::new()
        .compaction_trigger(2)
        .compaction_rate(1 << 10);
    let db = Lsm::open_with(dir.path(), config).unwrap();
    fill(&db, 0, 1024, 512);
    std::thread::sleep(Duration::from_millis(100));
    let began = Instant::now();
    db.compact().unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(db.run_count(), 1);
    check(&db, 1024);
}

#[test]
fn test_a_rate_set_to_zero_ends_the_pace_of_a_running_merge() {
    let dir = tempfile::tempdir().unwrap();
    let config = LsmConfig::new()
        .compaction_trigger(2)
        .compaction_rate(1 << 10);
    let db = Lsm::open_with(dir.path(), config).unwrap();
    fill(&db, 0, 1024, 512);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(db.compaction_rate(), 1 << 10);
    let began = Instant::now();
    db.set_compaction_rate(0);
    db.wait_for_idle();
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(db.run_count(), 1);
    check(&db, 1024);
}

/// With secure deletion the compactor's wipes are paced too, and every
/// replaced run is wiped and removed.
#[test]
fn test_paced_wipes_remove_every_replaced_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = LsmConfig::new()
        .compaction_trigger(2)
        .secure_delete(true)
        .compaction_rate(1 << 20);
    let db = Lsm::open_with(dir.path(), config.clone()).unwrap();
    let began = Instant::now();
    fill(&db, 0, 512, 256);
    db.wait_for_idle();
    // About 512 KiB merged and 512 KiB wiped at 1 MiB/s: near a second.
    assert!(
        began.elapsed() >= Duration::from_millis(700),
        "{:?}",
        began.elapsed()
    );
    let runs = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            let name = name.to_string_lossy();
            name.starts_with("run-") && name.ends_with(".sst")
        })
        .count();
    assert_eq!(runs, 1);
    check(&db, 512);
    db.close().unwrap();
    let db = Lsm::open_with(dir.path(), config).unwrap();
    check(&db, 512);
}

/// A flush waits for the compactor's wipe in progress; the wipe then runs
/// unpaced, so the flush does not wait out the pace.
#[test]
fn test_a_flush_does_not_wait_for_a_paced_wipe() {
    let dir = tempfile::tempdir().unwrap();
    // 4 KiB/s: paced, wiping two runs of 512 KiB would take minutes.
    let config = LsmConfig::new()
        .compaction_trigger(usize::MAX)
        .secure_delete(true)
        .compaction_rate(4 << 10);
    let db = Lsm::open_with(dir.path(), config).unwrap();
    fill(&db, 0, 1024, 512);
    // Merged on this thread, unpaced; the background compactor is woken
    // to wipe the two runs it replaced, at the rate.
    db.compact_now().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let began = Instant::now();
    db.flush().unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(10),
        "{:?}",
        began.elapsed()
    );
    db.wait_for_idle();
    check(&db, 1024);
}
