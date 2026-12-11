//! Browsing a debuggable app's data folder with `run-as`.

use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use super::super::storage::{FileBytes, FileEntry, MAX_READ_BYTES, StoragePath, StorageProvider};
use super::{AndroidDriver, QUICK};
use crate::runner::{BoxFuture, PlatformError, shell_quote};

static LS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([dlcbps-])\S*\s+\d+\s+\S+\s+\S+\s+(\d+)?\s*(\d{4}-\d\d-\d\d \d\d:\d\d)\s+(.+)$")
        .expect("valid ls regex")
});

fn target(path: &StoragePath) -> String {
    if path.is_root() {
        ".".to_string()
    } else {
        shell_quote(path.as_str())
    }
}

fn friendly(err: PlatformError, bundle_id: &str) -> PlatformError {
    let text = err.combined_text();
    if text.contains("not debuggable") {
        PlatformError::Unsupported(format!(
            "Android only lets tools read the data of debug builds; install a debug build of {bundle_id}"
        ))
    } else if text.contains("Unknown package") || text.contains("is unknown") {
        PlatformError::InvalidInput(format!("{bundle_id} is not installed"))
    } else {
        err
    }
}

/// Entries from `ls -lA`, folders first.
pub(super) fn parse_ls(out: &str, parent: &StoragePath) -> Vec<FileEntry> {
    let mut entries: Vec<FileEntry> = out
        .lines()
        .filter_map(|line| LS_RE.captures(line.trim_end()))
        .filter_map(|caps| {
            let kind = &caps[1];
            let raw = &caps[4];
            let name = if kind == "l" {
                raw.split(" -> ").next().unwrap_or(raw)
            } else {
                raw
            };
            Some(FileEntry {
                name: name.to_string(),
                path: parent.join(name)?,
                is_dir: kind == "d",
                size: (kind == "-")
                    .then(|| caps.get(2).and_then(|s| s.as_str().parse().ok()))
                    .flatten(),
                modified: Some(caps[3].to_string()),
            })
        })
        .collect();
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    entries
}

impl StorageProvider for AndroidDriver {
    fn list_files<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
        path: &'a StoragePath,
    ) -> BoxFuture<'a, Result<Vec<FileEntry>, PlatformError>> {
        Box::pin(async move {
            let (serial, _) = self.serial(device_id).await?;
            let line = format!("run-as {} ls -lA {}", shell_quote(bundle_id), target(path));
            let out = self
                .shell(&serial, &line, QUICK)
                .await
                .map_err(|e| friendly(e, bundle_id))?;
            if out.contains("run-as:") {
                return Err(friendly(PlatformError::Command(out), bundle_id));
            }
            if out.contains("No such file") {
                return Err(PlatformError::InvalidInput(format!(
                    "{} does not exist",
                    path.as_str()
                )));
            }
            Ok(parse_ls(&out, path))
        })
    }

    fn read_file<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
        path: &'a StoragePath,
    ) -> BoxFuture<'a, Result<Option<FileBytes>, PlatformError>> {
        Box::pin(async move {
            let (serial, _) = self.serial(device_id).await?;
            let pkg = shell_quote(bundle_id);
            let file = target(path);
            let result = self
                .bytes(
                    &serial,
                    &["exec-out", "run-as", pkg.as_str(), "cat", file.as_str()],
                    MAX_READ_BYTES,
                    Duration::from_secs(120),
                )
                .await;
            match result {
                Ok(bytes) if bytes.starts_with(b"run-as:") => Err(friendly(
                    PlatformError::Command(String::from_utf8_lossy(&bytes).into_owned()),
                    bundle_id,
                )),
                Ok(bytes) if bytes.starts_with(b"cat: ") => {
                    let text = String::from_utf8_lossy(&bytes);
                    if text.contains("No such file") {
                        Ok(None)
                    } else {
                        Err(PlatformError::InvalidInput(text.trim().to_string()))
                    }
                }
                Ok(bytes) => Ok(Some(FileBytes {
                    size: bytes.len() as u64,
                    bytes,
                })),
                Err(PlatformError::StorageLimit(_)) => Err(PlatformError::StorageLimit(format!(
                    "{} is too large to preview",
                    path.as_str()
                ))),
                Err(e) if e.combined_text().contains("No such file") => Ok(None),
                Err(e) => Err(friendly(e, bundle_id)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_toybox_ls() {
        let out = "total 24\n\
drwxrws--x 2 u0_a190 u0_a190_cache 4096 2026-12-01 10:02 cache\n\
drwxrwx--x 2 u0_a190 u0_a190 4096 2026-12-01 10:02 shared_prefs\n\
-rw-rw---- 1 u0_a190 u0_a190 12288 2026-12-01 10:03 app db.sqlite\n\
lrwxrwxrwx 1 root root 21 2026-12-01 10:02 lib -> /data/app/lib\n";
        let parent = StoragePath::root();
        let entries = parse_ls(out, &parent);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["cache", "shared_prefs", "app db.sqlite", "lib"]);
        assert_eq!(entries[2].size, Some(12288));
        assert_eq!(entries[1].path.as_str(), "shared_prefs");
        assert!(
            friendly(
                PlatformError::Command("run-as: package not debuggable: x".into()),
                "x"
            )
            .to_string()
            .contains("debug build")
        );
    }
}
