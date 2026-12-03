//! MCP server configuration persistence (`electron/mcp-config.mjs` 1-to-1 port).
//!
//! Stores `{ enabled, token, approvedRedirects }` in `<userData>/mcp.json` with `0o600`
//! permissions, disabled by default (`enabled: false`), with atomic save and token rotation.

use std::io;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default loopback TCP port for the Streamable HTTP MCP server.
pub const DEFAULT_MCP_PORT: u16 = 48722;
/// Maximum number of legacy display-only approved redirect targets stored in `mcp.json`.
pub const MAX_APPROVED_REDIRECTS: usize = 200;
/// Maximum UTF-16 length of a legacy display-only approved redirect target.
pub const MAX_APPROVED_REDIRECT_LEN: usize = 300;
/// Minimum UTF-16 length required for an MCP listener bearer token.
pub const MIN_AUTH_TOKEN_LEN: usize = 32;

static TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-f0-9]{64}$").expect("valid hex token regex"));
static REDIRECT_TARGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https?://[^\s/]+:\d{1,5}$").expect("valid redirect target regex")
});

/// Errors returned when reading, validating, or persisting MCP configuration.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Invalid MCP configuration")]
    InvalidConfig,
    #[error("Invalid server")]
    InvalidServer,
    #[error("{0}")]
    InvalidAuthToken(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Persisted `<userData>/mcp.json` configuration.
///
/// MCP starts disabled. Older installations may keep `approvedRedirects` as display-only metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    pub enabled: bool,
    pub token: String,
    #[serde(default)]
    pub approved_redirects: Vec<String>,
}

/// Generate a fresh 32-byte (64 lowercase hex characters) MCP bearer token.
#[must_use]
pub fn generate_mcp_token() -> String {
    use std::fmt::Write as _;

    use rand::Rng as _;

    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Validate a legacy display-only redirect target (`<= 300` UTF-16 chars, `http(s)://host:port`).
#[must_use]
pub fn is_valid_redirect_target(value: &str) -> bool {
    value.encode_utf16().count() <= MAX_APPROVED_REDIRECT_LEN && REDIRECT_TARGET_RE.is_match(value)
}

/// Validate an [`McpConfig`] against the 1-to-1 `mcp-config.mjs` schema.
pub fn validate_mcp_config(config: &McpConfig) -> Result<(), ConfigError> {
    if !TOKEN_RE.is_match(&config.token) {
        return Err(ConfigError::InvalidConfig);
    }
    if config.approved_redirects.len() > MAX_APPROVED_REDIRECTS
        || !config
            .approved_redirects
            .iter()
            .all(|t| is_valid_redirect_target(t))
    {
        return Err(ConfigError::InvalidConfig);
    }
    Ok(())
}

/// Validate an MCP listener bearer token (`>= 32` chars and no CR/LF).
pub fn validate_auth_token(token: &str) -> Result<(), ConfigError> {
    if token.encode_utf16().count() < MIN_AUTH_TOKEN_LEN
        || token.contains('\r')
        || token.contains('\n')
    {
        return Err(ConfigError::InvalidAuthToken(
            "MCP requires a dedicated bearer token of at least 32 characters".to_string(),
        ));
    }
    Ok(())
}

/// Load `<userData>/mcp.json`, creating a disabled config with a fresh 32-byte token (`0o600`)
/// when absent.
pub async fn load_mcp_config(file: &Path) -> Result<McpConfig, ConfigError> {
    match tokio::fs::read_to_string(file).await {
        Ok(raw) => {
            let parsed: McpConfig =
                serde_json::from_str(&raw).map_err(|_| ConfigError::InvalidConfig)?;
            validate_mcp_config(&parsed)?;
            set_private_file_mode(file).await?;
            Ok(parsed)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            ensure_private_parent_dir(file).await?;
            let config = McpConfig {
                enabled: false,
                token: generate_mcp_token(),
                approved_redirects: Vec::new(),
            };
            let encoded = serde_json::to_vec(&config)?;
            write_exclusive_private(file, &encoded).await?;
            Ok(config)
        }
        Err(err) => Err(err.into()),
    }
}

/// Persist `config` atomically to `<file>.tmp` with mode `0o600` and rename into `file`.
pub async fn save_mcp_config(file: &Path, config: &McpConfig) -> Result<(), ConfigError> {
    validate_mcp_config(config)?;
    ensure_private_parent_dir(file).await?;
    let tmp_name = format!(
        "{}.tmp",
        file.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("mcp.json")
    );
    let tmp_path = file.with_file_name(tmp_name);
    let encoded = serde_json::to_vec(config)?;
    write_truncate_private(&tmp_path, &encoded).await?;
    tokio::fs::rename(&tmp_path, file).await?;
    Ok(())
}

/// Rotate the persisted bearer token in `file`, preserving `enabled` and `approvedRedirects`.
pub async fn rotate_mcp_token(file: &Path) -> Result<McpConfig, ConfigError> {
    let mut cfg = load_mcp_config(file).await?;
    cfg.token = generate_mcp_token();
    save_mcp_config(file, &cfg).await?;
    Ok(cfg)
}

/// Remove a legacy display-only `approvedRedirects` entry (`main.mjs:462-466`).
pub async fn forget_approved_redirect(file: &Path, target: &str) -> Result<McpConfig, ConfigError> {
    if target.encode_utf16().count() > MAX_APPROVED_REDIRECT_LEN {
        return Err(ConfigError::InvalidServer);
    }
    let mut cfg = load_mcp_config(file).await?;
    cfg.approved_redirects.retain(|item| item != target);
    save_mcp_config(file, &cfg).await?;
    Ok(cfg)
}

/// Mask a bearer token for UI display while keeping its last 4 characters identifiable.
#[must_use]
pub fn mask_token(token: &str) -> String {
    if token.chars().count() <= 8 {
        return "••••••••".to_string();
    }
    let mut tail_chars: Vec<char> = token.chars().rev().take(4).collect();
    tail_chars.reverse();
    let tail: String = tail_chars.into_iter().collect();
    format!("••••••••{tail}")
}

/// Format an MCP client JSON snippet for Settings ▸ Agent (MCP) "Copy config".
#[must_use]
pub fn client_config_snippet(url: &str, token: &str) -> String {
    let payload = serde_json::json!({
        "mcpServers": {
            "streamglass": {
                "url": url,
                "headers": {
                    "Authorization": format!("Bearer {token}")
                }
            }
        }
    });
    serde_json::to_string_pretty(&payload).unwrap_or_default()
}

async fn ensure_private_parent_dir(file: &Path) -> Result<(), io::Error> {
    if let Some(parent) = file.parent()
        && !parent.as_os_str().is_empty()
    {
        let existed = tokio::fs::try_exists(parent).await.unwrap_or(false);
        tokio::fs::create_dir_all(parent).await?;
        #[cfg(unix)]
        if !existed {
            use std::fs::Permissions;
            use std::os::unix::fs::PermissionsExt as _;

            let _ = tokio::fs::set_permissions(parent, Permissions::from_mode(0o700)).await;
        }
        #[cfg(not(unix))]
        let _ = existed;
    }
    Ok(())
}

async fn set_private_file_mode(path: &Path) -> Result<(), io::Error> {
    #[cfg(unix)]
    {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt as _;

        tokio::fs::set_permissions(path, Permissions::from_mode(0o600)).await?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

async fn write_exclusive_private(path: &Path, data: &[u8]) -> Result<(), io::Error> {
    use tokio::io::AsyncWriteExt as _;

    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts.open(path).await?;
    file.write_all(data).await?;
    file.flush().await?;
    set_private_file_mode(path).await?;
    Ok(())
}

async fn write_truncate_private(path: &Path, data: &[u8]) -> Result<(), io::Error> {
    use tokio::io::AsyncWriteExt as _;

    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts.open(path).await?;
    file.write_all(data).await?;
    file.flush().await?;
    set_private_file_mode(path).await?;
    Ok(())
}
