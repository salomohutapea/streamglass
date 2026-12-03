//! WebSocket `/api/ws` handler (`backend/api.py:550-560`, `backend/service.py:579-590`).
//!
//! Protected by `boundary_middleware` (Bearer header only; `?token=` rejected).
//! Sends `{"type":"state","data":<full_state>}` immediately on connect, then coalesces
//! state mutations and `ProxyRuntime::subscribe()` events at 150 ms ticks with a 30 s ping
//! heartbeat and 1 s send timeout.

use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use bytes::Bytes;
use tokio::sync::broadcast::error::RecvError;
use tokio::time::{Instant, MissedTickBehavior};

use crate::ApiState;
use crate::error::ApiError;

const WS_MAX_MESSAGE_SIZE: usize = 4096;
const WS_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const WS_BROADCAST_INTERVAL: Duration = Duration::from_millis(150);
const WS_SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// `GET /api/ws`
pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<ApiState>) -> Response {
    ws.max_message_size(WS_MAX_MESSAGE_SIZE)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

fn build_state_frame(state: &ApiState) -> Result<(u64, String), ApiError> {
    let mut guard = state.engine.lock();
    let rev = guard.revision;
    let (_, body) = guard.state_json(None)?;
    let closed = guard.take_closed_lan_connections();
    drop(guard);
    state.proxy.close_connection_ids(&closed);
    let frame = format!("{{\"type\":\"state\",\"data\":{body}}}");
    Ok((rev, frame))
}

async fn send_text_with_timeout(socket: &mut WebSocket, text: String) -> bool {
    tokio::time::timeout(
        WS_SEND_TIMEOUT,
        socket.send(Message::Text(Utf8Bytes::from(text))),
    )
    .await
    .is_ok_and(|res| res.is_ok())
}

async fn handle_socket(mut socket: WebSocket, state: ApiState) {
    let mut rx = state.proxy.subscribe();

    let (mut last_sent_revision, initial_frame) = match build_state_frame(&state) {
        Ok(frame) => frame,
        Err(err) => {
            tracing::error!(%err, "failed to serialize initial WebSocket state frame");
            return;
        }
    };
    if !send_text_with_timeout(&mut socket, initial_frame).await {
        return;
    }

    let mut broadcast_tick = tokio::time::interval_at(
        Instant::now() + WS_BROADCAST_INTERVAL,
        WS_BROADCAST_INTERVAL,
    );
    broadcast_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut heartbeat_tick = tokio::time::interval_at(
        Instant::now() + WS_HEARTBEAT_INTERVAL,
        WS_HEARTBEAT_INTERVAL,
    );
    heartbeat_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut pending_push = false;

    loop {
        tokio::select! {
            msg = socket.recv() => {
                match msg {
                    None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                    Some(Ok(_)) => {
                        // Client messages are ignored (api.py:556-557).
                    }
                }
            }
            recv_res = rx.recv() => {
                match recv_res {
                    Ok(_) | Err(RecvError::Lagged(_)) => {
                        pending_push = true;
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            _ = broadcast_tick.tick() => {
                let current_rev = state.engine.lock().revision;
                if pending_push || current_rev != last_sent_revision {
                    pending_push = false;
                    let (rev, frame) = match build_state_frame(&state) {
                        Ok(frame) => frame,
                        Err(err) => {
                            tracing::error!(%err, "failed to serialize WebSocket state frame");
                            break;
                        }
                    };
                    last_sent_revision = rev;
                    if !send_text_with_timeout(&mut socket, frame).await {
                        break;
                    }
                }
            }
            _ = heartbeat_tick.tick() => {
                let ping_ok = tokio::time::timeout(
                    WS_SEND_TIMEOUT,
                    socket.send(Message::Ping(Bytes::new())),
                )
                .await
                .is_ok_and(|res| res.is_ok());
                if !ping_ok {
                    break;
                }
            }
        }
    }
}
