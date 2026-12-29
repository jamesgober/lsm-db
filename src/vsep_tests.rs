//! Value separation: the engine's own tests, crash images included.
//!
//! A crash image is a copy of the store taken at a named step of a flush or
//! compaction ([`crate::fault::image_at`]): the files as they stood when the
//! process could have died there. Each image is opened as a store and must
//! hold every acknowledged write, with every pointer leading to its value.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::*;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// The threshold every test uses: values of 1 KiB and up are separated.
const MIN: usize = 1024;

fn config() -> LsmConfig {
    LsmConfig::new()
        .compaction_trigger(usize::MAX)
        .value_separation(MIN)
}

fn big(tag: u8, n: usize) -> Vec<u8> {
    (0..n).map(|i| tag.wrapping_add((i % 251) as u8)).collect()
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn value_files(dir: &Path) -> Vec<String> {
    names(dir)
        .into_iter()
        .filter(|n| vlog::seq_of(n).is_some())
        .collect()
}

fn manifest_header(dir: &Path) -> String {
    fs::read_to_string(dir.join(manifest::MANIFEST))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned()
}

fn contents(db: &Lsm) -> Model {
    db.scan(..).unwrap().collect()
}

/// Every key of `model` reads back by `get`, a full scan is `model`, and the
/// reads of keys alone say the same without a value file.
fn check(db: &Lsm, model: &Model, what: &str) {
    assert_eq!(&contents(db), model, "{what}: scan");
    let _ = vlog::value_reads::take();
    let keys: Vec<Vec<u8>> = db.scan_keys(..).unwrap().collect();
    assert!(keys.iter().eq(model.keys()), "{what}: scan_keys");
    for k in model.keys() {
        assert!(db.contains(k).unwrap(), "{what}: contains");
    }
    assert_eq!(vlog::value_reads::take(), 0, "{what}: value files read");
    for (k, v) in model {
        assert_eq!(db.get(k).unwrap().as_ref(), Some(v), "{what}: get");
    }
}

fn apply(db: &Lsm, model: &mut Model, ops: &[(&[u8], Option<Vec<u8>>)]) {
    for (k, v) in ops {
        match v {
            Some(v) => {
                db.put(k, v).unwrap();
                let _ = model.insert(k.to_vec(), v.clone());
            }
            None => {
                db.delete(k).unwrap();
                let _ = model.remove(*k);
            }
        }
    }
}

#[test]
fn test_large_values_go_to_value_files() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    let large = big(1, 5000);
    db.put(b"big", &large).unwrap();
    db.put(b"edge", big(2, MIN)).unwrap();
    db.put(b"small", big(3, MIN - 1)).unwrap();
    db.flush().unwrap();

    assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v2");
    assert_eq!(value_files(dir.path()), vec![vlog::file_name(0)]);
    let space = db.value_space();
    assert_eq!(space.files(), 1);
    assert_eq!(space.bytes(), space.live_bytes());
    // The run holds the small value and the pointers, not the large ones.
    let run = fs::read(dir.path().join(manifest::run_filename(0))).unwrap();
    assert!(run.windows(64).all(|w| w != &large[..64]));
    assert!(run.windows(64).any(|w| w == &big(3, MIN - 1)[..64]));

    let mut model = Model::new();
    let _ = model.insert(b"big".to_vec(), large);
    let _ = model.insert(b"edge".to_vec(), big(2, MIN));
    let _ = model.insert(b"small".to_vec(), big(3, MIN - 1));
    check(&db, &model, "flushed");
    drop(db);
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    check(&db, &model, "reopened");
}

#[test]
fn test_compaction_moves_pointers_and_leaves_values() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    let mut model = Model::new();
    for round in 0..3u8 {
        for i in 0..4u8 {
            let key = [b'k', round, i];
            apply(&db, &mut model, &[(&key, Some(big(round * 4 + i, 3000)))]);
        }
        db.flush().unwrap();
    }
    let files = value_files(dir.path());
    assert_eq!(files.len(), 3);
    let sizes: Vec<u64> = files
        .iter()
        .map(|f| fs::metadata(dir.path().join(f)).unwrap().len())
        .collect();
    db.compact_now().unwrap();
    assert_eq!(db.run_count(), 1);
    // The same files, untouched; no value was written again.
    assert_eq!(value_files(dir.path()), files);
    let after: Vec<u64> = files
        .iter()
        .map(|f| fs::metadata(dir.path().join(f)).unwrap().len())
        .collect();
    assert_eq!(after, sizes);
    let run = names(dir.path())
        .into_iter()
        .find(|n| manifest::seq_of(n).is_some())
        .unwrap();
    assert!(fs::metadata(dir.path().join(run)).unwrap().len() < 2048);
    check(&db, &model, "compacted");
}

/// A file whose records are mostly overwritten is rewritten by the next
/// compaction, which the one that found the garbage asks for.
#[test]
fn test_a_file_past_the_bound_is_rewritten() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    let mut model = Model::new();
    for i in 0..4u8 {
        apply(&db, &mut model, &[(&[b'a', i], Some(big(i, 2000)))]);
    }
    db.flush().unwrap();
    let first = vlog::file_name(0);
    // Overwrite three of the four, delete nothing: the first file keeps a
    // quarter of its bytes live.
    for i in 0..3u8 {
        apply(&db, &mut model, &[(&[b'a', i], Some(big(i + 100, 2000)))]);
    }
    db.flush().unwrap();
    assert!(value_files(dir.path()).contains(&first));
    // The merge counts the garbage, and asks the background compactor for
    // the rewrite, though the run count would not.
    db.compact_now().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while value_files(dir.path()).contains(&first) {
        assert!(std::time::Instant::now() < deadline, "not rewritten");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    settle(&db);
    let space = db.value_space();
    assert_eq!(space.bytes(), space.live_bytes());
    check(&db, &model, "after the rewrite");
    drop(db);
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    check(&db, &model, "reopened");
}

#[test]
fn test_garbage_below_the_bound_stays() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config().value_file_rewrite(80)).unwrap();
    let mut model = Model::new();
    for i in 0..4u8 {
        apply(&db, &mut model, &[(&[b'a', i], Some(big(i, 2000)))]);
    }
    db.flush().unwrap();
    // Half garbage, under the bound of 80.
    apply(&db, &mut model, &[(b"a\x00", None), (b"a\x01", None)]);
    db.flush().unwrap();
    db.compact_now().unwrap();
    db.compact_now().unwrap();
    assert!(value_files(dir.path()).contains(&vlog::file_name(0)));
    let space = db.value_space();
    assert_eq!(space.live_bytes() * 2, space.bytes());
    check(&db, &model, "kept");
}

/// A file no run points into goes at the compaction that finds it so,
/// without a rewrite.
#[test]
fn test_a_wholly_dead_file_goes() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    let mut model = Model::new();
    apply(&db, &mut model, &[(b"x", Some(big(1, 4000)))]);
    db.flush().unwrap();
    apply(
        &db,
        &mut model,
        &[(b"x", None), (b"y", Some(b"small".to_vec()))],
    );
    db.flush().unwrap();
    db.compact_now().unwrap();
    assert!(value_files(dir.path()).is_empty());
    assert_eq!(db.value_space(), ValueSpace::default());
    check(&db, &model, "dead file dropped");
}

#[test]
fn test_secure_compact_wipes_value_files() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("db");
    let db = Lsm::open_with(&dir, config().secure_delete(true)).unwrap();
    // A pattern no other value in the store contains.
    let secret: Vec<u8> = b"SECRET-".iter().copied().cycle().take(4096).collect();
    db.put(b"secret", &secret).unwrap();
    db.put(b"other", big(5, 4096)).unwrap();
    db.flush().unwrap();
    // A second name for the value file shows what its removal left.
    let links = root.path().join("links");
    fs::create_dir_all(&links).unwrap();
    let link = links.join("v");
    fs::hard_link(dir.join(vlog::file_name(0)), &link).unwrap();
    db.delete(b"secret").unwrap();
    // Below the background bound: only the purge rewrites the file.
    db.compact().unwrap();
    assert!(!dir.join(vlog::file_name(0)).exists());
    let left = fs::read(&link).unwrap();
    assert!(left.iter().all(|&b| b == 0), "the old value file is zeroed");
    for name in names(&dir).into_iter().filter(|n| n != "LOCK") {
        let bytes = fs::read(dir.join(&name)).unwrap();
        assert!(
            !bytes.windows(64).any(|w| w == &secret[..64]),
            "{name} still holds the deleted value"
        );
    }
    assert_eq!(db.get(b"other").unwrap(), Some(big(5, 4096)));
    assert_eq!(db.get(b"secret").unwrap(), None);
}

#[test]
fn test_a_store_that_does_not_opt_in_stays_version_1() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(usize::MAX)).unwrap();
    for i in 0..3u8 {
        db.put([i], big(i, 50_000)).unwrap();
        db.flush().unwrap();
    }
    db.compact_now().unwrap();
    assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v1");
    assert!(value_files(dir.path()).is_empty());
    assert_eq!(db.value_space(), ValueSpace::default());
}

/// Opting in turns an existing store's manifest to version 2 at the open;
/// its large values in runs move to value files at the next compaction.
/// Opened later without the setting it stays version 2 and reads them all.
#[test]
fn test_opting_in_is_one_way() {
    let dir = tempfile::tempdir().unwrap();
    let mut model = Model::new();
    {
        let db =
            Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(usize::MAX)).unwrap();
        apply(
            &db,
            &mut model,
            &[
                (b"old-big", Some(big(1, 9000))),
                (b"old-small", Some(b"s".to_vec())),
            ],
        );
        db.flush().unwrap();
    }
    assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v1");
    {
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v2");
        check(&db, &model, "opted in");
        apply(&db, &mut model, &[(b"new-big", Some(big(2, 9000)))]);
        db.flush().unwrap();
        db.compact_now().unwrap();
        // Both large values are in value files now.
        let space = db.value_space();
        assert_eq!(space.files(), 2);
        let run = names(dir.path())
            .into_iter()
            .find(|n| manifest::seq_of(n).is_some())
            .unwrap();
        assert!(fs::metadata(dir.path().join(run)).unwrap().len() < 1024);
        check(&db, &model, "compacted");
    }
    let db = Lsm::open_with(dir.path(), LsmConfig::new().compaction_trigger(usize::MAX)).unwrap();
    assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v2");
    check(&db, &model, "opened without the setting");
    let files = value_files(dir.path());
    apply(&db, &mut model, &[(b"later-big", Some(big(3, 9000)))]);
    db.flush().unwrap();
    assert_eq!(
        value_files(dir.path()),
        files,
        "new values stay in the runs"
    );
    check(&db, &model, "after a flush without the setting");
}

/// What a build before 1.13 leaves after its `rebuild_manifest`: a version 1
/// manifest naming the runs, with the value files beside it. 1.13 takes the
/// files back and writes version 2 again.
#[test]
fn test_a_version_1_manifest_beside_value_files_is_restored() {
    let dir = tempfile::tempdir().unwrap();
    let mut model = Model::new();
    let runs = {
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        apply(
            &db,
            &mut model,
            &[(b"a", Some(big(1, 5000))), (b"b", Some(b"small".to_vec()))],
        );
        db.flush().unwrap();
        apply(&db, &mut model, &[(b"c", Some(big(2, 5000)))]);
        db.flush().unwrap();
        db.engine
            .read_guard()
            .runs
            .iter()
            .map(|r| r.file_name())
            .collect::<Vec<_>>()
    };
    Manifest::store(dir.path(), 3, &runs, None).unwrap();
    assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v1");

    let db = Lsm::open(dir.path()).unwrap();
    assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v2");
    assert_eq!(value_files(dir.path()).len(), 2);
    check(&db, &model, "restored");
    db.compact_now().unwrap();
    check(&db, &model, "compacted after the restore");
}

#[test]
fn test_rebuild_manifest_keeps_value_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut model = Model::new();
    {
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        apply(&db, &mut model, &[(b"a", Some(big(1, 5000)))]);
        db.flush().unwrap();
        apply(
            &db,
            &mut model,
            &[(b"a", Some(big(2, 5000))), (b"b", Some(big(3, 6000)))],
        );
        db.flush().unwrap();
    }
    fs::remove_file(dir.path().join(manifest::MANIFEST)).unwrap();
    assert!(matches!(
        Lsm::open(dir.path()),
        Err(Error::Corruption { .. })
    ));
    assert_eq!(Lsm::rebuild_manifest(dir.path()).unwrap(), 2);
    assert_eq!(manifest_header(dir.path()), "LSMDB-MANIFEST v2");
    let db = Lsm::open(dir.path()).unwrap();
    check(&db, &model, "rebuilt");
    db.compact_now().unwrap();
    check(&db, &model, "compacted after the rebuild");
}

#[test]
fn test_a_newer_manifest_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        db.put(b"a", big(1, 5000)).unwrap();
        db.flush().unwrap();
    }
    let text = fs::read_to_string(dir.path().join(manifest::MANIFEST)).unwrap();
    let newer = text.replacen("LSMDB-MANIFEST v2", "LSMDB-MANIFEST v3", 1);
    fs::write(dir.path().join(manifest::MANIFEST), &newer).unwrap();
    let before = names(dir.path());
    for err in [
        Lsm::open(dir.path()).unwrap_err(),
        Lsm::open_with(dir.path(), config()).unwrap_err(),
        Lsm::rebuild_manifest(dir.path()).unwrap_err(),
    ] {
        assert!(
            matches!(
                err,
                Error::NewerFormat {
                    what: "manifest",
                    version: 3
                }
            ),
            "{err}"
        );
    }
    assert_eq!(names(dir.path()), before);
    assert_eq!(
        fs::read_to_string(dir.path().join(manifest::MANIFEST)).unwrap(),
        newer
    );
}

#[test]
fn test_a_missing_value_file_refuses_the_open() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        db.put(b"a", big(1, 5000)).unwrap();
        db.flush().unwrap();
    }
    fs::remove_file(dir.path().join(vlog::file_name(0))).unwrap();
    let before = names(dir.path());
    assert!(matches!(
        Lsm::open(dir.path()),
        Err(Error::Corruption { .. })
    ));
    assert_eq!(names(dir.path()), before, "nothing removed");
}

/// A pointer into a file the manifest does not name is an error, never a
/// value read from somewhere else.
#[test]
fn test_a_dangling_pointer_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let runs = {
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        db.put(b"a", big(1, 5000)).unwrap();
        db.put(b"b", b"small").unwrap();
        db.flush().unwrap();
        db.engine
            .read_guard()
            .runs
            .iter()
            .map(|r| r.file_name())
            .collect::<Vec<_>>()
    };
    // A manifest that leaves the value file out: the open removes it as an
    // orphan, and the pointer has nothing to lead to.
    Manifest::store(dir.path(), 2, &runs, Some(&[])).unwrap();
    let db = Lsm::open(dir.path()).unwrap();
    assert!(value_files(dir.path()).is_empty());
    assert_eq!(db.get(b"b").unwrap(), Some(b"small".to_vec()));
    assert!(matches!(db.get(b"a"), Err(Error::Corruption { .. })));
    assert!(matches!(db.scan(..), Err(Error::Corruption { .. })));
    db.put(b"c", b"1").unwrap();
    db.flush().unwrap();
    assert!(matches!(db.compact_now(), Err(Error::Corruption { .. })));
}

#[test]
fn test_a_damaged_value_record_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    {
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        db.put(b"a", big(1, 5000)).unwrap();
        db.flush().unwrap();
    }
    let path = dir.path().join(vlog::file_name(0));
    let mut bytes = fs::read(&path).unwrap();
    bytes[100] ^= 0x40;
    fs::write(&path, &bytes).unwrap();
    let db = Lsm::open(dir.path()).unwrap();
    assert!(matches!(db.get(b"a"), Err(Error::Corruption { .. })));
}

// ---------------------------------------------------------------------------
// Failures and crash images.
// ---------------------------------------------------------------------------

/// The steps of a flush that writes a value file, in order.
const FLUSH_POINTS: &[&str] = &[
    "write value file",
    "install value file",
    "write flushed run",
    "install flushed run",
    "sync directory",
    "write manifest",
    "install manifest",
    "rename manifest over the old one",
    "sync manifest directory",
];

/// The steps of a compaction that rewrites a value file, in order.
const COMPACTION_POINTS: &[&str] = &[
    "write compacted values",
    "install compacted values",
    "write compacted run",
    "install compacted run",
    "sync directory",
    "write manifest",
    "install manifest",
    "rename manifest over the old one",
    "sync manifest directory",
];

/// A flush, failed at each step before its commit: the error is returned,
/// every write stays readable, nothing of the flush is left on disk, and
/// the next flush succeeds.
#[test]
fn test_a_failed_flush_leaves_no_value_file() {
    for &point in &FLUSH_POINTS[..8] {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(dir.path(), config()).unwrap();
        let mut model = Model::new();
        apply(&db, &mut model, &[(b"a", Some(big(1, 3000)))]);
        db.flush().unwrap();
        apply(
            &db,
            &mut model,
            &[(b"a", Some(big(2, 3000))), (b"b", Some(big(3, 3000)))],
        );
        let before = names(dir.path());
        crate::fault::arm(point);
        assert!(db.flush().is_err(), "{point}");
        assert_eq!(names(dir.path()), before, "{point}: files left");
        check(&db, &model, point);
        db.flush().unwrap();
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        check(&db, &model, point);
    }
}

#[test]
fn test_a_failed_rewrite_leaves_the_files_as_they_were() {
    for &point in &COMPACTION_POINTS[..8] {
        let dir = tempfile::tempdir().unwrap();
        let (db, model) = garbage_store(dir.path(), config());
        let before = names(dir.path());
        crate::fault::arm(point);
        assert!(db.compact_now().is_err(), "{point}");
        assert_eq!(names(dir.path()), before, "{point}: files changed");
        check(&db, &model, point);
        db.compact_now().unwrap();
        check(&db, &model, point);
    }
}

/// A store whose first value file is three quarters garbage, already
/// counted: its next compaction rewrites that file. It is built with a bound
/// the garbage does not reach, so the background compactor leaves it, and
/// opened again with `config`.
fn garbage_store(dir: &Path, config: LsmConfig) -> (Lsm, Model) {
    let db = Lsm::open_with(dir, config.clone().value_file_rewrite(99)).unwrap();
    let mut model = Model::new();
    for i in 0..4u8 {
        apply(&db, &mut model, &[(&[b'k', i], Some(big(i, 2500)))]);
    }
    apply(&db, &mut model, &[(b"s", Some(b"small".to_vec()))]);
    db.flush().unwrap();
    for i in 0..3u8 {
        apply(&db, &mut model, &[(&[b'k', i], Some(big(i + 50, 2500)))]);
    }
    apply(&db, &mut model, &[(b"s", None)]);
    db.flush().unwrap();
    db.compact_now().unwrap();
    drop(db);
    let db = Lsm::open_with(dir, config).unwrap();
    assert!(
        !db.engine
            .to_rewrite(&db.engine.read_guard().values, false)
            .is_empty()
    );
    // One more run, so the rewrite also merges.
    apply(&db, &mut model, &[(b"late", Some(big(9, 2500)))]);
    db.flush().unwrap();
    (db, model)
}

/// Open `image` and check it holds `model` exactly, every pointer leading to
/// its value, and that it goes on working: a compaction that rewrites every
/// value file with garbage, and a reopen.
fn check_image(image: &Path, model: &Model, what: &str) {
    let db = Lsm::open_with(image, config())
        .unwrap_or_else(|e| panic!("{what}: the image does not open: {e}"));
    check(&db, model, what);
    // Every file the manifest names is there, and nothing else is a value
    // file.
    let named: Vec<String> = db
        .engine
        .read_guard()
        .values
        .keys()
        .map(|&s| vlog::file_name(s))
        .collect();
    assert_eq!(value_files(image), named, "{what}: value files");
    db.compact().unwrap();
    let _ = db.engine.compact_once(true).unwrap();
    check(&db, model, what);
    drop(db);
    let db = Lsm::open(image).unwrap();
    check(&db, model, what);
}

/// A crash at each step of a flush that writes a value file. Before the
/// manifest names the run, the store is as it was before the flush (with
/// the `durability` feature the write-ahead log brings the writes back);
/// from then on it holds the flush. No pointer is ever left without its
/// value.
#[test]
fn test_a_crash_at_each_step_of_a_flush() {
    for &point in FLUSH_POINTS {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("db");
        let image = root.path().join("image");
        let db = Lsm::open_with(&dir, config()).unwrap();
        let mut before = Model::new();
        apply(
            &db,
            &mut before,
            &[
                (b"a", Some(big(1, 3000))),
                (b"b", Some(big(2, 3000))),
                (b"c", Some(b"small".to_vec())),
            ],
        );
        db.flush().unwrap();
        let mut after = before.clone();
        apply(
            &db,
            &mut after,
            &[
                (b"a", Some(big(3, 3000))),
                (b"b", None),
                (b"c", Some(big(4, 3000))),
                (b"d", Some(big(5, 3000))),
            ],
        );
        crate::fault::image_at(point, &dir, &image);
        db.flush().unwrap();
        assert!(crate::fault::image_taken(), "{point} was not reached");
        drop(db);
        let committed = point == "sync manifest directory";
        let expect = if committed || cfg!(feature = "durability") {
            &after
        } else {
            &before
        };
        check_image(&image, expect, point);
    }
}

/// A crash at each step of a compaction that rewrites a value file: the
/// store holds the same data whichever side of the commit the crash fell.
#[test]
fn test_a_crash_at_each_step_of_a_rewrite() {
    for &point in COMPACTION_POINTS {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("db");
        let image = root.path().join("image");
        let (db, model) = garbage_store(&dir, config());
        crate::fault::image_at(point, &dir, &image);
        db.compact_now().unwrap();
        assert!(crate::fault::image_taken(), "{point} was not reached");
        drop(db);
        check_image(&image, &model, point);
    }
}

/// A crash at each step of a compaction that only carries pointers.
#[test]
fn test_a_crash_at_each_step_of_a_merge() {
    for &point in &COMPACTION_POINTS[2..] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("db");
        let image = root.path().join("image");
        let db = Lsm::open_with(&dir, config()).unwrap();
        let mut model = Model::new();
        for round in 0..3u8 {
            apply(
                &db,
                &mut model,
                &[
                    (&[b'k', round], Some(big(round, 3000))),
                    (b"k\x00", Some(big(round + 9, 3000))),
                ],
            );
            db.flush().unwrap();
        }
        crate::fault::image_at(point, &dir, &image);
        db.compact_now().unwrap();
        assert!(crate::fault::image_taken(), "{point} was not reached");
        drop(db);
        check_image(&image, &model, point);
    }
}

/// A crash while a replaced value file is being wiped: the manifest no
/// longer names it, so the open wipes what is left.
#[test]
fn test_a_crash_during_a_wipe_leaves_an_orphan() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("db");
    let image = root.path().join("image");
    let (db, model) = garbage_store(&dir, config().secure_delete(true));
    crate::fault::image_at("sync manifest directory", &dir, &image);
    db.compact_now().unwrap();
    drop(db);
    // Half the replaced file zeroed, as a wipe cut short leaves it.
    let old = image.join(vlog::file_name(0));
    let mut bytes = fs::read(&old).unwrap();
    let half = bytes.len() / 2;
    bytes[..half].fill(0);
    fs::write(&old, &bytes).unwrap();
    let db = Lsm::open_with(&image, config().secure_delete(true)).unwrap();
    assert!(!old.exists());
    check(&db, &model, "after the wipe was cut short");
}

/// The order of a flush and a compaction: each value file is written,
/// synced, and renamed before its run is finished, and both are in place
/// before the manifest names them.
#[test]
fn test_value_files_are_durable_before_their_runs() {
    fn position(trace: &[&str], point: &str) -> usize {
        trace
            .iter()
            .position(|p| *p == point)
            .unwrap_or_else(|| panic!("{point} not in {trace:?}"))
    }
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    db.put(b"a", big(1, 3000)).unwrap();
    let _ = crate::fault::take_trace();
    db.flush().unwrap();
    let trace = crate::fault::take_trace();
    let order = [
        "write value file",
        "install value file",
        "write flushed run",
        "install flushed run",
        "sync directory",
        "install manifest",
    ];
    for pair in order.windows(2) {
        assert!(
            position(&trace, pair[0]) < position(&trace, pair[1]),
            "{trace:?}"
        );
    }

    drop(db);
    let (db, _) = garbage_store(dir.path().join("g").as_path(), config());
    let _ = crate::fault::take_trace();
    db.compact_now().unwrap();
    let trace = crate::fault::take_trace();
    for pair in COMPACTION_POINTS[..8].windows(2) {
        assert!(
            position(&trace, pair[0]) < position(&trace, pair[1]),
            "{trace:?}"
        );
    }
}

/// Compact until no value file is past the bound.
fn settle(db: &Lsm) {
    loop {
        while !db.engine.compact_once(false).unwrap() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if db
            .engine
            .to_rewrite(&db.engine.read_guard().values, false)
            .is_empty()
        {
            return;
        }
    }
}

/// Random work against a model, with a small threshold and bound so that
/// values move between runs and value files, files fill with garbage and
/// are rewritten, and stores reopen in between.
#[test]
fn test_random_work_matches_a_model() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for round in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let cfg = LsmConfig::new()
            .compaction_trigger(3)
            .value_separation(256)
            .value_file_rewrite(30)
            .memtable_capacity(16 * 1024)
            .secure_delete(round % 2 == 1);
        let mut db = Lsm::open_with(dir.path(), cfg.clone()).unwrap();
        let mut model = Model::new();
        for step in 0..1000 {
            let key = format!("k{:03}", next() % 120).into_bytes();
            match next() % 20 {
                0..=9 => {
                    let len = match next() % 3 {
                        0 => (next() % 200) as usize,
                        _ => 256 + (next() % 2000) as usize,
                    };
                    let value = big((next() % 251) as u8, len);
                    db.put(&key, &value).unwrap();
                    let _ = model.insert(key, value);
                }
                10..=13 => {
                    db.delete(&key).unwrap();
                    let _ = model.remove(&key);
                }
                14 | 15 => {
                    assert_eq!(
                        db.get(&key).unwrap(),
                        model.get(&key).cloned(),
                        "step {step}"
                    );
                }
                16 => db.flush().unwrap(),
                17 => db.compact().unwrap(),
                18 => {
                    drop(db);
                    db = Lsm::open_with(dir.path(), cfg.clone()).unwrap();
                }
                _ => assert_eq!(contents(&db), model, "step {step}"),
            }
        }
        db.compact().unwrap();
        settle(&db);
        check(&db, &model, "end");
        let space = db.value_space();
        // At bound 30 the files hold at most 100/70 of the live bytes.
        assert!(space.bytes() * 70 <= space.live_bytes() * 100, "{space:?}");
        if let Some(e) = db.take_compaction_error() {
            panic!("background compaction failed: {e}");
        }
        drop(db);
        let db = Lsm::open(dir.path()).unwrap();
        check(&db, &model, "reopened");
        // Nothing left on disk that the manifest does not name.
        let named: Vec<PathBuf> = db
            .engine
            .read_guard()
            .values
            .keys()
            .map(|&s| dir.path().join(vlog::file_name(s)))
            .collect();
        let found: Vec<PathBuf> = value_files(dir.path())
            .into_iter()
            .map(|n| dir.path().join(n))
            .collect();
        assert_eq!(found, named);
    }
}

/// The reads of keys alone never read a value file, whether the key is
/// separated, in a run, in the buffer, deleted, or absent; `get` and `scan`
/// do, which shows that the count works.
#[test]
fn test_key_reads_make_no_value_file_reads() {
    for cache in [0, 8 << 20] {
        let dir = tempfile::tempdir().unwrap();
        let db = Lsm::open_with(dir.path(), config().block_cache_capacity(cache)).unwrap();
        let mut model = Model::new();
        for round in 0..3u8 {
            for n in 0..40u8 {
                let (key, size) = ([b'k', n], if n % 2 == 0 { 4 * MIN } else { 100 });
                let value = (n % 7 != round).then(|| big(round + n, size));
                apply(&db, &mut model, &[(&key[..], value)]);
            }
            if round < 2 {
                db.flush().unwrap();
            }
        }
        let separated = db.value_space().files();
        assert!(separated > 0);

        let _ = vlog::value_reads::take();
        // Three passes, so that the blocks also come from the cache.
        for _ in 0..3 {
            for n in 0..60u8 {
                let key = [b'k', n];
                assert_eq!(db.contains(key).unwrap(), model.contains_key(&key[..]));
            }
            assert!(db.scan_keys(..).unwrap().eq(model.keys().cloned()));
            let range = vec![b'k', 5]..vec![b'k', 30];
            let keys = db.scan_keys_limit(range.clone(), 9).unwrap();
            assert!(keys.eq(model.range(range).take(9).map(|(k, _)| k.clone())));
        }
        assert_eq!(vlog::value_reads::take(), 0);

        // The same store, read with the values.
        let on_disk: Vec<u8> = vec![b'k', 2]; // deleted only in the buffer
        assert!(!db.contains(&on_disk).unwrap());
        db.flush().unwrap();
        let _ = vlog::value_reads::take();
        let _ = db.get([b'k', 4]).unwrap().unwrap();
        assert_eq!(vlog::value_reads::take(), 1);
        assert_eq!(contents(&db), model);
        assert!(vlog::value_reads::take() > 1);
    }
}

/// The one difference from `get` and `scan`: a key whose value file is damaged
/// is reported as present.
#[test]
fn test_a_key_with_a_damaged_value_is_reported_as_present() {
    let dir = tempfile::tempdir().unwrap();
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    db.put(b"a", big(1, 4 * MIN)).unwrap();
    db.put(b"b", b"small").unwrap();
    db.close().unwrap();
    let path = dir.path().join(&value_files(dir.path())[0]);
    let mut bytes = fs::read(&path).unwrap();
    bytes[2 * MIN] ^= 1;
    fs::write(&path, bytes).unwrap();

    let db = Lsm::open_with(dir.path(), config()).unwrap();
    assert!(matches!(db.get(b"a"), Err(Error::Corruption { .. })));
    assert!(db.scan(..).is_err());
    assert!(db.contains(b"a").unwrap());
    let keys: Vec<_> = db.scan_keys(..).unwrap().collect();
    assert_eq!(keys, vec![b"a".to_vec(), b"b".to_vec()]);
}
