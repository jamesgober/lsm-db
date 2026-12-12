//! Fuzz the value-file read path (since 1.13): arbitrary bytes as a value
//! file must never make an open, a read, a scan, or a compaction panic,
//! over-allocate, or read past the file.
//!
//! A real store that separates values is built with one value file, then
//! the file is replaced. The first input byte picks how: an odd byte writes
//! the rest as the whole file; an even one wraps the rest in a valid magic
//! and footer, and writes a manifest whose size matches, so the fuzzer's
//! bytes reach the record decoder through the runs' pointers. The second
//! byte sets how much of the file the manifest counts as live, so the
//! compaction at the end rewrites the file (reading every record) or
//! carries the pointers.

#![no_main]

use libfuzzer_sys::fuzz_target;
use lsm_db::{Lsm, LsmConfig};

const KEYS: [&[u8]; 3] = [b"a", b"b", b"c"];

fn config() -> LsmConfig {
    LsmConfig::new()
        .compaction_trigger(usize::MAX)
        .value_separation(16)
}

fn crc32c(bytes: &[u8]) -> u32 {
    lsm_db::format::crc32c(bytes)
}

fn wrap(records: &[u8]) -> Vec<u8> {
    let mut file = b"LSMVAL01".to_vec();
    file.extend_from_slice(records);
    // A record count that fits any data: one, or none for no data.
    let count = u64::from(!records.is_empty());
    let data_end = file.len() as u64;
    let mut footer = Vec::new();
    footer.extend_from_slice(&count.to_le_bytes());
    footer.extend_from_slice(&data_end.to_le_bytes());
    let crc = crc32c(&footer);
    footer.extend_from_slice(&crc.to_le_bytes());
    footer.extend_from_slice(b"LSMVFT01");
    file.extend_from_slice(&footer);
    file
}

fuzz_target!(|data: &[u8]| {
    let [mode, live, rest @ ..] = data else {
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
        for (i, key) in KEYS.iter().enumerate() {
            let _ = db.put(key, vec![i as u8; 40 + i * 30]);
        }
        let _ = db.put(b"small", b"1");
        if db.close().is_err() {
            return;
        }
    }
    let name = "val-0000000000.vlog";
    let Ok(manifest) = std::fs::read_to_string(p.join("MANIFEST")) else {
        return;
    };
    if mode % 2 == 1 {
        let _ = std::fs::write(p.join(name), rest);
    } else {
        let file = wrap(rest);
        let size = rest.len() as u64;
        let live = size * u64::from(*live) / 255;
        let mut text = String::new();
        for line in manifest.lines() {
            if line.starts_with(name) {
                text.push_str(&format!("{name} {size} {live}\n"));
            } else {
                text.push_str(line);
                text.push('\n');
            }
        }
        let _ = std::fs::write(p.join(name), file);
        let _ = std::fs::write(p.join("MANIFEST"), text);
    }

    if let Ok(db) = Lsm::open_with(p, config()) {
        for key in KEYS {
            let _ = db.get(key);
        }
        let _ = db.get(b"small");
        if let Ok(scan) = db.scan(..) {
            let _ = scan.count();
        }
        let _ = db.put(b"d", [7u8; 64]);
        let _ = db.compact();
        let _ = db.get(b"a");
    }
});
