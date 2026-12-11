//! Streamglass MCP Streamable HTTP server (`streamglass-mcp`).
//!
//! 1-to-1 Rust port of `electron/mcp-{server,config,tools,traffic-rules}.mjs`:
//! - `config`: private `0o600` `mcp.json` persistence, token generation and rotation
//! - `approval_text`: escaped, field-ordered text for approval prompts and workspace summaries
//! - `approvals`: per-change interactive approval broker, generation guard, HMAC signing,
//!   broad TLS pattern rejection, and mutation serialization
//! - `tools` & `traffic_tools`: complete 75-tool registry calling `streamglass-core`,
//!   `streamglass-proxy`, and `streamglass-platform` directly
//! - `server`: Axum Streamable HTTP `/mcp` listener with strict Host/Origin/Bearer checks,
//!   16-session cap, per-session 8-RPC pending cap, duplicate ID rejection, and SSE streaming

pub mod approval_text;
pub mod approvals;
pub mod config;
pub mod device_feature_tools;
pub mod device_tools;
pub mod diagnostics;
pub mod server;
pub mod tools;
pub mod traffic_tools;

pub use approvals::{
    APPROVAL_TIMEOUT, APPROVAL_TIMEOUT_MS, ApprovalBroker, ApprovalFuture, ApprovalInput,
    ApprovalKind, DENIED_MESSAGE, DenyAllApprovalBroker, GenerationBoundBroker,
    InteractiveApprovalBroker, MutationLock, PendingApproval, broad_tls_pattern,
    changed_map_local_rules, changed_map_remote_rules, changed_response_rewrite_rules,
    fixture_body_summary, map_local_needs_approval, redirect_target,
};
pub use config::{
    ConfigError, DEFAULT_MCP_PORT, MAX_APPROVED_REDIRECT_LEN, MAX_APPROVED_REDIRECTS,
    MIN_AUTH_TOKEN_LEN, McpConfig, client_config_snippet, forget_approved_redirect,
    generate_mcp_token, is_valid_redirect_target, load_mcp_config, mask_token, rotate_mcp_token,
    save_mcp_config, validate_auth_token, validate_mcp_config,
};
pub use diagnostics::{
    CaptureScope, TROUBLESHOOTING_INSTRUCTIONS, capture_host, diagnose_connection, last_activity,
    matches_capture_scope, normalize_host,
};
pub use server::{
    IDLE_TIMEOUT, MAX_BODY_BYTES, MAX_PENDING, MAX_REQUESTS, MAX_SESSIONS, McpServer,
    McpServerError, McpServerOptions, SWEEP_INTERVAL, mcp_router, mcp_router_with_context,
};
pub use tools::{
    AnnotationFlags, McpContext, PagedItems, ToolAnnotations, ToolCallExtra, ToolCallOutput,
    ToolDefinition, ToolDispatchError, ToolNotification, ToolRegistry,
};
