//! Management boundary security middleware (`backend/api.py:21-50`).
//!
//! Enforces:
//! 1. Exact `Host` header (`127.0.0.1:{port}` or `localhost:{port}`), else 403 `host_denied`
//!    (no CORS headers).
//! 2. Exact `Origin` allowlist (`app://streamglass`, `http://127.0.0.1:{port}`,
//!    `http://localhost:{port}`, plus `:5173` only when `allow_dev_origin` is true), else 403
//!    `origin_denied` (no CORS headers).
//! 3. `OPTIONS` preflight returns 204 with CORS + `Cache-Control: no-store`.
//! 4. Constant-time `Authorization: Bearer <token>` header verification (no `?token=` query auth).

use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, HOST, ORIGIN};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use streamglass_core::security;

use crate::ApiState;
use crate::error::ApiError;

enum HeaderLookup {
    Present(String),
    Missing,
    Invalid,
}

fn single_header_str(headers: &HeaderMap, name: &HeaderName) -> HeaderLookup {
    let mut all = headers.get_all(name).iter();
    let Some(first) = all.next() else {
        return HeaderLookup::Missing;
    };
    if all.next().is_some() {
        return HeaderLookup::Invalid;
    }
    match first.to_str() {
        Ok(value) => HeaderLookup::Present(value.to_string()),
        Err(_) => HeaderLookup::Invalid,
    }
}

fn apply_security_headers(response: &mut Response, origin: Option<&str>) {
    let headers = response.headers_mut();
    for (name, val) in security::response_security_headers(origin) {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&val),
        ) {
            headers.insert(header_name, header_value);
        }
    }
}

/// Axum middleware enforcing the Streamglass management boundary on every route,
/// including `/api/ws` upgrades (Bearer header only; `?token=` query auth rejected).
pub async fn boundary_middleware(
    State(state): State<ApiState>,
    req: Request,
    next: Next,
) -> Response {
    let port = state.config.port;
    let allow_dev = state.config.allow_dev_origin;

    // 1. Exact Host header check (no CORS headers on denial).
    let host_header = match single_header_str(req.headers(), &HOST) {
        HeaderLookup::Present(host) => Some(host),
        HeaderLookup::Missing => req.uri().authority().map(|a| a.as_str().to_string()),
        HeaderLookup::Invalid => {
            return ApiError::forbidden("host_denied", "Invalid management host").into_response();
        }
    };
    if let Err(err) = security::validate_host(host_header.as_deref(), port) {
        return ApiError::from(err).into_response();
    }

    // 2. Optional Origin header check (no CORS headers on denial).
    let origin = match single_header_str(req.headers(), &ORIGIN) {
        HeaderLookup::Present(value) => Some(value),
        HeaderLookup::Missing => None,
        HeaderLookup::Invalid => {
            return ApiError::forbidden("origin_denied", "Untrusted management origin")
                .into_response();
        }
    };
    if let Err(err) = security::validate_origin(origin.as_deref(), port, allow_dev) {
        return ApiError::from(err).into_response();
    }

    // 3. OPTIONS preflight returns 204 with CORS + Cache-Control: no-store.
    if req.method() == Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        apply_security_headers(&mut response, origin.as_deref());
        return response;
    }

    // 4. Bearer token check (non-ASCII or multiple Authorization headers fail closed with 401).
    let auth = match single_header_str(req.headers(), &AUTHORIZATION) {
        HeaderLookup::Present(value) => Some(value),
        HeaderLookup::Missing | HeaderLookup::Invalid => None,
    };
    if let Err(err) = security::check_management_boundary(
        req.method().as_str(),
        host_header.as_deref(),
        origin.as_deref(),
        auth.as_deref(),
        port,
        &state.config.token,
        allow_dev,
    ) {
        let mut response = ApiError::from(err).into_response();
        apply_security_headers(&mut response, origin.as_deref());
        return response;
    }

    let mut response = next.run(req).await;
    apply_security_headers(&mut response, origin.as_deref());
    response
}
