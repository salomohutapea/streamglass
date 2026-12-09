//! Configuration workspace snapshot persistence (`workspaces.mjs` 1-to-1 port).

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::cert;
use crate::runner::PlatformError;

/// Maximum aggregate encoded size allowed for `workspaces.json` (128 MiB).
pub const MAX_STORAGE_BYTES: usize = 128 * 1024 * 1024;
/// Maximum number of saved workspaces allowed.
pub const MAX_WORKSPACES: usize = 100;

/// Allowlisted engine configuration keys captured in each workspace snapshot.
pub const WORKSPACE_CONFIG_FIELDS: [&str; 7] = [
    "tlsDomains",
    "rules",
    "folders",
    "trafficTools",
    "scenarios",
    "codecs",
    "productivity",
];

static VALID_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]{1,128}$").expect("valid workspace id regex"));

fn storage_error() -> PlatformError {
    PlatformError::StorageLimit(
        "Saved workspace configurations exceed the 128 MiB aggregate storage limit".to_string(),
    )
}

/// Filter a configuration object down to the allowed workspace snapshot fields.
pub fn filter_workspace_config(value: &Value) -> Result<Map<String, Value>, PlatformError> {
    let Some(obj) = value.as_object() else {
        return Err(PlatformError::InvalidInput(
            "Invalid workspace configuration".to_string(),
        ));
    };
    let mut out = Map::new();
    for field in WORKSPACE_CONFIG_FIELDS {
        if let Some(v) = obj.get(field) {
            out.insert(field.to_string(), v.clone());
        }
    }
    Ok(out)
}

fn validate_name(value: &str) -> Result<String, PlatformError> {
    let trimmed = value.trim();
    let utf16_len = trimmed.encode_utf16().count();
    if trimmed.is_empty() || utf16_len > 100 {
        return Err(PlatformError::InvalidInput(
            "Workspace name must contain 1–100 characters".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_id(value: &str) -> Result<(), PlatformError> {
    if !VALID_ID_RE.is_match(value) {
        return Err(PlatformError::InvalidInput(
            "Invalid workspace ID".to_string(),
        ));
    }
    Ok(())
}

/// Sanitize an arbitrary workspace label into a safe single filename component.
#[must_use]
pub fn sanitize_workspace_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(100));
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch);
        } else if (ch.is_whitespace() || ch == '.') && !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 100 {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "workspace".to_string()
    } else {
        trimmed.to_string()
    }
}

fn measure_json_bytes(value: &Value, bytes: &mut usize) -> Result<(), PlatformError> {
    match value {
        Value::String(s) => {
            *bytes = bytes.saturating_add(s.len() + 2);
            if *bytes > MAX_STORAGE_BYTES {
                return Err(storage_error());
            }
            for ch in s.chars() {
                let code = ch as u32;
                if ch == '\\' || ch == '"' || matches!(code, 8 | 9 | 10 | 12 | 13) {
                    *bytes = bytes.saturating_add(1);
                } else if code < 32 {
                    *bytes = bytes.saturating_add(5);
                }
            }
        }
        Value::Array(arr) => {
            *bytes = bytes.saturating_add(2 + arr.len().saturating_sub(1));
            for item in arr {
                measure_json_bytes(item, bytes)?;
                if *bytes > MAX_STORAGE_BYTES {
                    return Err(storage_error());
                }
            }
        }
        Value::Object(obj) => {
            *bytes = bytes.saturating_add(2 + obj.len().saturating_sub(1));
            for (k, v) in obj {
                *bytes = bytes.saturating_add(k.len() + 3);
                if *bytes > MAX_STORAGE_BYTES {
                    return Err(storage_error());
                }
                measure_json_bytes(v, bytes)?;
                if *bytes > MAX_STORAGE_BYTES {
                    return Err(storage_error());
                }
            }
        }
        Value::Null => *bytes = bytes.saturating_add(4),
        Value::Bool(true) => *bytes = bytes.saturating_add(4),
        Value::Bool(false) => *bytes = bytes.saturating_add(5),
        Value::Number(n) => *bytes = bytes.saturating_add(n.to_string().len()),
    }
    if *bytes > MAX_STORAGE_BYTES {
        return Err(storage_error());
    }
    Ok(())
}

/// Full persisted workspace entry including its filtered engine snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecord {
    pub id: String,
    pub name: String,
    pub updated_at: String,
    pub config: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceFile {
    version: u32,
    active_id: Option<String>,
    workspaces: Vec<WorkspaceRecord>,
}

/// Lightweight workspace metadata returned in listings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSummary {
    pub id: String,
    pub name: String,
    pub updated_at: String,
}

/// Active workspace ID and summary list returned by workspace operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceList {
    pub active_id: Option<String>,
    pub workspaces: Vec<WorkspaceSummary>,
}

/// Input parameters for saving or overwriting a workspace snapshot.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceSaveInput {
    pub id: Option<String>,
    pub name: String,
}

/// Callback reading the current engine workspace snapshot as JSON.
pub type ReadConfigFn = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<Value, PlatformError>> + Send>> + Send + Sync,
>;

/// Callback applying a saved workspace snapshot to the live engine.
pub type ApplyConfigFn = Arc<
    dyn Fn(Map<String, Value>) -> Pin<Box<dyn Future<Output = Result<(), PlatformError>> + Send>>
        + Send
        + Sync,
>;

struct Inner {
    data: WorkspaceFile,
}

/// Manages serialized workspace snapshot persistence in `<userData>/workspaces.json`.
pub struct WorkspaceService {
    file: PathBuf,
    read_config: ReadConfigFn,
    apply_config: ApplyConfigFn,
    lock: tokio::sync::Mutex<Inner>,
}

impl fmt::Debug for WorkspaceService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceService")
            .field("file", &self.file)
            .finish()
    }
}

impl WorkspaceService {
    /// Load existing workspace snapshots from `file` (or initialize an empty store if absent).
    pub async fn open(
        file: PathBuf,
        read_config: ReadConfigFn,
        apply_config: ApplyConfigFn,
    ) -> Result<Self, PlatformError> {
        let mut data = WorkspaceFile {
            version: 1,
            active_id: None,
            workspaces: Vec::new(),
        };

        match tokio::fs::metadata(&file).await {
            Ok(meta) => {
                if meta.len() > MAX_STORAGE_BYTES as u64 {
                    return Err(storage_error());
                }
                let raw = tokio::fs::read_to_string(&file).await?;
                let saved: Value = serde_json::from_str(&raw)?;
                let version = saved.get("version").and_then(|v| v.as_u64());
                let Some(items) = saved.get("workspaces").and_then(|v| v.as_array()) else {
                    return Err(PlatformError::InvalidInput(
                        "Invalid workspace file".to_string(),
                    ));
                };
                if version != Some(1) || items.len() > MAX_WORKSPACES {
                    return Err(PlatformError::InvalidInput(
                        "Invalid workspace file".to_string(),
                    ));
                }
                let mut seen_ids = HashSet::new();
                let mut parsed_items = Vec::with_capacity(items.len());
                for item in items {
                    let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
                        return Err(PlatformError::InvalidInput(
                            "Invalid workspace entry".to_string(),
                        ));
                    };
                    if id.is_empty() {
                        return Err(PlatformError::InvalidInput(
                            "Invalid workspace entry".to_string(),
                        ));
                    }
                    validate_id(id)?;
                    if !seen_ids.insert(id.to_string()) {
                        return Err(PlatformError::InvalidInput(
                            "Duplicate workspace IDs".to_string(),
                        ));
                    }
                    let raw_name = item.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
                        PlatformError::InvalidInput(
                            "Workspace name must contain 1–100 characters".to_string(),
                        )
                    })?;
                    let clean_name = validate_name(raw_name)?;
                    let config_val = item.get("config").unwrap_or(&Value::Null);
                    let config = filter_workspace_config(config_val)?;
                    let updated_at = item
                        .get("updatedAt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    parsed_items.push(WorkspaceRecord {
                        id: id.to_string(),
                        name: clean_name,
                        updated_at,
                        config,
                    });
                }
                let active_id = match saved.get("activeId") {
                    Some(Value::Null) | None => None,
                    Some(Value::String(s)) => {
                        if !seen_ids.contains(s) {
                            return Err(PlatformError::InvalidInput(
                                "Invalid active workspace".to_string(),
                            ));
                        }
                        Some(s.clone())
                    }
                    _ => {
                        return Err(PlatformError::InvalidInput(
                            "Invalid active workspace".to_string(),
                        ));
                    }
                };
                data = WorkspaceFile {
                    version: 1,
                    active_id,
                    workspaces: parsed_items,
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        Ok(Self {
            file,
            read_config,
            apply_config,
            lock: tokio::sync::Mutex::new(Inner { data }),
        })
    }

    fn list_from(data: &WorkspaceFile) -> WorkspaceList {
        WorkspaceList {
            active_id: data.active_id.clone(),
            workspaces: data
                .workspaces
                .iter()
                .map(|w| WorkspaceSummary {
                    id: w.id.clone(),
                    name: w.name.clone(),
                    updated_at: w.updated_at.clone(),
                })
                .collect(),
        }
    }

    async fn persist(
        &self,
        inner: &mut Inner,
        next: WorkspaceFile,
    ) -> Result<WorkspaceList, PlatformError> {
        let next_val = serde_json::to_value(&next)?;
        let mut bytes = 0usize;
        measure_json_bytes(&next_val, &mut bytes)?;
        let encoded = serde_json::to_vec(&next_val)?;
        if encoded.len() > MAX_STORAGE_BYTES {
            return Err(storage_error());
        }
        cert::write_private_atomic(&self.file, &encoded).await?;
        inner.data = next;
        Ok(Self::list_from(&inner.data))
    }

    fn now_iso() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn add_entry(
        next: &mut WorkspaceFile,
        label: String,
        snapshot: Map<String, Value>,
    ) -> Result<String, PlatformError> {
        if next.workspaces.len() >= MAX_WORKSPACES {
            return Err(PlatformError::InvalidInput(
                "Maximum 100 workspaces".to_string(),
            ));
        }
        let id = Uuid::new_v4().to_string();
        next.workspaces.push(WorkspaceRecord {
            id: id.clone(),
            name: label,
            updated_at: Self::now_iso(),
            config: snapshot,
        });
        Ok(id)
    }

    /// Return the current workspace summary list and active workspace ID.
    pub async fn list(&self) -> WorkspaceList {
        let inner = self.lock.lock().await;
        Self::list_from(&inner.data)
    }

    /// Capture the current engine configuration into a new or existing workspace entry.
    pub async fn save(&self, input: WorkspaceSaveInput) -> Result<WorkspaceList, PlatformError> {
        let mut inner = self.lock.lock().await;
        if let Some(ref id) = input.id {
            validate_id(id)?;
        }
        let label = validate_name(&input.name)?;
        let raw_cfg = (self.read_config)().await?;
        let snapshot = filter_workspace_config(&raw_cfg)?;
        let mut next = inner.data.clone();

        if let Some(id) = input.id {
            let Some(existing) = next.workspaces.iter_mut().find(|w| w.id == id) else {
                return Err(PlatformError::InvalidInput(
                    "Workspace not found".to_string(),
                ));
            };
            existing.name = label;
            existing.config = snapshot;
            existing.updated_at = Self::now_iso();
            next.active_id = Some(id);
        } else {
            let new_id = Self::add_entry(&mut next, label, snapshot)?;
            next.active_id = Some(new_id);
        }

        self.persist(&mut inner, next).await
    }

    /// Return the saved configuration snapshot for workspace `id` without applying it.
    pub async fn config(&self, id: &str) -> Option<Map<String, Value>> {
        let inner = self.lock.lock().await;
        inner
            .data
            .workspaces
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.config.clone())
    }

    /// Switch to the saved workspace `id`, backing up any unsaved active configuration first.
    pub async fn load(&self, id: &str) -> Result<WorkspaceList, PlatformError> {
        self.load_inner(id, None).await
    }

    /// Like [`Self::load`], but only when workspace `id` still holds `expected`. MCP uses this
    /// so the configuration it applies is the one the user reviewed and approved.
    pub async fn load_if_unchanged(
        &self,
        id: &str,
        expected: &Map<String, Value>,
    ) -> Result<WorkspaceList, PlatformError> {
        self.load_inner(id, Some(expected)).await
    }

    async fn load_inner(
        &self,
        id: &str,
        expected: Option<&Map<String, Value>>,
    ) -> Result<WorkspaceList, PlatformError> {
        let mut inner = self.lock.lock().await;
        validate_id(id)?;
        let target_config = inner
            .data
            .workspaces
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.config.clone())
            .ok_or_else(|| PlatformError::InvalidInput("Workspace not found".to_string()))?;
        if expected.is_some_and(|e| *e != target_config) {
            return Err(PlatformError::InvalidInput(
                "Workspace changed while awaiting approval".to_string(),
            ));
        }

        if inner.data.active_id.as_deref() == Some(id) {
            return Ok(Self::list_from(&inner.data));
        }

        let previous = filter_workspace_config(&(self.read_config)().await?)?;
        let mut next = inner.data.clone();
        let active_id = next.active_id.clone();
        if let Some(active) = active_id
            .as_deref()
            .and_then(|aid| next.workspaces.iter_mut().find(|w| w.id == aid))
        {
            active.config = previous.clone();
            active.updated_at = Self::now_iso();
        } else {
            Self::add_entry(
                &mut next,
                "Previous configuration".to_string(),
                previous.clone(),
            )?;
        }
        next.active_id = Some(id.to_string());

        (self.apply_config)(target_config).await?;
        match self.persist(&mut inner, next).await {
            Ok(list) => Ok(list),
            Err(persist_err) => {
                if let Err(rollback_err) = (self.apply_config)(previous).await {
                    return Err(PlatformError::Command(format!(
                        "Workspace storage failed; restoring previous configuration also failed: {rollback_err}"
                    )));
                }
                Err(persist_err)
            }
        }
    }

    /// Rename a saved workspace `id` to `name`.
    pub async fn rename(&self, id: &str, name: &str) -> Result<WorkspaceList, PlatformError> {
        let mut inner = self.lock.lock().await;
        validate_id(id)?;
        let label = validate_name(name)?;
        let mut next = inner.data.clone();
        let Some(entry) = next.workspaces.iter_mut().find(|w| w.id == id) else {
            return Err(PlatformError::InvalidInput(
                "Workspace not found".to_string(),
            ));
        };
        entry.name = label;
        entry.updated_at = Self::now_iso();
        self.persist(&mut inner, next).await
    }

    /// Delete the saved workspace `id` from `workspaces.json`.
    pub async fn delete(&self, id: &str) -> Result<WorkspaceList, PlatformError> {
        let mut inner = self.lock.lock().await;
        validate_id(id)?;
        if !inner.data.workspaces.iter().any(|w| w.id == id) {
            return Err(PlatformError::InvalidInput(
                "Workspace not found".to_string(),
            ));
        }
        let mut next = inner.data.clone();
        next.workspaces.retain(|w| w.id != id);
        if next.active_id.as_deref() == Some(id) {
            next.active_id = None;
        }
        self.persist(&mut inner, next).await
    }
}
