//! Public request, response, error, and limit types for the QuickJS script sandbox.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Default QuickJS runtime heap limit (32 MiB).
pub const MEMORY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Default QuickJS call stack limit (512 KiB).
pub const MAX_STACK_BYTES: usize = 512 * 1024;
/// Default QuickJS interrupt deadline (750 ms).
pub const INTERRUPT_DEADLINE_MS: u64 = 750;
/// Default hard wall-clock timeout for traffic and codec scripts (1500 ms).
pub const WALL_TIMEOUT_MS: u64 = 1500;
/// Default hard wall-clock timeout for `onCustomField` scripts (2000 ms).
pub const CUSTOM_FIELD_WALL_TIMEOUT_MS: u64 = 2000;
/// Maximum serialized JSON output size (8 MiB).
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum concurrent traffic/codec script executions.
pub const MAX_CONCURRENT_SCRIPTS: usize = 4;
/// Maximum concurrent `onCustomField` executions (serial dedicated lane).
pub const MAX_CONCURRENT_CUSTOM_FIELDS: usize = 1;

/// Maximum serialized input payload size for `/execute` parity (8 MiB).
pub const MAX_TRAFFIC_INPUT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum serialized input payload size for `/custom-field` parity (3 MiB).
pub const MAX_CUSTOM_FIELD_INPUT_BYTES: usize = 3 * 1024 * 1024;
/// Maximum traffic hook source length in UTF-16 code units (128 KiB).
pub const MAX_TRAFFIC_SOURCE_CHARS: usize = 128 * 1024;
/// Maximum custom-field source length in UTF-16 code units (16 KiB).
pub const MAX_CUSTOM_FIELD_SOURCE_CHARS: usize = 16 * 1024;
/// Maximum custom-codec source length in UTF-16 code units (100,000 chars).
pub const MAX_CODEC_SOURCE_CHARS: usize = 100_000;
/// Maximum body size accepted/returned by custom codecs (4 MiB UTF-8).
pub const MAX_CODEC_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum number of input values passed to `onCustomField`.
pub const MAX_CUSTOM_FIELD_VALUES: usize = 5;
/// Maximum Unicode scalar values per `onCustomField` input string.
pub const MAX_CUSTOM_FIELD_VALUE_CODEPOINTS: usize = 65_536;
/// Maximum number of console log lines captured per invocation.
pub const MAX_CONSOLE_LOGS: usize = 100;
/// Maximum characters per captured console log line.
pub const MAX_CONSOLE_LOG_CHARS: usize = 2000;

/// Errors raised by the sandboxed QuickJS script runner.
#[must_use]
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ScriptError {
    #[error("Invalid script input: {0}")]
    InvalidInput(String),

    #[error("Input exceeds size limit ({size} bytes > {limit} bytes)")]
    InputTooLarge { size: usize, limit: usize },

    #[error("Worker capacity reached")]
    CapacityReached,

    #[error("Script deadline exceeded: {0}")]
    DeadlineExceeded(String),

    #[error("Script memory limit exceeded")]
    MemoryLimitExceeded,

    #[error("Script output exceeds 8 MiB")]
    OutputTooLarge,

    #[error("Script returned an unresolved promise")]
    UnresolvedPromise,

    #[error("Script worker exited without a result")]
    WorkerExited,

    #[error("Script execution failed: {0}")]
    Execution(String),

    #[error("Invalid script return value: {0}")]
    InvalidReturnValue(String),

    #[error("QuickJS error: {0}")]
    QuickJs(#[from] rquickjs::Error),
}

/// Traffic hook stage executed in the QuickJS sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScriptHook {
    #[serde(rename = "onRequest")]
    OnRequest,
    #[serde(rename = "onResponse")]
    OnResponse,
    #[serde(rename = "onEvent")]
    OnEvent,
}

impl ScriptHook {
    /// Return the JavaScript function name expected for this hook stage.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnRequest => "onRequest",
            Self::OnResponse => "onResponse",
            Self::OnEvent => "onEvent",
        }
    }
}

/// Request payload for executing a traffic rule hook (`onRequest`, `onResponse`, or `onEvent`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptRequest {
    /// User JavaScript source containing the hook function.
    pub source: String,
    /// Hook stage to invoke.
    pub hook: ScriptHook,
    /// Flow context object passed as the first hook argument.
    #[serde(default)]
    pub context: Value,
    /// Request URL passed as the second hook argument.
    #[serde(default)]
    pub url: String,
    /// Serialized request object passed as the third hook argument.
    #[serde(default)]
    pub request: Value,
    /// Serialized response object passed to `onResponse`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<Value>,
    /// Serialized SSE event object passed to `onEvent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<Value>,
}

impl ScriptRequest {
    /// Construct an `onRequest` hook request.
    #[must_use]
    pub fn on_request(
        source: impl Into<String>,
        url: impl Into<String>,
        context: Value,
        request: Value,
    ) -> Self {
        Self {
            source: source.into(),
            hook: ScriptHook::OnRequest,
            context,
            url: url.into(),
            request,
            response: None,
            event: None,
        }
    }

    /// Construct an `onResponse` hook request.
    #[must_use]
    pub fn on_response(
        source: impl Into<String>,
        url: impl Into<String>,
        context: Value,
        request: Value,
        response: Value,
    ) -> Self {
        Self {
            source: source.into(),
            hook: ScriptHook::OnResponse,
            context,
            url: url.into(),
            request,
            response: Some(response),
            event: None,
        }
    }

    /// Construct an `onEvent` hook request.
    #[must_use]
    pub fn on_event(
        source: impl Into<String>,
        url: impl Into<String>,
        context: Value,
        request: Value,
        event: Value,
    ) -> Self {
        Self {
            source: source.into(),
            hook: ScriptHook::OnEvent,
            context,
            url: url.into(),
            request,
            response: None,
            event: Some(event),
        }
    }
}

/// Result returned from a traffic hook execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScriptResult {
    /// Returned JSON stage value (or original value when hook returned `undefined`).
    pub value: Value,
    /// Captured `console.log`/`warn`/`error` lines.
    #[serde(default)]
    pub logs: Vec<String>,
}

/// Context object passed as the second argument to `onCustomField(values, context)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CustomFieldContext {
    /// Display name of the custom field.
    #[serde(default)]
    pub name: String,
    /// Captured request URL, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Captured HTTP method, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
}

/// Request payload for executing an `onCustomField` script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomFieldScriptRequest {
    /// User JavaScript source defining `onCustomField`.
    pub source: String,
    /// Extracted raw display values (at most 5).
    pub values: Vec<String>,
    /// Metadata context passed as the second argument.
    #[serde(default)]
    pub context: CustomFieldContext,
}

/// Result returned from an `onCustomField` execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomFieldScriptResult {
    /// Transformed JSON values returned by `onCustomField`.
    pub values: Vec<Value>,
}

/// Direction of a custom JS body codec invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodecDirection {
    Encode,
    Decode,
}

impl CodecDirection {
    /// Return the lowercase string name passed in `context.direction`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Encode => "encode",
            Self::Decode => "decode",
        }
    }
}

/// Request payload for executing a `custom-js` codec profile (`encodeSource` / `decodeSource`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodecScriptRequest {
    /// User JavaScript expression evaluating to `(body, headers, context) => string`.
    pub source: String,
    /// Whether encoding or decoding the body.
    pub direction: CodecDirection,
    /// Captured request URL.
    #[serde(default)]
    pub url: String,
    /// Body text passed to the codec function.
    pub body: String,
    /// Serialized request context object.
    #[serde(default)]
    pub request: Value,
    /// Serialized response object (headers and metadata).
    #[serde(default)]
    pub response: Value,
}

/// Result returned from a custom JS body codec execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecScriptResult {
    /// Transformed text body returned by the codec.
    pub body: String,
    /// Captured `console.log`/`warn`/`error` lines.
    #[serde(default)]
    pub logs: Vec<String>,
}
