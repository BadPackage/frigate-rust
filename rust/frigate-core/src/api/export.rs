use crate::config::SharedConfig;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use jiff::tz::TimeZone;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use frigate_config::types::FrigateConfig;

use crate::bookkeeping::BookkeepingManager;
use crate::config::CoreConfig;
use crate::db::CoreDb;
use crate::dispatcher::CoreDispatcher;
use crate::supervision::stream::{hwaccel_device, hwaccel_for};

use super::auth::{
    deny_response_for_media_uri, get_allowed_cameras_for_filter, get_current_user, random_hex,
    require_authenticated, require_camera_access, require_role,
};
use super::exporter::{
    Chapters, Encoder, ExportRequest, ExportStream, Exporter, PlaybackSource, TIMELAPSE_INPUT_ARGS,
    TIMELAPSE_OUTPUT_ARGS, export_video_path, is_current_hour, staging_dir, timezone,
    validate_ffmpeg_args,
};
use super::state::{ApiState, json_error, json_ok, now_ts};
use super::zip::{ZipEntry, write_zip};

const MAX_EXPORT_QUEUE: usize = 100;
const MAX_NAME_LENGTH: usize = 256;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const FINISHED_JOB_TTL: f64 = 60.0;
const QUEUE_FULL: &str = "Export queue is full. Try again once current exports finish.";

#[derive(Debug, Clone, Serialize)]
pub struct ExportJobModel {
    pub id: String,
    pub job_type: &'static str,
    pub status: &'static str,
    pub camera: String,
    pub name: Option<String>,
    pub export_case_id: Option<String>,
    pub request_start_time: f64,
    pub request_end_time: f64,
    pub start_time: Option<f64>,
    pub end_time: Option<f64>,
    pub error_message: Option<String>,
    pub results: Option<Value>,
    pub current_step: String,
    pub progress_percent: f64,
}

impl ExportJobModel {
    fn is_active(&self) -> bool {
        matches!(self.status, "queued" | "running")
    }
}

#[derive(Default)]
struct ExportJobs {
    jobs: HashMap<String, ExportJobModel>,
    queue: VecDeque<ExportRequest>,
    running: usize,
    last_broadcast: Option<Instant>,
}

pub struct ExportJobManager {
    config: SharedConfig,
    full_config: Arc<RwLock<FrigateConfig>>,
    bookkeeping: Arc<BookkeepingManager>,
    dispatcher: Arc<CoreDispatcher>,
    state: Mutex<ExportJobs>,
}

impl ExportJobManager {
    pub fn new(
        config: SharedConfig,
        full_config: Arc<RwLock<FrigateConfig>>,
        bookkeeping: Arc<BookkeepingManager>,
        dispatcher: Arc<CoreDispatcher>,
    ) -> Self {
        Self {
            config,
            full_config,
            bookkeeping,
            dispatcher,
            state: Mutex::default(),
        }
    }

    pub fn list_active(&self, allowed_cameras: &[String]) -> Vec<ExportJobModel> {
        let state = self.state.lock().unwrap();
        state
            .jobs
            .values()
            .filter(|j| j.is_active() && allowed_cameras.contains(&j.camera))
            .cloned()
            .collect()
    }

    pub fn get_job(&self, export_id: &str) -> Option<ExportJobModel> {
        self.state.lock().unwrap().jobs.get(export_id).cloned()
    }

    pub fn available_slots(&self) -> usize {
        MAX_EXPORT_QUEUE.saturating_sub(self.state.lock().unwrap().queue.len())
    }

    pub fn cancel_queued_for_case(&self, case_id: &str) {
        {
            let mut guard = self.state.lock().unwrap();
            let state = &mut *guard;
            state.queue.retain(|req| {
                let cancel = req.case_id.as_deref() == Some(case_id);
                if cancel && let Some(job) = state.jobs.get_mut(&req.id) {
                    job.status = "cancelled";
                    job.end_time = Some(now_ts());
                }
                !cancel
            });
        }
        self.broadcast(true);
    }

    /// Queues an export and returns its id, or `None` when the queue is full.
    pub fn enqueue(self: &Arc<Self>, mut req: ExportRequest) -> Option<String> {
        req.id = format!("{}_{}", req.camera, random_hex(3));
        req.start = req.start.trunc();
        req.end = req.end.trunc();
        let id = req.id.clone();
        {
            let mut state = self.state.lock().unwrap();
            if state.queue.len() >= MAX_EXPORT_QUEUE {
                return None;
            }
            let expired = now_ts() - FINISHED_JOB_TTL;
            state
                .jobs
                .retain(|_, j| j.is_active() || j.end_time.is_none_or(|t| t > expired));
            state.jobs.insert(
                id.clone(),
                ExportJobModel {
                    id: id.clone(),
                    job_type: "export",
                    status: "queued",
                    camera: req.camera.clone(),
                    name: req.name.clone(),
                    export_case_id: req.case_id.clone(),
                    request_start_time: req.start,
                    request_end_time: req.end,
                    start_time: None,
                    end_time: None,
                    error_message: None,
                    results: None,
                    current_step: "queued".to_string(),
                    progress_percent: 0.0,
                },
            );
            state.queue.push_back(req);
        }
        self.broadcast(true);
        self.start_next();
        Some(id)
    }

    fn start_next(self: &Arc<Self>) {
        let limit = self
            .full_config
            .read()
            .ok()
            .and_then(|c| {
                c.record
                    .extra
                    .get("export")?
                    .get("max_concurrent")?
                    .as_u64()
            })
            .unwrap_or(3)
            .max(1) as usize;
        loop {
            let req = {
                let mut state = self.state.lock().unwrap();
                if state.running >= limit {
                    return;
                }
                let Some(req) = state.queue.pop_front() else {
                    return;
                };
                state.running += 1;
                req
            };
            let id = req.id.clone();
            let manager = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("export".to_string())
                .spawn(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| manager.run(&req)))
                        .unwrap_or_else(|_| Err("Export failed unexpectedly".to_string()));
                    manager.finish(&req, result);
                    manager.start_next();
                });
            if let Err(e) = spawned {
                crate::error!("Failed to start export {id}: {e}");
                let mut state = self.state.lock().unwrap();
                state.running -= 1;
                if let Some(job) = state.jobs.get_mut(&id) {
                    job.status = "failed";
                    job.end_time = Some(now_ts());
                    job.error_message = Some("Failed to start the export".to_string());
                }
            }
        }
    }

    fn run(&self, req: &ExportRequest) -> Result<Value, String> {
        self.update(&req.id, true, |job| {
            job.status = "running";
            job.start_time = Some(now_ts());
        });
        let cfg = self.config.read().map(|c| c.clone()).unwrap_or_default();
        let db = self.bookkeeping.db().ok_or("Database unavailable")?;
        let files = Exporter {
            cfg: &cfg,
            db: &db,
            req,
            on_progress: &|step, percent| {
                self.update(&req.id, false, |job| {
                    job.current_step = step.to_string();
                    job.progress_percent = percent;
                });
            },
        }
        .run()?;
        Ok(json!({
            "export_id": req.id,
            "export_case_id": req.case_id,
            "video_path": files.video_path,
            "thumb_path": files.thumb_path,
        }))
    }

    fn finish(&self, req: &ExportRequest, result: Result<Value, String>) {
        self.state.lock().unwrap().running -= 1;
        self.update(&req.id, true, |job| {
            job.end_time = Some(now_ts());
            match result {
                Ok(results) => {
                    job.status = "success";
                    job.results = Some(results);
                }
                Err(e) => {
                    crate::error!("Export {} failed: {e}", job.id);
                    job.status = "failed";
                    job.error_message = Some("Export failed".to_string());
                }
            }
        });
    }

    fn update(&self, id: &str, force: bool, change: impl FnOnce(&mut ExportJobModel)) {
        if let Some(job) = self.state.lock().unwrap().jobs.get_mut(id) {
            change(job);
        }
        self.broadcast(force);
    }

    fn broadcast(&self, force: bool) {
        let payload = {
            let mut state = self.state.lock().unwrap();
            if !force
                && state
                    .last_broadcast
                    .is_some_and(|t| t.elapsed() < PROGRESS_INTERVAL)
            {
                return;
            }
            state.last_broadcast = Some(Instant::now());
            let active: Vec<&ExportJobModel> =
                state.jobs.values().filter(|j| j.is_active()).collect();
            let running = active.iter().any(|j| j.status == "running");
            json!({
                "job_type": "export",
                "status": if running { "running" } else { "queued" },
                "results": {"jobs": active},
            })
        };
        self.dispatcher.update_job_state(payload);
    }

    fn encoder(&self, camera: &str) -> Encoder {
        let Ok(cfg) = self.full_config.read() else {
            return Encoder::Software;
        };
        let Some(cam) = cfg.cameras.get(camera) else {
            return Encoder::Software;
        };
        let args = export_setting(&cfg, camera, "hwaccel_args")
            .filter(|v| v.as_str() != Some("auto"))
            .or_else(|| cam.ffmpeg.hwaccel_args.clone())
            .or_else(|| cfg.ffmpeg.hwaccel_args.clone());
        match hwaccel_for(args.as_ref()) {
            "cuda" => Encoder::Nvidia {
                hevc: args.as_ref().and_then(Value::as_str) == Some("preset-nvidia-h265"),
            },
            "vaapi" => Encoder::Vaapi {
                device: hwaccel_device(args.as_ref())
                    .unwrap_or_else(|| "/dev/dri/renderD128".to_string()),
            },
            _ => Encoder::Software,
        }
    }

    fn default_chapters(&self, camera: &str) -> Chapters {
        self.full_config
            .read()
            .ok()
            .and_then(|cfg| export_setting(&cfg, camera, "chapters"))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }
}

fn export_setting(cfg: &FrigateConfig, camera: &str, key: &str) -> Option<Value> {
    cfg.cameras
        .get(camera)?
        .record
        .extra
        .get("export")?
        .get(key)
        .cloned()
}

/// Settles exports a previous run left unfinished. Only call this before any
/// export can start.
pub fn reap_stale_exports(cfg: &CoreConfig, db: &CoreDb) {
    let _ = std::fs::remove_dir_all(staging_dir(cfg));
    let stale: Vec<(String, String, String)> = match db.query(|conn| {
        conn.prepare("SELECT id, video_path, thumb_path FROM export WHERE in_progress = 1")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    }) {
        Ok(rows) => rows,
        Err(e) => {
            crate::error!("Failed to query unfinished exports: {e}");
            return;
        }
    };
    for (id, video, thumb) in stale {
        let usable = std::fs::metadata(&video).is_ok_and(|m| m.len() > 0);
        let sql = if usable {
            "UPDATE export SET in_progress = 0, export_case_id = NULL WHERE id = ?1"
        } else {
            remove_export_files(cfg, &[&video, &thumb]);
            "DELETE FROM export WHERE id = ?1"
        };
        match db.query(|conn| conn.execute(sql, params![id])) {
            Ok(_) if usable => crate::info!("Recovered unfinished export {id}"),
            Ok(_) => crate::info!("Deleted unfinished export {id}, it has no usable file"),
            Err(e) => crate::error!("Failed to settle unfinished export {id}: {e}"),
        }
    }
}

/// Whether `path` is a file only an export uses.
pub(crate) fn is_owned_export_file(cfg: &CoreConfig, path: &Path) -> bool {
    [cfg.export_dir.clone(), cfg.clips_dir.join("export")]
        .iter()
        .any(|dir| path.parent() == Some(dir.as_path()))
}

fn remove_export_files(cfg: &CoreConfig, paths: &[&str]) {
    for path in paths.iter().map(Path::new) {
        if is_owned_export_file(cfg, path)
            && let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            crate::warning!("Failed removing export file {}: {e}", path.display());
        }
    }
}

fn db_error(e: impl std::fmt::Display) -> Response {
    crate::error!("Export database error: {e}");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Database error")
}

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/exports", get(list_exports))
        .route("/exports/batch", post(batch_export))
        .route("/exports/delete", post(delete_exports))
        .route("/exports/reassign", post(reassign_exports))
        .route("/exports/{export_id}", get(get_export))
        .route(
            "/export/{p1}/start/{start_time}/end/{end_time}",
            post(export_recording),
        )
        .route(
            "/export/custom/{camera_name}/start/{start_time}/end/{end_time}",
            post(export_custom),
        )
        .route("/export/{p1}/rename", patch(rename_export))
        .route("/cases", get(list_cases).post(create_case))
        .route(
            "/cases/{case_id}",
            get(get_case).patch(update_case).delete(delete_case),
        )
        .route("/cases/{case_id}/download", get(download_case_zip))
        .route("/jobs/export", get(list_export_jobs))
        .route("/jobs/export/{export_id}", get(get_export_job))
}

#[derive(Deserialize)]
struct ExportsQuery {
    export_case_id: Option<String>,
    #[serde(default = "default_all")]
    cameras: String,
    start_date: Option<f64>,
    end_date: Option<f64>,
}

fn default_all() -> String {
    "all".to_string()
}

/// Python stores dates as local text, numbers or a mix of both.
fn datetime_column(r: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<f64> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(idx)? {
        ValueRef::Integer(v) => v as f64,
        ValueRef::Real(v) => v,
        ValueRef::Text(t) => parse_datetime(&String::from_utf8_lossy(t)).unwrap_or(0.0),
        _ => 0.0,
    })
}

fn parse_datetime(text: &str) -> Option<f64> {
    let text = text.trim();
    if let Ok(ts) = text.parse::<f64>() {
        return Some(ts);
    }
    if let Ok(ts) = text.replacen(' ', "T", 1).parse::<jiff::Timestamp>() {
        return Some(ts.as_microsecond() as f64 / 1e6);
    }
    let local = text.parse::<jiff::civil::DateTime>().ok()?;
    let zoned = local.to_zoned_datetime(TimeZone::system()).ok()?;
    Some(zoned.timestamp().as_microsecond() as f64 / 1e6)
}

fn local_datetime(ts: f64) -> String {
    jiff::Timestamp::from_microsecond((ts * 1e6) as i64)
        .unwrap_or_default()
        .to_zoned_datetime(TimeZone::system())
        .strftime("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

fn row_to_export(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, String>(0)?,
        "camera": r.get::<_, String>(1)?,
        "name": r.get::<_, String>(2)?,
        "date": datetime_column(r, 3)?,
        "video_path": r.get::<_, String>(4)?,
        "thumb_path": r.get::<_, String>(5)?,
        "in_progress": r.get::<_, i64>(6)? != 0,
        "export_case_id": r.get::<_, Option<String>>(7)?,
    }))
}

async fn list_exports(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Query(q): Query<ExportsQuery>,
) -> Response {
    if let Err(resp) = require_authenticated(&headers) {
        return resp;
    }
    let cfg = state.cfg();
    let allowed = get_allowed_cameras_for_filter(&headers, &cfg);
    let cams: Vec<String> = if q.cameras == "all" {
        allowed
    } else {
        let req: HashSet<&str> = q.cameras.split(',').map(str::trim).collect();
        allowed
            .into_iter()
            .filter(|c| req.contains(c.as_str()))
            .collect()
    };
    if cams.is_empty() {
        return Json(Vec::<Value>::new()).into_response();
    }
    let db = match state.db() {
        Ok(d) => d,
        Err(r) => return r,
    };

    let rows = db.query(|conn| {
        let ph = vec!["?"; cams.len()].join(",");
        let mut clauses = vec![format!("camera IN ({ph})")];
        let mut vals: Vec<rusqlite::types::Value> = cams
            .iter()
            .map(|c| rusqlite::types::Value::Text(c.clone()))
            .collect();

        if let Some(ref cid) = q.export_case_id {
            if cid == "unassigned" {
                clauses.push("export_case_id IS NULL".to_string());
            } else {
                clauses.push("export_case_id = ?".to_string());
                vals.push(rusqlite::types::Value::Text(cid.clone()));
            }
        }
        if let Some(sd) = q.start_date {
            clauses.push("date >= ?".to_string());
            vals.push(rusqlite::types::Value::Real(sd));
        }
        if let Some(ed) = q.end_date {
            clauses.push("date <= ?".to_string());
            vals.push(rusqlite::types::Value::Real(ed));
        }
        let sql = format!(
            "SELECT id, camera, name, date, video_path, thumb_path, in_progress, export_case_id
                 FROM export WHERE {} ORDER BY date DESC",
            clauses.join(" AND ")
        );
        let mut stmt = conn.prepare(&sql)?;
        let mapped = stmt.query_map(rusqlite::params_from_iter(vals), row_to_export)?;
        mapped.collect::<Result<Vec<_>, _>>()
    });

    match rows {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => db_error(e),
    }
}

async fn get_export(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(export_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_authenticated(&headers) {
        return resp;
    }
    let db = match state.db() {
        Ok(d) => d,
        Err(r) => return r,
    };
    let found = db
        .query(|conn| {
            conn.query_row(
                "SELECT id, camera, name, date, video_path, thumb_path, in_progress, export_case_id
                 FROM export WHERE id = ?1",
                params![export_id],
                row_to_export,
            )
            .ok()
            .map_or(Ok(None), |v| Ok(Some(v)))
        })
        .ok()
        .flatten();

    let Some(exp) = found else {
        return json_error(StatusCode::NOT_FOUND, "Export not found");
    };
    let cfg = state.cfg();
    if let Some(cam) = exp.get("camera").and_then(|v| v.as_str())
        && let Err(resp) = require_camera_access(&headers, &cfg, cam)
    {
        return resp;
    }
    Json(exp).into_response()
}

#[derive(Deserialize)]
struct BatchExportItem {
    camera: String,
    start_time: f64,
    end_time: f64,
    image_path: Option<String>,
    friendly_name: Option<String>,
    client_item_id: Option<String>,
}

#[derive(Deserialize)]
struct BatchExportBody {
    items: Vec<BatchExportItem>,
    export_case_id: Option<String>,
    new_case_name: Option<String>,
    new_case_description: Option<String>,
    #[serde(default)]
    stream: ExportStream,
}

fn case_exists(db: &CoreDb, case_id: &str) -> Result<bool, Response> {
    db.query(|conn| {
        conn.query_row(
            "SELECT 1 FROM exportcase WHERE id = ?1",
            params![case_id],
            |_| Ok(()),
        )
        .optional()
    })
    .map(|row| row.is_some())
    .map_err(db_error)
}

/// Attaching to an existing case is limited to admins.
fn check_case(headers: &HeaderMap, db: &CoreDb, case_id: Option<&str>) -> Result<(), Response> {
    let Some(case_id) = case_id else {
        return Ok(());
    };
    if get_current_user(headers)?.1 != "admin" {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "Only admins can attach exports to an existing case.",
        ));
    }
    if !case_exists(db, case_id)? {
        return Err(json_error(StatusCode::NOT_FOUND, "Export case not found"));
    }
    Ok(())
}

/// Accepts an image inside the clips folder that the caller may read.
fn check_image(
    headers: &HeaderMap,
    cfg: &CoreConfig,
    db: &CoreDb,
    image: Option<&str>,
) -> Result<Option<PathBuf>, Response> {
    let Some(image) = image.filter(|i| !i.is_empty()) else {
        return Ok(None);
    };
    let invalid = || json_error(StatusCode::BAD_REQUEST, "Invalid image path");
    let path = Path::new(image);
    let relative = path.strip_prefix(&cfg.clips_dir).map_err(|_| invalid())?;
    if image.contains("..") || image.contains('\0') || relative.as_os_str().is_empty() {
        return Err(invalid());
    }
    let encoded: Vec<String> = relative
        .iter()
        .map(|part| utf8_percent_encode(&part.to_string_lossy(), NON_ALPHANUMERIC).to_string())
        .collect();
    let role = headers.get("remote-role").and_then(|v| v.to_str().ok());
    let uri = format!("/clips/{}", encoded.join("/"));
    if deny_response_for_media_uri(Some(&uri), role, cfg, Some(db)).is_some() {
        return Err(invalid());
    }
    if let (Ok(real), Ok(root)) = (path.canonicalize(), cfg.clips_dir.canonicalize())
        && !real.starts_with(root)
    {
        return Err(invalid());
    }
    Ok(Some(path.to_path_buf()))
}

fn check_name(name: Option<&str>) -> Result<(), Response> {
    if name.is_some_and(|n| n.chars().count() > MAX_NAME_LENGTH) {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid export name"));
    }
    Ok(())
}

fn source_error(db: &CoreDb, req: &ExportRequest) -> Result<Option<String>, Response> {
    let count = |sql: &str, stream: &str| {
        db.query(|conn| {
            conn.query_row(sql, params![req.camera, req.start, req.end, stream], |r| {
                r.get::<_, i64>(0)
            })
        })
        .map_err(db_error)
    };
    if req.source == PlaybackSource::Preview {
        let found = is_current_hour(req.start)
            || count(
                "SELECT COUNT(*) FROM previews
                 WHERE camera = ?1 AND start_time <= ?3 AND end_time >= ?2 AND ?4 = ?4",
                "",
            )? > 0;
        return Ok((!found).then(|| "No previews found for time range".to_string()));
    }
    let stream = req.stream.pinned();
    let found = count(
        "SELECT COUNT(*) FROM recordings
         WHERE camera = ?1 AND start_time < ?3 AND end_time > ?2
           AND (?4 = '' OR stream_type = ?4)",
        stream.unwrap_or(""),
    )? > 0;
    Ok((!found).then(|| match stream {
        Some(stream) => format!("No {stream} stream recordings found for time range"),
        None => "No recordings found for time range".to_string(),
    }))
}

async fn blocking(f: impl FnOnce() -> Response + Send + 'static) -> Response {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| {
        crate::error!("Export request failed: {e}");
        json_error(StatusCode::INTERNAL_SERVER_ERROR, "Export request failed")
    })
}

async fn batch_export(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<BatchExportBody>,
) -> Response {
    blocking(move || queue_batch(&state, &headers, body).unwrap_or_else(|r| r)).await
}

fn queue_batch(
    state: &ApiState,
    headers: &HeaderMap,
    body: BatchExportBody,
) -> Result<Response, Response> {
    require_authenticated(headers)?;
    let cfg = state.cfg();
    if body.items.is_empty() || body.items.len() > 50 {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "items must contain 1..50 entries",
        ));
    }
    let db = state.db()?;
    check_case(headers, &db, body.export_case_id.as_deref())?;

    let mut requests = Vec::new();
    for item in &body.items {
        require_camera_access(headers, &cfg, &item.camera)?;
        check_name(item.friendly_name.as_deref())?;
        let image = check_image(headers, &cfg, &db, item.image_path.as_deref())?;
        let req = ExportRequest {
            camera: item.camera.clone(),
            name: item.friendly_name.clone().filter(|n| !n.trim().is_empty()),
            image,
            start: item.start_time,
            end: item.end_time,
            stream: body.stream,
            chapters: state.exports.default_chapters(&item.camera),
            ..Default::default()
        };
        let error = if cfg.cameras.contains_key(&item.camera) {
            source_error(&db, &req)?
        } else {
            Some(format!("{} is not a valid camera.", item.camera))
        };
        requests.push((req, error));
    }

    let queueable = requests.iter().filter(|(_, e)| e.is_none()).count();
    if queueable == 0 {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "No exports could be queued: no recordings found for the requested ranges.",
        ));
    }
    if state.exports.available_slots() < queueable {
        return Err(json_error(StatusCode::SERVICE_UNAVAILABLE, QUEUE_FULL));
    }

    let mut case_id = body.export_case_id;
    if case_id.is_none()
        && let Some(name) = body.new_case_name.filter(|n| !n.is_empty())
    {
        let case = insert_case(&db, &name, body.new_case_description.as_deref())?;
        case_id = case["id"].as_str().map(String::from);
    }

    let mut export_ids = Vec::new();
    let mut results = Vec::new();
    for (index, ((mut req, mut error), item)) in requests.into_iter().zip(body.items).enumerate() {
        let mut export_id = None;
        if error.is_none() {
            req.case_id = case_id.clone();
            export_id = state.exports.enqueue(req);
            if export_id.is_none() {
                error = Some("Failed to queue export job".to_string());
            }
        }
        export_ids.extend(export_id.clone());
        results.push(json!({
            "camera": item.camera,
            "export_id": export_id,
            "success": export_id.is_some(),
            "status": export_id.as_ref().map(|_| "queued"),
            "error": error,
            "item_index": index,
            "client_item_id": item.client_item_id,
        }));
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "export_case_id": case_id,
            "export_ids": export_ids,
            "results": results,
        })),
    )
        .into_response())
}

#[derive(Deserialize, Default)]
pub(super) struct ExportRecordingsBody {
    #[serde(default)]
    source: PlaybackSource,
    name: Option<String>,
    image_path: Option<String>,
    export_case_id: Option<String>,
    chapters: Option<Chapters>,
    #[serde(default)]
    stream: ExportStream,
    ffmpeg_input_args: Option<String>,
    ffmpeg_output_args: Option<String>,
    #[serde(default)]
    cpu_fallback: bool,
}

async fn export_recording(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath((camera, start, end)): AxumPath<(String, f64, f64)>,
    body: Option<Json<ExportRecordingsBody>>,
) -> Response {
    let body = body.map(|j| j.0).unwrap_or_default();
    blocking(move || {
        queue_export(&state, &headers, camera, (start, end), body, false).unwrap_or_else(|r| r)
    })
    .await
}

async fn export_custom(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath((camera, start, end)): AxumPath<(String, f64, f64)>,
    body: Option<Json<ExportRecordingsBody>>,
) -> Response {
    let body = body.map(|j| j.0).unwrap_or_default();
    blocking(move || {
        queue_export(&state, &headers, camera, (start, end), body, true).unwrap_or_else(|r| r)
    })
    .await
}

pub(super) fn queue_export(
    state: &ApiState,
    headers: &HeaderMap,
    camera: String,
    (start, end): (f64, f64),
    body: ExportRecordingsBody,
    custom: bool,
) -> Result<Response, Response> {
    let cfg = state.cfg();
    require_camera_access(headers, &cfg, &camera)?;
    if !cfg.cameras.contains_key(&camera) {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            format!("{camera} is not a valid camera."),
        ));
    }
    check_name(body.name.as_deref())?;
    let db = state.db()?;
    let image = check_image(headers, &cfg, &db, body.image_path.as_deref())?;
    check_case(headers, &db, body.export_case_id.as_deref())?;

    let custom_args = if custom {
        if get_current_user(headers)?.1 != "admin" {
            for (label, args) in [
                ("input", &body.ffmpeg_input_args),
                ("output", &body.ffmpeg_output_args),
            ] {
                validate_ffmpeg_args(args.as_deref().unwrap_or("")).map_err(|e| {
                    json_error(
                        StatusCode::BAD_REQUEST,
                        format!("Invalid ffmpeg {label} arguments: {e}"),
                    )
                })?;
            }
        }
        Some((
            body.ffmpeg_input_args
                .unwrap_or_else(|| TIMELAPSE_INPUT_ARGS.to_string()),
            body.ffmpeg_output_args
                .unwrap_or_else(|| TIMELAPSE_OUTPUT_ARGS.to_string()),
        ))
    } else {
        None
    };

    let req = ExportRequest {
        id: String::new(),
        name: body.name.filter(|n| !n.trim().is_empty()),
        image,
        case_id: body.export_case_id,
        start,
        end,
        source: body.source,
        stream: body.stream,
        chapters: body
            .chapters
            .unwrap_or_else(|| state.exports.default_chapters(&camera)),
        encoder: if custom {
            state.exports.encoder(&camera)
        } else {
            Encoder::Software
        },
        custom_args,
        cpu_fallback: body.cpu_fallback,
        camera,
    };
    if let Some(error) = source_error(&db, &req)? {
        return Err(json_error(StatusCode::BAD_REQUEST, error));
    }
    let export_id = state
        .exports
        .enqueue(req)
        .ok_or_else(|| json_error(StatusCode::SERVICE_UNAVAILABLE, QUEUE_FULL))?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "success": true,
            "message": "Export queued.",
            "export_id": export_id,
            "status": "queued",
        })),
    )
        .into_response())
}

#[derive(Deserialize)]
struct RenameExportBody {
    name: String,
}

async fn rename_export(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(export_id): AxumPath<String>,
    Json(body): Json<RenameExportBody>,
) -> Response {
    blocking(move || rename(&state, &headers, &export_id, &body.name).unwrap_or_else(|r| r)).await
}

fn rename(
    state: &ApiState,
    headers: &HeaderMap,
    export_id: &str,
    name: &str,
) -> Result<Response, Response> {
    let cfg = state.cfg();
    require_role(headers, &cfg, &["admin"])?;
    if name.is_empty() {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid export name"));
    }
    check_name(Some(name))?;
    let db = state.db()?;
    let (camera, in_progress, old_path) = db
        .query(|conn| {
            conn.query_row(
                "SELECT camera, in_progress, video_path FROM export WHERE id = ?1",
                params![export_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)? != 0,
                        PathBuf::from(r.get::<_, String>(2)?),
                    ))
                },
            )
            .optional()
        })
        .map_err(db_error)?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "Export not found."))?;
    require_camera_access(headers, &cfg, &camera)?;
    if in_progress {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Export is still being written and can't be renamed yet.",
        ));
    }

    let new_path = if is_owned_export_file(&cfg, &old_path) {
        export_video_path(&cfg.export_dir, name, export_id)
    } else {
        old_path.clone()
    };
    let failed = || {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to rename export.",
        )
    };
    let moved = new_path != old_path;
    if moved {
        if new_path.exists() {
            return Err(json_error(
                StatusCode::CONFLICT,
                "Another export already uses that name.",
            ));
        }
        std::fs::rename(&old_path, &new_path).map_err(|e| {
            crate::error!("Failed to rename the file of export {export_id}: {e}");
            failed()
        })?;
    }
    let saved = db.query(|conn| {
        conn.execute(
            "UPDATE export SET name = ?1, video_path = ?2 WHERE id = ?3",
            params![name, new_path.to_string_lossy(), export_id],
        )
    });
    if let Err(e) = saved {
        crate::error!("Failed to save renamed export {export_id}: {e}");
        if moved {
            let _ = std::fs::rename(&new_path, &old_path);
        }
        return Err(failed());
    }
    Ok(json_ok("Successfully renamed export."))
}

#[derive(Deserialize)]
struct IdsBody {
    ids: Vec<String>,
}

async fn delete_exports(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<IdsBody>,
) -> Response {
    blocking(move || delete_by_ids(&state, &headers, &body.ids).unwrap_or_else(|r| r)).await
}

fn delete_by_ids(
    state: &ApiState,
    headers: &HeaderMap,
    ids: &[String],
) -> Result<Response, Response> {
    let cfg = state.cfg();
    require_role(headers, &cfg, &["admin"])?;
    let ids: HashSet<&String> = ids.iter().collect();
    if ids.is_empty() || ids.iter().any(|s| s.is_empty()) {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid export ids"));
    }
    let db = state.db()?;
    let ph = vec!["?"; ids.len()].join(",");
    let rows: Vec<(String, String, bool)> = db
        .query(|conn| {
            conn.prepare(&format!(
                "SELECT video_path, thumb_path, in_progress FROM export WHERE id IN ({ph})"
            ))?
            .query_map(rusqlite::params_from_iter(&ids), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0))
            })?
            .collect()
        })
        .map_err(db_error)?;
    if rows.len() != ids.len() {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "One or more exports not found",
        ));
    }
    if rows.iter().any(|(_, _, in_progress)| *in_progress) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Cannot delete export in progress",
        ));
    }
    db.query(|conn| {
        conn.execute(
            &format!("DELETE FROM export WHERE id IN ({ph})"),
            rusqlite::params_from_iter(&ids),
        )
    })
    .map_err(db_error)?;
    for (video, thumb, _) in &rows {
        remove_export_files(&cfg, &[video, thumb]);
    }
    Ok(json_ok("Exports deleted."))
}

#[derive(Deserialize)]
struct ReassignExportsBody {
    ids: Vec<String>,
    export_case_id: Option<String>,
}

async fn reassign_exports(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<ReassignExportsBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    if body.ids.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "ids must not be empty");
    }
    let db = match state.db() {
        Ok(d) => d,
        Err(r) => return r,
    };
    if let Some(ref cid) = body.export_case_id {
        let exists = db
            .query(|conn| {
                conn.query_row(
                    "SELECT 1 FROM exportcase WHERE id = ?1",
                    params![cid],
                    |_| Ok(true),
                )
                .ok()
                .map_or(Ok(false), Ok)
            })
            .unwrap_or(false);
        if !exists {
            return json_error(StatusCode::NOT_FOUND, "Export case not found");
        }
    }

    let updated = db
        .query(|conn| {
            let ph = vec!["?"; body.ids.len()].join(",");
            let mut vals: Vec<rusqlite::types::Value> = vec![match &body.export_case_id {
                Some(c) => rusqlite::types::Value::Text(c.clone()),
                None => rusqlite::types::Value::Null,
            }];
            for id in &body.ids {
                vals.push(rusqlite::types::Value::Text(id.clone()));
            }
            let sql = format!("UPDATE export SET export_case_id = ? WHERE id IN ({ph})");
            conn.execute(&sql, rusqlite::params_from_iter(vals))
        })
        .unwrap_or(0);

    if updated == 0 {
        return json_error(StatusCode::NOT_FOUND, "Exports not found");
    }
    json_ok("Exports reassigned.")
}

fn row_to_case(r: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, String>(0)?,
        "name": r.get::<_, String>(1)?,
        "description": r.get::<_, Option<String>>(2)?,
        "created_at": datetime_column(r, 3)?,
        "updated_at": datetime_column(r, 4)?,
    }))
}

fn insert_case(db: &CoreDb, name: &str, description: Option<&str>) -> Result<Value, Response> {
    let id = random_hex(6);
    let now = now_ts();
    db.query(|conn| {
        conn.execute(
            "INSERT INTO exportcase (id, name, description, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)",
            params![id, name, description, local_datetime(now)],
        )
    })
    .map_err(db_error)?;
    Ok(json!({
        "id": id,
        "name": name,
        "description": description,
        "created_at": now,
        "updated_at": now,
    }))
}

/// Every case, newest first.
pub(super) fn cases(db: &CoreDb) -> rusqlite::Result<Vec<Value>> {
    let mut rows = db.query(|conn| {
        conn.prepare("SELECT id, name, description, created_at, updated_at FROM exportcase")?
            .query_map([], row_to_case)?
            .collect::<Result<Vec<_>, _>>()
    })?;
    rows.sort_by(|a, b| {
        let created = |v: &Value| v["created_at"].as_f64().unwrap_or(0.0);
        created(b).total_cmp(&created(a))
    });
    Ok(rows)
}

async fn list_cases(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_authenticated(&headers) {
        return resp;
    }
    let db = match state.db() {
        Ok(d) => d,
        Err(r) => return r,
    };
    cases(&db).map_or_else(db_error, |rows| Json(rows).into_response())
}

#[derive(Deserialize)]
struct CreateCaseBody {
    name: String,
    description: Option<String>,
}

async fn create_case(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(body): Json<CreateCaseBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    if !valid_case_name(&body.name) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid case name");
    }
    state
        .db()
        .and_then(|db| insert_case(&db, &body.name, body.description.as_deref()))
        .map_or_else(|r| r, |case| Json(case).into_response())
}

fn valid_case_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 100
}

fn load_case(db: &CoreDb, case_id: &str) -> Result<Value, Response> {
    db.query(|conn| {
        conn.query_row(
            "SELECT id, name, description, created_at, updated_at FROM exportcase WHERE id = ?1",
            params![case_id],
            row_to_case,
        )
        .optional()
    })
    .map_err(db_error)?
    .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "Export case not found"))
}

async fn get_case(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(case_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_authenticated(&headers) {
        return resp;
    }
    state
        .db()
        .and_then(|db| load_case(&db, &case_id))
        .map_or_else(|r| r, |case| Json(case).into_response())
}

#[derive(Deserialize)]
struct UpdateCaseBody {
    name: Option<String>,
    description: Option<String>,
}

async fn update_case(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(case_id): AxumPath<String>,
    Json(body): Json<UpdateCaseBody>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_role(&headers, &cfg, &["admin"]) {
        return resp;
    }
    if body.name.as_deref().is_some_and(|n| !valid_case_name(n)) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid case name");
    }
    let db = match state.db() {
        Ok(d) => d,
        Err(r) => return r,
    };
    let updated = db.query(|conn| {
        conn.execute(
            "UPDATE exportcase SET name = COALESCE(?1, name),
                 description = COALESCE(?2, description), updated_at = ?3
             WHERE id = ?4",
            params![
                body.name,
                body.description,
                local_datetime(now_ts()),
                case_id
            ],
        )
    });
    match updated {
        Ok(0) => json_error(StatusCode::NOT_FOUND, "Export case not found"),
        Ok(_) => json_ok("Successfully updated export case."),
        Err(e) => db_error(e),
    }
}

#[derive(Deserialize, Default)]
struct DeleteCaseQuery {
    #[serde(default)]
    delete_exports: bool,
}

async fn delete_case(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(case_id): AxumPath<String>,
    Query(q): Query<DeleteCaseQuery>,
) -> Response {
    blocking(move || {
        remove_case(&state, &headers, &case_id, q.delete_exports).unwrap_or_else(|r| r)
    })
    .await
}

fn remove_case(
    state: &ApiState,
    headers: &HeaderMap,
    case_id: &str,
    delete_exports: bool,
) -> Result<Response, Response> {
    let cfg = state.cfg();
    require_role(headers, &cfg, &["admin"])?;
    let db = state.db()?;
    load_case(&db, case_id)?;

    let mut files: Vec<(String, String)> = Vec::new();
    if delete_exports {
        state.exports.cancel_queued_for_case(case_id);
        files = db
            .query(|conn| {
                conn.prepare(
                    "SELECT video_path, thumb_path FROM export
                     WHERE export_case_id = ?1 AND in_progress = 0",
                )?
                .query_map(params![case_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
            })
            .map_err(db_error)?;
        db.query(|conn| {
            conn.execute(
                "DELETE FROM export WHERE export_case_id = ?1 AND in_progress = 0",
                params![case_id],
            )
        })
        .map_err(db_error)?;
    }
    db.query(|conn| {
        conn.execute(
            "UPDATE export SET export_case_id = NULL WHERE export_case_id = ?1",
            params![case_id],
        )?;
        conn.execute("DELETE FROM exportcase WHERE id = ?1", params![case_id])
    })
    .map_err(db_error)?;
    for (video, thumb) in &files {
        remove_export_files(&cfg, &[video, thumb]);
    }
    Ok(json_ok("Successfully deleted export case."))
}

async fn download_case_zip(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(case_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_authenticated(&headers) {
        return resp;
    }
    let (name, entries) = match case_entries(&state, &headers, &case_id) {
        Ok(found) => found,
        Err(resp) => return resp,
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    tokio::task::spawn_blocking(move || {
        let sent = write_zip(&entries, &mut |chunk| {
            tx.blocking_send(Ok(chunk))
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))
        });
        if let Err(e) = sent
            && e.kind() != std::io::ErrorKind::BrokenPipe
        {
            crate::error!("Failed to build export case archive: {e}");
            let _ = tx.blocking_send(Err(e));
        }
    });
    let body = Body::from_stream(futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    }));

    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c))
        .collect();
    let base = if clean.trim().is_empty() {
        case_id.clone()
    } else {
        clean
    };
    let ascii = if base.is_ascii() { &base } else { &case_id };
    let disposition = format!(
        "attachment; filename=\"{ascii}.zip\"; filename*=UTF-8''{}.zip",
        utf8_percent_encode(&base, NON_ALPHANUMERIC)
    );
    let mut resp = Response::new(body);
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        resp.headers_mut().insert(CONTENT_DISPOSITION, value);
    }
    resp
}

fn case_entries(
    state: &ApiState,
    headers: &HeaderMap,
    case_id: &str,
) -> Result<(String, Vec<ZipEntry>), Response> {
    let cfg = state.cfg();
    let allowed = get_allowed_cameras_for_filter(headers, &cfg);
    let db = state.db()?;
    let case = load_case(&db, case_id)?;
    let rows: Vec<(String, PathBuf, f64)> = db
        .query(|conn| {
            conn.prepare(
                "SELECT camera, video_path, date FROM export
                 WHERE export_case_id = ?1 AND in_progress = 0 ORDER BY date ASC",
            )?
            .query_map(params![case_id], |r| {
                Ok((
                    r.get(0)?,
                    PathBuf::from(r.get::<_, String>(1)?),
                    datetime_column(r, 2)?,
                ))
            })?
            .collect()
        })
        .map_err(db_error)?;

    let tz = timezone(&cfg);
    let mut used = HashSet::new();
    let entries: Vec<ZipEntry> = rows
        .into_iter()
        .filter(|(camera, path, _)| allowed.contains(camera) && path.is_file())
        .map(|(_, path, date)| {
            let part =
                |p: Option<&std::ffi::OsStr>| p.unwrap_or_default().to_string_lossy().into_owned();
            let mut name = part(path.file_name());
            let mut counter = 1;
            while !used.insert(name.clone()) {
                name = format!(
                    "{}_{counter}.{}",
                    part(path.file_stem()),
                    part(path.extension())
                );
                counter += 1;
            }
            let modified = jiff::Timestamp::from_second(date as i64)
                .unwrap_or_default()
                .to_zoned_datetime(tz.clone())
                .datetime();
            ZipEntry {
                name,
                path,
                modified,
            }
        })
        .collect();
    if entries.is_empty() {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "No exports available to download.",
        ));
    }
    let name = case["name"].as_str().unwrap_or_default().to_string();
    Ok((name, entries))
}

async fn list_export_jobs(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_authenticated(&headers) {
        return resp;
    }
    let cfg = state.cfg();
    let allowed = get_allowed_cameras_for_filter(&headers, &cfg);
    Json(state.exports.list_active(&allowed)).into_response()
}

async fn get_export_job(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(export_id): AxumPath<String>,
) -> Response {
    if let Err(resp) = require_authenticated(&headers) {
        return resp;
    }
    let Some(job) = state.exports.get_job(&export_id) else {
        return json_error(StatusCode::NOT_FOUND, "Export job not found");
    };
    let cfg = state.cfg();
    if let Err(resp) = require_camera_access(&headers, &cfg, &job.camera) {
        return resp;
    }
    Json(job).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_dates_read_as_text_or_numbers() {
        let now = 1_766_500_000.25;
        let text = local_datetime(now);
        assert!(
            (parse_datetime(&text).unwrap() - now).abs() < 0.001,
            "{text}"
        );
        assert_eq!(parse_datetime("1766500000.5"), Some(1_766_500_000.5));
        assert_eq!(
            parse_datetime("2025-01-01T00:00:00Z"),
            Some(1_735_689_600.0)
        );
        assert_eq!(parse_datetime("never"), None);
    }

    #[test]
    fn only_export_files_are_owned() {
        let cfg = CoreConfig {
            export_dir: "/media/frigate/exports".into(),
            clips_dir: "/media/frigate/clips".into(),
            ..Default::default()
        };
        let owned = |p: &str| is_owned_export_file(&cfg, Path::new(p));
        assert!(owned("/media/frigate/exports/a.mp4"));
        assert!(owned("/media/frigate/clips/export/a.webp"));
        assert!(!owned("/media/frigate/clips/review/thumb-a.webp"));
        assert!(!owned("/media/frigate/recordings/a.mp4"));
        assert!(!owned("/config/frigate.db"));
    }

    #[test]
    fn unfinished_exports_are_settled_at_startup() {
        let root = std::env::temp_dir().join(format!("frigate-export-reap-{}", random_hex(6)));
        let cfg = CoreConfig {
            export_dir: root.join("exports"),
            clips_dir: root.join("clips"),
            ..Default::default()
        };
        let review_thumb = root.join("clips/review/thumb-a.webp");
        std::fs::create_dir_all(cfg.export_dir.join("staging")).unwrap();
        std::fs::create_dir_all(review_thumb.parent().unwrap()).unwrap();
        std::fs::write(&review_thumb, b"x").unwrap();
        std::fs::write(cfg.export_dir.join("good.mp4"), b"x").unwrap();
        std::fs::write(cfg.export_dir.join("empty.mp4"), b"").unwrap();

        let db = CoreDb::open_in_memory().unwrap();
        for id in ["good", "empty"] {
            db.query(|c| {
                c.execute(
                    "INSERT INTO export (id, camera, name, date, video_path, thumb_path, in_progress, export_case_id)
                     VALUES (?1, 'front', ?1, 1, ?2, ?3, 1, 'case')",
                    params![
                        id,
                        cfg.export_dir.join(format!("{id}.mp4")).to_string_lossy(),
                        review_thumb.to_string_lossy()
                    ],
                )
            })
            .unwrap();
        }
        reap_stale_exports(&cfg, &db);
        let rows: Vec<(String, i64, Option<String>)> = db
            .query(|c| {
                c.prepare("SELECT id, in_progress, export_case_id FROM export")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect()
            })
            .unwrap();
        assert_eq!(rows, vec![("good".to_string(), 0, None)]);
        assert!(!cfg.export_dir.join("empty.mp4").exists());
        assert!(!cfg.export_dir.join("staging").exists());
        assert!(review_thumb.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
