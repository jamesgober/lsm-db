// The writes behind the golden stores in `tests/data/golden-v1` (written by
// lsm-db 1.12.1) and `tests/data/golden-v2` (written by 1.13.0, with value
// separation at 1 KiB). Included by `tests/golden.rs` and by the `compat`
// crate, so every build runs exactly the same writes.

use std::collections::BTreeMap;

/// A store the workload writes to.
pub trait GoldenStore {
    fn put(&self, key: &[u8], value: &[u8]);
    fn delete(&self, key: &[u8]);
    fn flush(&self);
    fn compact(&self);
}

/// The separation threshold of the version 2 golden store.
pub const GOLDEN_MIN: usize = 1024;

fn golden_value(tag: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| tag.wrapping_add((i % 251) as u8))
        .collect()
}

fn key(i: u32) -> Vec<u8> {
    format!("key{i:03}").into_bytes()
}

/// Small and large values, overwrites, deletes, four flushes and a
/// compaction, ending with three runs.
pub fn golden_workload(db: &impl GoldenStore) {
    for i in 0..40u32 {
        let len = if i % 4 == 0 { 3000 } else { 40 };
        db.put(&key(i), &golden_value(i as u8, len));
    }
    db.flush();
    for i in (0..40u32).step_by(3) {
        db.delete(&key(i));
    }
    for i in (1..40u32).step_by(5) {
        db.put(&key(i), &golden_value(i as u8 + 100, 2500));
    }
    db.flush();
    db.compact();
    for i in 40..50u32 {
        db.put(&key(i), &golden_value(i as u8, 5000));
    }
    db.delete(&key(1));
    db.flush();
    db.put(b"tail", b"t");
    db.flush();
}

/// What the workload leaves: the model a golden store must read back as.
pub struct GoldenModel(pub std::cell::RefCell<BTreeMap<Vec<u8>, Vec<u8>>>);

impl GoldenStore for GoldenModel {
    fn put(&self, key: &[u8], value: &[u8]) {
        let _ = self.0.borrow_mut().insert(key.to_vec(), value.to_vec());
    }
    fn delete(&self, key: &[u8]) {
        let _ = self.0.borrow_mut().remove(key);
    }
    fn flush(&self) {}
    fn compact(&self) {}
}

pub fn golden_expected() -> BTreeMap<Vec<u8>, Vec<u8>> {
    let model = GoldenModel(std::cell::RefCell::new(BTreeMap::new()));
    golden_workload(&model);
    model.0.into_inner()
}

/// The files of a store that the format fixes: the manifest, runs, and
/// value files, by name.
pub fn golden_files(dir: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        let fixed = name == "MANIFEST"
            || (name.starts_with("run-") && name.ends_with(".sst"))
            || (name.starts_with("val-") && name.ends_with(".vlog"));
        if fixed {
            let bytes = std::fs::read(dir.join(&name)).unwrap();
            let _ = files.insert(name, bytes);
        }
    }
    files
}
