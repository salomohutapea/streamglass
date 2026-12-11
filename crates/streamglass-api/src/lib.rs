//! Local HTTP/WebSocket control API for Streamglass (`backend/api.py` 1-to-1 port).

pub mod auth;
pub mod error;
pub mod routes_devices;
pub mod routes_records;
pub mod routes_rules;
pub mod routes_sessions;
pub mod routes_state;
pub mod routes_tools;
pub mod server;
pub mod ws;

pub use server::{
    ApiConfig, ApiState, DEFAULT_MAX_BODY_BYTES, build_router, router, serve, serve_listener,
};
