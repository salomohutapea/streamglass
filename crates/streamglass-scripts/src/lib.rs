//! Sandboxed QuickJS scripting runtime for Streamglass.
//!
//! Provides in-process 1-to-1 execution parity with `electron/script-service.mjs`
//! and `electron/script-worker.mjs` for traffic hooks (`onRequest`, `onResponse`,
//! `onEvent`), custom fields (`onCustomField`), and custom JS body codecs.

mod sandbox;
mod types;

pub use sandbox::{SandboxConfig, SandboxStats, ScriptSandbox, create_sandboxed_runtime};
pub use types::{
    CUSTOM_FIELD_WALL_TIMEOUT_MS, CodecDirection, CodecScriptRequest, CodecScriptResult,
    CustomFieldContext, CustomFieldScriptRequest, CustomFieldScriptResult, INTERRUPT_DEADLINE_MS,
    MAX_CODEC_BODY_BYTES, MAX_CODEC_SOURCE_CHARS, MAX_CONCURRENT_CUSTOM_FIELDS,
    MAX_CONCURRENT_SCRIPTS, MAX_CONSOLE_LOG_CHARS, MAX_CONSOLE_LOGS, MAX_CUSTOM_FIELD_INPUT_BYTES,
    MAX_CUSTOM_FIELD_SOURCE_CHARS, MAX_CUSTOM_FIELD_VALUE_CODEPOINTS, MAX_CUSTOM_FIELD_VALUES,
    MAX_OUTPUT_BYTES, MAX_STACK_BYTES, MAX_TRAFFIC_INPUT_BYTES, MAX_TRAFFIC_SOURCE_CHARS,
    MEMORY_LIMIT_BYTES, ScriptError, ScriptHook, ScriptRequest, ScriptResult, WALL_TIMEOUT_MS,
};
