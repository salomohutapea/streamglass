//! Single-instance advisory file lock (`app.requestSingleInstanceLock` equivalent).

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use crate::os;
use crate::runner::PlatformError;

/// Guard holding an exclusive advisory lock on a lockfile until dropped.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
    path: PathBuf,
}

impl InstanceLock {
    /// Attempt to acquire an exclusive non-blocking lock on `path`.
    /// Returns `Ok(Some(lock))` if acquired, `Ok(None)` if another instance already holds it.
    pub fn try_acquire(path: impl AsRef<Path>) -> Result<Option<Self>, PlatformError> {
        use std::io::Write;

        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
            os::set_private_dir_permissions(parent)?;
        }

        let mut file = os::open_private_file(&path)?;

        match file.try_lock() {
            Ok(()) => {
                let _ = file.set_len(0);
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.flush();
                Ok(Some(Self { _file: file, path }))
            }
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err.into()),
        }
    }

    /// Return the path to the lockfile held by this guard.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}
