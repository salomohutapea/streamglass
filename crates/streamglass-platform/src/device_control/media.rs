//! Screenshots and recordings saved under the data directory, one folder per device.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};

use crate::runner::PlatformError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaKind {
    Screenshot,
    Recording,
}

impl MediaKind {
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            Self::Screenshot => "png",
            Self::Recording => "mov",
        }
    }

    fn from_extension(ext: &str) -> Option<Self> {
        match ext {
            "png" => Some(Self::Screenshot),
            "mov" | "mp4" => Some(Self::Recording),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceMedia {
    pub device_id: String,
    pub kind: MediaKind,
    pub path: PathBuf,
    pub file_name: String,
    pub created_at: DateTime<Utc>,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct MediaStore {
    root: PathBuf,
}

impl MediaStore {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Folder name for a device id; `:` is not portable in file names and ids never hold `~`.
    #[must_use]
    pub fn device_key(device_id: &str) -> String {
        device_id.replace(':', "~")
    }

    /// New file path for a capture, creating the device folder.
    pub fn new_file(&self, device_id: &str, kind: MediaKind) -> Result<PathBuf, PlatformError> {
        self.new_file_as(device_id, kind, kind.extension())
    }

    /// Like `new_file`, with the file extension the platform's recorder produces.
    pub fn new_file_as(
        &self,
        device_id: &str,
        kind: MediaKind,
        extension: &str,
    ) -> Result<PathBuf, PlatformError> {
        let dir = self.root.join(Self::device_key(device_id));
        std::fs::create_dir_all(&dir)?;
        let stem = Local::now().format("%Y-%m-%d at %H.%M.%S");
        let label = match kind {
            MediaKind::Screenshot => "Screenshot",
            MediaKind::Recording => "Recording",
        };
        let mut path = dir.join(format!("{label} {stem}.{extension}"));
        let mut n = 2;
        while path.exists() {
            path = dir.join(format!("{label} {stem} ({n}).{extension}"));
            n += 1;
        }
        Ok(path)
    }

    /// Folder for short-lived files such as previews and mirror frames.
    #[must_use]
    pub fn scratch_dir(&self, name: &str) -> PathBuf {
        self.root.join(".scratch").join(name)
    }

    /// Scratch file for inputs a command reads from disk; the caller removes it.
    pub fn scratch_file(&self, extension: &str) -> Result<PathBuf, PlatformError> {
        let dir = self.root.join(".scratch");
        std::fs::create_dir_all(&dir)?;
        Ok(dir.join(format!("{}.{extension}", uuid::Uuid::new_v4().simple())))
    }

    pub fn list(
        &self,
        device_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DeviceMedia>, PlatformError> {
        let mut out = Vec::new();
        let dirs = match std::fs::read_dir(&self.root) {
            Ok(dirs) => dirs,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        let wanted = device_id.map(Self::device_key);
        for dir in dirs.flatten() {
            let key = dir.file_name().to_string_lossy().into_owned();
            if key.starts_with('.') || wanted.as_ref().is_some_and(|w| *w != key) {
                continue;
            }
            let Some(id) = key_to_device_id(&key) else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(dir.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let Some(kind) = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .and_then(MediaKind::from_extension)
                else {
                    continue;
                };
                let Ok(meta) = file.metadata() else {
                    continue;
                };
                if !meta.is_file() || meta.len() == 0 {
                    continue;
                }
                let created = meta.created().or_else(|_| meta.modified()).ok();
                out.push(DeviceMedia {
                    device_id: id.clone(),
                    kind,
                    file_name: file.file_name().to_string_lossy().into_owned(),
                    path,
                    created_at: created.map_or_else(Utc::now, DateTime::<Utc>::from),
                    bytes: meta.len(),
                });
            }
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        out.truncate(limit);
        Ok(out)
    }
}

fn key_to_device_id(key: &str) -> Option<String> {
    key.contains('~').then(|| key.replace('~', ":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_lists_newest_first_per_device() {
        let root = std::env::temp_dir().join(format!("sg-media-{}", uuid::Uuid::new_v4()));
        let store = MediaStore::new(root.clone());
        let a = store
            .new_file("ios-simulator:AAA", MediaKind::Screenshot)
            .unwrap();
        std::fs::write(&a, b"png").unwrap();
        let b = store
            .new_file("ios-simulator:BBB", MediaKind::Recording)
            .unwrap();
        std::fs::write(&b, b"mov").unwrap();
        let empty = store
            .new_file("ios-simulator:BBB", MediaKind::Screenshot)
            .unwrap();
        std::fs::write(&empty, b"").unwrap();

        let all = store.list(None, 10).unwrap();
        assert_eq!(all.len(), 2);
        let only_a = store.list(Some("ios-simulator:AAA"), 10).unwrap();
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a[0].device_id, "ios-simulator:AAA");
        assert_eq!(only_a[0].kind, MediaKind::Screenshot);
        assert!(
            store
                .list(Some("ios-simulator:CCC"), 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            key_to_device_id(&MediaStore::device_key("android-emulator:Pixel_7_API_34")),
            Some("android-emulator:Pixel_7_API_34".to_string())
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn missing_root_lists_nothing() {
        let store = MediaStore::new(std::env::temp_dir().join("sg-media-missing-root-x"));
        assert!(store.list(None, 5).unwrap().is_empty());
    }
}
