pub mod crypto;
pub mod validate;

use crate::config::SharedConfig;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::{CoreConfig, PushSubscription};
use crate::ws::classifier::ws_has_camera_access;
use crypto::{VapidKey, encrypt_aes128gcm};
use validate::validate_push_endpoint;

pub type PublishCallback = Arc<dyn Fn(String, Value, bool) + Send + Sync>;
pub type ExpiredSubCallback = Arc<dyn Fn(String, String) + Send + Sync>;

#[derive(Debug, Clone)]
struct PushJob {
    user: String,
    sub: PushSubscription,
    payload: Vec<u8>,
    ttl: u32,
    email: String,
}

#[derive(Default)]
struct CooldownState {
    global_last: Option<Instant>,
    camera_last: HashMap<String, Instant>,
    /// Unix timestamp (seconds) until which notifications are suspended per camera (0 = active).
    suspended_until: HashMap<String, u64>,
}

pub struct WebPushHandle {
    config: SharedConfig,
    state: Arc<Mutex<CooldownState>>,
    tx: mpsc::UnboundedSender<PushJob>,
}

impl WebPushHandle {
    pub fn spawn(
        config: SharedConfig,
        publish_cb: PublishCallback,
        expired_cb: ExpiredSubCallback,
    ) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(CooldownState::default()));
        let vapid: Arc<Mutex<Option<VapidKey>>> = Arc::new(Mutex::new(None));

        let handle = Arc::new(Self {
            config: config.clone(),
            state: state.clone(),
            tx,
        });

        let vapid_worker = vapid.clone();
        let cfg_worker = config.clone();
        std::thread::Builder::new()
            .name("webpush_sender".to_string())
            .spawn(move || run_sender_loop(rx, cfg_worker, vapid_worker, expired_cb))
            .expect("spawn webpush_sender");

        let state_ticker = state.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            loop {
                interval.tick().await;
                let now = unix_now_secs();
                let mut expired = Vec::new();
                {
                    let mut st = state_ticker.lock().unwrap();
                    for (cam, until) in st.suspended_until.iter_mut() {
                        if *until > 0 && now > *until {
                            *until = 0;
                            expired.push(cam.clone());
                        }
                    }
                }
                for cam in expired {
                    publish_cb(
                        format!("{cam}/notifications/suspended"),
                        Value::String("0".to_string()),
                        true,
                    );
                }
            }
        });

        handle
    }

    pub fn suspend_notifications(&self, camera: &str, minutes: i64) -> u64 {
        let until = unix_now_secs().saturating_add((minutes.max(0) as u64) * 60);
        self.state
            .lock()
            .unwrap()
            .suspended_until
            .insert(camera.to_string(), until);
        until
    }

    pub fn unsuspend_notifications(&self, camera: &str) {
        self.state
            .lock()
            .unwrap()
            .suspended_until
            .insert(camera.to_string(), 0);
    }

    pub fn suspended_until(&self, camera: &str) -> u64 {
        self.state
            .lock()
            .unwrap()
            .suspended_until
            .get(camera)
            .copied()
            .unwrap_or(0)
    }

    pub fn is_camera_suspended(&self, camera: &str) -> bool {
        let until = self.suspended_until(camera);
        until > 0 && unix_now_secs() <= until
    }

    /// Handle an outbound topic broadcast (`reviews`, `triggers`, `camera_monitoring`, `notification_test`).
    pub fn handle_topic(&self, topic: &str, payload: &Value) {
        match topic {
            "reviews" => self.handle_review(payload),
            "triggers" => self.handle_trigger(payload),
            "camera_monitoring" => self.handle_camera_monitoring(payload),
            "notification_test" => self.handle_test(),
            _ => {}
        }
    }

    fn parse_json_payload(payload: &Value) -> Option<Value> {
        match payload {
            Value::String(s) => serde_json::from_str(s).ok(),
            Value::Object(_) => Some(payload.clone()),
            _ => None,
        }
    }

    fn cooling_down(&self, camera: &str, cfg: &CoreConfig) -> bool {
        let st = self.state.lock().unwrap();
        let within = |last: Option<&Instant>, cooldown: f64| {
            last.is_some_and(|t| t.elapsed().as_secs_f64() < cooldown)
        };
        let camera_cooldown = cfg
            .cameras
            .get(camera)
            .map_or(0.0, |c| c.notifications_cooldown);
        within(st.global_last.as_ref(), cfg.notifications.cooldown)
            || within(st.camera_last.get(camera), camera_cooldown)
    }

    fn mark_notified(&self, camera: &str) {
        let now = Instant::now();
        let mut st = self.state.lock().unwrap();
        st.global_last = Some(now);
        st.camera_last.insert(camera.to_string(), now);
    }

    fn enqueue_for_camera(&self, camera: Option<&str>, body: Value, ttl: u32) {
        let cfg = self.config.read().unwrap().clone();
        let Some(email) = cfg.notifications.email.clone().filter(|e| !e.is_empty()) else {
            return;
        };
        let Ok(bytes) = serde_json::to_vec(&body) else {
            return;
        };

        for (user, info) in &cfg.notifications.users {
            if let Some(cam) = camera
                && !ws_has_camera_access(Some(&info.role), cam, &cfg)
            {
                continue;
            }
            for sub in &info.tokens {
                if validate_push_endpoint(&sub.endpoint).is_err() {
                    continue;
                }
                let _ = self.tx.send(PushJob {
                    user: user.clone(),
                    sub: sub.clone(),
                    payload: bytes.clone(),
                    ttl,
                    email: email.clone(),
                });
            }
        }
    }

    fn handle_review(&self, payload: &Value) {
        let Some(data) = Self::parse_json_payload(payload) else {
            return;
        };
        let Some(after) = data.get("after") else {
            return;
        };
        let Some(camera) = after.get("camera").and_then(Value::as_str) else {
            return;
        };
        if after.get("severity").and_then(Value::as_str) != Some("alert") {
            return;
        }

        let cfg = self.config.read().unwrap().clone();
        let Some(cam_cfg) = cfg.cameras.get(camera) else {
            return;
        };
        if !cam_cfg.notifications.enabled || self.is_camera_suspended(camera) {
            return;
        }

        if self.cooling_down(camera, &cfg) {
            return;
        }

        let msg_type = data.get("type").and_then(Value::as_str).unwrap_or("");
        if msg_type == "update" && !is_notable_update(&data["before"], after) {
            return;
        }
        self.mark_notified(camera);

        let review_id = after.get("id").and_then(Value::as_str).unwrap_or("");
        let ended = matches!(msg_type, "end" | "genai");
        let direct_url = if ended {
            format!("/review?id={review_id}")
        } else {
            format!("/#{camera}")
        };
        let ttl = if ended {
            3600
        } else {
            cfg.notifications.ttl_seconds
        };

        let friendly = cam_cfg
            .friendly_name
            .clone()
            .unwrap_or_else(|| readable(camera));
        let info = &after["data"];
        let mut message = format!("Detected on {friendly}");
        let title = match info["metadata"]["title"].as_str() {
            Some(title) if msg_type == "genai" => {
                if let Some(summary) = info["metadata"]["shortSummary"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    message = summary.to_string();
                }
                match info["metadata"]["potential_threat_level"].as_i64() {
                    Some(1) => format!("Needs Review: {title}"),
                    Some(2) => format!("Security Concern: {title}"),
                    _ => title.to_string(),
                }
            }
            _ => detection_title(info, msg_type == "end", |zone| {
                cfg.full_config_json
                    .as_ref()
                    .and_then(|c| c["cameras"][camera]["zones"][zone]["friendly_name"].as_str())
                    .map_or_else(|| readable(zone), String::from)
            }),
        };
        // The web server serves the media folder from its root.
        let thumb = after["thumb_path"].as_str().unwrap_or("");
        let thumb = cfg
            .clips_dir
            .parent()
            .and_then(|media| thumb.strip_prefix(media.to_str()?))
            .unwrap_or(thumb);
        let body = json!({
            "title": title,
            "message": message,
            "direct_url": direct_url,
            "image": thumb,
            "id": review_id,
            "type": "alert",
        });

        self.enqueue_for_camera(Some(camera), body, ttl);
    }

    fn handle_trigger(&self, payload: &Value) {
        let Some(data) = Self::parse_json_payload(payload) else {
            return;
        };
        let Some(camera) = data.get("camera").and_then(Value::as_str) else {
            return;
        };
        let Some(trigger_name) = data.get("name").and_then(Value::as_str) else {
            return;
        };
        let event_id = data.get("event_id").and_then(Value::as_str).unwrap_or("");

        let cfg = self.config.read().unwrap().clone();
        let Some(cam_cfg) = cfg.cameras.get(camera) else {
            return;
        };
        if !cam_cfg.notifications.enabled || self.is_camera_suspended(camera) {
            return;
        }
        let Some(trig_cfg) = cam_cfg.triggers.get(trigger_name) else {
            return;
        };
        if !trig_cfg.actions.iter().any(|a| a == "notification") {
            return;
        }
        if self.cooling_down(camera, &cfg) {
            return;
        }
        self.mark_notified(camera);

        let display_name = trig_cfg.friendly_name.as_deref().unwrap_or(trigger_name);
        let cam_display = cam_cfg.friendly_name.as_deref().unwrap_or(camera);
        let body = json!({
            "title": format!("{display_name} triggered on {cam_display}"),
            "message": format!("Semantic trigger {display_name} matched on {cam_display}"),
            "direct_url": format!("/explore?event_id={event_id}"),
            "image": format!("api/events/{event_id}/thumbnail.webp"),
            "id": event_id,
            "type": "alert",
        });
        self.enqueue_for_camera(Some(camera), body, 0);
    }

    fn handle_camera_monitoring(&self, payload: &Value) {
        let Some(data) = Self::parse_json_payload(payload) else {
            return;
        };
        let Some(camera) = data.get("camera").and_then(Value::as_str) else {
            return;
        };
        let cfg = self.config.read().unwrap().clone();
        let Some(cam_cfg) = cfg.cameras.get(camera) else {
            return;
        };
        if !cam_cfg.notifications.enabled || self.is_camera_suspended(camera) {
            return;
        }
        let cam_display = cam_cfg.friendly_name.as_deref().unwrap_or(camera);
        let raw_msg = data
            .get("message")
            .or_else(|| data.get("reasoning"))
            .and_then(Value::as_str)
            .unwrap_or("Monitoring alert");
        let message: String = raw_msg.chars().take(200).collect();

        let body = json!({
            "title": format!("{cam_display}: Monitoring Alert"),
            "message": message,
            "direct_url": format!("/#{camera}"),
            "image": "",
            "id": data.get("id").and_then(Value::as_str).unwrap_or(""),
            "type": "alert",
        });
        self.enqueue_for_camera(Some(camera), body, 0);
    }

    fn handle_test(&self) {
        let cfg = self.config.read().unwrap().clone();
        if !cfg.notifications_enabled_in_config() {
            return;
        }
        let body = json!({
            "title": "Test Notification",
            "message": "This is a test notification from Frigate.",
            "direct_url": "/",
            "image": "",
            "id": "",
            "type": "test",
        });
        self.enqueue_for_camera(None, body, 0);
    }
}

/// Whether an update is worth another notification: it became an alert, or its
/// objects or zones grew.
fn is_notable_update(before: &Value, after: &Value) -> bool {
    let count = |review: &Value, key: &str| review["data"][key].as_array().map_or(0, Vec::len);
    before["severity"] != after["severity"]
        || ["objects", "zones"]
            .iter()
            .any(|key| count(before, key) != count(after, key))
}

fn detection_title(info: &Value, ended: bool, zone_name: impl Fn(&str) -> String) -> String {
    let names = |key: &str| {
        info[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
    };
    let objects: BTreeSet<&str> = names("objects")
        .filter(|o| !o.contains("-verified"))
        .chain(names("sub_labels"))
        .chain(names("audio"))
        .collect();
    let objects: Vec<&str> = objects.into_iter().collect();
    let was = if ended { " was" } else { "" };
    let mut title = format!("{}{was} detected", readable(&objects.join(", ")));
    let zones: Vec<String> = names("zones").map(zone_name).collect();
    if !zones.is_empty() {
        title.push_str(&format!(" in {}", zones.join(", ")));
    }
    title
}

/// `front_door` as `Front Door`.
fn readable(name: &str) -> String {
    let mut start = true;
    name.chars()
        .map(|c| {
            let c = if c == '_' { ' ' } else { c };
            let out = if start { c.to_ascii_uppercase() } else { c };
            start = c == ' ';
            out
        })
        .collect()
}

fn run_sender_loop(
    mut rx: mpsc::UnboundedReceiver<PushJob>,
    config: SharedConfig,
    vapid_slot: Arc<Mutex<Option<VapidKey>>>,
    expired_cb: ExpiredSubCallback,
) {
    let agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .build()
        .new_agent();

    while let Some(job) = rx.blocking_recv() {
        let Ok(url) = validate_push_endpoint(&job.sub.endpoint) else {
            continue;
        };
        let audience = format!("{}://{}", url.scheme(), url.host_str().unwrap_or(""));

        let auth_hdr = {
            let mut guard = vapid_slot.lock().unwrap();
            if guard.is_none() {
                let pem_path = config.read().unwrap().notifications.vapid_pem_path.clone();
                match VapidKey::load_or_generate(&pem_path) {
                    Ok(k) => *guard = Some(k),
                    Err(e) => {
                        warning!("WebPush VAPID key error: {e}");
                        continue;
                    }
                }
            }
            guard
                .as_ref()
                .unwrap()
                .authorization_header(&audience, &job.email)
        };

        let encrypted =
            match encrypt_aes128gcm(&job.sub.keys.p256dh, &job.sub.keys.auth, &job.payload) {
                Ok(b) => b,
                Err(e) => {
                    debug!("WebPush encryption failed for {}: {e}", job.user);
                    continue;
                }
            };

        let resp = agent
            .post(&job.sub.endpoint)
            .header("Content-Encoding", "aes128gcm")
            .header("Content-Type", "application/octet-stream")
            .header("TTL", &job.ttl.to_string())
            .header("Urgency", "high")
            .header("Authorization", &auth_hdr)
            .send(&encrypted);

        match resp {
            Ok(r) => {
                let status = r.status().as_u16();
                if status == 404 || status == 410 {
                    debug!("WebPush subscription expired ({status}) for {}", job.user);
                    expired_cb(job.user, job.sub.endpoint);
                } else if status >= 400 {
                    warning!("WebPush endpoint returned HTTP {status} for {}", job.user);
                }
            }
            Err(e) => {
                warning!("WebPush send failed for {}: {e}", job.user);
            }
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_notify_when_the_severity_or_contents_change() {
        let review = |severity: &str, objects: &[&str]| json!({"severity": severity, "data": {"objects": objects, "zones": []}});
        let person = review("alert", &["person"]);
        assert!(!is_notable_update(&person, &person));
        assert!(is_notable_update(
            &review("detection", &["person"]),
            &person
        ));
        assert!(is_notable_update(
            &person,
            &review("alert", &["person", "car"])
        ));
    }

    #[test]
    fn titles_name_objects_and_zones() {
        let info = json!({
            "objects": ["person", "person-verified"],
            "sub_labels": ["jane"],
            "audio": [],
            "zones": ["front_yard"],
        });
        assert_eq!(
            detection_title(&info, false, readable),
            "Jane, Person detected in Front Yard"
        );
        assert_eq!(
            detection_title(&json!({"objects": ["car"]}), true, readable),
            "Car was detected"
        );
    }
}
