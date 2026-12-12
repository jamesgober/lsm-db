//! Fuzz the manifest parser, version 2 included (since 1.13): arbitrary
//! text as a manifest must never make an open, a read, a compaction, or a
//! rebuild panic, or touch a file outside the store's directory.
//!
//! A real store that separates values is built with runs and value files,
//! then its manifest is replaced. The first input byte picks how: an odd
//! byte writes the rest as the whole manifest; an even one puts a valid
//! version 2 header and `next_seq` line before it, so the fuzzer's lines
//! reach the run and value-file line parsers.

#![no_main]

use libfuzzer_sys::fuzz_target;
use lsm_db::{Lsm, LsmConfig};

fn config() -> LsmConfig {
    LsmConfig::new()
        .compaction_trigger(usize::MAX)
        .value_separation(16)
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let Ok(dir) = tempfile::tempdir() else {
        return;
    };
    let p = dir.path();
    {
        let Ok(db) = Lsm::open_with(p, config()) else {
            return;
        };
        for round in 0..2u8 {
            let _ = db.put([b'k', round], vec![round; 100]);
            let _ = db.put(b"small", [round]);
            let _ = db.flush();
        }
        if db.close().is_err() {
            return;
        }
    }
    let manifest = if mode % 2 == 1 {
        rest.to_vec()
    } else {
        let mut text = b"LSMDB-MANIFEST v2\nnext_seq=9\n".to_vec();
        text.extend_from_slice(rest);
        text
    };
    let _ = std::fs::write(p.join("MANIFEST"), manifest);

    if let Ok(db) = Lsm::open(p) {
        let _ = db.get(b"k\x00");
        let _ = db.get(b"small");
        if let Ok(scan) = db.scan(..) {
            let _ = scan.count();
        }
        let _ = db.compact();
        drop(db);
    }
    let _ = Lsm::rebuild_manifest(p);
});
