//! Secure deletion ([`LsmConfig::secure_delete`](crate::LsmConfig::secure_delete)):
//! a file's bytes are overwritten with zeros and synced before it is
//! unlinked, so a removed run does not stay readable in the blocks the file
//! system frees.
//!
//! On a file system that writes in place the old bytes are gone once the
//! zeros are synced. A copy-on-write file system, a disk that remaps blocks
//! (SSD wear levelling), or a snapshot may still keep them: overwriting
//! cannot reach those copies.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Zeros written per call: large enough that the overwrite runs at disk
/// speed, small enough to stay off the stack's limits on the heap.
const CHUNK: usize = 256 * 1024;

/// Overwrite the file at `path` with zeros, sync it, and remove it. A file
/// that is already gone is not an error.
pub(crate) fn wipe_file(path: &Path) -> io::Result<()> {
    let mut file = match fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut left = file.metadata()?.len();
    if left > 0 {
        let zeros = vec![0u8; CHUNK];
        while left > 0 {
            let n = usize::try_from(left).map_or(CHUNK, |l| l.min(CHUNK));
            file.write_all(&zeros[..n])?;
            left -= n as u64;
        }
        file.sync_data()?;
    }
    drop(file);
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Remove the file at `path`, wiped first when `secure`.
pub(crate) fn remove(path: &Path, secure: bool) -> io::Result<()> {
    if secure {
        wipe_file(path)
    } else {
        fs::remove_file(path)
    }
}

/// Files of runs that compaction replaced, put here by the last reader to
/// let go of each, and wiped off that reader's thread: by the compactor
/// after each compaction, and by [`Lsm::flush`](crate::Lsm::flush),
/// [`Lsm::compact`](crate::Lsm::compact), and closing the store.
#[derive(Debug, Default)]
pub(crate) struct Graveyard {
    paths: Mutex<Vec<PathBuf>>,
}

impl Graveyard {
    /// Queue `path` to be wiped.
    pub(crate) fn bury(&self, path: PathBuf) {
        self.paths
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(path);
    }

    /// Wipe every queued file. One that cannot be wiped stays queued for the
    /// next call (and, if the process ends first, is wiped as an orphan at
    /// the next open); the first error is returned.
    pub(crate) fn wipe(&self) -> io::Result<()> {
        let paths = std::mem::take(&mut *self.paths.lock().unwrap_or_else(|p| p.into_inner()));
        if paths.is_empty() {
            return Ok(());
        }
        let mut first = None;
        let mut kept = Vec::new();
        for path in paths {
            if let Err(e) = wipe_file(&path) {
                if first.is_none() {
                    first = Some(e);
                }
                kept.push(path);
            }
        }
        if !kept.is_empty() {
            self.paths
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend(kept);
        }
        first.map_or(Ok(()), Err)
    }

    /// The number of files waiting. Test-only.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.paths.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_a_wiped_file_is_zeroed_before_it_goes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        fs::write(&path, vec![0xAB; CHUNK * 2 + 17]).unwrap();
        // A second name for the same bytes shows what the removal left: the
        // blocks the first name pointed at.
        let link = dir.path().join("link");
        fs::hard_link(&path, &link).unwrap();
        wipe_file(&path).unwrap();
        let left = fs::read(&link).unwrap();
        assert_eq!(left.len(), CHUNK * 2 + 17);
        assert!(left.iter().all(|&b| b == 0));
        assert!(!path.exists());
        // Gone already: not an error.
        wipe_file(&path).unwrap();
    }

    #[test]
    fn test_the_graveyard_wipes_what_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let graveyard = Graveyard::default();
        for name in ["a", "b"] {
            let path = dir.path().join(name);
            fs::write(&path, b"old").unwrap();
            graveyard.bury(path);
        }
        graveyard.bury(dir.path().join("missing"));
        assert_eq!(graveyard.len(), 3);
        graveyard.wipe().unwrap();
        assert_eq!(graveyard.len(), 0);
        assert!(!dir.path().join("a").exists());
        assert!(!dir.path().join("b").exists());
    }
}
