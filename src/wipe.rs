//! Secure deletion ([`LsmConfig::secure_delete`](crate::LsmConfig::secure_delete)):
//! a file's bytes are overwritten with zeros and synced before it is
//! unlinked, so a removed run does not stay readable in the blocks the file
//! system frees.
//!
//! On a file system that writes in place the old bytes are gone once the
//! zeros are synced. A copy-on-write file system, a disk that remaps blocks
//! (SSD wear levelling), or a snapshot may still keep them: overwriting
//! cannot reach those copies.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::disk as fs;

/// Zeros written per call: large enough that the overwrite runs at disk
/// speed, small enough to stay off the stack's limits on the heap.
const CHUNK: usize = 256 * 1024;

/// Overwrite the file at `path` with zeros, sync it, and remove it. A file
/// that is already gone is not an error.
pub(crate) fn wipe_file(path: &Path) -> io::Result<()> {
    wipe_file_paced(path, &mut crate::pace::Pace::off())
}

/// As [`wipe_file`], counting the zeros written to `pace`.
fn wipe_file_paced(path: &Path, pace: &mut crate::pace::Pace<'_>) -> io::Result<()> {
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
            pace.wrote(n);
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
/// let go of each, and wiped off that reader's thread: by the compactor,
/// which [`bury`](Graveyard::bury) wakes, and by
/// [`Lsm::flush`](crate::Lsm::flush), [`Lsm::compact`](crate::Lsm::compact),
/// and closing the store.
#[derive(Default)]
pub(crate) struct Graveyard {
    paths: Mutex<Vec<PathBuf>>,
    /// Held across a whole [`wipe`](Graveyard::wipe), so a second call waits
    /// for the files the first one took instead of finding the queue empty
    /// and returning while they are still being wiped.
    wiping: Mutex<()>,
    /// Wakes the compactor to wipe what was just queued.
    waker: OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Hold each wipe this long after it takes the queue. Test-only.
    #[cfg(test)]
    slow: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for Graveyard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Graveyard")
            .field("paths", &self.paths)
            .finish_non_exhaustive()
    }
}

impl Graveyard {
    /// Call `waker` each time a file is queued. Set once, at open.
    pub(crate) fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        let _ = self.waker.set(Box::new(waker));
    }

    /// Queue `path` to be wiped, and wake the compactor to wipe it. Costs
    /// the caller two short lock holds, never the wipe itself.
    pub(crate) fn bury(&self, path: PathBuf) {
        self.paths
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(path);
        if let Some(wake) = self.waker.get() {
            wake();
        }
    }

    /// Wipe every queued file. Returns once every file queued before the
    /// call is wiped, or kept after a failure: a wipe already running on
    /// another thread is waited for first. One that cannot be wiped stays
    /// queued for the next call (and, if the process ends first, is wiped as
    /// an orphan at the next open); the first error is returned, by this
    /// call or by the next one, which tries the file again.
    pub(crate) fn wipe(&self, pace: &mut crate::pace::Pace<'_>) -> io::Result<()> {
        let _one = self.wiping.lock().unwrap_or_else(|p| p.into_inner());
        let paths = std::mem::take(&mut *self.paths.lock().unwrap_or_else(|p| p.into_inner()));
        if paths.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        std::thread::sleep(std::time::Duration::from_millis(
            self.slow.load(std::sync::atomic::Ordering::Relaxed),
        ));
        let mut first = None;
        let mut kept = Vec::new();
        for path in paths {
            if let Err(e) = wipe_file_paced(&path, pace) {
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
        graveyard.wipe(&mut crate::pace::Pace::off()).unwrap();
        assert_eq!(graveyard.len(), 0);
        assert!(!dir.path().join("a").exists());
        assert!(!dir.path().join("b").exists());
    }

    #[test]
    fn test_a_wipe_waits_for_one_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let graveyard = std::sync::Arc::new(Graveyard::default());
        let path = dir.path().join("run");
        fs::write(&path, vec![0xAB; CHUNK]).unwrap();
        let link = dir.path().join("link");
        fs::hard_link(&path, &link).unwrap();
        graveyard.bury(path.clone());
        graveyard
            .slow
            .store(300, std::sync::atomic::Ordering::Relaxed);
        let first = {
            let graveyard = std::sync::Arc::clone(&graveyard);
            std::thread::spawn(move || graveyard.wipe(&mut crate::pace::Pace::off()))
        };
        // The first wipe has taken the queue and holds the file.
        while graveyard.len() > 0 {
            std::thread::yield_now();
        }
        graveyard
            .slow
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // A second wipe finds the queue empty, but returns only once the
        // file the first one took is wiped.
        graveyard.wipe(&mut crate::pace::Pace::off()).unwrap();
        assert!(!path.exists());
        assert!(fs::read(&link).unwrap().iter().all(|&b| b == 0));
        first.join().unwrap().unwrap();
    }

    #[test]
    fn test_burying_wakes_the_waker() {
        let graveyard = Graveyard::default();
        let woken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = std::sync::Arc::clone(&woken);
        graveyard.set_waker(move || {
            let _ = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });
        graveyard.bury(PathBuf::from("a"));
        graveyard.bury(PathBuf::from("b"));
        assert_eq!(woken.load(std::sync::atomic::Ordering::Relaxed), 2);
    }
}
