//! Capture session archives (v2 NDJSON export/import, save, list, inspect, rename, delete).

use std::collections::HashSet;
use std::io::{BufReader, Seek, SeekFrom};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::Stream;
use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_core::{CaptureRecord, CoreError, MAX_ARCHIVE_WIRE_BYTES, Storage};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::ApiState;
use crate::error::{self, ApiError, ApiJson};

struct ExportReaderGuard {
    readers: Arc<Mutex<HashSet<String>>>,
    session_id: String,
}

impl Drop for ExportReaderGuard {
    fn drop(&mut self) {
        self.readers.lock().remove(&self.session_id);
    }
}

struct ChunkedExportStream {
    reader: ReaderStream<tokio::fs::File>,
    _guard: ExportReaderGuard,
}

impl Stream for ChunkedExportStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.reader).poll_next(_cx)
    }
}

/// `GET /api/sessions` (`backend/capture_sessions.py:137-138`).
pub async fn list_sessions(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    let sessions = guard.storage.list_sessions()?;
    Ok(Json(json!({ "sessions": sessions })))
}

/// `POST /api/sessions` (`backend/capture_sessions.py:120-136`).
pub async fn create_session(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let map = error::expect_object(body, "Expected session name")?;
    if map.len() != 1 || !map.contains_key("name") {
        return Err(ApiError::invalid_request("Expected session name"));
    }
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_request("Session name must contain 1..100 characters"))?;

    let mut guard = state.engine.lock();
    let records: Vec<CaptureRecord> = guard.records.values().cloned().collect();
    let meta = guard.storage.save_session(name, &records)?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(meta).map_err(CoreError::from)?),
    ))
}

/// `GET /api/sessions/{session}` (`backend/capture_sessions.py:140-154`).
pub async fn get_session(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    let detail = guard.storage.load_session(&session_id)?;
    Ok(Json(serde_json::to_value(detail).map_err(CoreError::from)?))
}

/// `PATCH /api/sessions/{session}` — rename an existing saved session.
pub async fn rename_session(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected session name")?;
    if map.len() != 1 || !map.contains_key("name") {
        return Err(ApiError::invalid_request("Expected session name"));
    }
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_request("Session name must contain 1..100 characters"))?;

    let mut guard = state.engine.lock();
    let meta = guard.storage.rename_session(&session_id, name)?;
    Ok(Json(serde_json::to_value(meta).map_err(CoreError::from)?))
}

/// `DELETE /api/sessions/{session}` (`backend/capture_sessions.py:143-149`).
pub async fn delete_session(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let readers_arc = Arc::clone(&state.archive_readers);
    let engine = Arc::clone(&state.engine);
    let session_id_for_task = session_id.clone();

    tokio::task::spawn_blocking(move || -> Result<(), ApiError> {
        // Hold `archive_readers` before `engine` across the check + delete so a concurrent
        // `export_session` cannot register a reader between the check and SQLite deletion.
        let readers = readers_arc.lock();
        if readers.contains(&session_id_for_task) {
            return Err(ApiError::conflict_http(
                "This session is being exported. Try deleting it after export finishes.",
            ));
        }
        let mut guard = engine.lock();
        guard.storage.delete_session(&session_id_for_task)?;
        Ok(())
    })
    .await
    .map_err(|err| {
        ApiError::from(CoreError::Internal(format!(
            "Session delete task failed: {err}"
        )))
    })??;

    Ok(Json(json!({ "deleted": session_id })))
}

/// `GET /api/sessions/{session}/records/{record}` (`backend/capture_sessions.py:156-161`).
pub async fn get_session_record(
    State(state): State<ApiState>,
    Path((session_id, record_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    let val = guard.storage.load_session_record(&session_id, &record_id)?;
    Ok(Json(val))
}

/// `GET /api/sessions/{session}/export` — v2 NDJSON stream
/// (`backend/capture_sessions.py:163-183`).
pub async fn export_session(
    State(state): State<ApiState>,
    Path(session_id): Path<String>,
) -> Result<Response, ApiError> {
    {
        let mut readers = state.archive_readers.lock();
        if readers.contains(&session_id) {
            return Err(ApiError::conflict_http(
                "This session is already being exported",
            ));
        }
        readers.insert(session_id.clone());
    }
    let guard_cleanup = ExportReaderGuard {
        readers: Arc::clone(&state.archive_readers),
        session_id: session_id.clone(),
    };

    let engine = Arc::clone(&state.engine);
    let file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, CoreError> {
        let mut file = tempfile::tempfile()?;
        let db_path = engine.lock().storage.db_path().to_owned();
        if let Some(reader) = Storage::open_archive_reader(&db_path)? {
            reader.write_session_v2_ndjson(&session_id, &mut file)?;
        } else {
            engine
                .lock()
                .storage
                .write_session_v2_ndjson(&session_id, &mut file)?;
        }
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    })
    .await
    .map_err(|err| {
        ApiError::from(CoreError::Internal(format!(
            "Session export task failed: {err}"
        )))
    })??;

    let stream = ChunkedExportStream {
        reader: ReaderStream::with_capacity(tokio::fs::File::from_std(file), 65536),
        _guard: guard_cleanup,
    };
    let body = Body::from_stream(stream);
    Ok((
        StatusCode::OK,
        [(CONTENT_TYPE, "application/x-ndjson")],
        body,
    )
        .into_response())
}

/// `POST /api/sessions/import` — streamed v2 NDJSON import
/// (`backend/capture_sessions.py:187-240`).
pub async fn import_session(
    State(state): State<ApiState>,
    req: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    use futures_util::StreamExt;

    let _import_guard = state
        .import_lock
        .try_lock()
        .map_err(|_| ApiError::conflict_http("Another session import is in progress"))?;

    let mut body_stream = req.into_body().into_data_stream();
    let file = tempfile::tempfile().map_err(CoreError::from)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut total = 0usize;
    while let Some(chunk_res) = body_stream.next().await {
        let chunk = chunk_res.map_err(|e| ApiError::invalid_request(e.to_string()))?;
        total = total.saturating_add(chunk.len());
        if total > MAX_ARCHIVE_WIRE_BYTES {
            return Err(ApiError::invalid_request("Session import exceeds 256 MiB"));
        }
        file.write_all(&chunk).await.map_err(CoreError::from)?;
    }
    file.flush().await.map_err(CoreError::from)?;
    let file = file.into_std().await;

    let engine = Arc::clone(&state.engine);
    let meta = tokio::task::spawn_blocking(move || -> Result<_, CoreError> {
        let mut file = file;
        file.seek(SeekFrom::Start(0))?;
        let mut reader = BufReader::new(file);
        let mut guard = engine.lock();
        guard.storage.import_session_v2_ndjson(&mut reader)
    })
    .await
    .map_err(|err| {
        ApiError::from(CoreError::Internal(format!(
            "Session import task failed: {err}"
        )))
    })??;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(meta).map_err(CoreError::from)?),
    ))
}
