//! Describes tracked objects and review items with the `descriptions` provider.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64_STD;
use frigate_config::types::{CameraConfig, ObjectGenAiConfig, ReviewGenAiConfig};
use rusqlite::{OptionalExtension, params, params_from_iter};
use serde_json::{Value, json};

use super::ProviderClient;
use super::annotations::{self, Motion, TrackedEvent, title_case};
use super::prompts::{self, ReviewContext};
use crate::api::state::ApiState;
use crate::bookkeeping::review::ShmFrameReader;
use crate::bookkeeping::stats::GenAiStatsCache;
use crate::db::CoreDb;
use crate::images;

const MAX_THUMBNAILS: usize = 10;
const THUMBNAIL_SIZE: u32 = 500;
const MAX_IMAGE_TOKENS: usize = 24_000;
const PROMPT_TOKENS: usize = 4_100;
const MIN_FRAMES: usize = 3;
const MAX_ANNOTATED_FRAMES: usize = 28;
const RECORDING_HEIGHT: u32 = 480;
const PREVIEW_HEIGHT: u32 = 180;
const DELIVERY_NAMES: [(&str, &str); 14] = [
    ("amazon", "Amazon"),
    ("an_post", "An Post"),
    ("canada_post", "Canada Post"),
    ("dhl", "DHL"),
    ("dpd", "DPD"),
    ("fedex", "FedEx"),
    ("gls", "GLS"),
    ("nzpost", "NZ Post"),
    ("postnl", "PostNL"),
    ("postnord", "PostNord"),
    ("purolator", "Purolator"),
    ("royal_mail", "Royal Mail"),
    ("ups", "UPS"),
    ("usps", "USPS"),
];

type Error = Box<dyn std::error::Error + Send + Sync>;

#[derive(Default)]
struct Tracked {
    thumbnails: Vec<Vec<u8>>,
    asked_early: bool,
}

/// The images of objects in view, by event.
static TRACKED: Mutex<Option<HashMap<String, Tracked>>> = Mutex::new(None);

fn tracked<R>(f: impl FnOnce(&mut HashMap<String, Tracked>) -> R) -> R {
    f(TRACKED.lock().unwrap().get_or_insert_default())
}

pub fn start(api: ApiState) {
    std::thread::Builder::new()
        .name("genai_descriptions".to_string())
        .spawn(move || run(&api))
        .expect("spawn genai_descriptions");
}

fn run(api: &ApiState) {
    let socket = zmq::Context::new()
        .socket(zmq::SUB)
        .expect("descriptions SUB socket");
    for topic in ["event/update", "event/finalized", "review/"] {
        let _ = socket.set_subscribe(topic.as_bytes());
    }
    if let Err(e) = socket.connect(&api.cfg().ipc.proxy_sub) {
        crate::error!("GenAI descriptions can't listen for events: {e}");
        return;
    }
    let mut frames = ShmFrameReader::new();
    loop {
        let message = match socket.recv_string(0) {
            Ok(message) => message.unwrap_or_default(),
            Err(zmq::Error::EINTR) => continue,
            Err(e) => {
                crate::error!("GenAI descriptions stopped listening: {e}");
                return;
            }
        };
        let Some((topic, payload)) = message.split_once(' ') else {
            continue;
        };
        if !api.genai.has_role("descriptions") {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        match topic {
            "event/update" => object_updated(api, &mut frames, &payload),
            "event/finalized" => object_ended(api, &payload),
            _ if payload["type"] == "end" => review_ended(api, &payload["after"]),
            _ => {}
        }
    }
}

fn camera(api: &ApiState, name: &str) -> Option<CameraConfig> {
    api.full_config.read().unwrap().cameras.get(name).cloned()
}

fn client(api: &ApiState) -> Result<ProviderClient, Error> {
    let client = api.genai.client_for_role("descriptions");
    Ok(client
        .ok_or("no GenAI provider has the descriptions role")?
        .2)
}

fn spawn(what: String, work: impl FnOnce() -> Result<(), Error> + Send + 'static) {
    std::thread::spawn(move || {
        if let Err(e) = work() {
            crate::warning!("Failed to describe {what}: {e}");
        }
    });
}

fn wanted(config: &ObjectGenAiConfig, label: &str, zones: &Value) -> bool {
    let in_zone = |zone: &Value| {
        let zone = zone.as_str().unwrap_or_default();
        config.required_zones.iter().any(|z| z == zone)
    };
    (config.objects.is_empty() || config.objects.iter().any(|l| l == label))
        && (config.required_zones.is_empty()
            || zones.as_array().is_some_and(|z| z.iter().any(in_zone)))
}

fn object_updated(api: &ApiState, reader: &mut ShmFrameReader, update: &Value) {
    let (Some("tracked_object"), Some(name), Some(frame), Some(time)) = (
        update[0].as_str(),
        update[2].as_str(),
        update[3].as_str(),
        update[5].as_f64(),
    ) else {
        return;
    };
    let object = &update[4];
    let (Some(id), Some(config)) = (object["id"].as_str(), camera(api, name)) else {
        return;
    };
    let genai = &config.objects.genai;
    if update[1] == "end" || !genai.enabled || object["stationary"] == true {
        return;
    }
    let size = (
        config.detect.width.unwrap_or(1280),
        config.detect.height.unwrap_or(720),
    );
    let Some(thumbnail) = reader
        .read_frame(name, frame, time)
        .and_then(|yuv| thumbnail(&yuv, size, &object["box"]))
    else {
        return;
    };
    let count = tracked(|all| {
        let thumbnails = &mut all.entry(id.to_string()).or_default().thumbnails;
        if thumbnails.len() >= MAX_THUMBNAILS {
            thumbnails.remove(1);
        }
        thumbnails.push(thumbnail);
        thumbnails.len()
    });
    let label = object["label"].as_str().unwrap_or_default();
    if genai
        .send_triggers
        .after_significant_updates
        .is_none_or(|updates| count < updates)
        || object["has_clip"] != true
        || object["has_snapshot"] != true
        || !wanted(genai, label, &object["entered_zones"])
    {
        return;
    }
    let images = tracked(|all| {
        let entry = all.get_mut(id)?;
        (!std::mem::replace(&mut entry.asked_early, true)).then(|| entry.thumbnails.clone())
    });
    if let Some(images) = images {
        let (api, id, genai) = (api.clone(), id.to_string(), genai.clone());
        spawn(format!("object {id}"), move || {
            describe_object(&api, &id, &genai, &images)
        });
    }
}

/// The square around `bbox`, as JPEG.
fn thumbnail(yuv: &[u8], (width, height): (u32, u32), bbox: &Value) -> Option<Vec<u8>> {
    let side = |i: usize| bbox[i].as_f64();
    let area = [side(0)?, side(1)?, side(2)?, side(3)?];
    let square = images::square_around(area, 1.4, THUMBNAIL_SIZE, (width, height));
    let region = images::rgb_region(yuv, width, height, Some(square))?;
    let scaled = THUMBNAIL_SIZE * region.width() / region.height();
    let resized = image::imageops::resize(
        &region,
        scaled.max(1),
        THUMBNAIL_SIZE,
        image::imageops::FilterType::Triangle,
    );
    images::jpeg(&resized.into(), 95)
}

fn object_ended(api: &ApiState, ended: &Value) {
    let (Some(id), Some(name)) = (ended[0].as_str(), ended[1].as_str()) else {
        return;
    };
    let thumbnails = tracked(|all| all.remove(id)).unwrap_or_default().thumbnails;
    let Some(genai) = camera(api, name).map(|c| c.objects.genai) else {
        return;
    };
    if ended[2] != true || !genai.enabled || !genai.send_triggers.tracked_object_end {
        return;
    }
    let (api, id) = (api.clone(), id.to_string());
    spawn(format!("object {id}"), move || {
        let event = event(&api, &id)?;
        let label = event["label"].as_str().unwrap_or_default();
        if event["data"]["type"] != "object" || !wanted(&genai, label, &event["zones"]) {
            return Ok(());
        }
        let images = object_images(&api, &event, thumbnails, genai.use_snapshot)?;
        describe_object(&api, &id, &genai, &images)
    });
}

pub fn regenerate_event(api: ApiState, id: String, source: String) {
    spawn(format!("object {id}"), move || {
        let event = event(&api, &id)?;
        let name = event["camera"].as_str().unwrap_or_default();
        let genai = camera(&api, name)
            .ok_or("its camera no longer exists")?
            .objects
            .genai;
        let thumbnails = tracked(|all| all.get(&id).map(|t| t.thumbnails.clone()));
        let images = object_images(
            &api,
            &event,
            thumbnails.unwrap_or_default(),
            source == "snapshot",
        )?;
        describe_object(&api, &id, &genai, &images)
    });
}

fn event(api: &ApiState, id: &str) -> Result<Value, Error> {
    let db = api.bookkeeping.db().ok_or("the database is unavailable")?;
    let event = db.query(|conn| {
        conn.query_row("SELECT * FROM event WHERE id = ?1", params![id], |row| {
            let mut event = serde_json::Map::new();
            for (index, column) in row.as_ref().column_names().enumerate() {
                let value = match row.get_ref(index)? {
                    rusqlite::types::ValueRef::Integer(v) => json!(v),
                    rusqlite::types::ValueRef::Real(v) => json!(v),
                    rusqlite::types::ValueRef::Text(v) => json!(String::from_utf8_lossy(v)),
                    _ => Value::Null,
                };
                event.insert(column.to_string(), value);
            }
            for key in ["data", "zones"] {
                let text = event.get(key).and_then(Value::as_str);
                let parsed = text.and_then(|t| serde_json::from_str(t).ok());
                event.insert(key.to_string(), parsed.unwrap_or(Value::Null));
            }
            Ok(Value::Object(event))
        })
        .optional()
    })?;
    Ok(event.ok_or("it no longer exists")?)
}

fn object_images(
    api: &ApiState,
    event: &Value,
    thumbnails: Vec<Vec<u8>>,
    snapshot: bool,
) -> Result<Vec<Vec<u8>>, Error> {
    let cfg = api.cfg();
    let (id, camera) = (
        event["id"].as_str().unwrap_or_default(),
        event["camera"].as_str().unwrap_or_default(),
    );
    if snapshot && event["has_snapshot"].as_i64() == Some(1) {
        let saved = ["-clean.webp", "-clean.png", ".jpg"]
            .iter()
            .find_map(|end| std::fs::read(cfg.clips_dir.join(format!("{camera}-{id}{end}"))).ok())
            .ok_or("its snapshot is missing")?;
        let image = image::load_from_memory(&saved)?;
        let part = |i: usize, whole: f64| event["data"]["region"][i].as_f64().unwrap_or(whole);
        let (width, height) = (f64::from(image.width()), f64::from(image.height()));
        let cropped = image.crop_imm(
            (part(0, 0.0) * width) as u32,
            (part(1, 0.0) * height) as u32,
            (part(2, 1.0) * width) as u32,
            (part(3, 1.0) * height) as u32,
        );
        return Ok(vec![
            images::jpeg(&cropped, 95).ok_or("its snapshot can't be encoded")?,
        ]);
    }
    if !thumbnails.is_empty() {
        return Ok(thumbnails);
    }
    let file = cfg.thumb_dir.join(camera).join(format!("{id}.webp"));
    let stored = event["thumbnail"].as_str().filter(|t| !t.is_empty());
    let thumbnail = std::fs::read(file)
        .ok()
        .or_else(|| B64_STD.decode(stored?).ok())
        .and_then(images::to_jpeg)
        .ok_or("it has no thumbnail")?;
    Ok(vec![thumbnail])
}

fn describe_object(
    api: &ApiState,
    id: &str,
    genai: &ObjectGenAiConfig,
    images: &[Vec<u8>],
) -> Result<(), Error> {
    let event = event(api, id)?;
    let label = event["label"].as_str().unwrap_or_default();
    let template = genai.object_prompts.get(label).unwrap_or(&genai.prompt);
    let prompt = prompts::object_description(template, &event)?;
    if genai.debug_save_thumbnails {
        save(api, id, "prompt.txt", prompt.as_bytes());
        save_images(api, id, images);
    }
    let started = Instant::now();
    let description = client(api)?.send_vision(&prompt, images, &[], None)?;
    let description = description.trim();
    if description.is_empty() {
        return Err("the provider sent an empty reply".into());
    }
    record(api, started, |stats| {
        (
            &mut stats.object_description_speed,
            &mut stats.object_description_dps,
        )
    });
    crate::ipc::update_event_description(
        &json!({ "id": id, "description": description }),
        &api.dispatcher,
        &api.bookkeeping,
    );
    let searchable = api.full_config.read().unwrap().semantic_search.enabled;
    if searchable {
        let request = json!({ "id": id, "description": description, "upsert": true });
        api.embeddings.request("embed_description", request)?;
    }
    Ok(())
}

fn save(api: &ApiState, id: &str, name: &str, content: &[u8]) {
    let dir = api.cfg().clips_dir.join("genai-requests").join(id);
    if let Err(e) =
        std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(dir.join(name), content))
    {
        crate::warning!("Failed to save the GenAI request of {id}: {e}");
    }
}

fn save_images(api: &ApiState, id: &str, images: &[Vec<u8>]) {
    for (index, image) in images.iter().enumerate() {
        save(api, id, &format!("{index}.jpg"), image);
    }
}

/// Update the average time in ms and the number per second over ten seconds.
fn record(
    api: &ApiState,
    started: Instant,
    pick: impl Fn(&mut GenAiStatsCache) -> (&mut f64, &mut f64),
) {
    static RECENT: Mutex<Vec<(usize, Instant)>> = Mutex::new(Vec::new());
    static STATS: Mutex<GenAiStatsCache> = Mutex::new(GenAiStatsCache {
        review_description_speed: 0.0,
        review_description_dps: 0.0,
        object_description_speed: 0.0,
        object_description_dps: 0.0,
    });
    let mut stats = STATS.lock().unwrap();
    let mut probe = GenAiStatsCache::default();
    *pick(&mut probe).0 = 1.0;
    let kind = usize::from(probe.object_description_speed == 1.0);
    let mut recent = RECENT.lock().unwrap();
    recent.push((kind, Instant::now()));
    recent.retain(|(_, at)| at.elapsed() < Duration::from_secs(10));
    let count = recent.iter().filter(|(k, _)| *k == kind).count();
    let (speed, dps) = pick(&mut stats);
    let took = started.elapsed().as_secs_f64() * 1000.0;
    *speed = if *speed == 0.0 {
        took
    } else {
        (*speed * 9.0 + took) / 10.0
    };
    *dps = count as f64 / 10.0;
    if let Some(emitter) = api.bookkeeping.stats() {
        emitter.update_genai_stats(stats.clone());
    }
}

struct Review {
    id: String,
    camera: String,
    start: f64,
    end: f64,
    thumbnail: PathBuf,
    data: Value,
}

impl Review {
    fn load(db: &CoreDb, id: &str) -> Result<Self, Error> {
        let review = db.query(|conn| {
            conn.query_row(
                "SELECT camera, start_time, end_time, thumb_path, data FROM reviewsegment WHERE id = ?1",
                params![id],
                |row| {
                    let data: String = row.get(4)?;
                    Ok((
                        row.get::<_, Option<f64>>(2)?,
                        Self {
                            id: id.to_string(),
                            camera: row.get(0)?,
                            start: row.get(1)?,
                            end: 0.0,
                            thumbnail: PathBuf::from(row.get::<_, String>(3)?),
                            data: serde_json::from_str(&data).unwrap_or(Value::Null),
                        },
                    ))
                },
            )
            .optional()
        })?;
        let (end, review) = review.ok_or("it no longer exists")?;
        let end = end.ok_or("it has not ended yet")?;
        Ok(Self { end, ..review })
    }

    fn state_changes(&self) -> Vec<Value> {
        let changes = self.data["classification_state_changes"].as_array();
        let mut changes = changes.cloned().unwrap_or_default();
        let time = |change: &Value| change["timestamp"].as_f64().unwrap_or(0.0);
        changes.sort_by(|a, b| time(a).total_cmp(&time(b)));
        changes
    }

    fn detections(&self) -> Vec<String> {
        strings(&self.data["detections"])
    }
}

fn strings(list: &Value) -> Vec<String> {
    let items = list.as_array().into_iter().flatten();
    items.filter_map(|v| v.as_str().map(String::from)).collect()
}

fn review_ended(api: &ApiState, after: &Value) {
    let (Some(id), Some(name)) = (after["id"].as_str(), after["camera"].as_str()) else {
        return;
    };
    let Some(genai) = camera(api, name).map(|c| c.review.genai) else {
        return;
    };
    let wanted = match after["severity"].as_str() {
        Some("alert") => genai.alerts,
        _ => genai.detections,
    };
    if !genai.enabled || !wanted {
        return;
    }
    let (api, id) = (api.clone(), id.to_string());
    spawn(format!("review item {id}"), move || {
        let db = api.bookkeeping.db().ok_or("the database is unavailable")?;
        let review = Review::load(&db, &id)?;
        let recordings = genai.image_source == "recordings";
        describe_review(&api, &db, &review, recordings, true)
    });
}

/// Previews are gone or compressed by now, so this takes frames from recordings.
pub fn regenerate_review(api: ApiState, id: String) {
    spawn(format!("review item {id}"), move || {
        let db = api.bookkeeping.db().ok_or("the database is unavailable")?;
        let review = Review::load(&db, &id)?;
        describe_review(&api, &db, &review, true, false)
    });
}

fn describe_review(
    api: &ApiState,
    db: &CoreDb,
    review: &Review,
    recordings: bool,
    previews: bool,
) -> Result<(), Error> {
    let camera = camera(api, &review.camera).ok_or("its camera no longer exists")?;
    let genai = &camera.review.genai;
    let client = client(api)?;
    let mut frames = Vec::new();
    if recordings {
        frames = recording_frames(api, db, &client, &camera, review);
        if frames.is_empty() && !previews {
            return Err("there are no recordings of it".into());
        }
    }
    if frames.is_empty() {
        frames = preview_frames(api, &client, &camera, review);
    }
    if frames.is_empty() {
        return Err("there are no images of it".into());
    }

    let changes = review.state_changes();
    let (times, images): (Vec<f64>, Vec<Vec<u8>>) = frames.into_iter().unzip();
    let captions = if genai.frame_mode == "annotated_frames" {
        let (events, motions) = tracking(db, &review.detections())?;
        annotations::frame_captions(&events, &motions, &changes, &times)
    } else {
        Vec::new()
    };
    let context = review_context(api, db, &camera, review, &changes)?;
    let prompt = prompts::review_description(&context, images.len(), !captions.is_empty());
    let schema = prompts::review_schema(!genai.additional_concerns.is_empty());
    if genai.debug_save_thumbnails {
        save(api, &review.id, "prompt.txt", prompt.as_bytes());
        save_images(api, &review.id, &images);
        for (index, caption) in captions.iter().enumerate() {
            save(api, &review.id, &format!("{index}.txt"), caption.as_bytes());
        }
    }

    let started = Instant::now();
    let reply = client.send_vision(&prompt, &images, &captions, Some(&schema))?;
    record(api, started, |stats| {
        (
            &mut stats.review_description_speed,
            &mut stats.review_description_dps,
        )
    });
    if genai.debug_save_thumbnails {
        save(api, &review.id, "response.txt", reply.as_bytes());
    }
    let verified = context.objects.iter().any(|object| object.contains('←'));
    let metadata = parse_metadata(&reply, &context.start, verified)?;
    store_metadata(api, db, &review.id, metadata)
}

pub(super) fn strip_code_fence(reply: &str) -> &str {
    let reply = reply.trim();
    let Some(rest) = reply.strip_prefix("```") else {
        return reply;
    };
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
    rest.strip_suffix("```").unwrap_or(rest).trim()
}

fn parse_metadata(reply: &str, start: &str, verified: bool) -> Result<Value, Error> {
    let raw: Value = serde_json::from_str(strip_code_fence(reply))?;
    let text = |key: &str| -> Result<String, Error> {
        let text = raw[key].as_str().map(str::trim).filter(|t| !t.is_empty());
        Ok(text.ok_or(format!("the reply has no {key}"))?.to_string())
    };
    let title = text("title")?;
    let mut letters = title.chars();
    let title = letters
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
        + letters.as_str();
    let confidence = raw["confidence"].as_f64().unwrap_or(0.0).max(0.0);
    let confidence = if confidence > 1.0 {
        (confidence / 100.0).min(1.0)
    } else {
        confidence
    };
    let level = raw["potential_threat_level"]
        .as_f64()
        .ok_or("the reply has no potential_threat_level")?;
    let level = if verified {
        0
    } else {
        level.clamp(0.0, 2.0) as i64
    };
    Ok(json!({
        "observations": strings(&raw["observations"]),
        "scene": text("scene")?,
        "title": title,
        "shortSummary": text("shortSummary")?,
        "confidence": confidence,
        "potential_threat_level": level,
        "other_concerns": raw.get("other_concerns").filter(|c| c.is_array()),
        "time": start,
    }))
}

fn store_metadata(api: &ApiState, db: &CoreDb, id: &str, metadata: Value) -> Result<(), Error> {
    let (before, after) = {
        let mut conn = db.lock();
        let tx = conn.transaction()?;
        let before = tx.query_row(
            "SELECT id, camera, start_time, end_time, severity, thumb_path, data FROM reviewsegment WHERE id = ?1",
            params![id],
            |row| {
                Ok(json!({
                    "id": row.get::<_, String>(0)?,
                    "camera": row.get::<_, String>(1)?,
                    "start_time": row.get::<_, f64>(2)?,
                    "end_time": row.get::<_, Option<f64>>(3)?,
                    "severity": row.get::<_, String>(4)?,
                    "thumb_path": row.get::<_, String>(5)?,
                    "data": serde_json::from_str::<Value>(&row.get::<_, String>(6)?).unwrap_or(json!({})),
                }))
            },
        )?;
        let mut after = before.clone();
        after["data"]["metadata"] = metadata;
        tx.execute(
            "UPDATE reviewsegment SET data = ?1 WHERE id = ?2",
            params![after["data"].to_string(), id],
        )?;
        tx.commit()?;
        (before, after)
    };
    let update = json!({ "type": "genai", "before": before, "after": after });
    api.dispatcher.publish(
        "reviews",
        Value::String(update.to_string()),
        false,
        false,
        false,
    );
    Ok(())
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

fn tracking(db: &CoreDb, ids: &[String]) -> Result<(Vec<TrackedEvent>, Vec<Motion>), Error> {
    if ids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let list = placeholders(ids.len());
    Ok(db.query(|conn| {
        let events = conn
            .prepare(&format!(
                "SELECT id, label, sub_label, start_time, end_time, data FROM event WHERE id IN ({list}) ORDER BY start_time"
            ))?
            .query_map(params_from_iter(ids), |row| {
                let data: Option<String> = row.get(5)?;
                let data = data.and_then(|d| serde_json::from_str::<Value>(&d).ok());
                Ok(TrackedEvent {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    sub_label: row.get(2)?,
                    start: row.get(3)?,
                    end: row.get(4)?,
                    path: data.map_or(Value::Null, |mut d| d["path_data"].take()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let motions = conn
            .prepare(&format!(
                "SELECT source_id, timestamp, class_type FROM timeline WHERE source_id IN ({list}) AND class_type IN ('stationary', 'active')"
            ))?
            .query_map(params_from_iter(ids), |row| {
                Ok(Motion {
                    event_id: row.get(0)?,
                    time: row.get(1)?,
                    stationary: row.get::<_, String>(2)? == "stationary",
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((events, motions))
    })?)
}

fn local_time(time: f64, format: &str) -> String {
    jiff::Timestamp::from_second(time as i64)
        .map(|t| {
            t.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime(format)
                .to_string()
        })
        .unwrap_or_default()
}

fn camera_name(name: &str, camera: Option<&CameraConfig>) -> String {
    let friendly = camera.and_then(|c| c.friendly_name.clone());
    friendly
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| title_case(name))
}

fn review_context<'a>(
    api: &ApiState,
    db: &CoreDb,
    camera: &'a CameraConfig,
    review: &Review,
    changes: &[Value],
) -> Result<ReviewContext<'a>, Error> {
    let genai: &ReviewGenAiConfig = &camera.review.genai;
    let zones = strings(&review.data["zones"])
        .iter()
        .filter_map(|name| {
            let zone = camera.zones.get(name)?;
            Some(
                zone.friendly_name
                    .clone()
                    .unwrap_or_else(|| title_case(name)),
            )
        })
        .collect();

    let cfg = api.cfg();
    let attribute = |label: &str| cfg.all_attributes.iter().any(|a| a == label);
    let (events, _) = tracking(db, &review.detections())?;
    let mut objects: Vec<String> = events
        .iter()
        .filter_map(|event| {
            let name = event.sub_label.as_deref()?;
            (!name.is_empty() && !attribute(name))
                .then(|| format!("{} ← {}", title_case(name), event.label.replace('_', " ")))
        })
        .collect();
    let known = crate::supervision::inference::known_labels(&api.full_config.read().unwrap());
    for label in strings(&review.data["objects"]) {
        if label.contains("-verified") || !(known.contains(&label) || attribute(&label)) {
            continue;
        }
        let plain = label.replace('_', " ");
        objects.push(if attribute(&label) {
            let name = DELIVERY_NAMES.iter().find(|(l, _)| *l == label);
            format!(
                "{} (delivery/service)",
                name.map_or(plain.as_str(), |n| n.1)
            )
        } else {
            plain
        });
    }

    let state_changes = changes
        .iter()
        .map(|change| {
            let time = change["timestamp"].as_f64().unwrap_or(review.start);
            let when = if time < review.start {
                "just before the activity started".to_string()
            } else if time > review.end {
                "after the activity ended".to_string()
            } else {
                format!("{:.0}s into the activity", time - review.start)
            };
            format!("{}, {when}", annotations::state_change(change))
        })
        .collect();
    Ok(ReviewContext {
        camera: camera_name(&review.camera, Some(camera)),
        start: local_time(review.start, "%A, %I:%M %p"),
        duration: (review.end - review.start).round() as i64,
        zones,
        objects,
        state_changes,
        concerns: &genai.additional_concerns,
        activity: &genai.activity_context_prompt,
        language: genai
            .preferred_language
            .as_deref()
            .filter(|l| !l.is_empty()),
        style: &genai.response_style,
    })
}

/// How many frames fit the model, without sending more than one a second.
fn frame_count(client: &ProviderClient, camera: &CameraConfig, seconds: f64, short: u32) -> usize {
    let aspect = match (camera.detect.width, camera.detect.height) {
        (Some(width), Some(height)) if width > 0 && height > 0 => {
            f64::from(width) / f64::from(height)
        }
        _ => 16.0 / 9.0,
    };
    let long = (f64::from(short) * aspect.max(1.0 / aspect)) as u32;
    let (width, height) = if aspect >= 1.0 {
        (long, short)
    } else {
        (short, long)
    };
    let budget = client
        .context_size()
        .saturating_sub(PROMPT_TOKENS)
        .min(MAX_IMAGE_TOKENS);
    let mut count = (budget as f64 / client.image_tokens(width, height)).min(seconds) as usize;
    if camera.review.genai.frame_mode == "annotated_frames" {
        count = count.min(MAX_ANNOTATED_FRAMES);
    }
    count.max(MIN_FRAMES)
}

fn spread(from: f64, to: f64, count: usize) -> impl Iterator<Item = f64> {
    let step = (to - from) / (count.max(2) - 1) as f64;
    (0..count).map(move |i| from + step * i as f64)
}

fn recording_frames(
    api: &ApiState,
    db: &CoreDb,
    client: &ProviderClient,
    camera: &CameraConfig,
    review: &Review,
) -> Vec<(f64, Vec<u8>)> {
    // Process one review at a time because each frame starts an FFmpeg process.
    static TURN: Mutex<()> = Mutex::new(());

    let duration = review.end - review.start;
    let padding = (duration * 0.1).max((10.0 - duration) / 2.0).min(5.0);
    let (start, end) = (review.start - padding, review.end + padding);
    let count = frame_count(client, camera, end - start, RECORDING_HEIGHT);
    let ffmpeg = api.cfg().ffmpeg_path.clone();
    let frame = |time: f64| -> Option<Vec<u8>> {
        let (path, from): (String, f64) = db
            .query(|conn| {
                conn.query_row(
                    "SELECT path, start_time FROM recordings
                     WHERE camera = ?1 AND stream_type = 'main' AND start_time <= ?2 AND end_time >= ?2
                     ORDER BY start_time DESC LIMIT 1",
                    params![review.camera, time],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
            })
            .ok()??;
        images::video_frame(&ffmpeg, &path, time - from, Some(RECORDING_HEIGHT), "mjpeg")
    };
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    spread(start, end, count)
        .filter_map(|time| Some((time, frame(time).or_else(|| frame(time.ceil()))?)))
        .collect()
}

fn preview_frames(
    api: &ApiState,
    client: &ProviderClient,
    camera: &CameraConfig,
    review: &Review,
) -> Vec<(f64, Vec<u8>)> {
    let all = crate::api::preview::camera_preview_frames(&api.cfg().cache_dir, &review.camera);
    // Include adjacent frames because previews are only captured on motion.
    let from = all
        .partition_point(|(time, _)| *time < review.start)
        .saturating_sub(1);
    let to = all.partition_point(|(time, _)| *time <= review.end) + 1;
    let mut frames = all
        .get(from..to.min(all.len()))
        .unwrap_or_default()
        .to_vec();
    let count = frame_count(client, camera, review.end - review.start, PREVIEW_HEIGHT);
    if frames.len() > count {
        frames = spread(0.0, (frames.len() - 1) as f64, count)
            .map(|index| frames[index.round() as usize].clone())
            .collect();
    }
    if frames.is_empty() {
        frames.push((review.start, review.thumbnail.clone()));
    }
    frames
        .into_iter()
        .filter_map(|(time, path)| Some((time, images::to_jpeg(std::fs::read(path).ok()?)?)))
        .collect()
}

struct Described {
    camera: String,
    start: f64,
    end: f64,
    metadata: Value,
    state_changes: Vec<String>,
}

impl Described {
    fn important(&self) -> bool {
        self.metadata["potential_threat_level"].as_f64() > Some(0.0)
            || !strings(&self.metadata["other_concerns"]).is_empty()
    }

    fn item(&self) -> Value {
        let mut item = self.metadata.clone();
        item["camera"] = json!(self.camera);
        item["start_time"] = json!(self.start);
        item["end_time"] = json!(self.end);
        if !self.state_changes.is_empty() {
            item["state_changes"] = json!(self.state_changes);
        }
        item
    }
}

/// Every important item, with what other cameras saw meanwhile.
fn with_context(items: &[Described]) -> Vec<Value> {
    items
        .iter()
        .filter(|item| item.important())
        .map(|main| {
            let mut seen: Vec<&str> = Vec::new();
            let mut context = Vec::new();
            for other in items {
                let meanwhile = other.start < main.end && main.start < other.end;
                if other.camera == main.camera || other.important() || !meanwhile {
                    continue;
                }
                if seen.contains(&other.camera.as_str()) && other.state_changes.is_empty() {
                    continue;
                }
                seen.push(&other.camera);
                context.push(other.item());
            }
            let mut item = main.item();
            item["context"] = json!(context);
            item
        })
        .collect()
}

pub fn summarize(api: &ApiState, start: f64, end: f64) -> Result<String, String> {
    let summary = || -> Result<String, Error> {
        let db = api.bookkeeping.db().ok_or("the database is unavailable")?;
        let config = api.full_config.read().unwrap().clone();
        let items = db.query(|conn| {
            conn.prepare(
                "SELECT id, camera, start_time, end_time, data FROM reviewsegment
                 WHERE start_time < ?2 AND end_time > ?1
                   AND json_extract(data, '$.metadata') IS NOT NULL
                 ORDER BY start_time",
            )?
            .query_map(params![start, end], |row| {
                let data: String = row.get(4)?;
                let mut review = Review {
                    id: row.get(0)?,
                    camera: row.get(1)?,
                    start: row.get(2)?,
                    end: row.get(3)?,
                    thumbnail: PathBuf::new(),
                    data: serde_json::from_str(&data).unwrap_or(json!({})),
                };
                let changes = review.state_changes();
                Ok(Described {
                    camera: camera_name(&review.camera, config.cameras.get(&review.camera)),
                    start: review.start,
                    end: review.end,
                    metadata: review.data["metadata"].take(),
                    state_changes: changes.iter().map(annotations::state_change).collect(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })?;
        if items.is_empty() {
            return Ok("No activity was found during this time period.".to_string());
        }
        let events = with_context(&items);
        if events.is_empty() {
            return Ok("No concerns were found during this time period.".to_string());
        }
        let genai = &config.review.genai;
        let format = "%B %d, %Y at %I:%M %p";
        let range = format!(
            "{} to {}",
            local_time(start, format),
            local_time(end, format)
        );
        let prompt = prompts::review_summary(&range, &events, genai.preferred_language.as_deref());
        let folder = format!("{start}-{end}");
        if genai.debug_save_thumbnails {
            save(api, &folder, "prompt.txt", prompt.as_bytes());
        }
        let reply = client(api)?.send_vision(&prompt, &[], &[], None)?;
        if genai.debug_save_thumbnails {
            save(api, &folder, "response.txt", reply.as_bytes());
        }
        if reply.trim().is_empty() {
            return Err("the provider sent an empty reply".into());
        }
        Ok(reply)
    };
    summary().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_become_metadata() {
        let reply = "```json\n{\"title\": \"person walks\", \"scene\": \"s\", \"shortSummary\": \"x\", \"confidence\": 85, \"potential_threat_level\": 2, \"observations\": [\"a\"]}\n```";
        let metadata = parse_metadata(reply, "Friday, 09:00 AM", false).unwrap();
        assert_eq!(metadata["title"], "Person walks");
        assert_eq!(metadata["confidence"], 0.85);
        assert_eq!(metadata["potential_threat_level"], 2);
        assert_eq!(metadata["other_concerns"], Value::Null);
        let known = parse_metadata(reply, "", true).unwrap();
        assert_eq!(known["potential_threat_level"], 0);
        assert!(parse_metadata("{\"title\": \"x\"}", "", false).is_err());
        assert!(parse_metadata("I can't help", "", false).is_err());
    }

    #[test]
    fn summaries_add_what_other_cameras_saw() {
        let item = |camera: &str, start: f64, level: i64| Described {
            camera: camera.into(),
            start,
            end: start + 10.0,
            metadata: json!({ "potential_threat_level": level }),
            state_changes: Vec::new(),
        };
        let items = [
            item("Door", 100.0, 1),
            item("Drive", 105.0, 0),
            item("Drive", 107.0, 0),
            item("Door", 106.0, 0),
            item("Back", 300.0, 0),
        ];
        let events = with_context(&items);
        assert_eq!(events.len(), 1);
        let context = events[0]["context"].as_array().unwrap();
        assert_eq!(context.len(), 1);
        assert_eq!(context[0]["camera"], "Drive");
    }

    #[test]
    fn objects_must_match_label_and_zone() {
        let config: ObjectGenAiConfig =
            serde_json::from_value(json!({ "objects": "person", "required_zones": "yard" }))
                .unwrap();
        assert!(wanted(&config, "person", &json!(["yard", "x"])));
        assert!(!wanted(&config, "person", &json!(["x"])));
        assert!(!wanted(&config, "car", &json!(["yard"])));
    }
}
