//! Differential fuzz of the write buffer: a sequence of puts, deletes,
//! batches, reads, range and prefix scans, and flushes decoded from the input
//! is applied to an `Lsm` and to a `BTreeMap`, and every read must agree.
//!
//! Keys are built from stems that tie in their first eight bytes (or are
//! shorter, or run on past them) plus a short tail, so keys share or differ
//! only past the eighth byte and some keys are prefixes of others. Values
//! carry their own pattern, so a read of stale bytes shows. Most writes stay
//! in the buffer; a flush op moves it to a run, and enough flushes start a
//! background compaction, so reads also cross the buffer and the runs.

#![no_main]

use std::collections::BTreeMap;
use std::ops::Bound;

use libfuzzer_sys::fuzz_target;
use lsm_db::{Batch, Lsm, LsmConfig};

const STEMS: [&[u8]; 8] = [
    b"",
    b"a",
    b"shared:/",
    b"shared:/same-long-prefix/",
    b"shared:/same-long-prefiy",
    &[0; 8],
    &[0xff; 9],
    b"shared:/hot-",
];

/// The input, read a byte at a time; zeros once it runs out.
struct Input<'a> {
    data: &'a [u8],
}

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        match self.data.split_first() {
            Some((&b, rest)) => {
                self.data = rest;
                b
            }
            None => 0,
        }
    }

    fn done(&self) -> bool {
        self.data.is_empty()
    }

    fn key(&mut self) -> Vec<u8> {
        let mut key = STEMS[usize::from(self.byte()) % STEMS.len()].to_vec();
        let tail = self.byte() % 4;
        for _ in 0..tail {
            key.push(match self.byte() % 4 {
                0 => 0,
                1 => 1,
                2 => b'a',
                _ => 0xff,
            });
        }
        key
    }

    fn value(&mut self) -> Vec<u8> {
        let seed = self.byte();
        let len = match self.byte() % 8 {
            0..=4 => usize::from(self.byte()),
            5 | 6 => 1_000 + usize::from(self.byte()) * 120,
            // Around the length at which a value gets its own allocation.
            _ => 32 * 1024 - 2 + usize::from(self.byte() % 4),
        };
        (0..len)
            .map(|i| seed ^ (i as u8) ^ ((i >> 8) as u8))
            .collect()
    }

    fn bound(&mut self) -> Bound<Vec<u8>> {
        match self.byte() % 3 {
            0 => Bound::Unbounded,
            1 => Bound::Included(self.key()),
            _ => Bound::Excluded(self.key()),
        }
    }
}

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn model_range(model: &Model, start: &Bound<Vec<u8>>, end: &Bound<Vec<u8>>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let empty = match (start, end) {
        (Bound::Included(s), Bound::Included(e)) => s > e,
        (Bound::Included(s) | Bound::Excluded(s), Bound::Excluded(e))
        | (Bound::Excluded(s), Bound::Included(e)) => s >= e,
        _ => false,
    };
    if empty {
        return Vec::new();
    }
    model
        .range((start.clone(), end.clone()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fuzz_target!(|data: &[u8]| {
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let config = LsmConfig::new().memtable_capacity(usize::MAX);
    let Ok(db) = Lsm::open_with(dir.path(), config) else {
        return;
    };
    let mut model = Model::new();
    let mut input = Input { data };
    let mut ops = 0;
    while !input.done() && ops < 2_000 {
        ops += 1;
        match input.byte() % 16 {
            0..=5 => {
                let (k, v) = (input.key(), input.value());
                db.put(&k, &v).expect("put");
                let _ = model.insert(k, v);
            }
            6 | 7 => {
                // A hot key rewritten with a long value.
                let mut k = b"shared:/hot-".to_vec();
                k.push(input.byte() % 4);
                let v = input.value();
                db.put(&k, &v).expect("put");
                let _ = model.insert(k, v);
            }
            8 => {
                let k = input.key();
                db.delete(&k).expect("delete");
                let _ = model.remove(&k);
            }
            9 => {
                let mut batch = Batch::new();
                for _ in 0..input.byte() % 8 {
                    let k = input.key();
                    if input.byte() % 4 == 0 {
                        batch.delete(&k);
                        let _ = model.remove(&k);
                    } else {
                        let v = input.value();
                        batch.put(&k, &v);
                        let _ = model.insert(k, v);
                    }
                }
                db.write(batch).expect("write");
            }
            10 | 11 => {
                let k = input.key();
                assert_eq!(db.get(&k).expect("get"), model.get(&k).cloned(), "get {k:?}");
                assert_eq!(db.contains(&k).expect("contains"), model.contains_key(&k), "{k:?}");
            }
            12 | 13 => {
                let (start, end) = (input.bound(), input.bound());
                let limit = usize::from(input.byte() % 8);
                let want = model_range(&model, &start, &end);
                let keys = db.scan_keys((start.clone(), end.clone())).expect("scan_keys");
                assert!(keys.eq(want.iter().map(|(k, _)| k.clone())), "scan_keys {start:?}..{end:?}");
                if limit == 0 {
                    let got: Vec<_> = db.scan((start.clone(), end.clone())).expect("scan").collect();
                    assert_eq!(got, want, "scan {start:?}..{end:?}");
                } else {
                    let got: Vec<_> = db
                        .scan_limit((start.clone(), end.clone()), limit)
                        .expect("scan_limit")
                        .collect();
                    let want: Vec<_> = want.into_iter().take(limit).collect();
                    assert_eq!(got, want, "scan_limit {start:?}..{end:?} {limit}");
                }
            }
            14 => {
                let prefix = input.key();
                let got: Vec<_> = db.scan_prefix(&prefix).expect("scan_prefix").collect();
                let want: Vec<_> = model
                    .iter()
                    .filter(|(k, _)| k.starts_with(&prefix))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(got, want, "scan_prefix {prefix:?}");
            }
            _ => db.flush().expect("flush"),
        }
    }
    let got: Vec<_> = db.scan(..).expect("scan").collect();
    let want: Vec<_> = model.into_iter().collect();
    assert_eq!(got, want, "final scan");
});
