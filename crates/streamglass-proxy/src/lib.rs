//! MITM proxy, TLS certificate generation, and stream interception engine for Streamglass.

pub mod ca;
mod error;
pub mod events;
pub mod gates;
pub mod proxy;
pub mod replay;
pub mod spill;
pub mod sse_stream;
pub mod tls;
mod upstream_pool;

use std::sync::Arc;

use parking_lot::Mutex;
use streamglass_core::EngineState;

/// Thread-safe shared handle to [`EngineState`].
///
/// `EngineState` is `Send` but `!Sync` (due to `rusqlite::Connection` and `CustomFieldEngine`
/// interior `RefCell`s), so wrapping it in `parking_lot::Mutex` provides safe `Send + Sync`
/// sharing across `tokio::spawn` tasks, Axum handlers, and MCP handlers.
pub type SharedProxyState = Arc<Mutex<EngineState>>;

pub use ca::{CertAuthority, sign_leaf_for_host};
pub use error::ProxyError;
pub use events::{ProxyEvent, WakeResult};
pub use gates::{
    GateManager, MAX_PAUSED_QUEUE_BYTES, MAX_PAUSED_QUEUE_EVENTS, PausedSseQueue,
    SandboxScriptBridge,
};
pub use proxy::{ProxyConfig, ProxyRuntime, SetupPortProvider};
pub use replay::{
    ReplayIterationResult, ReplayJob, ReplayManager, ReplayRequestInput, StartRepeatJobRequest,
};
pub use sse_stream::{ProxyBoxBody, RecordWriteQueue, SseStreamContext};
pub use tls::{
    TlsConfigBuilder, TlsFailureTracker, compile_tls_allowlist, is_host_allowlisted,
    ring_crypto_provider,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_provider_compiles() {
        let _provider = ring_crypto_provider();
    }
}
