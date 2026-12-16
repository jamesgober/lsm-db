//! A power loss can bring back an older manifest while the runs it names were
//! being wiped, with the compaction's output, whole, beside them and named by
//! nothing. An open must not take that file for a leftover: it is the only
//! good copy of the data (1.13.2).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use lsm_db::{Error, Lsm, LsmConfig};

type Files = BTreeMap<PathBuf, Vec<u8>>;

fn config() -> LsmConfig {
    LsmConfig::new().secure_delete(true)
}

/// Every file of the store but the lock.
fn files(dir: &Path) -> Files {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().unwrap() != "LOCK")
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

fn is_run(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "sst")
}

/// A store as the power loss leaves it: three runs, merged into a fourth by a
/// compaction whose manifest is gone, and the three changed by `wipe`, which
/// gets the number of the run and its bytes. Returns what the store held.
fn store(dir: &Path, wipe: impl Fn(usize, &mut Vec<u8>)) -> Vec<(Vec<u8>, Vec<u8>)> {
    let db = Lsm::open_with(dir, config()).unwrap();
    for round in 0..3u8 {
        for key in 0..400u32 {
            let key_bytes = key.to_be_bytes();
            if round == 2 && key % 10 == 0 {
                db.delete(key_bytes).unwrap();
            } else if round == 0 || key % 3 == u32::from(round) {
                db.put(key_bytes, vec![round + 1; 300]).unwrap();
            }
        }
        db.flush().unwrap();
    }
    let held: Vec<_> = db.scan(..).unwrap().collect();
    db.close().unwrap();
    let before = files(dir);
    let db = Lsm::open_with(dir, config()).unwrap();
    db.compact().unwrap();
    db.close().unwrap();

    let mut number = 0;
    for (path, bytes) in &before {
        let mut bytes = bytes.clone();
        if is_run(path) {
            wipe(number, &mut bytes);
            number += 1;
        }
        fs::write(path, bytes).unwrap();
    }
    assert_eq!(number, 3);
    held
}

/// What the refused open says.
fn refusal(dir: &Path) -> &'static str {
    match Lsm::open_with(dir, config()) {
        Err(Error::Corruption { reason }) => reason,
        Err(other) => panic!("another error: {other}"),
        Ok(_) => panic!("the open went ahead"),
    }
}

fn run(n: u64) -> String {
    format!("run-{n:010}.sst")
}

/// The steps the error gives: move the files it names away, rebuild the
/// manifest, open, and read everything.
fn recover(dir: &Path, reason: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let (names, _) = reason.split_once(" missing or damaged").unwrap();
    for name in names.split(", ") {
        fs::rename(dir.join(name), dir.join(name).with_extension("aside")).unwrap();
    }
    let _ = Lsm::rebuild_manifest(dir).unwrap();
    let db = Lsm::open_with(dir, config()).unwrap();
    let held = db.scan(..).unwrap().collect();
    db.close().unwrap();
    held
}

/// The header and the footer of each run are right and a part in between is
/// zeros. Before 1.13.2 this open succeeded and wiped the good copy.
#[test]
fn test_runs_wiped_in_the_middle_refuse_the_open_and_keep_every_file() {
    let dir = tempfile::tempdir().unwrap();
    let held = store(dir.path(), |_, b| {
        let len = b.len();
        b[len / 3..len / 2].fill(0);
    });
    let before = files(dir.path());
    let reason = refusal(dir.path());
    for n in 0..3 {
        assert!(reason.contains(&run(n)), "{reason}");
    }
    assert!(!reason.contains(&run(3)), "{reason}");
    assert!(reason.contains("rebuild_manifest"), "{reason}");
    assert!(reason.contains("Keep the original"), "{reason}");
    assert_eq!(files(dir.path()), before);
    // The second try says and leaves the same.
    assert_eq!(refusal(dir.path()), reason);
    assert_eq!(files(dir.path()), before);

    assert_eq!(recover(dir.path(), reason), held);
}

#[test]
fn test_one_run_wiped_in_the_middle_is_the_one_named() {
    let dir = tempfile::tempdir().unwrap();
    let held = store(dir.path(), |n, b| {
        if n == 1 {
            let len = b.len();
            b[len / 2..len / 2 + 64].fill(0);
        }
    });
    let before = files(dir.path());
    let reason = refusal(dir.path());
    assert!(
        reason.starts_with(&format!("{} missing", run(1))),
        "{reason}"
    );
    assert_eq!(files(dir.path()), before);
    assert_eq!(recover(dir.path(), reason), held);
}

/// Wiped from the start, or whole: the open always refused these, and now
/// says what to do.
#[test]
fn test_runs_wiped_from_the_start_name_the_files_and_the_steps() {
    for part in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let held = store(dir.path(), |_, b| {
            let len = b.len();
            b[..len / part].fill(0);
        });
        let before = files(dir.path());
        let reason = refusal(dir.path());
        assert_eq!(files(dir.path()), before);
        assert_eq!(recover(dir.path(), reason), held);
    }
}

/// The manifest is older and its runs are whole: the merged run repeats them,
/// and goes.
#[test]
fn test_a_whole_run_goes_when_every_named_run_is_right() {
    let dir = tempfile::tempdir().unwrap();
    let held = store(dir.path(), |_, _| {});
    assert!(dir.path().join(run(3)).exists());
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    assert_eq!(db.scan(..).unwrap().collect::<Vec<_>>(), held);
    db.close().unwrap();
    assert!(!dir.path().join(run(3)).exists());
}

/// A run cut short is what a stopped compaction leaves. It is no copy of
/// anything: it goes, and the named runs are not read for it.
#[test]
fn test_a_run_cut_short_goes_and_refuses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let _ = store(dir.path(), |n, b| {
        if n == 0 {
            let len = b.len();
            b[len / 2..len / 2 + 64].fill(0);
        }
    });
    let merged = dir.path().join(run(3));
    let len = fs::metadata(&merged).unwrap().len();
    let file = fs::OpenOptions::new().write(true).open(&merged).unwrap();
    file.set_len(len / 2).unwrap();
    drop(file);
    let db = Lsm::open_with(dir.path(), config()).unwrap();
    assert!(!merged.exists());
    // The damage is still reported where it is read.
    assert!(db.scan(..).is_err());
}

/// A bloom filter that fails its checks is replaced only after the open has
/// accepted every run.
#[cfg(feature = "bloom")]
#[test]
fn test_a_refused_open_keeps_a_bad_filter_too() {
    let dir = tempfile::tempdir().unwrap();
    let _ = store(dir.path(), |n, b| {
        if n == 0 {
            let len = b.len();
            b[len / 2..len / 2 + 64].fill(0);
        }
    });
    for path in files(dir.path()).keys() {
        if path.extension().is_some_and(|e| e == "bloom") {
            fs::write(path, b"not a filter").unwrap();
        }
    }
    let before = files(dir.path());
    let _ = refusal(dir.path());
    assert_eq!(files(dir.path()), before);
}

#[test]
fn test_a_rebuild_names_the_file_it_stops_at() {
    let dir = tempfile::tempdir().unwrap();
    let _ = store(dir.path(), |_, b| b.fill(0));
    fs::remove_file(dir.path().join(run(2))).unwrap();
    let before = files(dir.path());
    match Lsm::rebuild_manifest(dir.path()) {
        Err(Error::Corruption { reason }) => assert!(reason.starts_with(&run(1)), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(files(dir.path()), before);
}
