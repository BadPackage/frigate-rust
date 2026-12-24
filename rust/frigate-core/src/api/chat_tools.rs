//! Runs the tools the chat model calls. Everything here blocks.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use frigate_config::types::FrigateConfig;
use serde_json::{Value, json};

use crate::db::CoreDb;
use crate::dispatcher::CAMERA_SET_COMMANDS;
use crate::genai::chat::strings;
use crate::genai::openai::data_url;
use crate::supervision::inference::resolve_model_spec;

use super::auth::{get_current_user, require_camera_access};
use super::chat::{NO_CHAT_PROVIDER, VlmMonitorBody, start_watch};
use super::events::{EventsQuery, query_events, similarity_scores};
use super::state::ApiState;
use super::{export, media};

const LIVE_HEIGHT: u32 = 480;
const MAX_RECAP: usize = 100;
/// The most matches one similarity search returns.
const MAX_MATCHES: usize = 100;

pub struct ToolOutput {
    pub value: Value,
    /// A caption and a data URL. Only user messages can hold an image.
    pub image: Option<(String, String)>,
}

impl From<Value> for ToolOutput {
    fn from(value: Value) -> Self {
        Self { value, image: None }
    }
}

pub fn execute(
    state: &ApiState,
    headers: &HeaderMap,
    name: &str,
    args: &Value,
) -> Result<ToolOutput, String> {
    let tools = Tools {
        state,
        headers,
        args,
    };
    match name {
        "search_objects" => tools.search_objects().map(Into::into),
        "get_categorized_object_names" => tools.object_names().map(Into::into),
        "find_similar_objects" => tools.similar_objects().map(Into::into),
        "set_camera_state" => tools.set_camera_state().map(Into::into),
        "get_live_context" => tools.live_context(),
        "start_camera_watch" => tools.start_watch().map(Into::into),
        "stop_camera_watch" => {
            if !state.genai.monitor.stop() {
                return Err("No active watch job to cancel".to_string());
            }
            Ok(json!({ "success": true }).into())
        }
        "get_profile_status" => tools.profile_status().map(Into::into),
        "get_recap" => tools.recap().map(Into::into),
        "get_export_cases" => tools.export_cases().map(Into::into),
        "create_export" => tools.create_export().map(Into::into),
        "get_event_image" => tools.event_image(),
        other => Err(format!("Unknown tool '{other}'")),
    }
}

pub fn local_time(time: f64) -> String {
    jiff::Timestamp::from_second(time as i64)
        .map(|t| {
            t.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %I:%M:%S %p")
                .to_string()
        })
        .unwrap_or_default()
}

/// Models write server local time, often with a `Z` that isn't meant.
fn parse_time(text: &str) -> Option<f64> {
    let local: String = text.trim().trim_end_matches('Z').chars().take(19).collect();
    let local = local.parse::<jiff::civil::DateTime>().ok()?;
    let zoned = local.to_zoned_datetime(jiff::tz::TimeZone::system()).ok()?;
    Some(zoned.timestamp().as_second() as f64)
}

/// Names as configured, for the friendly names and casing a model may use.
fn resolve_zones(zones: Vec<String>, config: &FrigateConfig, cameras: &[String]) -> Vec<String> {
    let known: Vec<(String, &String)> = cameras
        .iter()
        .filter_map(|camera| config.cameras.get(camera))
        .flat_map(|camera| &camera.zones)
        .flat_map(|(id, zone)| {
            let friendly = zone.friendly_name.clone();
            let friendly = friendly.unwrap_or_else(|| id.replace('_', " "));
            [(id.to_lowercase(), id), (friendly.to_lowercase(), id)]
        })
        .collect();
    zones
        .into_iter()
        .map(|zone| {
            let wanted = zone.trim().to_lowercase();
            let found = known.iter().find(|(name, _)| *name == wanted);
            found.map_or(zone, |(_, id)| (*id).clone())
        })
        .collect()
}

fn with_local_times(mut event: Value) -> Value {
    for (key, local) in [
        ("start_time", "start_time_local"),
        ("end_time", "end_time_local"),
    ] {
        if let Some(time) = event[key].as_f64() {
            event[local] = json!(local_time(time));
        }
    }
    event
}

/// The parts of an event worth the model's context.
pub fn brief(event: &Value) -> Value {
    let keys = [
        "id",
        "camera",
        "label",
        "sub_label",
        "zones",
        "start_time_local",
        "end_time_local",
        "score",
    ];
    let kept = keys
        .iter()
        .filter_map(|key| Some((key.to_string(), event.get(*key)?.clone())));
    Value::Object(kept.collect())
}

fn read_response(response: Response) -> (StatusCode, Vec<u8>) {
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX);
    let body = tokio::runtime::Handle::current().block_on(body);
    (status, body.map(Into::into).unwrap_or_default())
}

fn reply(response: Response) -> Result<Value, String> {
    let (status, body) = read_response(response);
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if status.is_success() {
        return Ok(body);
    }
    Err(body["message"]
        .as_str()
        .unwrap_or("The request failed")
        .to_string())
}

struct Tools<'a> {
    state: &'a ApiState,
    headers: &'a HeaderMap,
    args: &'a Value,
}

impl Tools<'_> {
    fn text(&self, key: &str) -> Option<&str> {
        let text = self.args[key].as_str()?.trim();
        (!text.is_empty()).then_some(text)
    }

    fn time(&self, key: &str) -> Result<Option<f64>, String> {
        match &self.args[key] {
            Value::Null => Ok(None),
            Value::Number(time) => Ok(time.as_f64()),
            Value::String(text) if text.trim().is_empty() => Ok(None),
            Value::String(text) => parse_time(text)
                .map(Some)
                .ok_or_else(|| format!("'{key}' must be in ISO 8601 format, not '{text}'")),
            _ => Err(format!("'{key}' must be in ISO 8601 format")),
        }
    }

    fn limit(&self, default: i64, max: i64) -> i64 {
        self.args["limit"].as_i64().unwrap_or(default).clamp(1, max)
    }

    fn db(&self) -> Result<CoreDb, String> {
        self.state
            .bookkeeping
            .db()
            .ok_or_else(|| "Database unavailable".to_string())
    }

    fn config(&self) -> Result<FrigateConfig, String> {
        let config = self.state.full_config.read();
        config.map(|c| c.clone()).map_err(|e| e.to_string())
    }

    fn all_cameras(&self) -> Vec<String> {
        self.state.cfg().cameras.keys().cloned().collect()
    }

    fn check_camera(&self, camera: &str) -> Result<(), String> {
        let cfg = self.state.cfg();
        if cfg.cameras.contains_key(camera)
            && require_camera_access(self.headers, &cfg, camera).is_ok()
        {
            return Ok(());
        }
        Err(format!(
            "Camera '{camera}' not found. Available cameras: {}",
            self.all_cameras().join(", ")
        ))
    }

    /// The requested cameras, or all of them.
    fn cameras(&self, requested: Vec<String>) -> Result<Vec<String>, String> {
        if requested.is_empty() || requested.iter().any(|c| c == "all" || c == "*") {
            return Ok(self.all_cameras());
        }
        for camera in &requested {
            self.check_camera(camera)?;
        }
        Ok(requested)
    }

    fn search_objects(&self) -> Result<Value, String> {
        let config = self.config()?;
        let cameras = self.cameras(strings(&self.args["camera"]))?;
        let zones = resolve_zones(strings(&self.args["zones"]), &config, &cameras);
        let limit = self.limit(25, 100);
        let mut query = EventsQuery::unfiltered(limit);
        query.after = self.time("after")?;
        query.before = self.time("before")?;
        if let Some(label) = self.text("label") {
            query.labels = label.to_string();
        }
        if let Some(name) = self.text("sub_label") {
            query.sub_labels = name.to_string();
        }
        if let Some(attribute) = self.text("attribute") {
            query.attributes = attribute.to_string();
        }
        if !zones.is_empty() {
            query.zones = zones.join(",");
        }

        let db = self.db()?;
        let semantic = self.text("semantic_query");
        let events = match semantic.filter(|_| config.semantic_search.enabled) {
            None => query_events(&db, &query, &cameras, None),
            Some(text) => {
                let search = json!({ "query": text });
                let visual = self.matches("search_thumbnail", search.clone())?;
                let described = self.matches("search_description", search)?;
                query.limit = i64::MAX;
                self.ranked(&db, &query, &cameras, visual, described, None)
                    .into_iter()
                    .take(limit as usize)
                    .collect()
            }
        };
        Ok(events.into_iter().map(with_local_times).collect())
    }

    fn matches(&self, topic: &str, payload: Value) -> Result<Vec<(String, f64)>, String> {
        let found = self.state.embeddings.request(topic, payload)?;
        serde_json::from_value(found).map_err(|e| e.to_string())
    }

    fn ranked(
        &self,
        db: &CoreDb,
        query: &EventsQuery,
        cameras: &[String],
        visual: Vec<(String, f64)>,
        described: Vec<(String, f64)>,
        min_score: Option<f64>,
    ) -> Vec<Value> {
        let scores = similarity_scores(visual, described);
        let ids: Vec<String> = scores.keys().cloned().collect();
        let mut events = query_events(db, query, cameras, Some(&ids));
        for event in &mut events {
            let score = event["id"].as_str().and_then(|id| scores.get(id));
            event["score"] = json!(score);
        }
        let score = |event: &Value| event["score"].as_f64().unwrap_or(0.0);
        events.retain(|event| min_score.is_none_or(|min| score(event) >= min));
        events.sort_by(|a, b| score(b).total_cmp(&score(a)));
        events
    }

    fn similar_objects(&self) -> Result<Value, String> {
        let config = self.config()?;
        if !config.semantic_search.enabled {
            return Err("Semantic search must be enabled to find similar objects. Enable it in the Frigate config under semantic_search.".to_string());
        }
        let id = self.text("event_id").ok_or("event_id is required")?;
        let db = self.db()?;
        let anchor = self.event(&db, id)?;

        let cameras = self.cameras(strings(&self.args["cameras"]))?;
        let zones = resolve_zones(strings(&self.args["zones"]), &config, &cameras);
        let mode = self.text("similarity_mode").unwrap_or("fused");
        let mut query = EventsQuery::unfiltered(i64::MAX);
        query.after = self.time("after")?;
        query.before = self.time("before")?;
        let labels = strings(&self.args["labels"]);
        query.labels = if labels.is_empty() {
            anchor["label"].as_str().unwrap_or("all").to_string()
        } else {
            labels.join(",")
        };
        for (filter, names) in [
            (&mut query.sub_labels, strings(&self.args["sub_labels"])),
            (&mut query.zones, zones),
        ] {
            if !names.is_empty() {
                *filter = names.join(",");
            }
        }

        let mut visual = Vec::new();
        let mut described = Vec::new();
        if mode != "semantic" {
            visual = self.matches("search_thumbnail", json!({ "event_id": id }))?;
        }
        if mode != "visual" {
            let text = [
                &anchor["data"]["description"],
                &anchor["sub_label"],
                &anchor["label"],
            ]
            .into_iter()
            .find_map(|v| v.as_str().filter(|s| !s.is_empty()))
            .unwrap_or_default();
            described = self.matches("search_description", json!({ "query": text }))?;
        }
        let truncated = visual.len() >= MAX_MATCHES || described.len() >= MAX_MATCHES;
        visual.retain(|(found, _)| found != id);
        described.retain(|(found, _)| found != id);

        let min_score = self.args["min_score"].as_f64();
        let limit = self.limit(10, 50) as usize;
        let results: Vec<Value> = self
            .ranked(&db, &query, &cameras, visual, described, min_score)
            .into_iter()
            .take(limit)
            .map(|event| brief(&with_local_times(event)))
            .collect();
        Ok(json!({
            "anchor": brief(&with_local_times(anchor)),
            "results": results,
            "similarity_mode": mode,
            "candidate_truncated": truncated,
        }))
    }

    fn event(&self, db: &CoreDb, id: &str) -> Result<Value, String> {
        let query = EventsQuery::unfiltered(1);
        query_events(db, &query, &self.all_cameras(), Some(&[id.to_string()]))
            .pop()
            .ok_or_else(|| format!("Could not find event {id}"))
    }

    fn object_names(&self) -> Result<Value, String> {
        let config = self.config()?;
        let cfg = self.state.cfg();
        let tracked: BTreeSet<&String> = config
            .cameras
            .values()
            .flat_map(|camera| &camera.objects.track)
            .collect();
        let mut attributes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let models: Vec<_> = if config.models.is_empty() {
            vec![resolve_model_spec(None)]
        } else {
            let entries = config.models.iter();
            entries.map(|m| resolve_model_spec(Some(m))).collect()
        };
        for (label, found) in models.into_iter().flat_map(|m| m.attributes_map) {
            attributes.entry(label).or_default().extend(found);
        }
        attributes.retain(|label, _| tracked.contains(label));
        let carrying = |attribute: &str| -> Vec<String> {
            let mut labels: Vec<String> = attributes
                .iter()
                .filter(|(_, found)| found.contains(attribute))
                .map(|(label, _)| label.clone())
                .collect();
            if tracked.iter().any(|t| *t == attribute) {
                labels.push(attribute.to_string());
            }
            labels
        };

        let mut names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (label, found) in &attributes {
            let logos = found
                .iter()
                .filter(|a| *a != "face" && *a != "license_plate")
                .cloned();
            names.entry(label.clone()).or_default().extend(logos);
        }
        let mut add = |labels: Vec<String>, found: Vec<String>| {
            for label in labels {
                let known = names.entry(label).or_default();
                known.extend(found.iter().cloned());
            }
        };
        let plates = config.lpr.extra.get("known_plates");
        if (config.lpr.enabled || config.cameras.values().any(|c| c.lpr.enabled))
            && let Some(plates) = plates.and_then(Value::as_object)
        {
            add(carrying("license_plate"), plates.keys().cloned().collect());
        }
        if config.face_recognition.enabled
            || config.cameras.values().any(|c| c.face_recognition.enabled)
        {
            let mut faces = folders(&cfg.face_dir);
            faces.retain(|name| name != "train");
            add(carrying("face"), faces);
        }
        for (key, model) in &config.classification.custom {
            let object = &model["object_config"];
            let kind = object["classification_type"].as_str();
            if model["enabled"] == false
                || !object.is_object()
                || kind.unwrap_or("sub_label") != "sub_label"
                || key.contains(['/', '\\'])
                || key.starts_with('.')
            {
                continue;
            }
            let labelmap = cfg.model_cache_dir.join(key).join("labelmap.txt");
            let labelmap = std::fs::read_to_string(labelmap).unwrap_or_default();
            let mut categories = folders(&cfg.clips_dir.join(key).join("dataset"));
            categories.extend(labelmap.lines().map(|l| l.trim().to_string()));
            categories.retain(|name| !name.is_empty() && name != "none");
            let mut labels = strings(&object["objects"]);
            labels.retain(|label| tracked.contains(label));
            add(labels, categories);
        }
        names.retain(|_, found| !found.is_empty());
        if names.is_empty() {
            return Ok(json!({
                "names": {},
                "message": "No names configured; search by label or semantic_query.",
            }));
        }
        Ok(json!({ "names": names }))
    }

    fn set_camera_state(&self) -> Result<Value, String> {
        let missing = "camera, feature, and value are all required";
        let camera = self.text("camera").ok_or(missing)?;
        let feature = self.text("feature").ok_or(missing)?;
        let value = match &self.args["value"] {
            Value::Bool(on) => if *on { "ON" } else { "OFF" }.to_string(),
            Value::Number(n) => n.to_string(),
            _ => self.text("value").ok_or(missing)?.to_string(),
        };
        let done = json!({
            "success": true, "camera": camera, "feature": feature, "value": value,
        });

        if feature == "profile" {
            if camera != "*" {
                return Err("The profile feature requires camera='*'".to_string());
            }
            if !value.eq_ignore_ascii_case("none") {
                let profiles = self.config()?.profiles;
                if !profiles.contains_key(&value) {
                    let known: Vec<&str> = profiles.keys().map(String::as_str).collect();
                    return Err(format!(
                        "Unknown profile '{value}'. Profiles: {}",
                        known.join(", ")
                    ));
                }
            }
            let dispatcher = &self.state.dispatcher;
            dispatcher.receive_inbound("profile/set", json!(value));
            return Ok(done);
        }

        let command = if feature == "record" {
            "recordings"
        } else {
            feature
        };
        if !CAMERA_SET_COMMANDS.contains(&command) {
            return Err(format!("Unknown feature '{feature}'"));
        }
        let value = match command {
            "motion_threshold" | "motion_contour_area" => {
                let number = value.parse::<i64>();
                json!(number.map_err(|_| format!("{feature} needs a whole number"))?)
            }
            "birdseye_modes" => json!(value.to_uppercase()),
            _ => match value.to_uppercase() {
                on if on == "ON" || on == "OFF" => json!(on),
                _ => return Err(format!("{feature} accepts ON or OFF, not '{value}'")),
            },
        };
        let cameras = if camera == "*" {
            self.all_cameras()
        } else {
            self.check_camera(camera)?;
            vec![camera.to_string()]
        };
        for camera in cameras {
            let topic = format!("{camera}/{command}/set");
            self.state.dispatcher.receive_inbound(&topic, value.clone());
        }
        Ok(done)
    }

    fn sees_images(&self) -> bool {
        let client = self.state.genai.client_for_role("chat");
        client.is_some_and(|(_, _, client)| client.supports_vision())
    }

    fn live_context(&self) -> Result<ToolOutput, String> {
        let camera = self.text("camera").unwrap_or("*");
        if camera == "*" || camera == "all" {
            return Err(format!(
                "get_live_context requires a single camera name; wildcards and empty values are not supported. Call this tool once per camera. Available cameras: {}",
                self.all_cameras().join(", ")
            ));
        }
        self.check_camera(camera)?;
        let cfg = self.state.cfg();
        if cfg.cameras.get(camera).is_some_and(|c| !c.enabled) {
            return Err(format!("Camera '{camera}' is turned off"));
        }

        let activity = {
            let snapshots = self.state.dispatcher.snapshots.read().unwrap();
            snapshots.camera_activity.get(camera).cloned()
        };
        let detections: Vec<Value> = activity
            .as_ref()
            .and_then(|a| a["objects"].as_array())
            .into_iter()
            .flatten()
            .map(|object| {
                let label = object["label"].as_str().unwrap_or_default();
                json!({
                    "label": label.strip_suffix("-verified").unwrap_or(label),
                    "zones": object["current_zones"],
                    "sub_label": object["sub_label"],
                    "stationary": object["stationary"],
                })
            })
            .collect();
        let mut value = json!({
            "camera": camera,
            "time_local": local_time(super::state::now_ts()),
            "detections": detections,
        });
        let Some(frame) = media::current_frame(camera, Default::default()) else {
            value["note"] = json!("The camera is sending no video right now.");
            return Ok(value.into());
        };
        if !self.sees_images() {
            return Ok(value.into());
        }
        let frame = media::shrink_to_height(frame, Some(LIVE_HEIGHT));
        let jpeg = crate::images::jpeg(&frame, 85).ok_or("The live image is broken")?;
        let caption = format!("Here is the current live image from camera '{camera}'.");
        Ok(ToolOutput {
            value,
            image: Some((caption, data_url(&jpeg))),
        })
    }

    fn start_watch(&self) -> Result<Value, String> {
        let mut watch: VlmMonitorBody =
            serde_json::from_value(self.args.clone()).map_err(|e| e.to_string())?;
        if watch.condition.trim().is_empty() {
            return Err("camera and condition are required".to_string());
        }
        self.check_camera(&watch.camera)?;
        if self.state.genai.client_for_role("chat").is_none() {
            return Err(NO_CHAT_PROVIDER.to_string());
        }
        if !self.sees_images() {
            return Err("A camera watch requires a chat model with vision support".to_string());
        }
        let camera = [watch.camera.clone()];
        watch.zones = resolve_zones(watch.zones, &self.config()?, &camera);
        let user = get_current_user(self.headers).map_or(String::new(), |(name, _)| name);
        let id = start_watch(self.state, watch, user)?;
        Ok(json!({
            "success": true,
            "job_id": id,
            "message": "Watching. The user is notified when the condition is met.",
        }))
    }

    fn profile_status(&self) -> Result<Value, String> {
        let config = self.config()?;
        let manager = self.state.profile_manager.lock();
        let mut info = manager
            .map_err(|e| e.to_string())?
            .get_profile_info(&config);
        if let Some(times) = info["last_activated"].as_object_mut() {
            for time in times.values_mut() {
                if let Some(seconds) = time.as_f64() {
                    *time = json!(local_time(seconds));
                }
            }
        }
        Ok(info)
    }

    fn recap(&self) -> Result<Value, String> {
        let after = self.time("after")?.ok_or("after is required")?;
        let before = self.time("before")?.ok_or("before is required")?;
        let requested = self.text("cameras").unwrap_or("all").split(',');
        let requested = requested.map(|c| c.trim().to_string());
        let cameras = self.cameras(requested.filter(|c| !c.is_empty()).collect())?;
        let severity = self.text("severity");
        type Row = (String, f64, Option<f64>, String, String);
        let mut rows: Vec<Row> = self
            .db()?
            .query(|conn| {
                let mut statement = conn.prepare(
                    "SELECT camera, start_time, end_time, severity, data FROM reviewsegment
                     WHERE start_time < ?1 AND (end_time IS NULL OR end_time > ?2)
                       AND camera IN (SELECT value FROM json_each(?3))
                       AND (?4 IS NULL OR severity = ?4)
                     ORDER BY start_time LIMIT ?5",
                )?;
                let cameras = json!(cameras).to_string();
                let limit = MAX_RECAP as i64 + 1;
                statement
                    .query_map(
                        rusqlite::params![before, after, cameras, severity, limit],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )?
                    .collect()
            })
            .map_err(|e| e.to_string())?;
        if rows.is_empty() {
            return Ok(json!({
                "events": [],
                "message": "No activity was found during this time period.",
            }));
        }
        let truncated = rows.len() > MAX_RECAP;
        rows.truncate(MAX_RECAP);
        let events: Vec<Value> = rows.into_iter().map(recap_entry).collect();
        let mut result = json!({ "events": events });
        if truncated {
            result["message"] = json!(format!(
                "Only the first {MAX_RECAP} are listed. Ask for a later period to see the rest."
            ));
        }
        Ok(result)
    }

    fn export_cases(&self) -> Result<Value, String> {
        let counts: BTreeMap<String, i64> = self
            .db()?
            .query(|conn| {
                conn.prepare(
                    "SELECT export_case_id, COUNT(*) FROM export
                     WHERE export_case_id IS NOT NULL GROUP BY export_case_id",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
            })
            .map_err(|e| e.to_string())?;
        let cases: Vec<Value> = export::cases(&self.db()?)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|case| {
                let count = case["id"].as_str().and_then(|id| counts.get(id));
                json!({
                    "id": case["id"],
                    "name": case["name"],
                    "description": case["description"],
                    "created_at_local": case["created_at"].as_f64().map(local_time),
                    "export_count": count.unwrap_or(&0),
                })
            })
            .collect();
        if cases.is_empty() {
            return Ok(json!({ "cases": [], "message": "No export cases exist yet." }));
        }
        Ok(json!({ "cases": cases }))
    }

    fn create_export(&self) -> Result<Value, String> {
        let missing = "camera, start_time, and end_time are all required";
        let camera = self.text("camera").ok_or(missing)?;
        let start = self.time("start_time")?.ok_or(missing)?;
        let end = self.time("end_time")?.ok_or(missing)?;
        self.check_camera(camera)?;
        if end <= start {
            return Err("end_time must be after start_time".to_string());
        }
        let source = self.text("source").unwrap_or("recordings");
        let body = serde_json::from_value(json!({
            "source": source,
            "name": self.text("name"),
            "export_case_id": self.text("export_case_id"),
        }))
        .map_err(|_| "source must be 'recordings' or 'preview'")?;
        let span = (start, end);
        let camera_name = camera.to_string();
        let queued = export::queue_export(self.state, self.headers, camera_name, span, body, false)
            .unwrap_or_else(|response| response);
        let queued = reply(queued)?;
        Ok(json!({
            "success": true,
            "export_id": queued["export_id"],
            "status": "queued",
            "camera": camera,
            "source": source,
            "start_time_local": local_time(start),
            "end_time_local": local_time(end),
            "message": "Export queued. It will appear on the Export page when finished.",
        }))
    }

    fn event_image(&self) -> Result<ToolOutput, String> {
        let id = self.text("event_id").ok_or("event_id is required")?;
        let mut kind = self.text("image").unwrap_or("thumbnail");
        if !["thumbnail", "snapshot"].contains(&kind) {
            return Err("image must be 'thumbnail' or 'snapshot'".to_string());
        }
        let event = self.event(&self.db()?, id)?;
        if !self.sees_images() {
            return Err(
                "The configured chat model does not support vision, so images cannot be viewed"
                    .to_string(),
            );
        }

        let image = |response| {
            let (status, body) = read_response(response);
            status.is_success().then_some(body)
        };
        let mut jpeg = None;
        let mut value = brief(&with_local_times(event.clone()));
        if kind == "snapshot" {
            let found = media::snapshot_jpeg(self.state, self.headers, id, LIVE_HEIGHT);
            jpeg = image(found);
            if jpeg.is_none() {
                value["note"] = json!("Snapshot not available; returning the thumbnail instead.");
                kind = "thumbnail";
            }
        }
        let jpeg = jpeg
            .or_else(|| image(media::thumbnail_jpeg(self.state, self.headers, id)))
            .ok_or_else(|| format!("No image is available for event {id}"))?;
        value["image"] = json!(kind);
        if let Some(text) = event["data"]["description"].as_str() {
            value["description"] = json!(text);
        }
        let name = event["sub_label"].as_str().or(event["label"].as_str());
        let caption = format!(
            "Here is the {kind} for event {id} ({} on {}).",
            name.unwrap_or("object"),
            event["camera"].as_str().unwrap_or("unknown"),
        );
        Ok(ToolOutput {
            value,
            image: Some((caption, data_url(&jpeg))),
        })
    }
}

fn folders(dir: &std::path::Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let names: HashSet<String> = entries
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.into_iter().collect()
}

fn recap_entry(
    (camera, start, end, severity, data): (String, f64, Option<f64>, String, String),
) -> Value {
    let data: Value = serde_json::from_str(&data).unwrap_or(Value::Null);
    let mut entry = json!({
        "camera": camera,
        "severity": severity,
        "start_time_local": local_time(start),
        "duration_seconds": end.map(|end| (end - start).round() as i64),
    });
    let metadata = &data["metadata"];
    let filled = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
    if filled(&metadata["title"]) {
        entry["title"] = metadata["title"].clone();
    }
    if let Some(threat) = metadata["potential_threat_level"].as_i64() {
        entry["threat_level"] = match threat {
            0 => json!("normal"),
            1 => json!("needs_review"),
            2 => json!("security_concern"),
            other => json!(other),
        };
    }
    if filled(&metadata["scene"]) {
        entry["description"] = metadata["scene"].clone();
        return entry;
    }
    for key in ["objects", "zones", "audio"] {
        if data[key].as_array().is_some_and(|items| !items.is_empty()) {
            entry[key] = data[key].clone();
        }
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_read_as_server_local_time() {
        let time = parse_time("2025-03-15T08:00:00Z").unwrap();
        assert_eq!(local_time(time), "2025-03-15 08:00:00 AM");
        assert_eq!(parse_time("2025-03-15T08:00:00"), Some(time));
        assert_eq!(parse_time("2025-03-15T08:00"), Some(time));
        assert_eq!(parse_time("2025-03-15T08:00:00.250Z"), Some(time));
        assert_eq!(parse_time("yesterday"), None);
    }

    #[test]
    fn zones_match_by_id_or_friendly_name() {
        let config: FrigateConfig = serde_json::from_value(json!({ "cameras": { "front": {
            "ffmpeg": { "inputs": [{ "path": "rtsp://127.0.0.1/x", "roles": ["detect"] }] },
            "zones": {
                "front_walk": { "friendly_name": "Front Walkway", "coordinates": "0,0,1,0,1,1" },
                "back_yard": { "coordinates": "0,0,1,0,1,1" },
            },
        } } }))
        .unwrap();
        let zones = ["front walkway", "Back Yard", "FRONT_WALK", "moon"];
        let zones = zones.map(String::from).to_vec();
        assert_eq!(
            resolve_zones(zones, &config, &["front".to_string()]),
            ["front_walk", "back_yard", "front_walk", "moon"]
        );
    }
}
