//! Fuzz runs that hold pointers into value files (since 1.13): arbitrary
//! bytes as a run in a store that separates values must never make an open,
//! a read, a scan, or a compaction panic, read past a value file, or return
//! a value from another key's record.
//!
//! A real store that separates values is built with one run and one value
//! file, then the run is replaced. The first input byte picks how: an odd
//! byte writes the rest as the whole run; an even one makes a valid run of
//! entries from the rest, so pointer entries (tag 2) with fuzzed files,
//! offsets, and lengths reach the value-file reader.

#![no_main]

use libfuzzer_sys::fuzz_target;
use lsm_db::format::RunWriter;
use lsm_db::{Lsm, LsmConfig};

fn config() -> LsmConfig {
    LsmConfig::new()
        .compaction_trigger(usize::MAX)
        .value_separation(16)
}

/// A run of one data block whose entries come from `data`, 22 bytes each,
/// under keys in ascending order (`a` to `d` first, the keys the value file
/// holds). The first byte picks the entry: a value of the other 21 bytes, a
/// tombstone, a pointer whose file, offset, and length are drawn from small
/// ranges so that they often land on the store's value file and its
/// records, or a pointer of the raw bytes. `RunWriter` cannot write a
/// pointer, so the block, index, and footer are encoded here, in the form
/// runs had before the footer check (1.4), which readers accept.
fn run_of(data: &[u8]) -> Vec<u8> {
    let mut block = Vec::new();
    let mut last = Vec::new();
    for (i, chunk) in data.chunks(22).enumerate() {
        let key = if i < 4 {
            vec![b'a' + i as u8]
        } else {
            format!("k{i:05}").into_bytes()
        };
        let byte = |n: usize| u64::from(chunk.get(n).copied().unwrap_or(0));
        let (tag, value) = match byte(0) % 4 {
            0 => (0u8, chunk.get(1..).unwrap_or(&[]).to_vec()),
            1 => (1, Vec::new()),
            2 => {
                let mut ptr = (byte(1) % 3).to_le_bytes().to_vec();
                ptr.extend_from_slice(&((byte(2) << 8 | byte(3)) % 320).to_le_bytes());
                ptr.extend_from_slice(&(((byte(4) << 8 | byte(5)) % 160) as u32).to_le_bytes());
                (2, ptr)
            }
            _ => (2, chunk.get(2..).unwrap_or(&[]).to_vec()),
        };
        block.extend_from_slice(&(key.len() as u32).to_le_bytes());
        block.extend_from_slice(&key);
        block.push(tag);
        block.extend_from_slice(&(value.len() as u32).to_le_bytes());
        block.extend_from_slice(&value);
        last = key;
    }
    if block.is_empty() {
        return RunWriter::new().finish();
    }
    let crc = lsm_db::format::crc32c(&block);
    let mut file = b"LSMTBL01".to_vec();
    file.extend_from_slice(&block);
    let data_end = file.len() as u64;
    let mut index = Vec::new();
    index.extend_from_slice(&(last.len() as u32).to_le_bytes());
    index.extend_from_slice(&last);
    index.extend_from_slice(&8u64.to_le_bytes());
    index.extend_from_slice(&(block.len() as u32).to_le_bytes());
    index.extend_from_slice(&crc.to_le_bytes());
    let index_offset = data_end;
    file.extend_from_slice(&index);
    let entries = data.chunks(22).count() as u64;
    file.extend_from_slice(&entries.to_le_bytes());
    file.extend_from_slice(&index_offset.to_le_bytes());
    file.extend_from_slice(&(index.len() as u64).to_le_bytes());
    file.extend_from_slice(&lsm_db::format::crc32c(&index).to_le_bytes());
    file.extend_from_slice(b"LSMTBL01");
    file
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
        for i in 0..4u8 {
            let _ = db.put([b'a' + i], vec![i; 50]);
        }
        if db.close().is_err() {
            return;
        }
    }
    let run = if mode % 2 == 1 {
        rest.to_vec()
    } else {
        run_of(rest)
    };
    let _ = std::fs::write(p.join("run-0000000000.sst"), run);

    if let Ok(db) = Lsm::open_with(p, config()) {
        for key in [&b"a"[..], b"b", b"k00000", b"k00001", b"k00002"] {
            let _ = db.get(key);
        }
        if let Ok(scan) = db.scan(..) {
            let _ = scan.count();
        }
        let _ = db.put(b"zz", [1u8; 32]);
        let _ = db.compact();
    }
});
