use std::io;

use streamglass_core::CoreError;
use thiserror::Error;

/// Errors returned by proxy initialization, certificate authority management, and TLS setup.
#[must_use]
#[derive(Debug, Error)]
pub enum ProxyError {
    /// Certificate generation or parsing failure from `rcgen`.
    #[error("certificate generation error: {0}")]
    Rcgen(#[from] rcgen::Error),
    /// TLS configuration or handshake error from `rustls`.
    #[error("TLS error: {0}")]
    Rustls(#[from] rustls::Error),
    /// Core engine or validation error.
    #[error("core error: {0}")]
    Core(#[from] CoreError),
    /// Underlying filesystem or network I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    /// Invalid or malformed Certificate Authority configuration or PEM data.
    #[error("invalid CA configuration: {0}")]
    InvalidCa(String),
    /// Proxy TCP listener failed to bind on the configured port.
    #[error("proxy bind failed on port {port}: {message}")]
    BindFailed { port: u16, message: String },
    /// Proxy runtime is disabled or not currently running.
    #[error("proxy is disabled or not running")]
    NotRunning,
}
