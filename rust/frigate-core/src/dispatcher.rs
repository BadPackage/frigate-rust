use crate::config::{SharedConfig, edit_config};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use base64::Engine as _;
use serde_json::{Map, Value, json};

use crate::config::CoreConfig;
use crate::mqtt::MqttHandle;
use crate::runtime_state::RuntimeStatePersistence;
use crate::webpush::WebPushHandle;
use crate::ws::WsHub;

pub const CAMERA_SET_COMMANDS: &[&str] = &[
    "audio",
    "audio_transcription",
    "detect",
    "enabled",
    "improve_contrast",
    "ptz_autotracker",
    "motion",
    "motion_contour_area",
    "motion_threshold",
    "notifications",
    "recordings",
    "snapshots",
    "birdseye",
    "birdseye_modes",
    "review_alerts",
    "review_detections",
    "object_descriptions",
    "review_descriptions",
];

pub const SUB_COMMAND_TOPICS: &[&str] = &["motion_mask", "object_mask", "zone"];
pub const GLOBAL_SET_COMMANDS: &[&str] = &["notifications", "profile"];
pub const BARE_COMMANDS: &[&str] = &["onConnect", "restart"];

pub type PtzCommandHandler = Arc<dyn Fn(String, String) + Send + Sync>;
pub type ProfileCommandHandler = Arc<dyn Fn(Option<String>) + Send + Sync>;
pub type ExpirePushTokenHandler = Arc<dyn Fn(String, String) + Send + Sync>;
/// Callback invoked whenever a runtime camera setting, toggle, numeric value,
/// or zone/mask state changes via MQTT or WebSocket: `(camera_name, key, value)`.
pub type CameraRuntimeCommandHandler = Arc<dyn Fn(String, String, Value) + Send + Sync>;

#[derive(Default)]
pub struct CachedSnapshots {
    pub camera_activity: Map<String, Value>,
    pub audio_detections: Map<String, Value>,
    pub model_state: Map<String, Value>,
    pub job_state: Map<String, Value>,
    pub embeddings_reindex: Map<String, Value>,
    pub birdseye_layout: Map<String, Value>,
    pub notices: Vec<Value>,
    pub audio_transcription_state: String,
}

/// Publishes on the detection bus. An XPUB socket can tell when the first
/// subscriptions have arrived; anything sent before that is lost.
struct BusPublisher {
    socket: zmq::Socket,
    subscribed: bool,
}

impl BusPublisher {
    const HANDSHAKE_MS: i64 = 1000;

    fn connect(endpoint: &str) -> Result<Self, zmq::Error> {
        let socket = zmq::Context::new().socket(zmq::XPUB)?;
        socket.set_linger(0)?;
        socket.connect(endpoint)?;
        Ok(Self {
            socket,
            subscribed: false,
        })
    }

    fn send(&mut self, message: &str) {
        if !self.subscribed {
            self.subscribed = self
                .socket
                .poll(zmq::POLLIN, Self::HANDSHAKE_MS)
                .is_ok_and(|n| n > 0);
            // the proxy forwards the other subscriptions right behind the first
            while self.socket.poll(zmq::POLLIN, 20).is_ok_and(|n| n > 0) {
                let _ = self.socket.recv_bytes(zmq::DONTWAIT);
            }
        }
        while self.socket.recv_bytes(zmq::DONTWAIT).is_ok() {}
        if let Err(e) = self.socket.send(message, 0) {
            crate::warning!("Detection bus publish failed: {e}");
        }
    }
}

const BIRDSEYE_MODES: [&str; 5] = [
    "continuous",
    "motion",
    "all_objects",
    "alerts",
    "detections",
];

/// The MQTT form of a camera's Birdseye modes.
pub fn birdseye_modes_payload(modes: &[String]) -> String {
    let active: Vec<String> = BIRDSEYE_MODES
        .iter()
        .filter(|m| modes.iter().any(|a| a.eq_ignore_ascii_case(m)))
        .map(|m| m.to_ascii_uppercase())
        .collect();
    if active.is_empty() {
        NO_BIRDSEYE_MODES.to_string()
    } else {
        active.join(",")
    }
}

fn parse_birdseye_modes(payload: &str) -> Option<Vec<String>> {
    if payload.trim().eq_ignore_ascii_case(NO_BIRDSEYE_MODES) {
        return Some(Vec::new());
    }
    payload
        .split(',')
        .map(|m| {
            let mode = m.trim().to_ascii_lowercase();
            BIRDSEYE_MODES.contains(&mode.as_str()).then_some(mode)
        })
        .collect()
}

const NO_BIRDSEYE_MODES: &str = "NONE";

pub struct CoreDispatcher {
    pub config: SharedConfig,
    pub ws: Arc<WsHub>,
    pub mqtt: RwLock<Option<MqttHandle>>,
    pub webpush: RwLock<Option<Arc<WebPushHandle>>>,
    pub runtime_state: RwLock<RuntimeStatePersistence>,
    pub snapshots: RwLock<CachedSnapshots>,
    ptz_handler: RwLock<Option<PtzCommandHandler>>,
    profile_handler: RwLock<Option<ProfileCommandHandler>>,
    expire_push_handler: RwLock<Option<ExpirePushTokenHandler>>,
    camera_command_handler: RwLock<Option<CameraRuntimeCommandHandler>>,
    bus: std::sync::Mutex<Option<BusPublisher>>,
    pub audio_activity: std::sync::Mutex<crate::audio_activity::AudioActivity>,
}

impl CoreDispatcher {
    pub fn new(config: SharedConfig) -> Arc<Self> {
        let rt_path = config.read().unwrap().runtime_state_path.clone();
        let ws = WsHub::new(config.clone());
        let snaps = CachedSnapshots {
            audio_transcription_state: "idle".to_string(),
            ..Default::default()
        };

        Arc::new(Self {
            config,
            ws,
            mqtt: RwLock::new(None),
            webpush: RwLock::new(None),
            runtime_state: RwLock::new(RuntimeStatePersistence::new(rt_path)),
            snapshots: RwLock::new(snaps),
            ptz_handler: RwLock::new(None),
            profile_handler: RwLock::new(None),
            expire_push_handler: RwLock::new(None),
            camera_command_handler: RwLock::new(None),
            bus: std::sync::Mutex::new(None),
            audio_activity: std::sync::Mutex::new(Default::default()),
        })
    }

    pub fn update_model_state(&self, model: &str, state: &str) {
        let snapshot = {
            let mut snaps = self.snapshots.write().unwrap();
            snaps
                .model_state
                .insert(model.to_string(), Value::String(state.to_string()));
            Value::Object(snaps.model_state.clone()).to_string()
        };
        self.publish("model_state", Value::String(snapshot), false, false, false);
    }

    /// Publish `topic payload` on the detection bus.
    pub fn publish_bus(&self, topic: &str, payload: Value) {
        let Ok(mut guard) = self.bus.lock() else {
            return;
        };
        if guard.is_none() {
            let endpoint = self.config.read().unwrap().ipc.proxy_pub.clone();
            match BusPublisher::connect(&endpoint) {
                Ok(bus) => *guard = Some(bus),
                Err(e) => {
                    crate::warning!("Detection bus connect {endpoint} failed: {e}");
                    return;
                }
            }
        }
        if let Some(bus) = guard.as_mut() {
            bus.send(&format!("{topic} {payload}"));
        }
    }

    pub fn set_ptz_handler(&self, cb: PtzCommandHandler) {
        *self.ptz_handler.write().unwrap() = Some(cb);
    }

    pub fn set_profile_handler(&self, cb: ProfileCommandHandler) {
        *self.profile_handler.write().unwrap() = Some(cb);
    }

    pub fn set_expire_push_handler(&self, cb: ExpirePushTokenHandler) {
        *self.expire_push_handler.write().unwrap() = Some(cb);
    }

    pub fn set_camera_command_handler(&self, cb: CameraRuntimeCommandHandler) {
        *self.camera_command_handler.write().unwrap() = Some(cb);
    }

    pub fn start_transports(self: &Arc<Self>) {
        let disp_ws = self.clone();
        self.ws.set_inbound(Arc::new(move |topic, payload| {
            disp_ws.receive_inbound(&topic, payload);
        }));

        let disp_wp_pub = self.clone();
        let disp_wp_exp = self.clone();
        let wp = WebPushHandle::spawn(
            self.config.clone(),
            Arc::new(move |topic, payload, retain| {
                disp_wp_pub.publish(&topic, payload, retain, false, false);
            }),
            Arc::new(move |user, endpoint| {
                let handler = disp_wp_exp.expire_push_handler.read().unwrap().clone();
                if let Some(cb) = handler {
                    cb(user, endpoint);
                }
            }),
        );
        *self.webpush.write().unwrap() = Some(wp);

        let cfg_cmd = self.config.clone();
        let disp_msg = self.clone();
        let disp_sub = self.clone();
        let mqtt = MqttHandle::spawn(
            self.config.clone(),
            Arc::new(move |topic| {
                let cfg = cfg_cmd.read().unwrap();
                is_command_topic(topic, &cfg)
            }),
            Arc::new(move |topic, payload| {
                disp_msg.receive_inbound(&topic, Value::String(payload));
            }),
            Arc::new(move || {
                disp_sub.publish_runtime_snapshot(true);
            }),
        );
        *self.mqtt.write().unwrap() = Some(mqtt);
    }

    pub async fn shutdown(&self) {
        let handle = self.mqtt.read().unwrap().clone();
        if let Some(m) = handle {
            m.shutdown().await;
        }
    }

    pub fn update_config(&self, new_cfg: CoreConfig) {
        let rt_path = new_cfg.runtime_state_path.clone();
        *self.config.write().unwrap() = Arc::new(new_cfg);
        *self.runtime_state.write().unwrap() = RuntimeStatePersistence::new(rt_path);
    }

    fn cache_snapshot_from_publish(&self, topic: &str, payload: &Value) {
        let parse_val = || -> Option<Value> {
            match payload {
                Value::String(s) => serde_json::from_str::<Value>(s).ok(),
                other => Some(other.clone()),
            }
        };

        match topic {
            "model_state" => {
                if let Some(Value::Object(m)) = parse_val() {
                    self.snapshots.write().unwrap().model_state = m;
                }
            }
            "job_state" => {
                if let Some(Value::Object(m)) = parse_val() {
                    self.snapshots.write().unwrap().job_state = m;
                }
            }
            "embeddings_reindex_progress" => {
                if let Some(Value::Object(m)) = parse_val() {
                    self.snapshots.write().unwrap().embeddings_reindex = m;
                }
            }
            "birdseye_layout" => {
                if let Some(Value::Object(m)) = parse_val() {
                    self.snapshots.write().unwrap().birdseye_layout = m;
                }
            }
            "notices" => {
                if let Some(Value::Array(a)) = parse_val() {
                    self.snapshots.write().unwrap().notices = a;
                }
            }
            "audio_detections" => {
                if let Some(Value::Object(m)) = parse_val() {
                    self.snapshots.write().unwrap().audio_detections = m;
                }
            }
            "audio_transcription_state" => {
                if let Some(Value::String(s)) = parse_val() {
                    self.snapshots.write().unwrap().audio_transcription_state = s;
                }
            }
            "profile/state" => {
                if let Some(s) = payload.as_str() {
                    Arc::make_mut(&mut self.config.write().unwrap()).active_profile =
                        if s.is_empty() || s == "none" {
                            None
                        } else {
                            Some(s.to_string())
                        };
                }
            }
            _ => {}
        }
    }

    pub fn update_job_state(&self, payload: Value) {
        let Some(job_type) = payload.get("job_type").and_then(Value::as_str) else {
            return;
        };
        let all = {
            let mut snaps = self.snapshots.write().unwrap();
            snaps
                .job_state
                .insert(job_type.to_string(), payload.clone());
            Value::Object(snaps.job_state.clone()).to_string()
        };
        self.publish("job_state", Value::String(all), false, false, false);
    }

    /// Publish to WebSocket, MQTT (unless `local_only`), and WebPush.
    pub fn publish(
        &self,
        topic: &str,
        payload: Value,
        retain: bool,
        binary: bool,
        local_only: bool,
    ) {
        if !binary {
            self.cache_snapshot_from_publish(topic, &payload);
        }

        // WebSocket clients skip binary payloads such as JPEG snapshots.
        if !binary {
            self.ws.publish(topic, &payload);
        }

        if !local_only && let Some(mqtt) = self.mqtt.read().unwrap().clone() {
            let bytes = if binary {
                payload
                    .as_str()
                    .and_then(|s| base64::engine::general_purpose::STANDARD.decode(s).ok())
                    .unwrap_or_default()
            } else {
                match &payload {
                    Value::String(s) => s.as_bytes().to_vec(),
                    Value::Null => Vec::new(),
                    other => other.to_string().into_bytes(),
                }
            };
            mqtt.publish(topic, bytes, retain);
        }

        if !binary && let Some(wp) = self.webpush.read().unwrap().clone() {
            wp.handle_topic(topic, &payload);
        }
    }

    pub fn build_camera_activity_snapshot(&self) -> (Value, Value) {
        let cfg = self.config.read().unwrap();
        let snaps = self.snapshots.read().unwrap();
        let wp = self.webpush.read().unwrap().clone();

        let mut camera_status = Map::new();
        for (cam_name, cam_cfg) in &cfg.cameras {
            let mut entry = snaps
                .camera_activity
                .get(cam_name)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();

            let suspended = wp
                .as_ref()
                .map(|w| w.suspended_until(cam_name))
                .unwrap_or(0);

            entry.insert(
                "config".to_string(),
                json!({
                    "detect": cam_cfg.detect_enabled,
                    "enabled": cam_cfg.enabled,
                    "snapshots": cam_cfg.snapshots_enabled,
                    "record": cam_cfg.record.enabled,
                    "audio": cam_cfg.audio.enabled,
                    "audio_transcription": cam_cfg.audio_transcription.enabled,
                    "notifications": cam_cfg.notifications.enabled,
                    "notifications_suspended": suspended,
                    "autotracking": cam_cfg.ptz_autotracker.enabled,
                    "alerts": cam_cfg.review_alerts.enabled,
                    "detections": cam_cfg.review_detections.enabled,
                    "object_descriptions": cam_cfg.object_descriptions.enabled,
                    "review_descriptions": cam_cfg.review_descriptions.enabled,
                }),
            );
            camera_status.insert(cam_name.clone(), Value::Object(entry));
        }

        let audio_det = Value::Object(snaps.audio_detections.clone());
        (Value::Object(camera_status), audio_det)
    }

    pub fn publish_runtime_snapshot(&self, mqtt_only: bool) {
        let (camera_status, audio_det) = self.build_camera_activity_snapshot();
        let (model_state, reindex, birdseye, notices, profile) = {
            let snaps = self.snapshots.read().unwrap();
            let cfg = self.config.read().unwrap();
            (
                Value::Object(snaps.model_state.clone()).to_string(),
                Value::Object(snaps.embeddings_reindex.clone()).to_string(),
                Value::Object(snaps.birdseye_layout.clone()).to_string(),
                Value::Array(snaps.notices.clone()).to_string(),
                cfg.active_profile
                    .clone()
                    .unwrap_or_else(|| "none".to_string()),
            )
        };

        let send = |topic: &str, val: String, retain: bool, local_only: bool| {
            if mqtt_only {
                if !local_only && let Some(mqtt) = self.mqtt.read().unwrap().clone() {
                    mqtt.publish(topic, val.into_bytes(), retain);
                }
            } else {
                self.publish(topic, Value::String(val), retain, false, local_only);
            }
        };

        send("camera_activity", camera_status.to_string(), false, false);
        send("model_state", model_state, false, false);
        send("embeddings_reindex_progress", reindex, false, false);
        send("birdseye_layout", birdseye, false, false);
        send("notices", notices, false, true);
        send("audio_detections", audio_det.to_string(), false, false);
        send("profile/state", profile, true, false);
    }

    /// Handle an inbound command from MQTT or WebSocket.
    pub fn receive_inbound(&self, topic: &str, payload: Value) {
        match topic {
            "onConnect" => {
                self.publish_runtime_snapshot(false);
                return;
            }
            "modelState" => {
                let s =
                    Value::Object(self.snapshots.read().unwrap().model_state.clone()).to_string();
                self.publish("model_state", Value::String(s), false, false, false);
                return;
            }
            "jobState" => {
                let s = Value::Object(self.snapshots.read().unwrap().job_state.clone()).to_string();
                self.publish("job_state", Value::String(s), false, false, false);
                return;
            }
            "audioTranscriptionState" => {
                let s = self
                    .snapshots
                    .read()
                    .unwrap()
                    .audio_transcription_state
                    .clone();
                self.publish(
                    "audio_transcription_state",
                    Value::String(Value::String(s).to_string()),
                    false,
                    false,
                    false,
                );
                return;
            }
            "embeddingsReindexProgress" => {
                let s = Value::Object(self.snapshots.read().unwrap().embeddings_reindex.clone())
                    .to_string();
                self.publish(
                    "embeddings_reindex_progress",
                    Value::String(s),
                    false,
                    false,
                    false,
                );
                return;
            }
            "birdseyeLayout" => {
                let s = Value::Object(self.snapshots.read().unwrap().birdseye_layout.clone())
                    .to_string();
                self.publish("birdseye_layout", Value::String(s), false, false, false);
                return;
            }
            "notification_test" => {
                self.publish(
                    "notification_test",
                    Value::String("Test notification".to_string()),
                    false,
                    false,
                    false,
                );
                return;
            }
            _ => {}
        }

        let parts: Vec<&str> = topic.split('/').collect();
        if parts.len() == 3 && parts[1] == "notifications" && parts[2] == "suspend" {
            let cam = parts[0];
            let minutes = payload
                .as_i64()
                .or_else(|| payload.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                .unwrap_or(0);
            let enabled = self
                .config
                .read()
                .unwrap()
                .cameras
                .get(cam)
                .is_some_and(|c| c.notifications.enabled);
            if enabled && let Some(wp) = self.webpush.read().unwrap().clone() {
                let state_str = if minutes != 0 {
                    wp.suspend_notifications(cam, minutes).to_string()
                } else {
                    wp.unsuspend_notifications(cam);
                    "0".to_string()
                };
                self.publish(
                    &format!("{cam}/notifications/suspended"),
                    Value::String(state_str),
                    true,
                    false,
                    false,
                );
            }
            return;
        }

        if parts.len() == 2
            && parts[1] == "ptz"
            && let Some(cmd) = payload.as_str()
            && let Some(cb) = self.ptz_handler.read().unwrap().clone()
        {
            cb(parts[0].to_string(), cmd.to_string());
            return;
        }

        if topic == "profile/set"
            && let Some(cb) = self.profile_handler.read().unwrap().clone()
        {
            let name = payload
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                .map(String::from);
            cb(name);
            return;
        }

        if topic == "notifications/set"
            && let Some(val_str) = payload.as_str()
        {
            let Some(on) = parse_on_off_payload(&payload) else {
                crate::warning!("Received unsupported value for {topic}: {val_str}");
                return;
            };
            edit_config(&self.config, |c| c.notifications.enabled = on);
            let state = if on { "ON" } else { "OFF" };
            self.publish(
                "notifications/state",
                Value::String(state.to_string()),
                true,
                false,
                false,
            );
            return;
        }

        // Handle `restart` (SIGTERM requests a clean container restart)
        if topic == "restart" {
            crate::info!("Received restart command; sending SIGTERM to self");
            #[cfg(unix)]
            unsafe {
                libc::kill(libc::getpid(), libc::SIGTERM);
            }
            return;
        }

        // Handle 4-part camera sub-commands: `<camera>/<zone|motion_mask|object_mask>/<name>/set`
        if parts.len() == 4 && parts[3] == "set" && SUB_COMMAND_TOPICS.contains(&parts[1]) {
            let cam_name = parts[0];
            let sub_cmd = parts[1];
            let target_name = parts[2];
            let Some(on) = parse_on_off_payload(&payload) else {
                crate::warning!("Received unsupported value for {topic}: {payload}");
                return;
            };
            let updated = if let Some(cam) = Arc::make_mut(&mut self.config.write().unwrap())
                .cameras
                .get_mut(cam_name)
            {
                let map = match sub_cmd {
                    "zone" => &mut cam.zones,
                    "motion_mask" => &mut cam.motion_masks,
                    "object_mask" => &mut cam.object_masks,
                    _ => return,
                };
                if let Some(entry) = map.get_mut(target_name) {
                    entry.enabled = on;
                    true
                } else {
                    false
                }
            } else {
                false
            };

            if updated {
                if let Some(cb) = self.camera_command_handler.read().unwrap().clone() {
                    cb(
                        cam_name.to_string(),
                        format!("{sub_cmd}/{target_name}"),
                        Value::Bool(on),
                    );
                }
                let state = if on { "ON" } else { "OFF" };
                self.publish(
                    &format!("{cam_name}/{sub_cmd}/{target_name}/state"),
                    Value::String(state.to_string()),
                    true,
                    false,
                    false,
                );
            }
            return;
        }

        // Persist tracked camera toggles and apply all camera commands to live CoreConfig
        // and downstream stream/detector pipelines.
        if parts.len() == 3 && parts[2] == "set" && CAMERA_SET_COMMANDS.contains(&parts[1]) {
            let cam_name = parts[0];
            let cmd = parts[1];

            if matches!(cmd, "motion_threshold" | "motion_contour_area") {
                let Some(num) = parse_i64_payload(&payload) else {
                    crate::warning!("Invalid numeric payload for {topic}: {payload}");
                    return;
                };
                let valid = if cmd == "motion_threshold" {
                    (1..=255).contains(&num)
                } else {
                    num >= 0
                };
                if !valid {
                    crate::warning!("Out-of-range value {num} for {topic}");
                    return;
                }
                let applied = if let Some(cam) = Arc::make_mut(&mut self.config.write().unwrap())
                    .cameras
                    .get_mut(cam_name)
                {
                    if cmd == "motion_threshold" {
                        cam.motion_threshold = num;
                    } else {
                        cam.motion_contour_area = num;
                    }
                    true
                } else {
                    false
                };
                if applied {
                    if let Some(cb) = self.camera_command_handler.read().unwrap().clone() {
                        cb(cam_name.to_string(), cmd.to_string(), json!(num));
                    }
                    self.publish(
                        &format!("{cam_name}/{cmd}/state"),
                        Value::String(num.to_string()),
                        true,
                        false,
                        false,
                    );
                }
                return;
            }

            if cmd == "birdseye_modes" {
                let Some(modes) = payload.as_str().and_then(parse_birdseye_modes) else {
                    crate::warning!("Invalid birdseye_modes command: {payload}");
                    return;
                };
                let state = birdseye_modes_payload(&modes);
                match Arc::make_mut(&mut self.config.write().unwrap())
                    .cameras
                    .get_mut(cam_name)
                {
                    Some(cam) if cam.birdseye_enabled => cam.birdseye_mode = state.clone(),
                    _ => return,
                }
                if let Some(cb) = self.camera_command_handler.read().unwrap().clone() {
                    cb(
                        cam_name.to_string(),
                        cmd.to_string(),
                        Value::String(modes.join(",")),
                    );
                }
                self.publish(
                    &format!("{cam_name}/{cmd}/state"),
                    Value::String(state),
                    true,
                    false,
                    false,
                );
                return;
            }

            let Some(on) = parse_on_off_payload(&payload) else {
                crate::warning!("Received unsupported value for {topic}: {payload}");
                return;
            };
            let mut motion_follows = false;
            {
                let cfg = self.config.read().unwrap();
                let Some(cam) = cfg.cameras.get(cam_name) else {
                    return;
                };
                let allowed = match cmd {
                    "enabled" => cam.enabled_in_config,
                    "recordings" => cam.record.enabled_in_config,
                    "audio" => cam.audio.enabled_in_config,
                    "audio_transcription" => cam.audio_transcription.enabled_in_config,
                    "notifications" => cam.notifications.enabled_in_config,
                    "ptz_autotracker" => cam.ptz_autotracker.enabled_in_config,
                    "review_alerts" => cam.review_alerts.enabled_in_config,
                    "review_detections" => cam.review_detections.enabled_in_config,
                    "object_descriptions" => cam.object_descriptions.enabled_in_config,
                    "review_descriptions" => cam.review_descriptions.enabled_in_config,
                    _ => true,
                };
                if on && !allowed {
                    crate::error!(
                        "{cmd} must be enabled in the config of {cam_name} to be turned on"
                    );
                    return;
                }
                if cmd == "motion" && !on && cam.detect_enabled {
                    crate::error!("Turning off motion is not allowed while detection is enabled");
                    return;
                }
                motion_follows |= cmd == "detect" && on && !cam.motion_enabled;
            }
            if crate::runtime_state::is_tracked_topic(cmd) {
                self.runtime_state.read().unwrap().set(cam_name, cmd, on);
            }
            let applied = if let Some(cam) = Arc::make_mut(&mut self.config.write().unwrap())
                .cameras
                .get_mut(cam_name)
            {
                match cmd {
                    "detect" => {
                        cam.detect_enabled = on;
                        cam.motion_enabled |= on;
                    }
                    "enabled" => cam.enabled = on,
                    "snapshots" => cam.snapshots_enabled = on,
                    "recordings" => cam.record.enabled = on,
                    "audio" => cam.audio.enabled = on,
                    "audio_transcription" => cam.audio_transcription.enabled = on,
                    "motion" => cam.motion_enabled = on,
                    "improve_contrast" => cam.motion_improve_contrast = on,
                    "birdseye" => cam.birdseye_enabled = on,
                    "notifications" => cam.notifications.enabled = on,
                    "ptz_autotracker" => cam.ptz_autotracker.enabled = on,
                    "review_alerts" => cam.review_alerts.enabled = on,
                    "review_detections" => cam.review_detections.enabled = on,
                    "object_descriptions" => cam.object_descriptions.enabled = on,
                    "review_descriptions" => cam.review_descriptions.enabled = on,
                    _ => {}
                }
                true
            } else {
                false
            };
            if applied {
                if let Some(cb) = self.camera_command_handler.read().unwrap().clone() {
                    cb(cam_name.to_string(), cmd.to_string(), Value::Bool(on));
                }
                let state = if on { "ON" } else { "OFF" };
                let mut states = vec![(format!("{cam_name}/{cmd}/state"), state)];
                if motion_follows {
                    states.push((format!("{cam_name}/motion/state"), "ON"));
                }
                if cmd == "notifications" {
                    if let Some(push) = self.webpush.read().unwrap().clone() {
                        push.unsuspend_notifications(cam_name);
                    }
                    states.push((format!("{cam_name}/notifications/suspended"), "0"));
                }
                for (topic, state) in states {
                    self.publish(&topic, Value::String(state.to_string()), true, false, false);
                }
            }
        }
    }

    pub fn suspended_map(&self) -> BTreeMap<String, u64> {
        let cfg = self.config.read().unwrap();
        let wp = self.webpush.read().unwrap().clone();
        let mut map = BTreeMap::new();
        if let Some(w) = wp {
            for cam in cfg.cameras.keys() {
                let until = w.suspended_until(cam);
                if until > 0 {
                    map.insert(cam.clone(), until);
                }
            }
        }
        map
    }
}

fn parse_on_off_payload(payload: &Value) -> Option<bool> {
    match payload {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|v| v != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "on" | "true" => Some(true),
            "off" | "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_i64_payload(payload: &Value) -> Option<i64> {
    payload
        .as_i64()
        .or_else(|| payload.as_f64().map(|f| f.round() as i64))
        .or_else(|| payload.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

/// Only accept supported command topics to prevent MQTT echo loops.
pub fn is_command_topic(topic: &str, cfg: &CoreConfig) -> bool {
    if BARE_COMMANDS.contains(&topic) {
        return true;
    }

    let parts: Vec<&str> = topic.split('/').collect();
    match parts.as_slice() {
        [cam, "ptz"] => cfg.cameras.contains_key(*cam),
        [global_cmd, "set"] => {
            if *global_cmd == "notifications" {
                cfg.notifications_enabled_in_config()
            } else {
                GLOBAL_SET_COMMANDS.contains(global_cmd)
            }
        }
        [cam, cmd, "set"] => cfg.cameras.contains_key(*cam) && CAMERA_SET_COMMANDS.contains(cmd),
        [cam, "notifications", "suspend"] => cfg.cameras.contains_key(*cam),
        [cam, sub_cmd, _name, "set"] => {
            cfg.cameras.contains_key(*cam) && SUB_COMMAND_TOPICS.contains(sub_cmd)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CameraCoreConfig;
    use crate::config::shared_config;

    #[test]
    fn command_topic_matching_prevents_echo_loops() {
        let mut cfg = CoreConfig::default();
        cfg.cameras
            .insert("front".to_string(), CameraCoreConfig::default());
        cfg.notifications.enabled_in_config = true;

        assert!(is_command_topic("onConnect", &cfg));
        assert!(is_command_topic("restart", &cfg));
        assert!(is_command_topic("front/ptz", &cfg));
        assert!(is_command_topic("front/detect/set", &cfg));
        assert!(is_command_topic("front/zone/yard/set", &cfg));
        assert!(is_command_topic("front/motion_mask/tree/set", &cfg));
        assert!(is_command_topic("front/notifications/suspend", &cfg));
        assert!(is_command_topic("notifications/set", &cfg));
        assert!(is_command_topic("profile/set", &cfg));

        assert!(!is_command_topic("front/detect/state", &cfg));
        assert!(!is_command_topic("front/motion", &cfg));
        assert!(!is_command_topic("events", &cfg));
        assert!(!is_command_topic("stats", &cfg));
        assert!(!is_command_topic("unknown_cam/detect/set", &cfg));
        assert!(!is_command_topic("front/zone/set", &cfg));

        cfg.notifications.enabled_in_config = false;
        assert!(!is_command_topic("notifications/set", &cfg));
    }

    #[test]
    fn inbound_handles_numeric_birdseye_and_zone_mask_commands() {
        use crate::config::ToggleConfig;
        use std::sync::Mutex;

        let mut cfg = CoreConfig::default();
        let mut cam = CameraCoreConfig {
            birdseye_enabled: true,
            ..Default::default()
        };
        cam.zones.insert(
            "yard".to_string(),
            ToggleConfig {
                enabled: true,
                enabled_in_config: true,
            },
        );
        cam.motion_masks.insert(
            "tree".to_string(),
            ToggleConfig {
                enabled: true,
                enabled_in_config: true,
            },
        );
        cfg.cameras.insert("front".to_string(), cam);

        let shared = shared_config(cfg);
        let disp = CoreDispatcher::new(shared.clone());
        let events = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let ev_clone = events.clone();
        disp.set_camera_command_handler(Arc::new(move |c, k, v| {
            ev_clone.lock().unwrap().push((c, k, v));
        }));

        disp.receive_inbound("front/motion_threshold/set", json!("42"));
        disp.receive_inbound("front/motion_contour_area/set", json!(25));
        disp.receive_inbound("front/birdseye_modes/set", json!("MOTION,ALERTS"));
        disp.receive_inbound("front/zone/yard/set", json!("OFF"));
        disp.receive_inbound("front/motion_mask/tree/set", json!("OFF"));

        let g = shared.read().unwrap();
        assert_eq!(g.cameras["front"].motion_threshold, 42);
        assert_eq!(g.cameras["front"].motion_contour_area, 25);
        assert_eq!(g.cameras["front"].birdseye_mode, "MOTION,ALERTS");
        assert!(!g.cameras["front"].zones["yard"].enabled);
        assert!(!g.cameras["front"].motion_masks["tree"].enabled);
        assert_eq!(events.lock().unwrap().len(), 5);
    }

    #[test]
    fn toggles_respect_the_config_and_reject_unknown_values() {
        let mut cfg = CoreConfig {
            runtime_state_path: std::env::temp_dir()
                .join(format!("frigate-toggles-{}.json", std::process::id())),
            ..CoreConfig::default()
        };
        let mut cam = CameraCoreConfig::default();
        cam.record.enabled = false;
        cam.record.enabled_in_config = false;
        cam.detect_enabled = false;
        cam.motion_enabled = false;
        cfg.cameras.insert("front".to_string(), cam);
        let shared = shared_config(cfg);
        let disp = CoreDispatcher::new(shared.clone());
        let front = || shared.read().unwrap().cameras["front"].clone();

        disp.receive_inbound("front/recordings/set", json!("ON"));
        assert!(!front().record.enabled);
        disp.receive_inbound("front/detect/set", json!("ON"));
        assert!(front().detect_enabled && front().motion_enabled);
        disp.receive_inbound("front/detect/set", json!("garbage"));
        assert!(front().detect_enabled);
        disp.receive_inbound("front/motion/set", json!("OFF"));
        assert!(front().motion_enabled);
        disp.runtime_state.read().unwrap().clear_all();
    }

    #[test]
    fn the_first_bus_message_arrives() {
        let dir = std::env::temp_dir().join(format!("frigate-bus-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let endpoint = |name: &str| format!("ipc://{}/{name}", dir.display());
        let mut cfg = CoreConfig::default();
        cfg.ipc.proxy_pub = endpoint("pub");
        cfg.ipc.proxy_sub = endpoint("sub");
        crate::ipc::start_detection_proxy(&cfg.ipc.proxy_pub, &cfg.ipc.proxy_sub).unwrap();
        let sub = zmq::Context::new().socket(zmq::SUB).unwrap();
        sub.connect(&cfg.ipc.proxy_sub).unwrap();
        sub.set_subscribe(b"").unwrap();
        sub.set_rcvtimeo(3000).unwrap();
        let disp = CoreDispatcher::new(shared_config(cfg));
        disp.publish_bus("event_metadata/test", json!([1]));
        assert_eq!(
            sub.recv_string(0).unwrap().unwrap(),
            "event_metadata/test [1]"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn audio_transcription_state_stays_a_json_string() {
        let disp = CoreDispatcher::new(shared_config(CoreConfig::default()));
        let reply = || {
            disp.receive_inbound("audioTranscriptionState", Value::Null);
            disp.snapshots
                .read()
                .unwrap()
                .audio_transcription_state
                .clone()
        };
        assert_eq!(reply(), "idle");

        disp.publish(
            "audio_transcription_state",
            Value::String(json!("processing").to_string()),
            false,
            false,
            false,
        );
        assert_eq!(reply(), "processing");
    }
}
