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
//! temporary file, `fsync`ed, then renamed over the old one. A crash therefore
//! leaves either the old manifest or the new one, never a torn list; any run
//! file not named by the surviving manifest is an orphan the next open reclaims.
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
/// First line identifying the manifest and its version.
const HEADER: &str = "LSMDB-MANIFEST v1";
const HEADER_V2: &str = "LSMDB-MANIFEST v2";
/// What every header starts with, whatever its version.
const HEADER_PREFIX: &str = "LSMDB-MANIFEST v";
/// The highest manifest version this build reads.
pub(crate) const VERSION: u64 = 2;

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
    /// Only a manifest that does not exist (`NotFound`) is `None`; any other
    /// failure to read it is an error, so a permission or sharing problem is
    /// never mistaken for a missing manifest.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the file exists but cannot be read, and
    /// [`Error::Corruption`] when it is malformed or names a file that is not
    /// a run (a path, or a name the engine does not write).
    pub(crate) fn load(dir: &Path) -> Result<Option<Manifest>> {
        let path = dir.join(MANIFEST);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("read manifest", e)),
        };
        Self::parse(&text).map(Some)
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
        Self::install(dir, next_seq, runs, values)?;
        // The manifest is durable only once its name is.
        crate::fault::sync_name(dir, MANIFEST)
    }

    /// Atomically replace the manifest in `dir`: write a temporary file, sync
    /// it, rename it over the old one. The directory is not synced; the
    /// caller does that, and knows on an error from that sync that the new
    /// manifest is already in place, so the files it names must stay.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] when the manifest could not be installed. The old one
    /// is then still in place.
    pub(crate) fn install(
        dir: &Path,
        next_seq: u64,
        runs: &[String],
        values: Option<&[ValueMeta]>,
    ) -> Result<()> {
        use std::io::Write;

        let body = Self::render(next_seq, runs, values);

        let tmp = dir.join(MANIFEST_TMP);
        let final_path = dir.join(MANIFEST);
        {
            let mut file = fs::File::create(&tmp).map_err(|e| Error::io("create manifest", e))?;
            file.write_all(body.as_bytes())
                .map_err(|e| Error::io("write manifest", e))?;
            file.sync_all()
                .map_err(|e| Error::io("flush manifest to stable storage", e))?;
        }
        let installed = crate::fault::check("install manifest").and_then(|()| {
            fs::rename(&tmp, &final_path).map_err(|e| Error::io("install manifest", e))
        });
        if let Err(err) = installed {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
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
