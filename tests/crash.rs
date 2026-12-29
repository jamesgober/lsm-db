//! Power cuts at every point, on the `outage` kit's simulated disk.
//!
//! Built only with `RUSTFLAGS="--cfg outage"`, which sends the engine's file
//! system calls through `outage::fs` (see `src/lib.rs`), and `wal-db`'s with
//! them, so a store and its log are on one simulated disk. Each test runs a
//! workload once there, then opens the store on the states a power cut could
//! leave at every point of it and checks what is in it:
//!
//! - every write acknowledged before the cut is there: with `durability` each
//!   `put`, `delete`, and `write` that returned; without it, what a `flush`,
//!   `compact`, or `close` covered;
//! - the store holds what it held after some write, so a batch is whole or
//!   absent and a deleted value does not come back;
//! - the store opens, compacts, and closes, and so does the store a second
//!   cut leaves while it does that.
//!
//! The disk is a model with explicit rules, not a real one. The states are
//! all of them where there are few and a seeded sample where there are many.
//!
//! ```text
//! RUSTFLAGS="--cfg outage" cargo test --test crash --all-features
//! RUSTFLAGS="--cfg outage" cargo test --test crash
//! RUSTFLAGS="--cfg outage --cfg windows_path" cargo test --test crash --all-features
//! LSM_CRASH_COMPACTION_RATE=16384 RUSTFLAGS="--cfg outage" cargo test --test crash
//! ```
//!
//! With `LSM_CRASH_COMPACTION_RATE` set, every store's background
//! compaction is paced at that many bytes per second
//! (`LsmConfig::compaction_rate`), so each case runs paced as well.
//!
//! The last line, on a Unix host, builds the Windows code path, which syncs
//! renamed files and no directory. It is checked under the kit's ordered rule
//! for names (a name change is durable at the next sync of any file), the
//! Unix path under its strict rule (a name is durable once its directory is
//! synced).

#![cfg(outage)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use lsm_db::{Batch, Error, Lsm, LsmConfig};
use outage::failpoint::{self, Action, When};
use outage::{Acks, Budget, Model, Outage, fs};

/// Whether a write is durable when it returns.
const DURABLE: bool = cfg!(feature = "durability");

/// What a store holds.
type State = BTreeMap<Vec<u8>, Vec<u8>>;

/// One call a workload makes.
#[derive(Debug, Clone)]
enum Step {
    /// A `put`, a `delete` (no value), or, for more than one, a `write`.
    Write(Vec<(&'static str, Option<Vec<u8>>)>),
    Flush,
    Compact,
    /// Compact, remove none of the replaced files, and end there, as a
    /// process that died. The next open clears them.
    CompactAndDie,
    /// Close the store and open it with this configuration.
    Reopen(LsmConfig),
    /// Close the store, lose its manifest, and rebuild it.
    Rebuild,
}

use Step::{Compact, CompactAndDie, Flush, Rebuild, Reopen};

/// `len` bytes that differ between tags and between a value's blocks.
fn value(tag: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| tag.wrapping_add((i / 64) as u8)).collect()
}

fn put(key: &'static str, tag: u8, len: usize) -> Step {
    Step::Write(vec![(key, Some(value(tag, len)))])
}

fn delete(key: &'static str) -> Step {
    Step::Write(vec![(key, None)])
}

fn apply(state: &mut State, ops: &[(&'static str, Option<Vec<u8>>)]) {
    for (key, value) in ops {
        let key = key.as_bytes().to_vec();
        match value {
            Some(value) => drop(state.insert(key, value.clone())),
            None => drop(state.remove(&key)),
        }
    }
}

fn write(db: &Lsm, ops: &[(&'static str, Option<Vec<u8>>)]) -> Result<(), Error> {
    if let [(key, value)] = ops {
        return match value {
            Some(value) => db.put(key, value),
            None => db.delete(key),
        };
    }
    let mut batch = Batch::new();
    for (key, value) in ops {
        match value {
            Some(value) => batch.put(key.as_bytes(), value.clone()),
            None => batch.delete(key.as_bytes()),
        }
    }
    db.write(batch)
}

/// Take the manifest away for good.
fn lose_manifest(dir: &Path) -> Result<(), String> {
    // A manifest written through two names may be under either of them.
    for name in ["MANIFEST", "MANIFEST.next"] {
        match fs::remove_file(dir.join(name)) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(format!("lose {name}: {e}"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// What the store holds, read by a scan and by a `get` of every key the
/// workload or the store has. The reads of keys alone must agree with both.
fn contents(db: &Lsm, keys: &State) -> Result<State, String> {
    let all: State = db.scan(..).map_err(|e| format!("scan: {e}"))?.collect();
    let every = ["a", "b", "c", "d", "e", "f", "s"].map(|key| key.as_bytes().to_vec());
    for key in every.iter().chain(keys.keys()).chain(all.keys()) {
        let name = String::from_utf8_lossy(key);
        let got = db.get(key).map_err(|e| format!("get {name:?}: {e}"))?;
        if got.as_ref() != all.get(key) {
            return Err(format!("get and scan disagree on {name:?}"));
        }
        let there = db
            .contains(key)
            .map_err(|e| format!("contains {name:?}: {e}"))?;
        if there != got.is_some() {
            return Err(format!("contains says {there} of {name:?}, get does not"));
        }
    }
    let found = db.scan_keys(..).map_err(|e| format!("scan_keys: {e}"))?;
    if !found.eq(all.keys().cloned()) {
        return Err("scan_keys and scan disagree".to_owned());
    }
    Ok(all)
}

/// A state in a failure's message: each key with its value's first byte and
/// length.
fn show(state: &State) -> String {
    let parts: Vec<String> = state
        .iter()
        .map(|(key, value)| {
            let tag = value.first().copied().unwrap_or(0);
            format!("{}={tag}x{}", String::from_utf8_lossy(key), value.len())
        })
        .collect();
    parts.join(" ")
}

/// The kit, with the rule for names that fits the code path built.
fn model() -> Model {
    #[cfg(any(not(unix), windows_path))]
    let model = Model::ordered();
    #[cfg(all(unix, not(windows_path)))]
    let model = Model::strict();
    model
}

/// How a check gets at the store a power cut left.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Entry {
    /// `open`, which must work.
    Open,
    /// `open`, or `rebuild_manifest` first where the manifest is gone.
    RebuildIfLost,
    /// The manifest is lost with the power, whatever it said.
    Lost,
}

/// A workload and how to check it.
#[derive(Clone)]
struct Case {
    config: LsmConfig,
    steps: Vec<Step>,
    entry: Entry,
    model: Model,
}

/// `config`, paced at `LSM_CRASH_COMPACTION_RATE` when that is set.
fn paced(config: LsmConfig) -> LsmConfig {
    match std::env::var("LSM_CRASH_COMPACTION_RATE") {
        Ok(rate) => config.compaction_rate(rate.parse().expect("a rate in bytes per second")),
        Err(_) => config,
    }
}

impl Case {
    fn new(config: LsmConfig, steps: Vec<Step>) -> Self {
        let steps = steps
            .into_iter()
            .map(|step| match step {
                Reopen(next) => Reopen(paced(next)),
                step => step,
            })
            .collect();
        Case {
            config: paced(config),
            steps,
            entry: Entry::Open,
            model: model(),
        }
    }

    /// What the store holds before any write and after each one.
    fn states(&self) -> Vec<State> {
        let mut out = vec![State::new()];
        for step in &self.steps {
            if let Step::Write(ops) = step {
                let mut next = out[out.len() - 1].clone();
                apply(&mut next, ops);
                out.push(next);
            }
        }
        out
    }

    /// Run the steps, pushing how many writes are durable as that grows.
    fn workload(&self, dir: &Path, acks: &mut Acks<usize>) -> Result<(), Error> {
        // The power is cut from the first acknowledgement on, so inside the
        // open that makes the store as well.
        acks.push(0);
        let mut config = self.config.clone();
        let mut db = Lsm::open_with(dir, config.clone())?;
        let mut writes = 0;
        for step in &self.steps {
            match step {
                Step::Write(ops) => {
                    write(&db, ops)?;
                    writes += 1;
                    if DURABLE {
                        acks.push(writes);
                    }
                    continue;
                }
                Flush => db.flush()?,
                Compact => db.compact()?,
                CompactAndDie => {
                    let mut scope = failpoint::scope();
                    let fails = Action::Error(ErrorKind::PermissionDenied);
                    scope.arm("outage.fs.remove", When::Always, fails);
                    db.compact()?;
                    drop(scope);
                    acks.push(writes);
                    std::mem::forget(db);
                    db = Lsm::open_with(dir, config.clone())?;
                }
                Reopen(next) => {
                    config = next.clone();
                    db.close()?;
                    acks.push(writes);
                    db = Lsm::open_with(dir, config.clone())?;
                }
                Rebuild => {
                    db.close()?;
                    acks.push(writes);
                    lose_manifest(dir).expect("the workload's disk has no faults");
                    let _ = Lsm::rebuild_manifest(dir)?;
                    db = Lsm::open_with(dir, config.clone())?;
                }
            }
            acks.push(writes);
        }
        if let Some(err) = db.take_compaction_error() {
            return Err(err);
        }
        db.close()?;
        acks.push(writes);
        Ok(())
    }

    /// Check the store a power cut left after `acked` writes were durable.
    fn check(&self, dir: &Path, states: &[State], acked: usize) -> Result<(), String> {
        let db = match self.open(dir)? {
            Some(db) => db,
            None if acked == 0 => return Ok(()),
            None => return Err(format!("{acked} writes were durable; the store is gone")),
        };
        // With a log each write is durable before the next starts, so only
        // the one under way can be there as well.
        let last = states.len() - 1;
        let last = if DURABLE { last.min(acked + 1) } else { last };
        let judge = |when: &str| {
            let found = contents(&db, &states[acked])?;
            if states[acked..=last].contains(&found) {
                return Ok(());
            }
            Err(format!(
                "{when}: {acked} writes were durable: [{}]; the store holds [{}]",
                show(&states[acked]),
                show(&found)
            ))
        };
        judge("after the open")?;
        db.compact().map_err(|e| format!("compact: {e}"))?;
        judge("after a compaction")?;
        db.close().map_err(|e| format!("close: {e}"))
    }

    fn open(&self, dir: &Path) -> Result<Option<Lsm>, String> {
        let lost = match self.entry {
            Entry::Open => false,
            // A `MANIFEST.next` without `MANIFEST` is the manifest, which
            // an open (and a rebuild) puts in place: not lost.
            Entry::RebuildIfLost => {
                fs::metadata(dir.join("MANIFEST")).is_err()
                    && fs::metadata(dir.join("MANIFEST.next")).is_err()
            }
            Entry::Lost => {
                lose_manifest(dir)?;
                true
            }
        };
        if lost {
            if fs::metadata(dir).is_err() {
                return Ok(None);
            }
            let _ = Lsm::rebuild_manifest(dir).map_err(|e| format!("rebuild_manifest: {e}"))?;
        }
        Lsm::open_with(dir, self.config.clone())
            .map(Some)
            .map_err(|e| format!("open: {e}"))
    }

    /// Cut the power at every point of the workload.
    fn run(&self) {
        let states = self.states();
        let report = Outage::new()
            .model(self.model)
            .budget(Budget::new(48, 6_000))
            .recovery(Budget::new(8, 3_000))
            .run(
                |root: &Path, acks: &mut Acks<usize>| self.workload(&root.join("db"), acks),
                |root: &Path, acked: &[usize]| {
                    let acked = acked.last().copied().unwrap_or(0);
                    self.check(&root.join("db"), &states, acked)
                },
            )
            .unwrap_or_else(|e| panic!("{e}"));
        println!("{report}");
        assert!(report.states_checked > 0 && report.recovery_states_checked > 0);
    }
}

/// No compaction but the ones a workload asks for, so a run repeats.
fn manual() -> LsmConfig {
    LsmConfig::new().compaction_trigger(usize::MAX)
}

/// Puts, deletes, and batches across flushes and a compaction. Some records
/// fit a block of the disk and some do not.
fn steps() -> Vec<Step> {
    vec![
        put("a", 1, 10),
        put("b", 2, 700),
        Flush,
        delete("a"),
        put("c", 3, 800),
        Step::Write(vec![
            ("b", Some(value(9, 600))),
            ("c", None),
            ("d", Some(value(4, 900))),
        ]),
        Flush,
        put("a", 5, 20),
        delete("d"),
        Compact,
        put("e", 6, 1_100),
        delete("b"),
    ]
}

/// Large values written over and deleted, so the value files that hold them
/// fill with garbage and are rewritten or dropped.
fn garbage() -> Vec<Step> {
    vec![
        put("c", 3, 800),
        put("d", 4, 600),
        Flush,
        Compact,
        put("a", 5, 950),
        delete("b"),
        put("c", 6, 650),
        Compact,
        delete("d"),
        Compact,
    ]
}

#[test]
fn test_writes_survive_across_flushes_and_a_compaction() {
    Case::new(manual(), steps()).run();
}

#[test]
fn test_writes_survive_when_the_buffer_flushes_itself() {
    Case::new(manual().memtable_capacity(1_000), steps()).run();
}

/// The compactor thread merges whenever two runs exist, next to the writes.
/// Its place among them can differ from run to run; a failure's report has
/// the operations in the order they ran.
#[test]
fn test_writes_survive_background_compaction() {
    Case::new(manual().compaction_trigger(2), steps()).run();
}

/// As above with the compactor paced at 16 KiB/s, so it sleeps part way
/// through its merges and wipes while the writes go on.
#[test]
fn test_writes_survive_paced_background_compaction() {
    let config = manual().compaction_trigger(2).compaction_rate(16 << 10);
    Case::new(config.clone(), steps()).run();
    Case::new(config.secure_delete(true).value_separation(500), garbage()).run();
}

#[test]
fn test_writes_survive_secure_deletion() {
    Case::new(manual().secure_delete(true), steps()).run();
}

/// A store with its values in its runs is opened with value separation, and
/// then overwrites and deletes large values until files are rewritten.
#[test]
fn test_writes_survive_turning_value_separation_on() {
    let mut all = vec![
        put("a", 1, 900),
        put("b", 2, 700),
        put("s", 7, 7),
        Reopen(manual().value_separation(500)),
    ];
    all.extend(garbage());
    Case::new(manual(), all).run();
}

#[test]
fn test_writes_survive_value_file_rewrites_with_secure_deletion() {
    let mut all = vec![put("a", 1, 900), put("b", 2, 700), Flush];
    all.extend(garbage());
    let config = manual().value_separation(500).secure_delete(true);
    Case::new(config, all).run();
}

/// Writes torn at every 64 bytes. Without a log, a file that grew also shows
/// what was in its blocks before where its own bytes did not arrive; a log
/// whose first record is such bytes is refused as not a log.
#[test]
fn test_writes_survive_fine_tears() {
    let config = manual().value_separation(500).secure_delete(true);
    let mut case = Case::new(config, steps());
    case.model = model().block(64).stale(!DURABLE);
    case.run();
}

/// A directory whose name changes reach the disk in any order.
#[cfg(all(unix, not(windows_path)))]
#[test]
fn test_writes_survive_names_out_of_order() {
    for config in [manual(), manual().secure_delete(true).value_separation(500)] {
        let mut case = Case::new(config, steps());
        case.model = Model::unordered();
        case.run();
    }
}

/// The workload loses its manifest and rebuilds it. A cut in between can
/// leave a store with none, and a rebuild brings that one back too.
#[test]
fn test_a_rebuilt_manifest_survives() {
    for config in [manual(), manual().value_separation(500)] {
        let mut all = steps();
        all.insert(7, Rebuild);
        all.push(Rebuild);
        all.push(put("f", 8, 30));
        let mut case = Case::new(config, all);
        case.entry = Entry::RebuildIfLost;
        case.run();
    }
}

/// The power cut takes the manifest with it. Files a compaction replaced may
/// still be there, cleared by the compaction or by the next open, and must
/// not bring a deleted value back.
#[test]
fn test_a_manifest_lost_in_a_power_cut_is_rebuilt() {
    for config in [manual(), manual().value_separation(500)] {
        for compact in [Compact, CompactAndDie] {
            let mut all = steps();
            let at = all.iter().position(|s| matches!(s, Compact)).unwrap();
            all[at] = compact;
            let mut case = Case::new(config.clone(), all);
            case.entry = Entry::Lost;
            case.run();
        }
    }
}

/// What a workload does when a call fails.
#[derive(Debug, Clone, Copy)]
enum After {
    /// Carries on with the same handle.
    CarryOn,
    /// Closes the store and opens it again.
    Reopen,
    /// Ends there, closing nothing, and the store is opened again: a process
    /// that died.
    Die,
}

/// Bit `i` is set once write `i` is durable.
type Durable = u32;

impl Case {
    /// Run the steps on a disk that fails once, then push what is durable.
    fn faulty_workload(
        &self,
        after: After,
        dir: &Path,
        acks: &mut Acks<Durable>,
    ) -> Result<(), Error> {
        acks.push(0);
        // The fault can hit the open itself, and then not the next one.
        let open = || Lsm::open_with(dir, self.config.clone()).or_else(|_| self.reopen(dir));
        let mut db = open()?;
        // The writes that returned, and those of them known to be durable.
        let (mut returned, mut durable): (Durable, Durable) = (0, 0);
        let mut i = 0;
        for step in &self.steps {
            let (result, covers) = match step {
                Step::Write(ops) => {
                    let result = write(&db, ops);
                    if result.is_ok() {
                        returned |= 1 << i;
                    }
                    i += 1;
                    (result, DURABLE)
                }
                Flush => (db.flush(), true),
                Compact => (db.compact(), true),
                CompactAndDie | Reopen(_) | Rebuild => unreachable!("not in these workloads"),
            };
            let failed = result.is_err() || db.take_compaction_error().is_some();
            if result.is_ok() && covers {
                durable = returned;
                acks.push(durable);
            }
            if failed {
                match after {
                    After::CarryOn => continue,
                    After::Reopen => {
                        if db.close().is_ok() {
                            durable = returned;
                            acks.push(durable);
                        }
                    }
                    After::Die => std::mem::forget(db),
                }
                db = open()?;
                // What only the old handle's memory held is gone.
                returned = durable;
            }
        }
        if db.close().is_ok() {
            acks.push(returned);
        }
        Ok(())
    }

    fn reopen(&self, dir: &Path) -> Result<Lsm, Error> {
        Lsm::open_with(dir, self.config.clone())
    }

    /// Every key holds what its last durable write left, or what a later
    /// write to it did: one that failed may have reached the disk. The two
    /// keys only batches write always agree.
    fn faulty_check(&self, dir: &Path, durable: Durable) -> Result<(), String> {
        let writes: Vec<_> = self
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Write(ops) => Some(ops),
                _ => None,
            })
            .collect();
        let keys: State = writes
            .iter()
            .flat_map(|ops| ops.iter().map(|(k, _)| (k.as_bytes().to_vec(), Vec::new())))
            .collect();
        let db = self.reopen(dir).map_err(|e| format!("open: {e}"))?;
        for when in ["after the open", "after a compaction"] {
            let found = contents(&db, &keys)?;
            for key in keys.keys() {
                let of_key = |ops: &&Vec<(&'static str, Option<Vec<u8>>)>| {
                    ops.iter()
                        .rev()
                        .find(|(k, _)| k.as_bytes() == key.as_slice())
                        .map(|(_, value)| value.clone())
                };
                let last = (0..writes.len())
                    .rev()
                    .find(|&i| durable & (1 << i) != 0 && of_key(&writes[i]).is_some());
                let mut allowed: Vec<Option<Vec<u8>>> = writes[last.unwrap_or(0)..]
                    .iter()
                    .filter_map(of_key)
                    .collect();
                if last.is_none() {
                    allowed.push(None);
                }
                if !allowed.contains(&found.get(key).cloned()) {
                    return Err(format!(
                        "{when}: writes {durable:b} were durable; key {:?} is wrong in [{}]",
                        String::from_utf8_lossy(key),
                        show(&found)
                    ));
                }
            }
            if found.get(&b"x"[..]) != found.get(&b"y"[..]) {
                return Err(format!("{when}: half a batch in [{}]", show(&found)));
            }
            db.compact().map_err(|e| format!("compact: {e}"))?;
        }
        db.close().map_err(|e| format!("close: {e}"))
    }

    /// Fail the operation `point` names on its first hit, then its second,
    /// and so on, and cut the power at every point of each run.
    fn run_with_faults(&self, point: &str) {
        for after in [After::CarryOn, After::Reopen, After::Die] {
            for nth in 1.. {
                let mut scope = failpoint::scope();
                scope.arm(point, When::Nth(nth), Action::Error(ErrorKind::Other));
                let result = Outage::new()
                    .model(self.model)
                    .budget(Budget::new(12, 1_000))
                    .recovery(Budget::new(4, 200))
                    .run(
                        |root: &Path, acks: &mut Acks<Durable>| {
                            self.faulty_workload(after, &root.join("db"), acks)
                        },
                        |root: &Path, acked: &[Durable]| {
                            let durable = acked.last().copied().unwrap_or(0);
                            self.faulty_check(&root.join("db"), durable)
                        },
                    );
                if let Err(e) = result {
                    panic!("{point} fails on hit {nth}, then {after:?}: {e}");
                }
                if scope.hits(point) < nth {
                    println!("{point}, then {after:?}: {} faults", nth - 1);
                    assert!(nth > 1, "{point} was never reached");
                    break;
                }
            }
        }
    }
}

/// The steps a fault is put into. Only batches write `x` and `y`, with one
/// value for both.
fn faulted() -> Case {
    let pair = |value: Option<Vec<u8>>| Step::Write(vec![("x", value.clone()), ("y", value)]);
    Case::new(
        manual().value_separation(500).secure_delete(true),
        vec![
            put("a", 1, 10),
            pair(Some(value(2, 600))),
            Flush,
            delete("a"),
            pair(Some(value(3, 300))),
            put("c", 4, 700),
            Compact,
            put("a", 5, 20),
            delete("c"),
            pair(None),
            Flush,
        ],
    )
}

#[test]
fn test_a_failed_sync_loses_nothing_acknowledged() {
    faulted().run_with_faults("outage.fs.sync");
}

#[cfg(all(unix, not(windows_path)))]
#[test]
fn test_a_failed_directory_sync_loses_nothing_acknowledged() {
    faulted().run_with_faults("outage.fs.sync_dir");
}

#[test]
fn test_a_failed_rename_loses_nothing_acknowledged() {
    faulted().run_with_faults("outage.fs.rename");
}

#[test]
fn test_a_failed_write_loses_nothing_acknowledged() {
    faulted().run_with_faults("outage.fs.write");
}

/// Only the log is removed on the thread the fault is set on.
#[cfg(feature = "durability")]
#[test]
fn test_a_failed_removal_loses_nothing_acknowledged() {
    faulted().run_with_faults("outage.fs.remove");
}
