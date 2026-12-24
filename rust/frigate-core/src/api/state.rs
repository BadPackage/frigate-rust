use crate::config::SharedConfig;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use frigate_config::{FrigateConfig, ProfileManager};
use serde_json::{Value, json};

use crate::bookkeeping::BookkeepingManager;
use crate::config::{
    CoreConfig, PushSubscription, PushSubscriptionKeys, UserPushInfo, edit_config,
};
use crate::db::CoreDb;
use crate::debug_replay::DebugReplay;
use crate::dispatcher::CoreDispatcher;
use crate::genai::GenAiManager;
use crate::onvif::OnvifController;
use crate::supervision::{SupervisionManager, core_config_from_frigate};

use super::auth::AuthState;
use super::export::ExportJobManager;
use super::motion_search::MotionSearchManager;
use super::notices::NoticeRegistry;

/// Media sync background job state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MediaSyncJob {
    pub id: String,
    pub job_type: String,
    pub status: String,
    pub dry_run: bool,
    pub media_types: Vec<String>,
    pub force: bool,
    pub verbose: bool,
    pub start_time: f64,
    pub end_time: Option<f64>,
    pub results: Option<Value>,
    pub error_message: Option<String>,
}

/// ZMQ REQ client talking to `frigate-detector`'s embeddings responder
/// (`ipc:///tmp/cache/embeddings`).
#[derive(Clone)]
pub struct EmbeddingsZmqClient {
    endpoint: Arc<RwLock<String>>,
    turn: Arc<Mutex<()>>,
}

impl EmbeddingsZmqClient {
    pub fn new(endpoint: String) -> Self {
        Self {
            endpoint: Arc::new(RwLock::new(endpoint)),
            turn: Arc::default(),
        }
    }

    pub fn set_endpoint(&self, endpoint: String) {
        if let Ok(mut guard) = self.endpoint.write() {
            *guard = endpoint;
        }
    }

    pub fn request(&self, topic: &str, data: Value) -> Result<Value, String> {
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        let endpoint = self
            .endpoint
            .read()
            .map(|e| e.clone())
            .unwrap_or_else(|_| "ipc:///tmp/cache/embeddings".to_string());

        (|| {
            let ctx = zmq::Context::new();
            let sock = ctx
                .socket(zmq::REQ)
                .map_err(|e| format!("zmq socket: {e}"))?;
            let _ = sock.set_linger(0);
            let _ = sock.set_rcvtimeo(15_000);
            let _ = sock.set_sndtimeo(5_000);
            sock.connect(&endpoint)
                .map_err(|e| format!("zmq connect {endpoint}: {e}"))?;
            let payload =
                serde_json::to_string(&json!([topic, data])).map_err(|e| e.to_string())?;
            sock.send(&payload, 0)
                .map_err(|e| format!("zmq send: {e}"))?;
            let reply = sock.recv_string(0).map_err(|e| format!("zmq recv: {e}"))?;
            let text = reply.map_err(|_| "non-utf8 embeddings reply".to_string())?;
            serde_json::from_str::<Value>(&text).map_err(|e| format!("json parse: {e}"))
        })()
    }
}

/// Shared state passed to every Axum HTTP handler in `frigate-core`.
#[derive(Clone)]
pub struct ApiState {
    pub config: SharedConfig,
    pub full_config: Arc<RwLock<FrigateConfig>>,
    pub profile_manager: Arc<Mutex<ProfileManager>>,
    pub dispatcher: Arc<CoreDispatcher>,
    pub bookkeeping: Arc<BookkeepingManager>,
    pub auth: Arc<AuthState>,
    pub notices: Arc<NoticeRegistry>,
    pub genai: Arc<GenAiManager>,
    pub onvif: Arc<OnvifController>,
    pub autotracker: Arc<crate::autotrack::AutoTracker>,
    pub embeddings: EmbeddingsZmqClient,
    pub exports: Arc<ExportJobManager>,
    pub motion_search: Arc<MotionSearchManager>,
    pub media_sync_jobs: Arc<Mutex<HashMap<String, MediaSyncJob>>>,
    pub current_media_sync_id: Arc<Mutex<Option<String>>>,
    pub debug_replay: Arc<DebugReplay>,
    pub supervision: Arc<RwLock<Option<Arc<SupervisionManager>>>>,
    pub enforce_default_admin: bool,
}

impl ApiState {
    pub fn new(
        config: SharedConfig,
        dispatcher: Arc<CoreDispatcher>,
        bookkeeping: Arc<BookkeepingManager>,
    ) -> Self {
        let (endpoint, config_dir) = config
            .read()
            .map(|c| (c.embeddings_endpoint.clone(), c.config_dir.clone()))
            .unwrap_or_else(|_| {
                (
                    "ipc:///tmp/cache/embeddings".to_string(),
                    std::path::PathBuf::from("/config"),
                )
            });
        let full_cfg = FrigateConfig::default();
        let profile_manager = Arc::new(Mutex::new(ProfileManager::new(&config_dir, &full_cfg)));
        let auth = Arc::new(AuthState::new(config.clone()));
        let notices = Arc::new(NoticeRegistry::new(bookkeeping.clone()));
        let genai = GenAiManager::new(BTreeMap::new());
        let onvif = OnvifController::new(BTreeMap::new());
        let full_config = Arc::new(RwLock::new(full_cfg));
        let exports = Arc::new(ExportJobManager::new(
            config.clone(),
            full_config.clone(),
            bookkeeping.clone(),
            dispatcher.clone(),
        ));
        let motion_search = Arc::new(MotionSearchManager::new(
            config.clone(),
            bookkeeping.clone(),
            dispatcher.clone(),
        ));

        Self {
            config,
            full_config,
            profile_manager,
            dispatcher,
            bookkeeping,
            auth,
            notices,
            genai,
            onvif,
            autotracker: Default::default(),
            embeddings: EmbeddingsZmqClient::new(endpoint),
            exports,
            motion_search,
            media_sync_jobs: Arc::new(Mutex::new(HashMap::new())),
            current_media_sync_id: Arc::new(Mutex::new(None)),
            debug_replay: Default::default(),
            supervision: Arc::new(RwLock::new(None)),
            enforce_default_admin: true,
        }
    }

    /// Attach the running `SupervisionManager` so live toggles and in-memory
    /// config updates propagate to `frigate-stream` and `frigate-detector`.
    pub fn set_supervision(&self, sup: Arc<SupervisionManager>) {
        if let Ok(mut guard) = self.supervision.write() {
            *guard = Some(sup);
        }
    }

    /// Reload all WebPush user notification tokens from SQLite into `CoreConfig`.
    pub fn reload_notification_users(&self) {
        let Some(db) = self.bookkeeping.db() else {
            return;
        };
        let loaded = db
            .query(|conn| {
                let mut stmt =
                    conn.prepare(r#"SELECT username, role, notification_tokens FROM "user""#)?;
                let rows = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?;
                let mut map: HashMap<String, UserPushInfo> = HashMap::new();
                for row in rows.flatten() {
                    let (username, role, raw_tokens) = row;
                    let tokens_val: Vec<Value> = raw_tokens
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_default();
                    let parsed_subs: Vec<PushSubscription> = tokens_val
                        .iter()
                        .filter_map(|v| {
                            let ep = v.get("endpoint")?.as_str()?.to_string();
                            let keys = v.get("keys")?;
                            let p256dh = keys.get("p256dh")?.as_str()?.to_string();
                            let auth = keys.get("auth")?.as_str()?.to_string();
                            Some(PushSubscription {
                                endpoint: ep,
                                keys: PushSubscriptionKeys { p256dh, auth },
                            })
                        })
                        .collect();
                    if !parsed_subs.is_empty() {
                        map.insert(
                            username,
                            UserPushInfo {
                                role,
                                tokens: parsed_subs,
                            },
                        );
                    }
                }
                Ok(map)
            })
            .unwrap_or_default();

        edit_config(&self.config, |c| c.notifications.users = loaded);
    }

    /// Apply a live MQTT/WS camera command onto `full_config` and push the
    /// updated camera settings to `frigate-stream` and `frigate-detector`.
    pub fn apply_camera_runtime_command(&self, cam_name: &str, key: &str, val: &Value) {
        let updated_full = {
            let Ok(mut fc) = self.full_config.write() else {
                return;
            };
            let Some(cam) = fc.cameras.get_mut(cam_name) else {
                return;
            };
            if let Some((sub_cmd, target)) = key.split_once('/') {
                let on = val.as_bool().unwrap_or(false);
                match sub_cmd {
                    "zone" => {
                        if let Some(z) = cam.zones.get_mut(target) {
                            z.enabled = on;
                        }
                    }
                    "motion_mask" => {
                        if let Some(m) = cam.motion.mask.get_mut(target) {
                            m.enabled = on;
                        }
                    }
                    "object_mask" => {
                        if let Some(m) = cam.objects.mask.get_mut(target) {
                            m.enabled = on;
                        }
                    }
                    _ => {}
                }
            } else {
                match key {
                    "enabled" => cam.enabled = val.as_bool().unwrap_or(cam.enabled),
                    "detect" => {
                        cam.detect.enabled = val.as_bool().unwrap_or(cam.detect.enabled);
                        cam.motion.enabled |= cam.detect.enabled;
                    }
                    "snapshots" => {
                        cam.snapshots.enabled = val.as_bool().unwrap_or(cam.snapshots.enabled)
                    }
                    "recordings" => {
                        cam.record.enabled = val.as_bool().unwrap_or(cam.record.enabled)
                    }
                    "audio" => cam.audio.enabled = val.as_bool().unwrap_or(cam.audio.enabled),
                    "audio_transcription" => {
                        cam.audio_transcription.live_enabled = val
                            .as_bool()
                            .unwrap_or(cam.audio_transcription.live_enabled);
                    }
                    "motion" => cam.motion.enabled = val.as_bool().unwrap_or(cam.motion.enabled),
                    "improve_contrast" => {
                        cam.motion.improve_contrast =
                            val.as_bool().unwrap_or(cam.motion.improve_contrast)
                    }
                    "motion_threshold" => {
                        if let Some(n) = val.as_i64() {
                            cam.motion.threshold = n;
                        }
                    }
                    "motion_contour_area" => {
                        if let Some(n) = val.as_i64() {
                            cam.motion.contour_area = n;
                        }
                    }
                    "birdseye" => {
                        cam.birdseye.enabled = val.as_bool().unwrap_or(cam.birdseye.enabled)
                    }
                    "birdseye_modes" => {
                        if let Some(s) = val.as_str() {
                            cam.birdseye.modes = s
                                .split(',')
                                .map(str::trim)
                                .filter(|m| !m.is_empty())
                                .map(String::from)
                                .collect();
                        }
                    }
                    "notifications" => {
                        cam.notifications.enabled =
                            val.as_bool().unwrap_or(cam.notifications.enabled)
                    }
                    "ptz_autotracker" => {
                        cam.onvif.autotracking.enabled =
                            val.as_bool().unwrap_or(cam.onvif.autotracking.enabled)
                    }
                    "review_alerts" => {
                        cam.review.alerts.enabled =
                            val.as_bool().unwrap_or(cam.review.alerts.enabled)
                    }
                    "review_detections" => {
                        cam.review.detections.enabled =
                            val.as_bool().unwrap_or(cam.review.detections.enabled)
                    }
                    "object_descriptions" => {
                        cam.objects.genai.enabled =
                            val.as_bool().unwrap_or(cam.objects.genai.enabled)
                    }
                    "review_descriptions" => {
                        cam.review.genai.enabled = val.as_bool().unwrap_or(cam.review.genai.enabled)
                    }
                    _ => {}
                }
            }
            fc.clone()
        };

        let json = serde_json::to_value(&updated_full).ok();
        edit_config(&self.config, |c| c.full_config_json = json);
        if let Ok(guard) = self.supervision.read()
            && let Some(ref sup) = *guard
        {
            let core = self.cfg();
            let db = self.bookkeeping.db();
            sup.sync_camera(cam_name, &updated_full, &core, db.as_ref(), false);
        }
    }

    /// The configuration as saved, without the active profile or live toggles.
    pub fn base_config(&self) -> FrigateConfig {
        let full = self
            .full_config
            .read()
            .map(|c| c.clone())
            .unwrap_or_default();
        match self.profile_manager.lock() {
            Ok(pm) => pm.base_config(&full),
            Err(_) => full,
        }
    }

    /// Store what a camera calibration measured, in the config file and in memory.
    pub fn save_movement_weights(&self, camera: &str, weights: Vec<String>) -> Result<(), String> {
        let mut base = self.base_config();
        let Ok(mut full) = self.full_config.write() else {
            return Err("config lock poisoned".to_string());
        };
        for config in [&mut base, &mut *full] {
            if let Some(cam) = config.cameras.get_mut(camera) {
                cam.onvif.autotracking.movement_weights = weights.clone();
            }
        }
        drop(full);
        if let Ok(mut pm) = self.profile_manager.lock() {
            pm.snapshot_base(&base);
        }
        let key = frigate_config::yaml_edit::escape_key_segment(camera);
        let update = (
            format!("cameras.{key}.onvif.autotracking.movement_weights"),
            Value::String(weights.join(", ")),
        );
        let file = frigate_config::types::find_config_file(&self.cfg().config_dir);
        frigate_config::yaml_edit::update_config_file(&file, &[], &BTreeMap::from([update]))
            .map(|_| ())
    }

    /// Switch to a profile, or to none. Live toggles belong to the settings
    /// below them, so they are dropped.
    pub fn activate_profile(&self, name: Option<&str>) -> Result<Option<String>, String> {
        let base = self.base_config();
        let mut effective = base.clone();
        self.profile_manager
            .lock()
            .map_err(|_| "profile lock poisoned".to_string())?
            .activate(&mut effective, name)?;
        self.dispatcher.runtime_state.read().unwrap().clear_all();
        self.swap_frigate_config(base);
        Ok(effective.active_profile)
    }

    /// Propagate a freshly parsed configuration to the running services, with
    /// the active profile and the live camera toggles applied on top.
    pub fn swap_frigate_config(&self, base: FrigateConfig) {
        let config_dir = self.cfg().config_dir.clone();
        let mut new_cfg = base.clone();
        if !base.safe_mode
            && let Ok(mut pm) = self.profile_manager.lock()
        {
            pm.snapshot_base(&base);
            pm.restore_persisted(&mut new_cfg);
        }
        self.debug_replay.add_camera(&mut new_cfg);
        let mut new_core = core_config_from_frigate(&new_cfg, &config_dir);
        if new_cfg.active_profile.is_some() {
            crate::supervision::copy_config_flags(
                &core_config_from_frigate(&base, &config_dir),
                &mut new_core,
            );
        }
        let toggles =
            crate::runtime_state::RuntimeStatePersistence::new(new_core.runtime_state_path.clone())
                .load();
        if !base.safe_mode && !toggles.is_empty() {
            crate::supervision::apply_runtime_state_to_configs(
                &mut new_cfg,
                &mut new_core,
                &toggles,
            );
        }

        let onvif_map: BTreeMap<_, _> = new_cfg
            .cameras
            .iter()
            .map(|(k, c)| (k.clone(), c.onvif.clone()))
            .collect();
        self.genai.update_providers(new_cfg.genai.clone());
        self.onvif.update_configs(onvif_map);
        let old_cfg = self
            .full_config
            .write()
            .map(|mut fc| std::mem::replace(&mut *fc, new_cfg.clone()))
            .unwrap_or_default();
        self.dispatcher.update_config(new_core);
        self.reload_notification_users();
        self.on_config_updated();

        if let Ok(guard) = self.supervision.read()
            && let Some(ref sup) = *guard
        {
            let core = self.cfg();
            let db = self.bookkeeping.db();
            sup.sync_config(&old_cfg, &new_cfg, &core, db.as_ref());
        }
    }

    /// Initialize auth (admin user, JWT secret, session map) and WebPush tokens
    /// after DB init.
    pub fn on_db_ready(&self) {
        if let Some(db) = self.bookkeeping.db() {
            self.auth.init_with_db(&db);
        }
        self.reload_notification_users();
    }

    /// Refresh derived API state after `CoreConfig` changes.
    pub fn on_config_updated(&self) {
        if let Ok(cfg) = self.config.read() {
            self.embeddings
                .set_endpoint(cfg.embeddings_endpoint.clone());
            self.auth.configure(&cfg);
        }
        if let Some(db) = self.bookkeeping.db() {
            self.auth.refresh_all_sessions(&db);
        }
    }

    pub fn db(&self) -> Result<CoreDb, Response> {
        self.bookkeeping.db().ok_or_else(|| {
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Database is not initialized",
            )
        })
    }

    pub fn cfg(&self) -> Arc<CoreConfig> {
        self.config.read().map(|c| c.clone()).unwrap_or_default()
    }
}

/// For features the Rust runtime does not have yet.
pub fn unavailable(feature: &str) -> Response {
    json_error(
        StatusCode::NOT_IMPLEMENTED,
        format!("{feature} is not available in this version."),
    )
}

pub fn now_ts() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn json_ok(message: impl Into<String>) -> Response {
    (
        StatusCode::OK,
        Json(json!({ "success": true, "message": message.into() })),
    )
        .into_response()
}

pub fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "success": false, "message": message.into() })),
    )
        .into_response()
}

pub fn http_detail(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}
