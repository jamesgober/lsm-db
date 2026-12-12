//! lsm-db 1.12.1 (`old`) against this checkout (`new`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

include!("../../tests/golden/workload.rs");

impl GoldenStore for old::Lsm {
    fn put(&self, key: &[u8], value: &[u8]) {
        old::Lsm::put(self, key, value).unwrap();
    }
    fn delete(&self, key: &[u8]) {
        old::Lsm::delete(self, key).unwrap();
    }
    fn flush(&self) {
        old::Lsm::flush(self).unwrap();
    }
    fn compact(&self) {
        old::Lsm::compact(self).unwrap();
    }
}

impl GoldenStore for new::Lsm {
    fn put(&self, key: &[u8], value: &[u8]) {
        new::Lsm::put(self, key, value).unwrap();
    }
    fn delete(&self, key: &[u8]) {
        new::Lsm::delete(self, key).unwrap();
    }
    fn flush(&self) {
        new::Lsm::flush(self).unwrap();
    }
    fn compact(&self) {
        new::Lsm::compact(self).unwrap();
    }
}

fn old_config() -> old::LsmConfig {
    old::LsmConfig::new().compaction_trigger(usize::MAX)
}

fn new_config() -> new::LsmConfig {
    new::LsmConfig::new().compaction_trigger(usize::MAX)
}

fn separated() -> new::LsmConfig {
    new_config().value_separation(GOLDEN_MIN)
}

/// Every file in `dir` but the lock (whose content is a process id), by name.
fn all_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name() != "LOCK")
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

fn header(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("MANIFEST"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned()
}

fn separated_store() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let db = new::Lsm::open_with(dir.path(), separated()).unwrap();
    golden_workload(&db);
    db.close().unwrap();
    assert_eq!(header(dir.path()), "LSMDB-MANIFEST v2");
    dir
}

/// Every file both builds write for the same writes, filter sidecars and
/// the write-ahead log included, is the same, byte for byte.
#[test]
fn a_store_that_does_not_opt_in_is_byte_identical() {
    let old_dir = tempfile::tempdir().unwrap();
    let new_dir = tempfile::tempdir().unwrap();
    {
        let db = old::Lsm::open_with(old_dir.path(), old_config()).unwrap();
        golden_workload(&db);
        db.close().unwrap();
    }
    {
        let db = new::Lsm::open_with(new_dir.path(), new_config()).unwrap();
        golden_workload(&db);
        db.close().unwrap();
    }
    let old_files = all_files(old_dir.path());
    let new_files = all_files(new_dir.path());
    assert_eq!(
        old_files.keys().collect::<Vec<_>>(),
        new_files.keys().collect::<Vec<_>>()
    );
    for (name, bytes) in &old_files {
        assert!(bytes == &new_files[name], "{name} differs");
    }
    // And each build reads the other's store.
    let expected = golden_expected();
    let db = new::Lsm::open_with(old_dir.path(), new_config()).unwrap();
    assert_eq!(db.scan(..).unwrap().collect::<BTreeMap<_, _>>(), expected);
    drop(db);
    let db = old::Lsm::open_with(new_dir.path(), old_config()).unwrap();
    assert_eq!(db.scan(..).unwrap().collect::<BTreeMap<_, _>>(), expected);
}

/// 1.12 refuses a store that separates values at open, with the error the
/// release notes name, and leaves every file as it was.
#[test]
fn an_old_build_refuses_a_separated_store_untouched() {
    for dir in [separated_store().keep(), golden_copy("golden-v2")] {
        let before = all_files(&dir);
        for err in [
            old::Lsm::open(&dir).err().unwrap(),
            old::Lsm::open_with(&dir, old_config()).err().unwrap(),
        ] {
            match err {
                old::Error::Corruption { reason } => {
                    assert_eq!(reason, "manifest header missing or unrecognised")
                }
                other => panic!("expected Corruption, got {other}"),
            }
        }
        assert_eq!(all_files(&dir), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 1.12's `rebuild_manifest` over a separated store writes a version 1
/// manifest naming its runs. 1.12 then opens it, but reads a separated value
/// as an error, never as data; what it writes goes to its own runs. 1.13
/// opens the store with every value, 1.12's writes included, and its
/// manifest at version 2 again.
#[test]
fn an_old_rebuild_then_a_new_open_loses_nothing() {
    let dir = separated_store();
    let mut expected = golden_expected();

    assert!(old::Lsm::rebuild_manifest(dir.path()).unwrap() > 0);
    assert_eq!(header(dir.path()), "LSMDB-MANIFEST v1");
    {
        let db = old::Lsm::open_with(dir.path(), old_config()).unwrap();
        assert_eq!(
            db.get(b"tail").unwrap(),
            Some(b"t".to_vec()),
            "a small value reads"
        );
        let separated_key = expected
            .iter()
            .find(|(_, v)| v.len() >= GOLDEN_MIN)
            .map(|(k, _)| k.clone())
            .unwrap();
        assert!(matches!(
            db.get(&separated_key),
            Err(old::Error::Corruption { .. })
        ));
        assert!(db.scan(..).is_err());
        db.put(b"written-by-1.12", b"kept").unwrap();
        db.put(b"key002", vec![9u8; 4000]).unwrap();
        db.close().unwrap();
        let _ = expected.insert(b"written-by-1.12".to_vec(), b"kept".to_vec());
        let _ = expected.insert(b"key002".to_vec(), vec![9u8; 4000]);
    }

    let db = new::Lsm::open(dir.path()).unwrap();
    assert_eq!(header(dir.path()), "LSMDB-MANIFEST v2");
    assert_eq!(db.scan(..).unwrap().collect::<BTreeMap<_, _>>(), expected);
    for (k, v) in &expected {
        assert_eq!(db.get(k).unwrap().as_ref(), Some(v));
    }
    db.compact().unwrap();
    assert_eq!(db.scan(..).unwrap().collect::<BTreeMap<_, _>>(), expected);
    drop(db);
    let db = new::Lsm::open(dir.path()).unwrap();
    assert_eq!(db.scan(..).unwrap().collect::<BTreeMap<_, _>>(), expected);
}

fn golden(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("tests")
        .join("data")
        .join(name)
}

fn golden_copy(name: &str) -> PathBuf {
    let dir = tempfile::tempdir().unwrap().keep();
    for (file, bytes) in golden_files(&golden(name)) {
        std::fs::write(dir.join(file), bytes).unwrap();
    }
    dir
}

/// The golden stores in this build's checked-in form match what 1.12.1 and
/// this build write now.
#[test]
fn the_goldens_are_what_the_builds_write() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = old::Lsm::open_with(dir.path(), old_config()).unwrap();
        golden_workload(&db);
        db.close().unwrap();
    }
    assert_eq!(golden_files(dir.path()), golden_files(&golden("golden-v1")));
    assert_eq!(
        golden_files(separated_store().path()),
        golden_files(&golden("golden-v2"))
    );
}

/// Write the golden stores: `golden-v1` by 1.12.1, `golden-v2` by this
/// build. Run once, by hand, when a golden is made:
/// `cargo test --manifest-path compat/Cargo.toml -- --ignored write_goldens`.
#[test]
#[ignore]
fn write_goldens() {
    let v1 = tempfile::tempdir().unwrap();
    {
        let db = old::Lsm::open_with(v1.path(), old_config()).unwrap();
        golden_workload(&db);
        db.close().unwrap();
    }
    let v2 = separated_store();
    for (name, dir) in [("golden-v1", v1.path()), ("golden-v2", v2.path())] {
        let out = golden(name);
        std::fs::create_dir_all(&out).unwrap();
        for (file, bytes) in golden_files(dir) {
            std::fs::write(out.join(file), bytes).unwrap();
        }
    }
}
