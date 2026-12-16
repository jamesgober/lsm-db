//! `scan_limit(range, n)` yields exactly what `scan(range).take(n)` yields at
//! the same moment, over data in the write buffer, in runs, and in both, with
//! overwrites and deletes between and at the bounds, for every bound kind.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    ops::Bound,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use lsm_db::{Batch, Lsm, LsmConfig};
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Op {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Flush,
}

/// Short keys from a small alphabet, so keys recur and bounds land on them.
fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(0u8..5, 1..4)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => (key(), proptest::collection::vec(any::<u8>(), 0..6)).prop_map(|(k, v)| Op::Put(k, v)),
        3 => key().prop_map(Op::Delete),
        1 => Just(Op::Flush),
    ]
}

fn bound() -> impl Strategy<Value = Bound<Vec<u8>>> {
    prop_oneof![
        key().prop_map(Bound::Included),
        key().prop_map(Bound::Excluded),
        Just(Bound::Unbounded),
    ]
}

/// Where the data ends up: only in the buffer, flushed as the ops say, or
/// flushed on every write.
fn config() -> impl Strategy<Value = LsmConfig> {
    prop_oneof![
        Just(LsmConfig::new().memtable_capacity(1 << 30)),
        Just(LsmConfig::new().compaction_trigger(usize::MAX)),
        Just(LsmConfig::new().memtable_capacity(0)),
        Just(LsmConfig::new().compaction_trigger(2)),
    ]
}

fn apply(db: &Lsm, ops: &[Op]) {
    for op in ops {
        match op {
            Op::Put(k, v) => db.put(k, v).unwrap(),
            Op::Delete(k) => db.delete(k).unwrap(),
            Op::Flush => db.flush().unwrap(),
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn scan_limit_equals_scan_take(
        ops in proptest::collection::vec(op(), 0..120),
        config in config(),
        start in bound(),
        end in bound(),
        limit in prop_oneof![Just(0usize), Just(1usize), 0usize..40, Just(usize::MAX)],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(dir.path(), config).unwrap();
        apply(&db, &ops);
        let range = (start, end);
        let want: Vec<_> = db.scan(range.clone()).unwrap().take(limit).collect();
        let got = db.scan_limit(range, limit).unwrap();
        prop_assert!(got.len() <= limit);
        prop_assert_eq!(got.len(), want.len());
        prop_assert_eq!(got.collect::<Vec<_>>(), want);
    }

    /// The reads of keys alone are the reads of pairs without the values:
    /// `contains` is `get(..).is_some()` for every key there could be, and
    /// `scan_keys` and `scan_keys_limit` give the keys of `scan`.
    #[test]
    fn key_reads_agree_with_get_and_scan(
        ops in proptest::collection::vec(op(), 0..120),
        config in config(),
        separate in prop_oneof![Just(None), (1usize..5).prop_map(Some)],
        cached in any::<bool>(),
        start in bound(),
        end in bound(),
        limit in prop_oneof![Just(0usize), Just(1usize), 0usize..40, Just(usize::MAX)],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let config = match separate {
            Some(len) => config.value_separation(len),
            None => config,
        };
        let config = if cached { config } else { config.block_cache_capacity(0) };
        let db = Lsm::open_with(dir.path(), config).unwrap();
        apply(&db, &ops);
        // Twice: the second time, blocks also come from the cache.
        for _ in 0..2 {
            for a in 0u8..5 {
                for tail in [&[][..], &[0], &[3], &[1, 2], &[4, 4]] {
                    let key = [&[a], tail].concat();
                    prop_assert_eq!(db.contains(&key).unwrap(), db.get(&key).unwrap().is_some());
                }
            }
            let range = (start.clone(), end.clone());
            let want: Vec<_> = db.scan(range.clone()).unwrap().map(|(k, _)| k).collect();
            for key in &want {
                prop_assert!(db.contains(key).unwrap());
            }
            let first: Vec<_> = want.iter().take(limit).cloned().collect();
            let got = db.scan_keys_limit(range.clone(), limit).unwrap();
            prop_assert_eq!(got.len(), first.len());
            prop_assert_eq!(got.collect::<Vec<_>>(), first);
            prop_assert_eq!(db.scan_keys(range).unwrap().collect::<Vec<_>>(), want);
        }
    }

    /// Paging with `scan_limit` from the last key of each page visits the
    /// whole range once, in order.
    #[test]
    fn pages_cover_the_range(
        ops in proptest::collection::vec(op(), 0..120),
        config in config(),
        size in 1usize..6,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(dir.path(), config).unwrap();
        apply(&db, &ops);
        let want: Vec<_> = db.scan(..).unwrap().collect();
        let mut got = Vec::new();
        let mut from = Bound::Unbounded;
        loop {
            let page: Vec<_> = db.scan_limit((from, Bound::Unbounded), size).unwrap().collect();
            let Some((last, _)) = page.last() else { break };
            from = Bound::Excluded(last.clone());
            let short = page.len() < size;
            got.extend(page);
            if short {
                break;
            }
        }
        prop_assert_eq!(got, want);
    }
}

#[test]
fn an_inverted_or_empty_range_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open(dir.path()).unwrap();
    for k in [b"a", b"b", b"c"] {
        db.put(k, b"v").unwrap();
    }
    db.flush().unwrap();
    db.put(b"d", b"v").unwrap();
    let inverted = (
        Bound::Included(b"c".to_vec()),
        Bound::Excluded(b"a".to_vec()),
    );
    assert_eq!(db.scan_limit(inverted, 10).unwrap().len(), 0);
    let empty = (
        Bound::Excluded(b"b".to_vec()),
        Bound::Excluded(b"b".to_vec()),
    );
    assert_eq!(db.scan_limit(empty, 10).unwrap().len(), 0);
    let point = (
        Bound::Included(b"b".to_vec()),
        Bound::Included(b"b".to_vec()),
    );
    assert_eq!(db.scan_limit(point, 10).unwrap().len(), 1);
}

/// A batch is wholly in a limited scan or wholly out of it: a writer
/// rewrites ten keys in one batch, with the round number as every value,
/// while readers page the ten keys; every scan sees one round.
#[test]
fn a_batch_is_all_in_or_all_out() {
    let dir = tempfile::tempdir().unwrap();
    let db =
        Arc::new(Lsm::open_with(dir.path(), LsmConfig::new().memtable_capacity(4096)).unwrap());
    let keys: Vec<Vec<u8>> = (0..10u8).map(|i| vec![b'k', i]).collect();
    let mut first = Batch::new();
    for k in &keys {
        first.put(k, 0u32.to_be_bytes());
    }
    db.write(first).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|r| {
            let db = Arc::clone(&db);
            let done = Arc::clone(&done);
            thread::spawn(move || {
                let mut scans = 0u64;
                while !done.load(Ordering::Acquire) {
                    // Limits of 10 and below: a partial page is one round too.
                    let limit = 10 - (scans as usize + r) % 4;
                    let page: Vec<_> = db.scan_limit(.., limit).unwrap().collect();
                    assert_eq!(page.len(), limit);
                    let round = &page[0].1;
                    assert!(page.iter().all(|(_, v)| v == round), "{page:?}");
                    scans += 1;
                }
                scans
            })
        })
        .collect();
    for round in 1..2_000u32 {
        let mut batch = Batch::new();
        for k in &keys {
            batch.put(k, round.to_be_bytes());
        }
        db.write(batch).unwrap();
    }
    done.store(true, Ordering::Release);
    let scans: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    assert!(scans > 0);
}

/// A limited scan is a snapshot: writes, a flush, and a compaction after
/// the call do not change it.
#[test]
fn later_writes_do_not_change_a_limited_scan() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(2)).unwrap();
    for i in 0..100u8 {
        db.put([i], [i]).unwrap();
    }
    db.flush().unwrap();
    let scan = db.scan_limit(.., 50).unwrap();
    for i in 0..100u8 {
        db.delete([i]).unwrap();
    }
    db.flush().unwrap();
    db.flush().unwrap();
    let got: Vec<_> = scan.collect();
    assert_eq!(got.len(), 50);
    assert!(
        got.iter()
            .enumerate()
            .all(|(i, (k, v))| k == &[i as u8] && v == &[i as u8])
    );
    assert_eq!(db.scan_limit(.., 50).unwrap().len(), 0);
}
