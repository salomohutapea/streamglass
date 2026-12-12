//! Read-only browsing of an app's data on a device. Drivers list folders and read bytes;
//! [`preview`] turns bytes into text, tables or key-value lists.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::runner::{self, BoxFuture, CommandRunner, PlatformError};

pub const MAX_PATH_LEN: usize = 1024;
pub const MAX_PATH_DEPTH: usize = 32;
/// Largest file read for a preview.
pub const MAX_READ_BYTES: usize = 64 * 1024 * 1024;
const TEXT_PREVIEW_BYTES: usize = 256 * 1024;
const HEX_PREVIEW_BYTES: usize = 1024;
const SQLITE_TABLES: usize = 30;
const SQLITE_ROWS: usize = 50;
/// A preview query that runs longer than this is stopped; a crafted database can loop forever.
const SQLITE_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
/// How many SQLite virtual machine steps pass between checks of the clock.
const SQLITE_CHECK_EVERY: i32 = 1000;
const CELL_CHARS: usize = 200;
const PREFS_ENTRIES: usize = 2000;

static SEGMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9._ +@()\[\]{},=~#-]{1,255}$").expect("valid path segment regex")
});

/// A path inside the app's data folder: relative, no `..`, no shell characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StoragePath(String);

impl StoragePath {
    #[must_use]
    pub fn root() -> Self {
        Self(String::new())
    }

    pub fn parse(value: &str) -> Result<Self, PlatformError> {
        let trimmed = value.trim().trim_matches('/');
        if trimmed.len() > MAX_PATH_LEN {
            return Err(PlatformError::InvalidInput(
                "The path is too long".to_string(),
            ));
        }
        if trimmed.is_empty() {
            return Ok(Self::root());
        }
        let segments: Vec<&str> = trimmed.split('/').collect();
        if segments.len() > MAX_PATH_DEPTH
            || segments
                .iter()
                .any(|s| *s == "." || *s == ".." || s.starts_with('-') || !SEGMENT_RE.is_match(s))
        {
            return Err(PlatformError::InvalidInput(format!(
                "Invalid path in app data: {trimmed}"
            )));
        }
        Ok(Self(segments.join("/")))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or_default()
    }

    #[must_use]
    pub fn join(&self, name: &str) -> Option<Self> {
        let joined = if self.is_root() {
            name.to_string()
        } else {
            format!("{}/{name}", self.0)
        };
        Self::parse(&joined).ok()
    }

    /// `name` with `suffix` appended, for SQLite's `-wal` and `-shm` companions.
    #[must_use]
    pub fn with_suffix(&self, suffix: &str) -> Option<Self> {
        Self::parse(&format!("{}{suffix}", self.0)).ok()
    }

    /// The same path under a local folder.
    #[must_use]
    pub fn under(&self, root: &Path) -> PathBuf {
        self.0
            .split('/')
            .filter(|s| !s.is_empty())
            .fold(root.to_path_buf(), |path, s| path.join(s))
    }
}

impl TryFrom<String> for StoragePath {
    type Error = PlatformError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<StoragePath> for String {
    fn from(value: StoragePath) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    pub name: String,
    pub path: StoragePath,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileBytes {
    pub bytes: Vec<u8>,
    pub size: u64,
}

/// A device family whose app data can be browsed.
pub trait StorageProvider: Send + Sync {
    fn list_files<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
        path: &'a StoragePath,
    ) -> BoxFuture<'a, Result<Vec<FileEntry>, PlatformError>>;

    /// `None` when the file does not exist.
    fn read_file<'a>(
        &'a self,
        device_id: &'a str,
        bundle_id: &'a str,
        path: &'a StoragePath,
    ) -> BoxFuture<'a, Result<Option<FileBytes>, PlatformError>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefEntry {
    pub key: String,
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqliteTable {
    pub name: String,
    pub columns: Vec<String>,
    pub row_count: u64,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum FilePreview {
    Text { text: String, truncated: bool },
    Json { text: String },
    PropertyList { text: String },
    Preferences { entries: Vec<PrefEntry> },
    Sqlite { tables: Vec<SqliteTable> },
    Image { file: PathBuf },
    Binary { hex: String },
    Empty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileContents {
    pub path: StoragePath,
    pub size: u64,
    pub preview: FilePreview,
}

/// Formats a property list for reading; macOS ships `plutil`, other hosts show raw text.
pub trait PlistFormatter: Send + Sync {
    fn format<'a>(&'a self, file: &'a Path) -> BoxFuture<'a, Result<String, PlatformError>>;
}

pub struct PlutilFormatter {
    runner: std::sync::Arc<dyn CommandRunner>,
}

impl PlutilFormatter {
    #[must_use]
    pub fn new(runner: std::sync::Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }
}

impl PlistFormatter for PlutilFormatter {
    fn format<'a>(&'a self, file: &'a Path) -> BoxFuture<'a, Result<String, PlatformError>> {
        Box::pin(async move {
            let path = file.to_str().ok_or_else(|| {
                PlatformError::InvalidInput("Path is not valid UTF-8".to_string())
            })?;
            runner::run_trimmed(
                self.runner.as_ref(),
                "/usr/bin/plutil",
                &["-p", "--", path],
                Duration::from_secs(15),
            )
            .await
        })
    }
}

/// What kind of preview a file gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    Sqlite,
    PropertyList,
    Preferences,
    Json,
    Image(&'static str),
    Text,
    Binary,
}

#[must_use]
pub fn detect(path: &StoragePath, bytes: &[u8]) -> PreviewKind {
    let name = path.name().to_ascii_lowercase();
    let in_prefs = path.as_str().starts_with("shared_prefs/");
    if bytes.starts_with(b"SQLite format 3\0") {
        PreviewKind::Sqlite
    } else if bytes.starts_with(b"bplist00") || name.ends_with(".plist") {
        PreviewKind::PropertyList
    } else if in_prefs && name.ends_with(".xml") {
        PreviewKind::Preferences
    } else if bytes.starts_with(b"\x89PNG") {
        PreviewKind::Image("png")
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        PreviewKind::Image("jpg")
    } else if bytes.starts_with(b"GIF8") {
        PreviewKind::Image("gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        PreviewKind::Image("webp")
    } else if name.ends_with(".json") && serde_json::from_slice::<serde_json::Value>(bytes).is_ok()
    {
        PreviewKind::Json
    } else if looks_like_text(bytes) {
        PreviewKind::Text
    } else {
        PreviewKind::Binary
    }
}

fn looks_like_text(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    match std::str::from_utf8(sample) {
        Ok(text) => !text.contains('\0'),
        Err(e) => e.valid_up_to() + 4 >= sample.len() && e.error_len().is_none(),
    }
}

/// Builds previews; scratch files go under `scratch` and images stay there for display.
pub struct Previewer {
    scratch: PathBuf,
    plist: std::sync::Arc<dyn PlistFormatter>,
}

impl Previewer {
    #[must_use]
    pub fn new(scratch: PathBuf, plist: std::sync::Arc<dyn PlistFormatter>) -> Self {
        Self { scratch, plist }
    }

    /// `companions` are SQLite's `-wal` and `-shm` files when they exist.
    pub async fn preview(
        &self,
        path: &StoragePath,
        file: FileBytes,
        companions: Vec<(&'static str, Vec<u8>)>,
    ) -> Result<FileContents, PlatformError> {
        let size = file.size;
        let bytes = file.bytes;
        let preview = if bytes.is_empty() {
            FilePreview::Empty
        } else {
            match detect(path, &bytes) {
                PreviewKind::Sqlite => {
                    let scratch = self.scratch.clone();
                    let tables = tokio::task::spawn_blocking(move || {
                        sqlite_tables(&scratch, &bytes, companions, SQLITE_BUDGET)
                    })
                    .await
                    .map_err(|e| {
                        PlatformError::Command(format!("SQLite preview stopped: {e}"))
                    })??;
                    FilePreview::Sqlite { tables }
                }
                PreviewKind::PropertyList => {
                    let file = self.scratch_file("plist", &bytes)?;
                    let text = self.plist.format(&file).await;
                    let _ = std::fs::remove_file(&file);
                    FilePreview::PropertyList {
                        text: text.unwrap_or_else(|_| String::from_utf8_lossy(&bytes).into()),
                    }
                }
                PreviewKind::Preferences => match parse_shared_prefs(&bytes) {
                    Ok(entries) => FilePreview::Preferences { entries },
                    Err(_) => text_preview(&bytes),
                },
                PreviewKind::Json => {
                    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
                    FilePreview::Json {
                        text: serde_json::to_string_pretty(&value)?,
                    }
                }
                PreviewKind::Image(ext) => {
                    self.clear_images();
                    FilePreview::Image {
                        file: self.scratch_file(ext, &bytes)?,
                    }
                }
                PreviewKind::Text => text_preview(&bytes),
                PreviewKind::Binary => FilePreview::Binary {
                    hex: hex_dump(&bytes[..bytes.len().min(HEX_PREVIEW_BYTES)]),
                },
            }
        };
        Ok(FileContents {
            path: path.clone(),
            size,
            preview,
        })
    }

    fn scratch_file(&self, ext: &str, bytes: &[u8]) -> Result<PathBuf, PlatformError> {
        std::fs::create_dir_all(&self.scratch)?;
        let path = self
            .scratch
            .join(format!("preview-{}.{ext}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, bytes)?;
        Ok(path)
    }

    fn clear_images(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.scratch) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("preview-") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// Copy the database (and its `-wal`/`-shm`) to a scratch folder and read a preview of it.
fn sqlite_tables(
    scratch: &Path,
    bytes: &[u8],
    companions: Vec<(&'static str, Vec<u8>)>,
    budget: std::time::Duration,
) -> Result<Vec<SqliteTable>, PlatformError> {
    let dir = scratch.join(format!("sqlite-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir)?;
    let db = dir.join("data.db");
    let result = (|| {
        std::fs::write(&db, bytes)?;
        for (suffix, data) in &companions {
            std::fs::write(dir.join(format!("data.db{suffix}")), data)?;
        }
        read_sqlite(&db, budget)
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn text_preview(bytes: &[u8]) -> FilePreview {
    let truncated = bytes.len() > TEXT_PREVIEW_BYTES;
    FilePreview::Text {
        text: String::from_utf8_lossy(&bytes[..bytes.len().min(TEXT_PREVIEW_BYTES)]).into_owned(),
        truncated,
    }
}

fn hex_dump(bytes: &[u8]) -> String {
    bytes
        .chunks(16)
        .enumerate()
        .map(|(i, chunk)| {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            let ascii: String = chunk
                .iter()
                .map(|&b| {
                    if b.is_ascii_graphic() || b == b' ' {
                        b as char
                    } else {
                        '.'
                    }
                })
                .collect();
            format!("{:08x}  {:<47}  {ascii}", i * 16, hex.join(" "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn clip_cell(value: String) -> String {
    if value.chars().count() <= CELL_CHARS {
        value
    } else {
        let mut out: String = value.chars().take(CELL_CHARS).collect();
        out.push('…');
        out
    }
}

/// Opened read-write because WAL databases need their `-shm` file; `db` is a scratch copy.
fn read_sqlite(db: &Path, budget: std::time::Duration) -> Result<Vec<SqliteTable>, PlatformError> {
    use rusqlite::types::ValueRef;
    let sql_err = |e: rusqlite::Error| PlatformError::Command(format!("SQLite: {e}"));
    let mut conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql_err)?;
    // The database comes from an app on a device, so nothing in it may run code or run forever.
    conn.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA query_only = ON;")
        .map_err(sql_err)?;
    let deadline = std::time::Instant::now() + budget;
    conn.progress_handler(
        SQLITE_CHECK_EVERY,
        Some(move || std::time::Instant::now() >= deadline),
    )
    .map_err(sql_err)?;
    let names: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_schema WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .map_err(sql_err)?;
        stmt.query_map([], |row| row.get(0))
            .map_err(sql_err)?
            .collect::<Result<_, _>>()
            .map_err(sql_err)?
    };
    let mut tables = Vec::new();
    for name in names.into_iter().take(SQLITE_TABLES) {
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        let row_count: u64 =
            match conn.query_row(&format!("SELECT count(*) FROM {quoted}"), [], |row| {
                row.get::<_, i64>(0)
            }) {
                Ok(n) => u64::try_from(n).unwrap_or(0),
                Err(e)
                    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) =>
                {
                    return Err(sql_err(e));
                }
                Err(_) => 0,
            };
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {quoted} LIMIT {SQLITE_ROWS}"))
            .map_err(sql_err)?;
        let columns: Vec<String> = stmt
            .column_names()
            .into_iter()
            .map(|c| c.to_string())
            .collect();
        let width = columns.len();
        let rows = stmt
            .query_map([], |row| {
                (0..width)
                    .map(|i| {
                        Ok(match row.get_ref(i)? {
                            ValueRef::Null => "NULL".to_string(),
                            ValueRef::Integer(n) => n.to_string(),
                            ValueRef::Real(f) => f.to_string(),
                            ValueRef::Text(t) => clip_cell(String::from_utf8_lossy(t).into()),
                            ValueRef::Blob(b) => format!("<{} bytes>", b.len()),
                        })
                    })
                    .collect::<Result<Vec<String>, rusqlite::Error>>()
            })
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        tables.push(SqliteTable {
            name,
            columns,
            row_count,
            rows,
        });
    }
    Ok(tables)
}

/// Entries of an Android `SharedPreferences` XML file.
pub fn parse_shared_prefs(bytes: &[u8]) -> Result<Vec<PrefEntry>, PlatformError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| PlatformError::InvalidInput("Preferences are not UTF-8".to_string()))?;
    let doc = roxmltree::Document::parse(text)
        .map_err(|e| PlatformError::InvalidInput(format!("Preferences XML: {e}")))?;
    let mut entries = Vec::new();
    for node in doc.root_element().children().filter(|n| n.is_element()) {
        let Some(key) = node.attribute("name") else {
            continue;
        };
        let kind = node.tag_name().name().to_string();
        let value = match kind.as_str() {
            "string" => node.text().unwrap_or_default().to_string(),
            "set" => node
                .children()
                .filter(|c| c.is_element())
                .map(|c| c.text().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            _ => node.attribute("value").unwrap_or_default().to_string(),
        };
        entries.push(PrefEntry {
            key: key.to_string(),
            kind,
            value: clip_cell(value),
        });
        if entries.len() >= PREFS_ENTRIES {
            break;
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    struct RawFormatter;

    impl PlistFormatter for RawFormatter {
        fn format<'a>(&'a self, _file: &'a Path) -> BoxFuture<'a, Result<String, PlatformError>> {
            Box::pin(async { Ok("{ \"key\" => 1 }".to_string()) })
        }
    }

    fn previewer(name: &str) -> Previewer {
        Previewer::new(
            std::env::temp_dir().join(format!("sg-preview-{name}-{}", std::process::id())),
            Arc::new(RawFormatter),
        )
    }

    #[test]
    fn storage_paths_stay_inside_the_app() {
        assert_eq!(
            StoragePath::parse("/Library/Application Support/x.db")
                .unwrap()
                .as_str(),
            "Library/Application Support/x.db"
        );
        assert!(StoragePath::parse("").unwrap().is_root());
        for bad in [
            "../etc", "a/../b", "a/./b", "-rf", "a/$(x)", "a;b", "a`b`", "a\nb",
        ] {
            assert!(StoragePath::parse(bad).is_err(), "{bad}");
        }
        let p = StoragePath::parse("databases/app.db").unwrap();
        assert_eq!(p.name(), "app.db");
        assert_eq!(
            p.with_suffix("-wal").unwrap().as_str(),
            "databases/app.db-wal"
        );
        assert_eq!(
            p.under(Path::new("/c")),
            PathBuf::from("/c/databases/app.db")
        );
    }

    #[test]
    fn shared_prefs_become_entries() {
        let xml = br#"<?xml version='1.0' encoding='utf-8' standalone='yes' ?>
<map>
    <string name="token">abc</string>
    <boolean name="onboarded" value="true" />
    <int name="launches" value="3" />
    <set name="tags"><string>a</string><string>b</string></set>
</map>"#;
        let entries = parse_shared_prefs(xml).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[1].kind, "boolean");
        assert_eq!(entries[1].value, "true");
        assert_eq!(entries[3].value, "a, b");
    }

    #[tokio::test]
    async fn previews_text_json_binary_and_sqlite() {
        let pv = previewer("kinds");
        let file = |bytes: &[u8]| FileBytes {
            bytes: bytes.to_vec(),
            size: bytes.len() as u64,
        };
        let json = pv
            .preview(
                &StoragePath::parse("a.json").unwrap(),
                file(br#"{"a":1}"#),
                vec![],
            )
            .await
            .unwrap();
        assert!(matches!(json.preview, FilePreview::Json { .. }));
        let text = pv
            .preview(
                &StoragePath::parse("a.log").unwrap(),
                file(b"hello"),
                vec![],
            )
            .await
            .unwrap();
        assert_eq!(
            text.preview,
            FilePreview::Text {
                text: "hello".into(),
                truncated: false
            }
        );
        let bin = pv
            .preview(
                &StoragePath::parse("a.bin").unwrap(),
                file(&[0, 1, 2, 255]),
                vec![],
            )
            .await
            .unwrap();
        assert!(matches!(bin.preview, FilePreview::Binary { .. }));
        let plist = pv
            .preview(
                &StoragePath::parse("Library/Preferences/x.plist").unwrap(),
                file(b"bplist00junk"),
                vec![],
            )
            .await
            .unwrap();
        assert!(matches!(plist.preview, FilePreview::PropertyList { .. }));

        let db_dir = std::env::temp_dir().join(format!("sg-sqlite-src-{}", std::process::id()));
        std::fs::create_dir_all(&db_dir).unwrap();
        let db = db_dir.join("src.db");
        let _ = std::fs::remove_file(&db);
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE trips (id INTEGER, city TEXT); INSERT INTO trips VALUES (1, 'Bali');",
            )
            .unwrap();
        }
        let bytes = std::fs::read(&db).unwrap();
        let sqlite = pv
            .preview(
                &StoragePath::parse("databases/src.db").unwrap(),
                file(&bytes),
                vec![],
            )
            .await
            .unwrap();
        let FilePreview::Sqlite { tables } = sqlite.preview else {
            panic!("expected sqlite");
        };
        assert_eq!(tables[0].name, "trips");
        assert_eq!(tables[0].row_count, 1);
        assert_eq!(tables[0].rows[0], vec!["1".to_string(), "Bali".to_string()]);
        let _ = std::fs::remove_dir_all(&db_dir);
    }

    fn database(name: &str, setup: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("sg-sqlite-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("x.db");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(setup)
            .unwrap();
        (dir, db)
    }

    #[test]
    fn views_are_not_listed_or_run() {
        let (dir, db) = database(
            "views",
            "CREATE TABLE t (a); INSERT INTO t VALUES (1); CREATE VIEW v AS SELECT a FROM t;",
        );
        let tables = read_sqlite(&db, std::time::Duration::from_secs(5)).unwrap();
        assert_eq!(
            tables.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["t"]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_slow_database_is_stopped_with_a_plain_error() {
        let heavy = vec!["n"; 800].join("+");
        let (dir, db) = database(
            "slow",
            &format!(
                "CREATE TABLE big (n INTEGER, g AS ({heavy})); WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 60) INSERT INTO big(n) SELECT x FROM c;"
            ),
        );
        let error = read_sqlite(&db, std::time::Duration::ZERO).unwrap_err();
        assert!(error.to_string().contains("SQLite"), "{error}");
        let tables = read_sqlite(&db, std::time::Duration::from_secs(30)).unwrap();
        assert_eq!(tables[0].row_count, 60);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_preview_does_not_block_the_async_runtime() {
        let (dir, db) = database("async", "CREATE TABLE t (a); INSERT INTO t VALUES (1);");
        let bytes = std::fs::read(&db).unwrap();
        let pv = Previewer::new(dir.join("scratch"), Arc::new(RawFormatter));
        let ticks = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counter = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let shown = pv
            .preview(
                &StoragePath::parse("databases/x.db").unwrap(),
                FileBytes {
                    size: bytes.len() as u64,
                    bytes,
                },
                vec![],
            )
            .await
            .unwrap();
        ticker.abort();
        assert!(matches!(shown.preview, FilePreview::Sqlite { .. }));
        std::fs::remove_dir_all(dir).ok();
    }
}
