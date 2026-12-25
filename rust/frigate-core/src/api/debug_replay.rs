use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::{OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;

use super::auth::require_role;
use super::coverage::Coverage;
use super::exporter::{probe_duration, vod_url};
use super::media::current_frame;
use super::state::{ApiState, json_error};
use crate::debug_replay::{Source, status};

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/debug_replay/start", post(start_replay))
        .route("/debug_replay/start_from_export", post(start_from_export))
        .route("/debug_replay/status", get(replay_status))
        .route("/debug_replay/stop", post(stop_replay))
}

#[derive(Deserialize)]
struct StartReplayBody {
    camera: String,
    start_time: f64,
    end_time: f64,
}

async fn start_replay(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<StartReplayBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let (start, end) = (body.start_time, body.end_time);
    if !cfg.cameras.contains_key(&body.camera) || end <= start {
        return json_error(StatusCode::BAD_REQUEST, "Invalid debug replay parameters");
    }
    let db = match state.db() {
        Ok(db) => db,
        Err(resp) => return resp,
    };
    let camera = body.camera.clone();
    let coverage = tokio::task::spawn_blocking(move || {
        db.query(|conn| Coverage::load(conn, &camera, start, end))
    })
    .await;
    let Ok(Ok(coverage)) = coverage else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read the recordings",
        );
    };
    let is_main = coverage.intervals.iter().any(|i| i.main.is_some());
    if !is_main && !coverage.intervals.iter().any(|i| i.sub.is_some()) {
        return json_error(
            StatusCode::NOT_FOUND,
            "No recordings found in the selected time range",
        );
    }
    let url = vod_url(&cfg, &body.camera, is_main, start, end);
    let args = ["-protocol_whitelist", "pipe,file,http,tcp", "-i", &url];
    let source = Source {
        camera: body.camera,
        start_time: start,
        end_time: end,
        ffmpeg_args: args.map(String::from).to_vec(),
    };
    begin(&state, source)
}

fn begin(state: &ApiState, source: Source) -> Response {
    let Some(session) = state.debug_replay.start(state, source) else {
        return json_error(StatusCode::CONFLICT, "A replay session is already active");
    };
    let body = json!({
        "success": true,
        "replay_camera": session.camera,
        "job_id": session.id,
    });
    (StatusCode::ACCEPTED, Json(body)).into_response()
}

#[derive(Deserialize)]
struct StartFromExportBody {
    export_id: String,
}

async fn start_from_export(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<StartFromExportBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let db = match state.db() {
        Ok(db) => db,
        Err(resp) => return resp,
    };
    let export = db.query(|conn| {
        conn.query_row(
            "SELECT camera, date, video_path FROM export WHERE id = ?1",
            params![body.export_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
    });
    let export: (String, f64, String) = match export {
        Ok(Some(export)) => export,
        Ok(None) => return json_error(StatusCode::NOT_FOUND, "Export not found"),
        Err(e) => {
            crate::error!("Failed to read export {}: {e}", body.export_id);
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to read the export",
            );
        }
    };
    let (camera, start_time, path) = export;
    if !cfg.cameras.contains_key(&camera) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid debug replay parameters");
    }
    let video = path.clone();
    let duration = tokio::task::spawn_blocking(move || probe_duration(&cfg, &video)).await;
    let Some(duration) = duration.ok().flatten().filter(|d| *d > 0.0) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Could not determine export duration",
        );
    };
    let source = Source {
        camera,
        start_time,
        end_time: start_time + duration,
        ffmpeg_args: vec!["-i".to_string(), path],
    };
    begin(&state, source)
}

async fn replay_status(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let session = state.debug_replay.session();
    let mut live_ready = false;
    if let Some(camera) = session.as_ref().map(|s| s.camera.clone())
        && cfg.cameras.contains_key(&camera)
    {
        let frame = tokio::task::spawn_blocking(move || current_frame(&camera, Default::default()));
        live_ready = frame.await.is_ok_and(|frame| frame.is_some());
    }
    Json(status(session, live_ready)).into_response()
}

async fn stop_replay(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    let stopped = tokio::task::spawn_blocking(move || state.debug_replay.stop(&state, None)).await;
    match stopped {
        Ok(true) => Json(json!({ "success": true })).into_response(),
        Ok(false) => json_error(StatusCode::BAD_REQUEST, "No active replay session"),
        Err(e) => {
            crate::error!("Failed to stop the debug replay: {e}");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stop replay session due to an internal error.",
            )
        }
    }
}
