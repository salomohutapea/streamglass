//! Error mapping and JSON body extraction matching `backend/api.py`.

use std::fmt;

use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Map, Value, json};
use streamglass_core::CoreError;
use streamglass_proxy::ProxyError;

/// Unified HTTP error envelope matching `backend/api.py:45-50`.
#[must_use]
#[derive(Debug, Clone, PartialEq)]
pub struct ApiError {
    /// HTTP status code returned to the caller.
    pub status: StatusCode,
    /// Machine-readable error code inside `{"error":{"code":...}}`.
    pub code: String,
    /// Human-readable error message.
    pub message: String,
    /// Additional top-level JSON fields merged into the error response body.
    pub extra: Map<String, Value>,
}

impl ApiError {
    /// Build a `400 Bad Request` error with code `"invalid_request"`.
    #[must_use]
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_request".to_string(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    /// Build a `404 Not Found` error with code `"http_error"`.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: "http_error".to_string(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    /// Build a `405 Method Not Allowed` error with code `"http_error"`.
    #[must_use]
    pub fn method_not_allowed(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::METHOD_NOT_ALLOWED,
            code: "http_error".to_string(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    /// Build a `409 Conflict` error with code `"http_error"`.
    #[must_use]
    pub fn conflict_http(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "http_error".to_string(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    /// Build a `409 Conflict` error with a custom machine-readable `code`.
    #[must_use]
    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: code.into(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    /// Build a `403 Forbidden` error with a custom machine-readable `code`.
    #[must_use]
    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: code.into(),
            message: message.into(),
            extra: Map::new(),
        }
    }

    /// Build a `428 Precondition Required` error with code `"revision_required"`.
    #[must_use]
    pub fn revision_required(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PRECONDITION_REQUIRED,
            code: "revision_required".to_string(),
            message: message.into(),
            extra: Map::new(),
        }
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.status, self.code, self.message)
    }
}

impl std::error::Error for ApiError {}

impl From<CoreError> for ApiError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::Validation(msg) => Self::invalid_request(msg),
            CoreError::Json(e) => Self::invalid_request(e.to_string()),
            CoreError::NotFound(msg) => Self::not_found(msg),
            CoreError::RevisionRequired(msg) => Self::revision_required(msg),
            CoreError::RevisionConflict(rc) => {
                let mut extra = Map::new();
                if let (Some(key), Some(rev)) = (rc.conflict_key, rc.current_revision)
                    && key != "mcpTlsBaseline"
                {
                    extra.insert(key, Value::Number(rev.into()));
                }
                Self {
                    status: StatusCode::CONFLICT,
                    code: rc.code,
                    message: rc.message,
                    extra,
                }
            }
            CoreError::Conflict { code, message } => Self {
                status: StatusCode::CONFLICT,
                code,
                message,
                extra: Map::new(),
            },
            CoreError::Forbidden { code, message } => Self::forbidden(code, message),
            CoreError::Unauthorized(msg) => Self {
                status: StatusCode::UNAUTHORIZED,
                code: "unauthorized".to_string(),
                message: msg,
                extra: Map::new(),
            },
            CoreError::Storage(e) => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: "internal_error".to_string(),
                message: e.to_string(),
                extra: Map::new(),
            },
            CoreError::Io(e) => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: "internal_error".to_string(),
                message: e.to_string(),
                extra: Map::new(),
            },
            CoreError::Internal(msg) => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: "internal_error".to_string(),
                message: msg,
                extra: Map::new(),
            },
        }
    }
}

impl From<ProxyError> for ApiError {
    fn from(err: ProxyError) -> Self {
        match err {
            ProxyError::Core(e) => Self::from(e),
            ProxyError::BindFailed { message, .. } => Self::invalid_request(message),
            ProxyError::NotRunning => Self::invalid_request("Proxy is disabled or not running"),
            other => Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                code: "internal_error".to_string(),
                message: other.to_string(),
                extra: Map::new(),
            },
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = Map::new();
        body.insert(
            "error".to_string(),
            json!({
                "code": self.code,
                "message": self.message,
            }),
        );
        for (k, v) in self.extra {
            body.insert(k, v);
        }
        (self.status, axum::Json(Value::Object(body))).into_response()
    }
}

/// JSON value extractor that returns `400 {"error":{"code":"invalid_request",...}}`
/// on malformed JSON or non-UTF8 payloads, matching `aiohttp` + `api.py:49-50`.
#[derive(Debug, Clone)]
pub struct ApiJson(pub Value);

impl<S> FromRequest<S> for ApiJson
where
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|rej| ApiError {
                status: rej.status(),
                code: "http_error".to_string(),
                message: rej.body_text(),
                extra: Map::new(),
            })?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|e| ApiError::invalid_request(e.to_string()))?;
        Ok(Self(value))
    }
}

/// Helper to ensure a `Value` is a JSON object, returning its map.
pub fn expect_object(value: Value, msg: &str) -> Result<Map<String, Value>, ApiError> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(ApiError::invalid_request(msg)),
    }
}
