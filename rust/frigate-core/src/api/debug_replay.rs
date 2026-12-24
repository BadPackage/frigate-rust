use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::require_role;
use super::state::{ApiState, json_error, unavailable};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/debug_replay/start", post(start_replay))
        .route("/debug_replay/start_from_export", post(start_from_export))
        .route("/debug_replay/status", get(replay_status))
        .route("/debug_replay/stop", post(stop_replay))
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct StartReplayBody {
    camera: String,
    start_time: f64,
    end_time: f64,
}

async fn start_replay(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(_): Json<StartReplayBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    unavailable("Debug replay")
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct StartFromExportBody {
    export_id: String,
}

async fn start_from_export(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(_): Json<StartFromExportBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    unavailable("Debug replay")
}

async fn replay_status(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    match state.debug_replay.lock().ok().and_then(|g| g.clone()) {
        Some(s) => Json(json!({
            "active": true,
            "replay_camera": s.replay_camera,
            "source_camera": s.source_camera,
            "start_time": s.start_time,
            "end_time": s.end_time,
            "live_ready": s.live_ready,
        }))
        .into_response(),
        None => Json(json!({
            "active": false,
            "replay_camera": Value::Null,
            "source_camera": Value::Null,
            "start_time": Value::Null,
            "end_time": Value::Null,
            "live_ready": false,
        }))
        .into_response(),
    }
}

async fn stop_replay(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let removed = state.debug_replay.lock().ok().and_then(|mut g| g.take());
    if removed.is_none() {
        return json_error(StatusCode::BAD_REQUEST, "No active debug replay session");
    }
    Json(json!({ "success": true })).into_response()
}
