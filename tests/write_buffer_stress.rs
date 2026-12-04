//! Readers against a writer that rewrites a few keys in the write buffer.
//!
//! One writer rewrites eight keys 20,000 times with values whose lengths
//! jump around (shorter, longer, and across the length at which a value gets
//! an allocation of its own), so values are written in place, moved, and
//! compacted while three readers look them up. Every value carries its write
//! number and a pattern derived from it: a reader must only ever see a whole
//! value, and for each key never one older than a value it saw before.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use lsm_db::{Lsm, LsmConfig};

const KEYS: u64 = 8;
const WRITES: u64 = 20_000;

fn key(k: u64) -> Vec<u8> {
    format!("bucket/{k:04}/messages").into_bytes()
}

/// The value of write `n`: its number, then bytes that follow from it.
fn value(n: u64) -> Vec<u8> {
    let len = 100 + (n.wrapping_mul(7_919) % 40_000) as usize;
    let mut v = n.to_le_bytes().to_vec();
    v.extend((0..len).map(|i| (n as u8) ^ (i as u8) ^ ((i >> 8) as u8)));
    v
}

/// The write number in `v`, if `v` is exactly the value that write made.
fn check(v: &[u8]) -> u64 {
    let n = u64::from_le_bytes(v[..8].try_into().unwrap());
    assert!(
        v == value(n).as_slice(),
        "a torn or stale value for write {n}"
    );
    n
}

#[test]
fn readers_see_whole_and_ordered_values_while_keys_are_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    // 8 MiB: the buffer flushes now and then, and holds the keys between.
    let db =
        Arc::new(Lsm::open_with(dir.path(), LsmConfig::new().memtable_capacity(8 << 20)).unwrap());
    let stop = Arc::new(AtomicBool::new(false));

    let readers: Vec<_> = (0..3u64)
        .map(|r| {
            let (db, stop) = (Arc::clone(&db), Arc::clone(&stop));
            thread::spawn(move || {
                let mut seen = [0u64; KEYS as usize];
                let mut reads = 0u64;
                let mut i = r;
                while !stop.load(Ordering::Relaxed) {
                    i = i.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let k = (i >> 33) % KEYS;
                    if let Some(v) = db.get(key(k)).unwrap() {
                        let n = check(&v);
                        assert_eq!(n % KEYS, k, "write {n} under key {k}");
                        assert!(
                            n >= seen[k as usize],
                            "key {k} went back from {} to {n}",
                            seen[k as usize]
                        );
                        seen[k as usize] = n;
                    }
                    reads += 1;
                }
                reads
            })
        })
        .collect();

    for n in 0..WRITES {
        db.put(key(n % KEYS), value(n)).unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let reads: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
    assert!(reads > 0);

    for k in 0..KEYS {
        let last = WRITES - KEYS + k;
        assert_eq!(check(&db.get(key(k)).unwrap().unwrap()), last);
    }
}
