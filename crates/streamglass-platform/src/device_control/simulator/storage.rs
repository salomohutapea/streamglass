//! Browsing an app's data container on the Mac's disk.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};

use super::super::storage::{FileBytes, FileEntry, MAX_READ_BYTES, StoragePath, StorageProvider};
use super::{QUICK, SimulatorDriver, checked_container, native};
use crate::runner::{BoxFuture, PlatformError};

impl SimulatorDriver {
    async fn container(&self, device_id: &str, bundle_id: &str) -> Result<PathBuf, PlatformError> {
        let device = self.booted(device_id).await?;
        let udid = native(&device);
        let path = self
            .simctl(&["get_app_container", udid, bundle_id, "data"], QUICK)
            .await?;
        checked_container(Path::new(&path), udid)
    }
}

/// `path` inside `container`, refusing anything a symlink points outside it.
fn resolve(container: &Path, path: &StoragePath) -> Result<Option<PathBuf>, PlatformError> {
    let candidate = path.under(container);
    match std::fs::canonicalize(&candidate) {
        Ok(real) if real.starts_with(container) => Ok(Some(real)),
        Ok(_) => Err(PlatformError::InvalidInput(format!(
            "{} points outside the app's data",
            path.as_str()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn list_dir(
    container: &Path,
    path: &StoragePath,
) -> Result<Vec<FileEntry>, PlatformError> {
    let Some(dir) = resolve(container, path)? else {
        return Err(PlatformError::InvalidInput(format!(
            "{} does not exist",
            path.as_str()
        )));
    };
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(child) = path.join(&name) else {
            continue;
        };
        let meta = entry.metadata().ok();
        entries.push(FileEntry {
            name,
            path: child,
            is_dir: meta.as_ref().is_some_and(std::fs::Metadata::is_dir),
            size: meta
                .as_ref()
                .filter(|m| m.is_file())
                .map(std::fs::Metadata::len),
            modified: meta.and_then(|m| m.modified().ok()).map(|t| {
                DateTime::<Local>::from(t)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            }),
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

pub(super) fn read(
    container: &Path,
    path: &StoragePath,
) -> Result<Option<FileBytes>, PlatformError> {
    let Some(file) = resolve(container, path)? else {
        return Ok(None);
    };
    let meta = std::fs::metadata(&file)?;
    if !meta.is_file() {
        return Err(PlatformError::InvalidInput(format!(
            "{} is a folder",
            path.as_str()
        )));
    }
    if meta.len() > MAX_READ_BYTES as u64 {
        return Err(PlatformError::StorageLimit(format!(
            "{} is too large to preview",
            path.as_str()
        )));
    }
    Ok(Some(FileBytes {
        bytes: std::fs::read(&file)?,
        size: meta.len(),
    }))
}

impl StorageProvider for SimulatorDriver {
    fn list_files<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
        path: &'a StoragePath,
    ) -> BoxFuture<'a, Result<Vec<FileEntry>, PlatformError>> {
        Box::pin(async move {
            let container = self.container(device_id, bundle_id).await?;
            list_dir(&container, path)
        })
    }

    fn read_file<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
        path: &'a StoragePath,
    ) -> BoxFuture<'a, Result<Option<FileBytes>, PlatformError>> {
        Box::pin(async move {
            let container = self.container(device_id, bundle_id).await?;
            read(&container, path)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_folders_first_and_stays_inside() {
        let root = std::env::temp_dir().join(format!("sg-sim-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("Library/Preferences")).unwrap();
        std::fs::write(root.join("a.txt"), b"hi").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let entries = list_dir(&root, &StoragePath::root()).unwrap();
        assert_eq!(entries[0].name, "Library");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].size, Some(2));
        let file = read(&root, &StoragePath::parse("a.txt").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(file.bytes, b"hi");
        assert!(
            read(&root, &StoragePath::parse("missing").unwrap())
                .unwrap()
                .is_none()
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", root.join("escape")).unwrap();
            assert!(list_dir(&root, &StoragePath::parse("escape").unwrap()).is_err());
        }
        std::fs::remove_dir_all(root).ok();
    }
}
