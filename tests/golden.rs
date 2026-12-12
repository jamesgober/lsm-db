//! Golden stores: the bytes this build writes, against stores written by
//! lsm-db 1.12.1 and 1.13.0 from the same writes, and those stores read back.
//!
//! A store that does not opt in to value separation must stay byte-identical
//! to what 1.12 writes; a store that does must match the 1.13.0 golden, so
//! that any change to the version 2 format fails here. The `compat` crate
//! (`compat/`) runs the published 1.12.1 itself against this build.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use lsm_db::{Lsm, LsmConfig};

include!("golden/workload.rs");

impl GoldenStore for Lsm {
    fn put(&self, key: &[u8], value: &[u8]) {
        Lsm::put(self, key, value).unwrap();
    }
    fn delete(&self, key: &[u8]) {
        Lsm::delete(self, key).unwrap();
    }
    fn flush(&self) {
        Lsm::flush(self).unwrap();
    }
    fn compact(&self) {
        Lsm::compact(self).unwrap();
    }
}

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("data")
        .join(name)
}

fn v1() -> LsmConfig {
    LsmConfig::new().compaction_trigger(usize::MAX)
}

fn v2() -> LsmConfig {
    v1().value_separation(GOLDEN_MIN)
}

fn write(config: LsmConfig) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config).unwrap();
    golden_workload(&db);
    db.close().unwrap();
    dir
}

fn assert_same(written: &Path, golden_dir: &Path) {
    let ours = golden_files(written);
    let theirs = golden_files(golden_dir);
    assert_eq!(
        ours.keys().collect::<Vec<_>>(),
        theirs.keys().collect::<Vec<_>>(),
        "file names"
    );
    for (name, bytes) in &ours {
        assert!(bytes == &theirs[name], "{name} differs from the golden");
    }
}

/// Copy the golden store `name` to a scratch directory and open it.
fn open_golden(name: &str) -> (tempfile::TempDir, Lsm) {
    let dir = tempfile::tempdir().unwrap();
    for (file, bytes) in golden_files(&golden(name)) {
        std::fs::write(dir.path().join(file), bytes).unwrap();
    }
    let db = Lsm::open(dir.path()).unwrap();
    (dir, db)
}

#[test]
fn test_a_store_without_value_separation_is_byte_identical_to_1_12() {
    let dir = write(v1());
    assert_same(dir.path(), &golden("golden-v1"));
    let manifest = std::fs::read_to_string(dir.path().join("MANIFEST")).unwrap();
    assert!(manifest.starts_with("LSMDB-MANIFEST v1\n"));
}

#[test]
fn test_a_store_with_value_separation_matches_its_golden() {
    let dir = write(v2());
    assert_same(dir.path(), &golden("golden-v2"));
}

#[test]
fn test_both_goldens_read_back() {
    let expected = golden_expected();
    for name in ["golden-v1", "golden-v2"] {
        let (_dir, db) = open_golden(name);
        let got: std::collections::BTreeMap<_, _> = db.scan(..).unwrap().collect();
        assert_eq!(got, expected, "{name}");
        for (k, v) in &expected {
            assert_eq!(db.get(k).unwrap().as_ref(), Some(v), "{name}");
        }
    }
    let (_dir, db) = open_golden("golden-v2");
    assert!(db.value_space().files() > 0);
    let (_dir, db) = open_golden("golden-v1");
    assert_eq!(db.value_space().files(), 0);
}
