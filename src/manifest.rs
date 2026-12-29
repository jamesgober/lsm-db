//! The on-disk manifest: which runs are live, and in what order.
//!
//! A store with several runs cannot recover its state from the run files
//! alone with certainty: a run's
//! filename does not say whether it is still live or how recent it is relative
//! to the others, and a crash mid-compaction can leave both the inputs and the
//! output on disk. The manifest is the single source of truth: it lists the live
//! runs in recency order (newest first) and the next sequence number to hand out.
//!
//! It is rewritten atomically on every flush and compaction — written to a
//! temporary file, `fsync`ed, renamed to `MANIFEST.next` (a free name), then
//! renamed over the old one. A crash therefore leaves either the old manifest
//! or the new one, never a torn list; any run file not named by the surviving
//! manifest is an orphan the next open reclaims.
//!
//! Where a rename over a file is two steps (NTFS and FAT remove the old file
//! first), a crash between them leaves no `MANIFEST` and the new one whole as
//! `MANIFEST.next`. [`Manifest::load`] reads it then, and an open puts it in
//! place ([`Manifest::put_next_in_place`]) before it changes anything. Before
//! 1.16 the temporary file was renamed straight over `MANIFEST`, and that
//! crash left a store that refused to open until `MANIFEST.tmp` was renamed
//! by hand.
//!
//! A `MANIFEST.next` that is not put in place (one beside `MANIFEST`, or
//! beside a `MANIFEST.tmp`) is stale, and the rule is: **a stale
//! `MANIFEST.next` is removed, durably, before anything that could leave it
//! alone**: moving `MANIFEST` away (a rebuild), and creating or removing
//! `MANIFEST.tmp` (an install). Left alone, it would be taken by the next
//! open as the manifest, and the orphan sweep would remove the runs it does
//! not name.
//!
//! ## Format (text, line-oriented)
//!
//! ```text
//! LSMDB-MANIFEST v1
//! next_seq=<u64>
//! <run filename>      # newest
//! <run filename>
//! …                   # oldest
//! ```
//!
//! Since 1.4 every run line must be a run filename the engine writes
//! (`run-<seq>.sst`, the sequence number zero-padded to ten digits): a path,
//! a parent reference, or any other name makes the manifest corrupt, so a
//! manifest can never make the engine open or delete a file outside its
//! directory.
//!
//! ## Version 2 (since 1.13)
//!
//! A store that separates values writes `LSMDB-MANIFEST v2`. The run lines
//! are as in version 1; after them, one line per live value file:
//!
//! ```text
//! val-<seq>.vlog <size> <live>
//! ```
//!
//! `size` is the bytes of the file's records and `live` the bytes of the
//! records runs still point to (at most `size`), both in base 10. Builds
//! before 1.13 refuse the header, so they never open a store whose runs
//! point into value files. A header with a higher version is
//! [`Error::NewerFormat`].

use std::path::Path;

use crate::disk as fs;
use crate::error::{Error, Result};

/// Name of the manifest file inside the database directory.
pub(crate) const MANIFEST: &str = "MANIFEST";
/// Name of the temporary manifest written before the atomic rename.
const MANIFEST_TMP: &str = "MANIFEST.tmp";
/// The flushed temporary manifest is renamed here, a name that is free, and
/// then over [`MANIFEST`] (since 1.16). A file under this name is always
/// whole.
pub(crate) const MANIFEST_NEXT: &str = "MANIFEST.next";
/// First line identifying the manifest and its version.
const HEADER: &str = "LSMDB-MANIFEST v1";
const HEADER_V2: &str = "LSMDB-MANIFEST v2";
/// What every header starts with, whatever its version.
const HEADER_PREFIX: &str = "LSMDB-MANIFEST v";
/// The highest manifest version this build reads.
pub(crate) const VERSION: u64 = 2;

/// Why [`Manifest::install`] failed, which tells the caller whether the
/// files the new manifest names may go.
#[derive(Debug)]
pub(crate) enum Installed {
    /// Not installed: the old manifest is in place.
    No(Error),
    /// The new manifest may be the one on disk: keep what it names.
    Unsure(Error),
}

impl Installed {
    /// The error, whichever case.
    pub(crate) fn into_error(self) -> Error {
        match self {
            Installed::No(err) | Installed::Unsure(err) => err,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// How many renames over the manifest on this thread still lose the old
    /// name and then fail, as a two-step rename that stopped halfway.
    static CUT_RENAMES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Whether the next rename over the manifest on this thread happens and
    /// then reports an error, as a network drive can.
    static RENAME_THEN_FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Make the next rename over the manifest on this thread take place and
/// then return an error.
#[cfg(test)]
pub(crate) fn rename_then_fail() {
    RENAME_THEN_FAIL.with(|fail| fail.set(true));
}

/// Make the next `count` renames over the manifest on this thread remove
/// the old manifest and then fail, leaving the new one as `MANIFEST.next`.
#[cfg(test)]
pub(crate) fn cut_renames(count: u32) {
    CUT_RENAMES.with(|cut| cut.set(count));
}

/// Rename `from` over `to`.
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if CUT_RENAMES.with(|cut| {
        let left = cut.get();
        cut.set(left.saturating_sub(1));
        left > 0
    }) {
        let _ = fs::remove_file(to);
        return Err(std::io::Error::other("the rename stopped halfway"));
    }
    #[cfg(test)]
    if RENAME_THEN_FAIL.with(|fail| fail.replace(false)) {
        fs::rename(from, to)?;
        return Err(std::io::Error::other(
            "the rename took place and reported an error",
        ));
    }
    fs::rename(from, to)
}

/// Remove a `MANIFEST.next` in `dir`, and make the removal durable. Called
/// only once [`Manifest::put_next_in_place`] has left one there, which makes
/// it stale (see the module docs for when it must run).
///
/// # Errors
///
/// [`Error::Io`] when it cannot be removed or the removal synced.
pub(crate) fn remove_stale_next(dir: &Path) -> Result<()> {
    match fs::remove_file(dir.join(MANIFEST_NEXT)) {
        Ok(()) => crate::fault::sync_dir(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io("remove a stale manifest", e)),
    }
}

/// Whether `path` names anything. Any error but "not found" is returned, so
/// an unreadable directory is never taken for a missing file.
fn present(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io("look for the manifest", e)),
    }
}

/// A live value file as the manifest records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ValueMeta {
    pub(crate) seq: u64,
    /// The bytes of its records.
    pub(crate) size: u64,
    /// The bytes of the records runs still point to.
    pub(crate) live: u64,
}

/// The live run list and sequence counter, as recorded on disk.
#[derive(Debug, Clone, Default)]
pub(crate) struct Manifest {
    /// The next sequence number to allocate.
    pub(crate) next_seq: u64,
    /// Live run filenames, newest first.
    pub(crate) runs: Vec<String>,
    /// The live value files: `Some` in a version 2 manifest (a store that
    /// separates values), `None` in version 1.
    pub(crate) values: Option<Vec<ValueMeta>>,
}

impl Manifest {
    /// Load the manifest from `dir`, or `None` if there is none.
    ///
    /// With no `MANIFEST`, a `MANIFEST.next` is the manifest: a crash between
    /// the two renames of [`install`](Self::install) left it. It is read
    /// where it is; the open puts it in place under the lock. Not with a
    /// `MANIFEST.tmp` beside it: see [`put_next_in_place`](Self::put_next_in_place).
    /// Only a manifest that does not exist under either name (`NotFound`) is
    /// `None`; any other failure to read it is an error, so a permission or
    /// sharing problem is never mistaken for a missing manifest.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the file exists but cannot be read, and
    /// [`Error::Corruption`] when it is malformed or names a file that is not
    /// a run (a path, or a name the engine does not write).
    pub(crate) fn load(dir: &Path) -> Result<Option<Manifest>> {
        let text = match fs::read_to_string(dir.join(MANIFEST)) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if present(&dir.join(MANIFEST_TMP))? {
                    return Ok(None);
                }
                match fs::read_to_string(dir.join(MANIFEST_NEXT)) {
                    Ok(text) => text,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(Error::io("read manifest", e)),
                }
            }
            Err(e) => return Err(Error::io("read manifest", e)),
        };
        Self::parse(&text).map(Some)
    }

    /// Put `MANIFEST.next` in place as `MANIFEST` when there is no
    /// `MANIFEST`: what a crash between the two renames of
    /// [`install`](Self::install) leaves where a rename over a file is two
    /// steps. Its contents are checked by [`load`](Self::load), as for any
    /// manifest. Nothing is deleted.
    ///
    /// Nothing is done when `MANIFEST` is there (a `MANIFEST.next` beside it
    /// is from an install that did not finish, and the next install removes
    /// it), when there is no `MANIFEST.next`, or when a `MANIFEST.tmp` is
    /// there too. 1.16 never leaves `MANIFEST.tmp`, `MANIFEST.next` and no
    /// `MANIFEST` together: an install renames the temporary file to
    /// `MANIFEST.next` before `MANIFEST` can go, and runs this before it
    /// creates the temporary file. That state comes from a version before
    /// 1.16 run on the store after a 1.16 install stopped between its
    /// renames: the older version ignores `MANIFEST.next`, writes a newer
    /// manifest through `MANIFEST.tmp` straight over `MANIFEST`, and a crash
    /// in that rename leaves the newer one in `MANIFEST.tmp`. Taking the
    /// stale `MANIFEST.next` would bring back runs a later compaction
    /// removed, or name runs that are gone. The store is then refused, as
    /// the older version refused it, and nothing is deleted.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the names cannot be read, or the rename or its sync
    /// fails.
    pub(crate) fn put_next_in_place(dir: &Path) -> Result<()> {
        if present(&dir.join(MANIFEST))?
            || !present(&dir.join(MANIFEST_NEXT))?
            || present(&dir.join(MANIFEST_TMP))?
        {
            return Ok(());
        }
        fs::rename(dir.join(MANIFEST_NEXT), dir.join(MANIFEST))
            .map_err(|e| Error::io("put the manifest in place", e))?;
        crate::fault::sync_name(dir, MANIFEST)
    }

    /// Parse a manifest's text.
    pub(crate) fn parse(text: &str) -> Result<Manifest> {
        let mut lines = text.lines();
        let v2 = match lines.next() {
            Some(HEADER) => false,
            Some(HEADER_V2) => true,
            Some(line) => {
                // A later version of the format: the store is not damaged,
                // this build is too old for it.
                let newer = line
                    .strip_prefix(HEADER_PREFIX)
                    .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&v| v > VERSION);
                return Err(match newer {
                    Some(version) => Error::NewerFormat {
                        what: "manifest",
                        version,
                    },
                    None => Error::corruption("manifest header missing or unrecognised"),
                });
            }
            None => return Err(Error::corruption("manifest header missing or unrecognised")),
        };
        let next_seq = match lines.next() {
            Some(line) => line
                .strip_prefix("next_seq=")
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| Error::corruption("manifest next_seq line malformed"))?,
            None => return Err(Error::corruption("manifest truncated")),
        };
        let mut runs = Vec::new();
        let mut values: Vec<ValueMeta> = Vec::new();
        for line in lines.filter(|l| !l.is_empty()) {
            if v2 {
                if let Some((name, sizes)) = line.split_once(' ') {
                    values.push(parse_value_line(name, sizes)?);
                    continue;
                }
                if !values.is_empty() {
                    return Err(Error::corruption(
                        "manifest names a run after its value files",
                    ));
                }
            }
            // Only the names the engine writes: no path separators, no
            // parent references, nothing outside the directory.
            if !is_run_name(line) {
                return Err(Error::corruption("manifest names a file that is not a run"));
            }
            runs.push(line.to_owned());
        }
        if v2 {
            let mut seqs: Vec<u64> = values.iter().map(|v| v.seq).collect();
            seqs.sort_unstable();
            if seqs.windows(2).any(|w| w[0] == w[1]) {
                return Err(Error::corruption("manifest names a value file twice"));
            }
        }
        Ok(Manifest {
            next_seq,
            runs,
            values: v2.then_some(values),
        })
    }

    /// Atomically write the manifest to `dir`, then sync the directory.
    pub(crate) fn store(
        dir: &Path,
        next_seq: u64,
        runs: &[String],
        values: Option<&[ValueMeta]>,
    ) -> Result<()> {
        Self::install(dir, next_seq, runs, values).map_err(Installed::into_error)?;
        // The manifest is durable only once its name is.
        crate::fault::sync_name(dir, MANIFEST)
    }

    /// Atomically replace the manifest in `dir`: write a temporary file, sync
    /// it, rename it to `MANIFEST.next`, then over the old one. The directory
    /// is not synced; the caller does that, and knows on an error from that
    /// sync that the new manifest is already in place, so the files it names
    /// must stay.
    ///
    /// A lone `MANIFEST.next` is put in place first, as an open does: a
    /// failed install in this process can leave one, and it is then the only
    /// manifest, which must not be removed. A `MANIFEST.next` still there
    /// after that is stale (beside `MANIFEST`, or beside a `MANIFEST.tmp` an
    /// older version wrote) and is removed, durably, before `MANIFEST.tmp` is
    /// created: an error writing it removes it again, and must not leave the
    /// stale one alone. The first rename is then to a free name.
    ///
    /// Cost: one more rename per manifest written, and one failed removal;
    /// both at a flush or compaction's commit, not per write.
    ///
    /// # Errors
    ///
    /// [`Installed::No`] when the manifest could not be installed: the old
    /// one is then still in place. [`Installed::Unsure`] when the last
    /// rename failed and left no `MANIFEST`, so the new manifest is the one
    /// on disk (as `MANIFEST.next`, which the next open or install puts in
    /// place): the files it names must stay, as after a failed directory
    /// sync.
    pub(crate) fn install(
        dir: &Path,
        next_seq: u64,
        runs: &[String],
        values: Option<&[ValueMeta]>,
    ) -> std::result::Result<(), Installed> {
        use std::io::Write;

        let tmp = dir.join(MANIFEST_TMP);
        let next = dir.join(MANIFEST_NEXT);
        let final_path = dir.join(MANIFEST);
        // Both steps must stay before the temporary file is created. The
        // first is what lets `put_next_in_place` take `MANIFEST.next` only
        // when no `MANIFEST.tmp` is beside it; the second removes a stale
        // one before creating or removing `MANIFEST.tmp` could leave it alone.
        Self::put_next_in_place(dir).map_err(Installed::No)?;
        remove_stale_next(dir).map_err(Installed::No)?;
        let body = Self::render(next_seq, runs, values);

        let written = (|| {
            let mut file = fs::File::create(&tmp).map_err(|e| Error::io("create manifest", e))?;
            crate::fault::check("write manifest")?;
            file.write_all(body.as_bytes())
                .map_err(|e| Error::io("write manifest", e))?;
            file.sync_all()
                .map_err(|e| Error::io("flush manifest to stable storage", e))?;
            drop(file);
            crate::fault::check("install manifest")?;
            fs::rename(&tmp, &next).map_err(|e| Error::io("install manifest", e))
        })();
        if let Err(err) = written {
            let _ = fs::remove_file(&tmp);
            return Err(Installed::No(err));
        }
        let renamed = crate::fault::check("rename manifest over the old one").and_then(|()| {
            rename_over(&next, &final_path).map_err(|e| Error::io("install manifest", e))
        });
        let Err(err) = renamed else {
            return Ok(());
        };
        match (present(&final_path), present(&next)) {
            // Both still there: the rename did not happen, the old manifest
            // is in place, and the new one goes.
            (Ok(true), Ok(true)) => {
                let _ = fs::remove_file(&next);
                Err(Installed::No(err))
            }
            // `MANIFEST.next` gone and `MANIFEST` there: the rename took
            // place and reported an error anyway (a network drive can), so
            // `MANIFEST` is the new one.
            (Ok(true), Ok(false)) => Err(Installed::Unsure(err)),
            // No manifest under its name: the new one is the only one. Try
            // the rename once more, and keep it whatever happens.
            (Ok(false), _) => match rename_over(&next, &final_path) {
                Ok(()) => Ok(()),
                Err(_) => Err(Installed::Unsure(err)),
            },
            _ => Err(Installed::Unsure(err)),
        }
    }

    /// A manifest's text: version 1 without value files, version 2 with
    /// (even an empty list).
    pub(crate) fn render(next_seq: u64, runs: &[String], values: Option<&[ValueMeta]>) -> String {
        let mut body = String::with_capacity(64 + runs.len() * 24);
        body.push_str(if values.is_some() { HEADER_V2 } else { HEADER });
        body.push('\n');
        body.push_str("next_seq=");
        body.push_str(&next_seq.to_string());
        body.push('\n');
        for run in runs {
            body.push_str(run);
            body.push('\n');
        }
        for value in values.unwrap_or_default() {
            body.push_str(&crate::vlog::file_name(value.seq));
            body.push(' ');
            body.push_str(&value.size.to_string());
            body.push(' ');
            body.push_str(&value.live.to_string());
            body.push('\n');
        }
        body
    }
}

/// Parse a version 2 value line, `val-<seq>.vlog <size> <live>`.
fn parse_value_line(name: &str, sizes: &str) -> Result<ValueMeta> {
    let seq = crate::vlog::seq_of(name)
        .ok_or_else(|| Error::corruption("manifest names a file that is not a value file"))?;
    let (size, live) = sizes
        .split_once(' ')
        .and_then(|(size, live)| Some((decimal(size)?, decimal(live)?)))
        .ok_or_else(|| Error::corruption("manifest value file line malformed"))?;
    if live > size {
        return Err(Error::corruption(
            "manifest counts more live bytes than a value file holds",
        ));
    }
    Ok(ValueMeta { seq, size, live })
}

/// A base-10 `u64` of digits only, as the engine writes it.
fn decimal(text: &str) -> Option<u64> {
    let n = text.parse::<u64>().ok()?;
    (n.to_string() == text).then_some(n)
}

/// The filename for the run with sequence number `seq`.
pub(crate) fn run_filename(seq: u64) -> String {
    format!("run-{seq:010}.sst")
}

/// Extract the sequence number from a run filename, if it is one: exactly
/// the name [`run_filename`] gives that number.
pub(crate) fn seq_of(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("run-")?.strip_suffix(".sst")?;
    if digits.len() < 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seq = digits.parse::<u64>().ok()?;
    (run_filename(seq) == name).then_some(seq)
}

/// Whether `name` is a run filename the engine writes.
pub(crate) fn is_run_name(name: &str) -> bool {
    seq_of(name).is_some()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_filename_and_seq_roundtrip() {
        assert_eq!(run_filename(42), "run-0000000042.sst");
        assert_eq!(seq_of("run-0000000042.sst"), Some(42));
        assert_eq!(seq_of("MANIFEST"), None);
        assert_eq!(seq_of("run-bad.sst"), None);
        assert_eq!(seq_of("run-+000000042.sst"), None);
        assert_eq!(seq_of("run-42.sst"), None);
        assert_eq!(seq_of("run-00000000042.sst"), None);
        assert_eq!(seq_of(&run_filename(u64::MAX)), Some(u64::MAX));
    }

    #[test]
    fn test_names_outside_the_directory_are_corruption() {
        for name in [
            "../run-0000000001.sst",
            "/tmp/run-0000000001.sst",
            "x.sst",
            "sub/run-0000000001.sst",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join(MANIFEST),
                format!(
                    "{HEADER}
next_seq=2
{name}
"
                ),
            )
            .unwrap();
            assert!(
                matches!(Manifest::load(dir.path()), Err(Error::Corruption { .. })),
                "{name}"
            );
        }
    }

    #[test]
    fn test_store_then_load() {
        let dir = tempfile::tempdir().unwrap();
        let runs = vec![run_filename(5), run_filename(3), run_filename(1)];
        Manifest::store(dir.path(), 6, &runs, None).unwrap();

        let loaded = Manifest::load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.next_seq, 6);
        assert_eq!(loaded.runs, runs);
    }

    #[test]
    fn test_version_1_is_written_without_value_files() {
        let runs = vec![run_filename(2)];
        let text = Manifest::render(3, &runs, None);
        assert_eq!(text, "LSMDB-MANIFEST v1\nnext_seq=3\nrun-0000000002.sst\n");
        let m = Manifest::parse(&text).unwrap();
        assert_eq!((m.next_seq, m.runs, m.values), (3, runs, None));
    }

    #[test]
    fn test_version_2_roundtrips() {
        let runs = vec![run_filename(9), run_filename(4)];
        let values = vec![
            ValueMeta {
                seq: 4,
                size: 1000,
                live: 400,
            },
            ValueMeta {
                seq: 9,
                size: 7,
                live: 7,
            },
        ];
        let text = Manifest::render(10, &runs, Some(&values));
        assert_eq!(
            text,
            "LSMDB-MANIFEST v2\nnext_seq=10\nrun-0000000009.sst\nrun-0000000004.sst\n\
             val-0000000004.vlog 1000 400\nval-0000000009.vlog 7 7\n"
        );
        let m = Manifest::parse(&text).unwrap();
        assert_eq!((m.runs, m.values), (runs.clone(), Some(values)));
        // An empty list is still version 2.
        let m = Manifest::parse(&Manifest::render(1, &runs, Some(&[]))).unwrap();
        assert_eq!(m.values, Some(Vec::new()));
    }

    #[test]
    fn test_a_newer_version_is_newer_format() {
        for (header, newer) in [
            ("LSMDB-MANIFEST v3", Some(3)),
            ("LSMDB-MANIFEST v12", Some(12)),
            ("LSMDB-MANIFEST v0", None),
            ("LSMDB-MANIFEST v", None),
            ("LSMDB-MANIFEST v+3", None),
            ("LSMDB-MANIFEST v99999999999999999999999", None),
            ("LSMDB-MANIFEST", None),
        ] {
            let got = Manifest::parse(&format!("{header}\nnext_seq=1\n"));
            match newer {
                Some(v) => assert!(
                    matches!(got, Err(Error::NewerFormat { what: "manifest", version }) if version == v),
                    "{header}: {got:?}"
                ),
                None => assert!(matches!(got, Err(Error::Corruption { .. })), "{header}"),
            }
        }
    }

    #[test]
    fn test_bad_value_lines_are_corruption() {
        for body in [
            // A value line in version 1.
            "LSMDB-MANIFEST v1\nnext_seq=1\nval-0000000001.vlog 1 1\n",
            // More live than size, bad numbers, bad names, duplicates.
            "LSMDB-MANIFEST v2\nnext_seq=1\nval-0000000001.vlog 1 2\n",
            "LSMDB-MANIFEST v2\nnext_seq=1\nval-0000000001.vlog 01 1\n",
            "LSMDB-MANIFEST v2\nnext_seq=1\nval-0000000001.vlog +1 1\n",
            "LSMDB-MANIFEST v2\nnext_seq=1\nval-0000000001.vlog 1\n",
            "LSMDB-MANIFEST v2\nnext_seq=1\nval-0000000001.vlog 1 1 1\n",
            "LSMDB-MANIFEST v2\nnext_seq=1\n../val-0000000001.vlog 1 1\n",
            "LSMDB-MANIFEST v2\nnext_seq=1\nrun-0000000001.sst 1 1\n",
            "LSMDB-MANIFEST v2\nnext_seq=1\nval-0000000001.vlog 1 1\nval-0000000001.vlog 2 2\n",
            // A run after the value files.
            "LSMDB-MANIFEST v2\nnext_seq=1\nval-0000000001.vlog 1 1\nrun-0000000001.sst\n",
        ] {
            assert!(
                matches!(Manifest::parse(body), Err(Error::Corruption { .. })),
                "{body}"
            );
        }
    }

    #[test]
    fn test_load_absent_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Manifest::load(dir.path()).unwrap().is_none());
    }

    #[test]
    fn test_load_empty_run_list() {
        let dir = tempfile::tempdir().unwrap();
        Manifest::store(dir.path(), 1, &[], None).unwrap();
        let loaded = Manifest::load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.next_seq, 1);
        assert!(loaded.runs.is_empty());
    }

    #[test]
    fn test_bad_header_is_corruption() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(MANIFEST), "garbage\n").unwrap();
        assert!(Manifest::load(dir.path()).is_err());
    }
}
