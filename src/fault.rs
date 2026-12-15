//! Durability steps that can fail, named so tests can make each one fail.
//!
//! In a normal build [`check`] does nothing and [`sync_dir`] syncs the
//! directory. In the crate's own tests a point can be armed on the current
//! thread with [`arm`]: the next [`check`] of that point on that thread
//! fails once with an I/O error, which is how the fault-injection tests
//! drive a flush through every failure deterministically.

use std::path::Path;

use crate::error::Result;

#[cfg(test)]
thread_local! {
    static ARMED: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
    static DIR_SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// A crash image to take at a point: the point, the store, and where to
    /// copy it.
    static IMAGE: std::cell::RefCell<Option<(&'static str, std::path::PathBuf, std::path::PathBuf)>> =
        const { std::cell::RefCell::new(None) };
    /// Every point checked on this thread, in order.
    static TRACE: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// At the next [`check`] of `point` on this thread, copy every file of the
/// store in `dir` (but its lock) to `image`, as the store would be found
/// after the process died there: what is in `image` is what had been written
/// when the step was reached. The operation then goes on.
#[cfg(test)]
pub(crate) fn image_at(point: &'static str, dir: &Path, image: &Path) {
    IMAGE.with(|i| *i.borrow_mut() = Some((point, dir.to_path_buf(), image.to_path_buf())));
}

/// Whether the image armed by [`image_at`] was taken.
#[cfg(test)]
pub(crate) fn image_taken() -> bool {
    IMAGE.with(|i| i.borrow().is_none())
}

/// The points checked on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_trace() -> Vec<&'static str> {
    TRACE.with(|t| std::mem::take(&mut *t.borrow_mut()))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
fn take_image(point: &'static str) {
    let armed = IMAGE.with(|i| {
        let mut i = i.borrow_mut();
        match &*i {
            Some((p, _, _)) if *p == point => i.take(),
            _ => None,
        }
    });
    if let Some((_, dir, image)) = armed {
        std::fs::create_dir_all(&image).expect("create the crash image");
        for entry in std::fs::read_dir(&dir).expect("read the store") {
            let entry = entry.expect("read a directory entry");
            if entry.file_name() == crate::lock::LOCK_FILE {
                continue;
            }
            let _ = std::fs::copy(entry.path(), image.join(entry.file_name()))
                .expect("copy a file into the crash image");
        }
    }
}

/// Make the next [`check`] of `point` on this thread fail.
#[cfg(test)]
pub(crate) fn arm(point: &'static str) {
    ARMED.with(|armed| armed.set(Some(point)));
}

/// How many directory syncs this thread has made.
#[cfg(test)]
pub(crate) fn dir_syncs() -> usize {
    DIR_SYNCS.with(std::cell::Cell::get)
}

/// Fail here when a test armed `point`; otherwise nothing.
#[inline]
pub(crate) fn check(point: &'static str) -> Result<()> {
    #[cfg(test)]
    TRACE.with(|t| t.borrow_mut().push(point));
    #[cfg(test)]
    take_image(point);
    #[cfg(test)]
    if ARMED.with(std::cell::Cell::get) == Some(point) {
        ARMED.with(|armed| armed.set(None));
        return Err(crate::error::Error::io(
            point,
            std::io::Error::other("injected fault"),
        ));
    }
    let _ = point;
    Ok(())
}

/// Sync the directory `dir`, so the files created, renamed, or removed in
/// it survive a power loss with the names they now have. On Unix this is an
/// `fsync` of the directory. On Windows, which cannot open a directory as a
/// file through the standard library, nothing: a name there is made durable
/// with [`sync_name`], and until then name changes reach the disk in the
/// order they were made, through the file system's own journal.
///
/// # Errors
///
/// [`Error::Io`] when the directory cannot be opened or synced.
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    check("sync directory")?;
    #[cfg(test)]
    DIR_SYNCS.with(|n| n.set(n.get() + 1));
    #[cfg(all(unix, not(windows_path)))]
    crate::disk::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| crate::error::Error::io("sync directory", e))?;
    #[cfg(any(not(unix), windows_path))]
    let _ = dir;
    Ok(())
}

/// Make the rename that put the file `name` in `dir` durable, and every name
/// change in `dir` before it. On Unix this is [`sync_dir`]. On Windows the
/// renamed file itself is flushed, which takes the journal up to its rename
/// to the disk.
///
/// # Errors
///
/// [`Error::Io`] when the directory or the file cannot be opened or synced.
pub(crate) fn sync_name(dir: &Path, name: &str) -> Result<()> {
    sync_dir(dir)?;
    #[cfg(any(not(unix), windows_path))]
    crate::disk::OpenOptions::new()
        .write(true)
        .open(dir.join(name))
        .and_then(|file| file.sync_all())
        .map_err(|e| crate::error::Error::io("sync a renamed file", e))?;
    #[cfg(all(unix, not(windows_path)))]
    let _ = name;
    Ok(())
}

/// Create `dir` and its missing parents, and sync the directories that hold
/// the new names: without that a power loss can take a new store's whole
/// directory with everything synced inside it. The directory holding `dir`
/// is synced even when `dir` is there already: the process that made it may
/// have ended before it got to this, or been a build that did not do it.
///
/// # Errors
///
/// [`Error::Io`] when a directory cannot be created or synced.
pub(crate) fn create_dir_durably(dir: &Path) -> Result<()> {
    let mut holders = vec![parent(dir)];
    while let Some(holder) = holders.last() {
        match crate::disk::metadata(holder) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let above = parent(holder);
                if above == *holder {
                    break;
                }
                holders.push(above);
            }
            _ => break,
        }
    }
    crate::disk::create_dir_all(dir)
        .map_err(|e| crate::error::Error::io("create database directory", e))?;
    for holder in holders.iter().rev() {
        sync_holder(holder)?;
    }
    Ok(())
}

/// The directory that holds `path`'s name.
fn parent(path: &Path) -> std::path::PathBuf {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        None if path.has_root() => path.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    }
}

/// Sync a directory outside the store. One this process may not read, or on
/// a file system that does not sync directories, is left as it is.
fn sync_holder(dir: &Path) -> Result<()> {
    #[cfg(all(unix, not(windows_path)))]
    {
        use std::io::ErrorKind;
        let synced = crate::disk::File::open(dir).and_then(|d| d.sync_all());
        if let Err(e) = synced {
            if !matches!(
                e.kind(),
                ErrorKind::PermissionDenied | ErrorKind::InvalidInput | ErrorKind::Unsupported
            ) {
                return Err(crate::error::Error::io("sync the parent directory", e));
            }
        }
    }
    #[cfg(any(not(unix), windows_path))]
    let _ = dir;
    Ok(())
}
