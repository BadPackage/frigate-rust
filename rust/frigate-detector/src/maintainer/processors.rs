use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::{ImageFormat, RgbImage};
use serde_json::{Value, json};

use crate::classify::{ClassifyEngine, ClassifyKind, ClassifyLoadParams, ClassifyPredictParams};
use crate::embeddings::downloader::{ensure_model_files, face_embedding_urls, scrfd_urls};
use crate::embeddings::store::now_unix_secs;
use crate::embeddings::{
    EmbeddingsDb, EmbeddingsService, SearchStatsFile, ZScoreNormalization, cosine_distance,
    deserialize_f32_le,
};
use crate::face::{
    FaceConfigureParams, FaceEngine, FaceMatchResult, FaceProcessMode, FaceProcessShmParams,
    ShmCropReader, crop_rgb,
};
use crate::lpr::matcher::{
    PlateObservation, cluster_representative, jaro_winkler_similarity, match_known_plate,
    passes_plate_filters,
};
use crate::lpr::{LprEngine, OcrOptions, swap_red_blue};
use crate::state::identity::{Candidate, FaceReading};
use crate::track::image::{Image, Interpolation, resize};
use crate::track::regions::calculate_region;
use crate::whisper::{WhisperBackend, WhisperWavRequest};

use super::config::{
    AudioTranscriptionGlobalConfig, BirdConfig, CameraMaintainerConfig, CustomModelConfig,
    FaceConfig, LprConfig,
};
use super::ipc::MaintainerIpc;
use super::metrics::MaintainerMetrics;

const NO_BIRD_ID: usize = 964;
const MAX_FACE_ATTEMPTS: usize = 12;
const MAX_FACE_ATTEMPTS_POST_REC: usize = 6;
/// How often a person is checked again once their attempts are used up.
const FACE_RECHECK_SECONDS: f64 = 30.0;
const MAX_OBJECT_CLASSIFICATIONS: usize = 16;

/// (name, score, area) of each recognized face of a person.
type FaceHistory = Vec<(String, f64, i64)>;

const MAX_FACE_WEIGHT: i64 = 4000;
const UPLOAD_DETECTION_THRESHOLD: f32 = 0.5;

/// The name most faces agree on and its score, weighted by face size and
/// confidence.
fn weighted_face(
    history: &[(String, f64, i64)],
    unknown_score: f64,
    min_faces: usize,
) -> Option<(String, f64)> {
    let mut names: Vec<(&str, usize, f64, f64)> = Vec::new();
    for (name, score, area) in history.iter().filter(|(name, ..)| name != "unknown") {
        let weight = (*area).min(MAX_FACE_WEIGHT) as f64 * (score - unknown_score) * 10.0;
        let at = names
            .iter()
            .position(|(known, ..)| known == name)
            .unwrap_or_else(|| {
                names.push((name, 0, 0.0, 0.0));
                names.len() - 1
            });
        names[at].1 += 1;
        names[at].2 += score * weight;
        names[at].3 += weight;
    }

    let mut best = *names.first()?;
    for &candidate in &names[1..] {
        if candidate.2 > best.2 {
            best = candidate;
        }
    }
    let (name, count, scores, weights) = best;
    let tied = names.iter().any(|n| n.0 != name && n.1 == count);
    if count < min_faces || tied || weights <= 0.0 {
        return None;
    }
    Some((name.to_string(), scores / weights))
}

/// Every name the faces resembled, unknown ones included, by average score.
fn face_candidates(guesses: &[(String, f64)]) -> Vec<Candidate> {
    let mut list: Vec<Candidate> = Vec::new();
    for (name, score) in guesses.iter().filter(|(name, _)| !name.is_empty()) {
        let share = score / guesses.len() as f64;
        match list.iter_mut().find(|c| &c.name == name) {
            Some(known) => known.likelihood += share,
            None => list.push(Candidate {
                name: name.clone(),
                likelihood: share,
            }),
        }
    }
    list.sort_by(|a, b| b.likelihood.total_cmp(&a.likelihood));
    list
}

/// Names are one `-` separated part of a training file's name.
fn training_label(name: &str) -> String {
    name.replace('-', "_")
}

pub struct FaceProcessor {
    config: FaceConfig,
    model_cache_dir: PathBuf,
    face_dir: PathBuf,
    engine: Arc<FaceEngine>,
    metrics: Arc<MaintainerMetrics>,
    configured: bool,
    history: HashMap<String, FaceHistory>,
    guesses: HashMap<String, Vec<(String, f64)>>,
    last_attempt: HashMap<String, f64>,
}

impl FaceProcessor {
    pub fn new(
        config: FaceConfig,
        model_cache_dir: PathBuf,
        clips_dir: PathBuf,
        engine: Arc<FaceEngine>,
        metrics: Arc<MaintainerMetrics>,
    ) -> Self {
        let face_dir = clips_dir.join("faces");
        let mut proc = Self {
            config,
            model_cache_dir,
            face_dir,
            engine,
            metrics,
            configured: false,
            history: HashMap::new(),
            guesses: HashMap::new(),
            last_attempt: HashMap::new(),
        };
        if proc.config.enabled {
            proc.configure();
        }
        proc
    }

    pub fn update_config(&mut self, config: FaceConfig) {
        self.config = config;
        if self.config.enabled {
            self.configure();
        }
    }

    fn configure(&mut self) {
        let facedet_dir = self.model_cache_dir.join("facedet");
        let scrfd = scrfd_urls();
        if let Err(err) = ensure_model_files("facedet", &facedet_dir, &scrfd, None) {
            crate::error!("Failed downloading SCRFD face detector: {err}");
            return;
        }
        let (emb_file, emb_type, default_dev, emb_urls) =
            face_embedding_urls(&self.config.model_size);
        if let Err(err) = ensure_model_files("facedet", &facedet_dir, &emb_urls, None) {
            crate::error!("Failed downloading face embedding model: {err}");
            return;
        }

        let device = self
            .config
            .device
            .clone()
            .filter(|d| !d.is_empty())
            .unwrap_or(default_dev);

        let det_path = facedet_dir.join("scrfd_2.5g_bnkps.onnx");
        let emb_path = facedet_dir.join(&emb_file);
        let params = FaceConfigureParams {
            detector_path: det_path.clone(),
            detector_device: device.clone(),
            embedder_path: emb_path.clone(),
            embedder_device: device,
            embedder_model_type: emb_type.clone(),
            face_dir: self.face_dir.clone(),
            unknown_score: self.config.unknown_score,
            blur_confidence_filter: self.config.blur_confidence_filter,
        };

        match self.engine.configure(params) {
            Ok(res) => {
                self.metrics.record_loaded_device(
                    &det_path.to_string_lossy(),
                    "scrfd",
                    &res.detector_device,
                );
                self.metrics.record_loaded_device(
                    &emb_path.to_string_lossy(),
                    &emb_type,
                    &res.embedder_device,
                );
                self.configured = true;
            }
            Err(err) => {
                crate::error!("Failed configuring FaceEngine: {err}");
            }
        }
    }

    pub fn process_frame(
        &mut self,
        obj_data: &Value,
        frame_name: &str,
        frame_time: Option<f64>,
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        if !self.config.enabled || !self.configured || !cam_cfg.face_enabled {
            return;
        }
        if obj_data.get("label").and_then(Value::as_str) != Some("person") {
            return;
        }
        let Some(object_id) = obj_data.get("id").and_then(Value::as_str) else {
            return;
        };

        let has_sub_label = obj_data
            .get("sub_label")
            .is_some_and(|label| !label.is_null() && label.as_str() != Some(""));
        let source = obj_data.get("sub_label_source").and_then(Value::as_str);
        let verified = has_sub_label && source != Some("memory");
        let attempts = self.history.get(object_id).map(Vec::len);
        let used_up = verified && attempts.is_none_or(|n| n >= MAX_FACE_ATTEMPTS_POST_REC)
            || attempts.is_some_and(|n| n >= MAX_FACE_ATTEMPTS);
        let now = now_unix_secs();
        if used_up {
            let waited = self
                .last_attempt
                .get(object_id)
                .is_none_or(|last| now - last >= FACE_RECHECK_SECONDS);
            let named_by_other = has_sub_label && source.is_none();
            if self.config.identity_memory <= 0.0 || named_by_other || !waited {
                return;
            }
        }
        if self.config.identity_memory > 0.0 {
            self.last_attempt.insert(object_id.to_string(), now);
        }

        // Prefer a detected `face` attribute box if present and >= min_area; else person box.
        let mut chosen_box = parse_box(obj_data.get("box"));
        let mut mode = FaceProcessMode::Manual;
        let min_area = cam_cfg.face_min_area;

        if let Some(attrs) = obj_data.get("current_attributes").and_then(Value::as_array) {
            for attr in attrs {
                if attr.get("label").and_then(Value::as_str) == Some("face")
                    && let Some(b) = parse_box(attr.get("box"))
                {
                    let area = ((b[2] - b[0]).max(0) as i64) * ((b[3] - b[1]).max(0) as i64);
                    if area >= min_area {
                        chosen_box = Some(b);
                        mode = FaceProcessMode::Attribute;
                        break;
                    }
                }
            }
        }

        let Some(bbox) = chosen_box else {
            return;
        };

        let start = Instant::now();
        let params = FaceProcessShmParams {
            shm_name: Some(frame_name.to_string()),
            camera: Some(cam_cfg.name.clone()),
            frame_time,
            width: cam_cfg.detect_width,
            height: cam_cfg.detect_height,
            bbox,
            mode,
            detection_threshold: self.config.detection_threshold,
            min_area,
            return_crop: self.config.save_attempts > 0,
            raw_rgb_bytes: 0,
            crop_width: 0,
            crop_height: 0,
        };

        let Ok((res, crop_bytes)) = self.engine.process_shm(params, &[]) else {
            return;
        };
        if res.status != "ok" {
            return;
        }
        self.metrics.record_face(start.elapsed().as_secs_f64());

        let score = res.score.unwrap_or(0.0);
        let guess = (res.face_name.clone().unwrap_or_default(), score);
        let face_name = res
            .face_name
            .filter(|_| score > self.config.unknown_score)
            .unwrap_or_else(|| "unknown".to_string());

        if !used_up
            && self.config.save_attempts > 0
            && !crop_bytes.is_empty()
            && res.crop_width > 0
            && res.crop_height > 0
        {
            save_training_webp(
                &self.face_dir.join("train"),
                &training_filename(object_id, now_unix_secs(), &face_name, score),
                &crop_bytes,
                res.crop_width as u32,
                res.crop_height as u32,
                self.config.save_attempts,
            );
        }

        let history = self.history.entry(object_id.to_string()).or_default();
        if history.len() >= MAX_FACE_ATTEMPTS {
            history.remove(0);
        }
        history.push((face_name, score, res.face_area.unwrap_or(0)));
        let best = weighted_face(history, self.config.unknown_score, self.config.min_faces);
        let (name, weighted_score) = best.map_or((None, 0.0), |(name, score)| (Some(name), score));

        let _ = ipc.send_comms(
            "tracked_object_update",
            Value::String(
                json!({
                    "type": "face",
                    "id": object_id,
                    "camera": cam_cfg.name,
                    "timestamp": now_unix_secs(),
                    "name": name,
                    "score": weighted_score,
                })
                .to_string(),
            ),
        );
        let mut confirmed = None;
        if let Some(name) = name
            && weighted_score >= self.config.recognition_threshold
        {
            ipc.publish_event_metadata("sub_label", json!([object_id, name, weighted_score]));
            confirmed = Some(name);
        }

        let guesses = self.guesses.entry(object_id.to_string()).or_default();
        if guesses.len() >= MAX_FACE_ATTEMPTS {
            guesses.remove(0);
        }
        guesses.push(guess);
        let reading = FaceReading {
            name: confirmed,
            score: weighted_score,
            candidates: face_candidates(guesses),
            faces: guesses.len(),
            time: frame_time.unwrap_or(now),
        };
        ipc.publish_event_metadata("face", json!([object_id, reading]));
    }

    /// The API's answer to a recognized upload.
    fn named_match(&self, found: FaceMatchResult) -> Result<(String, f64), Value> {
        let failed = |message: &str| json!({"success": false, "message": message});
        match (found.status.as_str(), found.face_name, found.score) {
            ("invalid_image", ..) => Err(failed("Invalid image file.")),
            ("no_face", ..) => Err(failed("No face was detected.")),
            ("building", ..) => Err(failed(
                "Model is still training, please try again in a few moments.",
            )),
            (_, Some(name), Some(score)) if found.found => {
                let known = score > self.config.unknown_score;
                Ok((if known { name } else { "unknown".to_string() }, score))
            }
            _ => Err(failed("No face was recognized.")),
        }
    }

    pub fn expire_object(&mut self, object_id: &str) {
        self.history.remove(object_id);
        self.guesses.remove(object_id);
        self.last_attempt.remove(object_id);
    }

    pub fn handle_request(&mut self, topic: &str, data: &Value) -> Option<Value> {
        match topic {
            "clear_face_classifier" => {
                self.engine.clear_gallery();
                Some(json!({"success": true}))
            }
            "recognize_face" => {
                let b64 = data.get("image").and_then(Value::as_str)?;
                let bytes = BASE64.decode(b64).ok()?;
                let found = match self.engine.recognize(&bytes, UPLOAD_DETECTION_THRESHOLD) {
                    Ok(found) => found,
                    Err(err) => return Some(json!({"success": false, "message": err})),
                };
                Some(match self.named_match(found) {
                    Ok((name, score)) => {
                        json!({"success": true, "face_name": name, "score": score})
                    }
                    Err(failure) => failure,
                })
            }
            "register_face" => {
                let name = data.get("face_name").and_then(Value::as_str)?;
                let b64 = data.get("image").and_then(Value::as_str)?;
                let bytes = BASE64.decode(b64).ok()?;
                let cropped = data
                    .get("cropped")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

                let target_dir = self.face_dir.join(name);
                if let Err(err) = std::fs::create_dir_all(&target_dir) {
                    return Some(json!({"success": false, "message": err.to_string()}));
                }
                let filename = format!("{name}_{}.webp", now_unix_secs());
                let dest = target_dir.join(filename);

                if cropped {
                    if let Ok(img) = image::load_from_memory(&bytes) {
                        let _ = img.save_with_format(&dest, ImageFormat::WebP);
                    } else {
                        let _ = std::fs::write(&dest, &bytes);
                    }
                } else {
                    match self.engine.detect_crop(&bytes, UPLOAD_DETECTION_THRESHOLD) {
                        Ok(res) if res.found => {
                            if let (Ok(img), Some(b)) = (image::load_from_memory(&bytes), res.bbox)
                            {
                                let x1 = b[0].clamp(0, img.width() as i32) as u32;
                                let y1 = b[1].clamp(0, img.height() as i32) as u32;
                                let cw = (b[2] - b[0]).max(1) as u32;
                                let ch = (b[3] - b[1]).max(1) as u32;
                                let cropped_img = img.crop_imm(
                                    x1,
                                    y1,
                                    cw.min(img.width().saturating_sub(x1)),
                                    ch.min(img.height().saturating_sub(y1)),
                                );
                                let _ = cropped_img.save_with_format(&dest, ImageFormat::WebP);
                            }
                        }
                        Ok(_) => {
                            return Some(
                                json!({"success": false, "message": "No face was detected."}),
                            );
                        }
                        Err(err) => {
                            return Some(json!({"success": false, "message": err}));
                        }
                    }
                }
                self.engine.clear_gallery();
                Some(json!({"success": true, "message": "Successfully registered face."}))
            }
            "reprocess_face" => {
                let image_file = data.get("image_file").and_then(Value::as_str)?;
                let path = PathBuf::from(image_file);
                let found = match self.engine.reprocess(&path, UPLOAD_DETECTION_THRESHOLD) {
                    Ok(found) => found,
                    Err(err) => return Some(json!({"success": false, "message": err})),
                };
                let (name, score) = match self.named_match(found) {
                    Ok(named) => named,
                    Err(failure) => return Some(failure),
                };
                let name = training_label(&name);
                let stem = path.file_stem()?.to_str()?;
                let parts: Vec<&str> = stem.split('-').collect();
                if let [time, rand, timestamp, ..] = parts[..] {
                    let renamed = format!("{time}-{rand}-{timestamp}-{name}-{score}.webp");
                    if let Err(err) = std::fs::rename(&path, path.with_file_name(renamed)) {
                        return Some(json!({"success": false, "message": err.to_string()}));
                    }
                }
                Some(json!({
                    "success": true,
                    "message": format!("Successfully reprocessed face. Result: {name} (score: {score:.2})"),
                    "face_name": name,
                    "score": score,
                }))
            }
            _ => None,
        }
    }
}

pub struct BirdProcessor {
    config: BirdConfig,
    engine: Arc<ClassifyEngine>,
    labels: Vec<String>,
    detected_birds: HashMap<String, f64>,
    loaded: bool,
}

impl BirdProcessor {
    pub fn new(config: BirdConfig, engine: Arc<ClassifyEngine>) -> Self {
        let mut proc = Self {
            config,
            engine,
            labels: Vec::new(),
            detected_birds: HashMap::new(),
            loaded: false,
        };
        if proc.config.enabled {
            proc.load();
        }
        proc
    }

    pub fn update_config(&mut self, config: BirdConfig) {
        self.config = config;
        if self.config.enabled && !self.loaded {
            self.load();
        }
    }

    fn load(&mut self) {
        let model_path = self
            .config
            .model_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("/bird_model/bird.onnx"));
        let label_path = self
            .config
            .labelmap_path
            .clone()
            .unwrap_or_else(|| PathBuf::from("/bird_model/birdmap.txt"));

        if let Ok(content) = std::fs::read_to_string(&label_path) {
            self.labels = content.lines().map(ToString::to_string).collect();
        }
        if !model_path.exists() {
            return;
        }
        let params = ClassifyLoadParams {
            name: "bird".to_string(),
            kind: ClassifyKind::Model,
            path: model_path,
            backbone_path: None,
            device: Some("AUTO".to_string()),
        };
        match self.engine.load(params) {
            Ok(_) => self.loaded = true,
            Err(err) => crate::error!("Failed loading bird classifier: {err}"),
        }
    }

    pub fn process_frame(
        &mut self,
        obj_data: &Value,
        frame_name: &str,
        frame_time: Option<f64>,
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        if !self.config.enabled || !self.loaded {
            return;
        }
        if obj_data.get("label").and_then(Value::as_str) != Some("bird") {
            return;
        }
        let Some(object_id) = obj_data.get("id").and_then(Value::as_str) else {
            return;
        };
        let Some(bbox) = parse_box(obj_data.get("box")) else {
            return;
        };

        let region = square_region(
            bbox,
            cam_cfg.detect_width as i32,
            cam_cfg.detect_height as i32,
            1.1,
        );
        let params = ClassifyPredictParams {
            name: "bird".to_string(),
            shm_name: Some(frame_name.to_string()),
            camera: Some(cam_cfg.name.clone()),
            frame_time,
            width: cam_cfg.detect_width,
            height: cam_cfg.detect_height,
            bbox: region,
            raw_rgb_bytes: 0,
            crop_width: 0,
            crop_height: 0,
        };

        let Ok(res) = self.engine.predict(params, &[]) else {
            return;
        };
        if res.status != "ok" || res.probs.is_empty() {
            return;
        }

        let (best_idx, best_score) = res
            .probs
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, &s)| (i, s as f64))
            .unwrap_or((NO_BIRD_ID, 0.0));

        if best_idx == NO_BIRD_ID || best_score < self.config.threshold {
            return;
        }
        let prev = self.detected_birds.get(object_id).copied().unwrap_or(0.0);
        if best_score <= prev {
            return;
        }
        if let Some(label) = self.labels.get(best_idx) {
            self.detected_birds
                .insert(object_id.to_string(), best_score);
            ipc.publish_event_metadata("sub_label", json!([object_id, label, best_score]));
        }
    }

    pub fn expire_object(&mut self, object_id: &str) {
        self.detected_birds.remove(object_id);
    }
}

const STATE_SAVE_ATTEMPTS: usize = 100;
const OBJECT_SAVE_ATTEMPTS: usize = 200;

struct CameraState {
    current: Option<String>,
    pending: Option<String>,
    pending_since: f64,
    pending_count: usize,
    last_run: Option<Instant>,
}

impl CameraState {
    fn new() -> Self {
        Self {
            current: None,
            pending: None,
            pending_since: 0.0,
            pending_count: 0,
            last_run: None,
        }
    }

    fn due(&self, now: Instant, interval: Option<f64>, motion: bool) -> bool {
        let Some(last_run) = self.last_run else {
            return interval.is_some_and(|i| i > 0.0) || motion;
        };
        let elapsed = now.duration_since(last_run).as_secs_f64();
        interval.is_some_and(|i| i > 0.0 && elapsed > i)
            || motion && elapsed > 1.0
            || self.pending.is_some() && elapsed > 0.5
    }

    /// Whether the image can teach the model something: the state is new or
    /// changing, or the score isn't perfect.
    fn worth_saving(&self, label: &str, score: f64) -> bool {
        score < 1.0 || self.pending.is_some() || self.current.as_deref() != Some(label)
    }

    /// Takes a state on after 3 results in a row, returning the one before and
    /// when the new one was first seen.
    fn verify(&mut self, label: &str, timestamp: f64) -> Option<(Option<String>, f64)> {
        if self.current.as_deref() == Some(label) {
            self.pending = None;
            self.pending_count = 0;
            return None;
        }
        if self.pending.as_deref() != Some(label) {
            self.pending = Some(label.to_string());
            self.pending_since = timestamp;
            self.pending_count = 1;
            return None;
        }
        self.pending_count += 1;
        if self.pending_count < 3 {
            return None;
        }
        self.pending_count = 0;
        self.pending = None;
        Some((self.current.replace(label.to_string()), self.pending_since))
    }
}

/// The label at least 60% of 3 or more results agree on, unless that's "none".
fn object_consensus(history: &[(String, f64)]) -> Option<(String, f64)> {
    if history.len() < 3 {
        return None;
    }
    history.iter().find_map(|(label, _)| {
        let scores: Vec<f64> = history
            .iter()
            .filter(|(l, _)| l == label)
            .map(|(_, s)| *s)
            .collect();
        (label != "none" && scores.len() * 10 >= history.len() * 6).then(|| {
            (
                label.clone(),
                scores.iter().sum::<f64>() / scores.len() as f64,
            )
        })
    })
}

struct CustomModelState {
    config: CustomModelConfig,
    labels: Vec<String>,
    loaded: bool,
    cam_state: HashMap<String, CameraState>,
    obj_history: HashMap<String, Vec<(String, f64)>>,
}

impl CustomModelState {
    /// The best label and its score, "unknown" for a model that isn't trained.
    fn classify(
        &self,
        name: &str,
        crop: &Image,
        engine: &ClassifyEngine,
        metrics: &MaintainerMetrics,
    ) -> Option<(String, f64)> {
        if !self.loaded {
            return Some(("unknown".to_string(), 0.0));
        }
        let start = Instant::now();
        let probs = engine.predict_image(&format!("custom:{name}"), crop).ok()?;
        metrics.record_classification(name, start.elapsed().as_secs_f64());
        let total: f32 = probs.iter().sum();
        let (best, score) = probs.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
        let score = (f64::from(score / total) * 100.0).round() / 100.0;
        Some((self.labels.get(best)?.clone(), score))
    }

    fn save_attempt(
        &self,
        train_dir: &Path,
        event_id: &str,
        crop: &Image,
        (label, score): (&str, f64),
        default_attempts: usize,
    ) {
        let attempts = self.config.save_attempts.unwrap_or(default_attempts);
        if attempts > 0 {
            save_training_webp(
                train_dir,
                &training_filename(event_id, now_unix_secs(), label, score),
                &crop.data,
                crop.width as u32,
                crop.height as u32,
                attempts,
            );
        }
    }
}

fn read_shm_crop(
    engine: &ClassifyEngine,
    frame_name: &str,
    frame_time: Option<f64>,
    cam_cfg: &CameraMaintainerConfig,
    bbox: [i32; 4],
) -> Option<Image> {
    let params = ClassifyPredictParams {
        name: String::new(),
        shm_name: Some(frame_name.to_string()),
        camera: Some(cam_cfg.name.clone()),
        frame_time,
        width: cam_cfg.detect_width,
        height: cam_cfg.detect_height,
        bbox,
        raw_rgb_bytes: 0,
        crop_width: 0,
        crop_height: 0,
    };
    let crop = engine.crop(&params, &[]).ok()??;
    (crop.width > 0 && crop.height > 0).then_some(crop)
}

pub struct CustomClassificationManager {
    model_cache_dir: PathBuf,
    clips_dir: PathBuf,
    backbone_path: PathBuf,
    engine: Arc<ClassifyEngine>,
    metrics: Arc<MaintainerMetrics>,
    models: HashMap<String, CustomModelState>,
}

impl CustomClassificationManager {
    pub fn new(
        configs: HashMap<String, CustomModelConfig>,
        model_cache_dir: PathBuf,
        clips_dir: PathBuf,
        backbone_path: PathBuf,
        engine: Arc<ClassifyEngine>,
        metrics: Arc<MaintainerMetrics>,
    ) -> Self {
        let mut mgr = Self {
            model_cache_dir,
            clips_dir,
            backbone_path,
            engine,
            metrics,
            models: HashMap::new(),
        };
        for (name, cfg) in configs {
            if cfg.enabled {
                mgr.upsert_model(name, Some(cfg));
            }
        }
        mgr
    }

    pub fn upsert_model(&mut self, name: String, cfg: Option<CustomModelConfig>) {
        let Some(cfg) = cfg else {
            self.remove_model(&name);
            return;
        };
        if !cfg.enabled {
            self.remove_model(&name);
            return;
        }
        if let Some(existing) = self.models.get_mut(&name) {
            existing.config = cfg;
            return;
        }
        let mut state = CustomModelState {
            config: cfg,
            labels: Vec::new(),
            loaded: false,
            cam_state: HashMap::new(),
            obj_history: HashMap::new(),
        };
        self.load_model_into(&name, &mut state);
        self.models.insert(name, state);
    }

    pub fn remove_model(&mut self, name: &str) {
        if self.models.remove(name).is_some() {
            self.engine.unload(&format!("custom:{name}"));
            self.metrics.remove_classification(name);
        }
    }

    pub fn reload_model(&mut self, name: &str) -> bool {
        let Some(mut state) = self.models.remove(name) else {
            return false;
        };
        self.engine.unload(&format!("custom:{name}"));
        self.load_model_into(name, &mut state);
        let ok = state.loaded;
        self.models.insert(name.to_string(), state);
        ok
    }

    fn load_model_into(&self, name: &str, state: &mut CustomModelState) {
        let model_dir = self.model_cache_dir.join(name);
        let label_path = model_dir.join("labelmap.txt");
        if let Ok(content) = std::fs::read_to_string(&label_path) {
            state.labels = content.lines().map(ToString::to_string).collect();
        }
        let params = ClassifyLoadParams {
            name: format!("custom:{name}"),
            kind: ClassifyKind::Custom,
            path: model_dir,
            backbone_path: Some(self.backbone_path.clone()),
            device: None,
        };
        match self.engine.load(params) {
            Ok(_) => {
                state.loaded = true;
                // a retrained model may no longer know a camera's state
                let labels = &state.labels;
                state
                    .cam_state
                    .retain(|_, s| s.current.as_ref().is_some_and(|c| labels.contains(c)));
            }
            Err(err) => {
                crate::warning!("Custom classification model {name} not loaded yet: {err}");
                state.loaded = false;
            }
        }
    }

    pub fn has_enabled_models(&self) -> bool {
        !self.models.is_empty()
    }

    pub fn process_object_frame(
        &mut self,
        obj_data: &Value,
        frame_name: &str,
        frame_time: Option<f64>,
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        if obj_data
            .get("false_positive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || obj_data.get("end_time").is_some_and(|v| !v.is_null())
        {
            return;
        }
        let Some(object_id) = obj_data.get("id").and_then(Value::as_str) else {
            return;
        };
        let Some(obj_label) = obj_data.get("label").and_then(Value::as_str) else {
            return;
        };
        let Some(bbox) = parse_box(obj_data.get("box")) else {
            return;
        };
        let [x1, y1, x2, y2] = bbox.map(f64::from);
        let region = calculate_region(
            (cam_cfg.detect_height, cam_cfg.detect_width),
            x1,
            y1,
            x2,
            y2,
            (x2 - x1).max(y2 - y1) as i64,
            1.0,
        )
        .map(|v| v as i32);

        for (name, state) in &mut self.models {
            let Some(obj_cfg) = &state.config.object_config else {
                continue;
            };
            if !obj_cfg.objects.iter().any(|o| o == obj_label) {
                continue;
            }
            let attempts = state.obj_history.get(object_id).map_or(0, Vec::len);
            if attempts >= MAX_OBJECT_CLASSIFICATIONS {
                continue;
            }
            let Some(crop) = read_shm_crop(&self.engine, frame_name, frame_time, cam_cfg, region)
            else {
                continue;
            };
            let Some((label, score)) = state.classify(name, &crop, &self.engine, &self.metrics)
            else {
                continue;
            };
            state.save_attempt(
                &self.clips_dir.join(name).join("train"),
                object_id,
                &crop,
                (&label, score),
                OBJECT_SAVE_ATTEMPTS,
            );
            if state.loaded && score < state.config.threshold {
                continue;
            }

            let hist = state.obj_history.entry(object_id.to_string()).or_default();
            hist.push((label, score));
            if state.loaded
                && let Some((winner, avg_score)) = object_consensus(hist)
            {
                let ts = now_unix_secs();
                if obj_cfg.classification_type == "attribute" {
                    ipc.publish_event_metadata(
                        "attribute",
                        json!([object_id, name, winner, avg_score]),
                    );
                    let _ = ipc.send_comms(
                        "tracked_object_update",
                        Value::String(
                            json!({
                                "type": "classification",
                                "id": object_id,
                                "camera": cam_cfg.name,
                                "timestamp": ts,
                                "model": name,
                                "attribute": winner,
                                "score": avg_score,
                            })
                            .to_string(),
                        ),
                    );
                } else {
                    ipc.publish_event_metadata("sub_label", json!([object_id, winner, avg_score]));
                    let _ = ipc.send_comms(
                        "tracked_object_update",
                        Value::String(
                            json!({
                                "type": "classification",
                                "id": object_id,
                                "camera": cam_cfg.name,
                                "timestamp": ts,
                                "model": name,
                                "sub_label": winner,
                                "score": avg_score,
                            })
                            .to_string(),
                        ),
                    );
                }
            }
        }
    }

    pub fn process_state_frame(
        &mut self,
        camera: &str,
        frame_name: &str,
        frame_time: Option<f64>,
        motion_boxes: &[[i32; 4]],
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        let now = Instant::now();
        for (name, state) in &mut self.models {
            let Some(st_cfg) = &state.config.state_config else {
                continue;
            };
            let Some(cam_crop) = st_cfg.cameras.get(camera) else {
                continue;
            };

            let w = cam_cfg.detect_width as f64;
            let h = cam_cfg.detect_height as f64;
            let crop_box = [
                (cam_crop.crop[0] * w) as i32,
                (cam_crop.crop[1] * h) as i32,
                (cam_crop.crop[2] * w) as i32,
                (cam_crop.crop[3] * h) as i32,
            ];

            let motion =
                st_cfg.motion && motion_boxes.iter().any(|mb| boxes_overlap(crop_box, *mb));
            let entry = state
                .cam_state
                .entry(camera.to_string())
                .or_insert_with(CameraState::new);
            if !entry.due(now, st_cfg.interval, motion) {
                continue;
            }
            entry.last_run = Some(now);

            let timestamp = now_unix_secs();
            let Some(crop) = read_shm_crop(&self.engine, frame_name, frame_time, cam_cfg, crop_box)
            else {
                continue;
            };
            let Some((label, score)) = state.classify(name, &crop, &self.engine, &self.metrics)
            else {
                continue;
            };
            if state.cam_state[camera].worth_saving(&label, score) {
                state.save_attempt(
                    &self.clips_dir.join(name).join("train"),
                    "none-none",
                    &crop,
                    (&label, score),
                    STATE_SAVE_ATTEMPTS,
                );
            }
            if !state.loaded || score < state.config.threshold {
                continue;
            }

            let Some((previous, since)) = state
                .cam_state
                .get_mut(camera)
                .and_then(|entry| entry.verify(&label, timestamp))
            else {
                continue;
            };
            let _ = ipc.send_comms(
                &format!("{camera}/classification/{name}"),
                Value::String(label.clone()),
            );
            if let Some(previous) = previous {
                ipc.publish_detection(
                    "classification_state",
                    json!([
                        camera,
                        {
                            "model": name,
                            "from": previous,
                            "to": label,
                            "timestamp": since,
                        }
                    ]),
                );
            }
        }
    }

    pub fn expire_object(&mut self, object_id: &str) {
        for state in self.models.values_mut() {
            state.obj_history.remove(object_id);
        }
    }
}

struct PlateTrackState {
    camera: String,
    rep_plate: String,
    observations: Vec<PlateObservation>,
    last_seen: f64,
    dedicated: bool,
}

pub struct LprProcessor {
    config: LprConfig,
    engine: Arc<LprEngine>,
    metrics: Arc<MaintainerMetrics>,
    shm_frames: ShmCropReader,
    clips_dir: PathBuf,
    tracks: HashMap<String, PlateTrackState>,
}

impl LprProcessor {
    pub fn new(
        config: LprConfig,
        engine: Arc<LprEngine>,
        metrics: Arc<MaintainerMetrics>,
        shm_dir: PathBuf,
        clips_dir: PathBuf,
    ) -> Self {
        if config.enabled
            && let Ok(devices) = engine.ensure_loaded()
        {
            for (path, mtype, dev) in devices {
                metrics.record_loaded_device(&path, &mtype, &dev);
            }
        }
        Self {
            config,
            engine,
            metrics,
            shm_frames: ShmCropReader::new(shm_dir),
            clips_dir,
            tracks: HashMap::new(),
        }
    }

    pub fn config(&self) -> &LprConfig {
        &self.config
    }

    pub fn update_config(&mut self, config: LprConfig) {
        self.config = config;
        if self.config.enabled
            && let Ok(devices) = self.engine.ensure_loaded()
        {
            for (path, mtype, dev) in devices {
                self.metrics.record_loaded_device(&path, &mtype, &dev);
            }
        }
    }

    pub fn process_object_frame(
        &mut self,
        obj_data: &Value,
        frame_name: &str,
        frame_time: Option<f64>,
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        if !self.config.enabled || !cam_cfg.lpr_enabled {
            return;
        }
        let Some(object_id) = obj_data.get("id").and_then(Value::as_str) else {
            return;
        };
        let label = obj_data["label"].as_str().unwrap_or_default();
        let native = label == "license_plate";
        if !native && !self.config.objects.iter().any(|l| l == label) {
            return;
        }
        if !worth_reading(obj_data, cam_cfg) {
            return;
        }
        let Some(obj_box) = parse_box(obj_data.get("box")) else {
            return;
        };

        let (plate, plate_box) = if cam_cfg.objects_track.iter().any(|l| l == "license_plate") {
            let found = if native {
                Some(obj_box)
            } else {
                best_plate_attribute(obj_data)
            };
            let Some([x1, y1, x2, y2]) = found else {
                return;
            };
            if box_area([x1, y1, x2, y2]) < cam_cfg.lpr_min_area {
                return;
            }
            let (dx, dy) = (f64::from(x2 - x1) * 0.1, f64::from(y2 - y1) * 0.1);
            let expanded = [
                (f64::from(x1) - dx).max(0.0) as i32,
                (f64::from(y1) - dy).max(0.0) as i32,
                (f64::from(x2) + dx).min(cam_cfg.detect_width as f64) as i32,
                (f64::from(y2) + dy).min(cam_cfg.detect_height as f64) as i32,
            ];
            let Some((plate, _)) = self.read_bgr(frame_name, frame_time, cam_cfg, expanded) else {
                return;
            };
            (plate, expanded)
        } else {
            let Some((mut vehicle, origin)) =
                self.read_bgr(frame_name, frame_time, cam_cfg, obj_box)
            else {
                return;
            };
            self.black_out_masked(&mut vehicle, origin, cam_cfg);
            let vehicle = doubled(&vehicle);
            let Some(found) = self.detect_plate(&vehicle) else {
                return;
            };
            // the vehicle was doubled in both directions
            if box_area(found) < cam_cfg.lpr_min_area * 4 {
                return;
            }
            let plate_box = [
                origin[0] + found[0] / 2,
                origin[1] + found[1] / 2,
                origin[0] + found[2] / 2,
                origin[1] + found[3] / 2,
            ];
            (crop_rgb(&vehicle, found), plate_box)
        };
        if plate.data.is_empty() {
            return;
        }
        self.recognize_and_publish(
            Some(object_id),
            &doubled(&plate),
            None,
            plate_box,
            cam_cfg,
            ipc,
        );
    }

    pub fn process_dedicated_frame(
        &mut self,
        frame_name: &str,
        frame_time: Option<f64>,
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        if !self.config.enabled || !cam_cfg.lpr_enabled {
            return;
        }
        let whole = [
            0,
            0,
            cam_cfg.detect_width as i32,
            cam_cfg.detect_height as i32,
        ];
        let Some((frame, origin)) = self.read_bgr(frame_name, frame_time, cam_cfg, whole) else {
            return;
        };
        let mut masked = frame.clone();
        self.black_out_masked(&mut masked, origin, cam_cfg);
        let Some(plate_box) = self.detect_plate(&masked) else {
            return;
        };
        let plate = crop_rgb(&masked, plate_box);
        if box_area(plate_box) < cam_cfg.lpr_min_area || plate.data.is_empty() {
            return;
        }
        self.recognize_and_publish(None, &doubled(&plate), Some(frame), plate_box, cam_cfg, ipc);
    }

    fn read_bgr(
        &mut self,
        frame_name: &str,
        frame_time: Option<f64>,
        cam_cfg: &CameraMaintainerConfig,
        bbox: [i32; 4],
    ) -> Option<(Image, [i32; 4])> {
        let read = self.shm_frames.read_crop(
            Some(frame_name),
            Some(&cam_cfg.name),
            frame_time,
            cam_cfg.detect_width,
            cam_cfg.detect_height,
            bbox,
        );
        let (mut image, bbox) = read.ok().flatten()?;
        if image.data.is_empty() {
            return None;
        }
        swap_red_blue(&mut image);
        Some((image, bbox))
    }

    fn black_out_masked(
        &mut self,
        image: &mut Image,
        origin: [i32; 4],
        cam_cfg: &CameraMaintainerConfig,
    ) {
        let Some(mask) = &cam_cfg.motion_mask else {
            return;
        };
        let masked = mask.decode(cam_cfg.detect_width * cam_cfg.detect_height);
        for (i, px) in image.data.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let x = origin[0] as usize + i % image.width;
            let y = origin[1] as usize + i / image.width;
            if masked[y * cam_cfg.detect_width + x] {
                *px = [0; 3];
            }
        }
    }

    fn detect_plate(&self, image: &Image) -> Option<[i32; 4]> {
        let started = Instant::now();
        let found = self
            .engine
            .detect_plate_box(image, self.config.detection_threshold);
        self.metrics
            .record_yolov9_lpr(started.elapsed().as_secs_f64());
        found.unwrap_or_else(|e| {
            crate::warning!("License plate detection failed: {e}");
            None
        })
    }

    fn recognize_and_publish(
        &mut self,
        object_id: Option<&str>,
        plate_image: &Image,
        full_frame: Option<Image>,
        plate_box: [i32; 4],
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        let dedicated = object_id.is_none();
        let save_dir = self.config.debug_save_plates.then(|| {
            self.clips_dir
                .join("lpr")
                .join(&cam_cfg.name)
                .join(object_id.unwrap_or("dedicated-lpr"))
        });
        let started = Instant::now();
        let read = self.engine.recognize_plate_crop(
            plate_image,
            &OcrOptions {
                enhancement: cam_cfg.lpr_enhancement,
                threshold: self.config.recognition_threshold,
                replace_rules: &self.config.replace_rules,
                save_dir: save_dir.as_deref(),
            },
        );
        self.metrics.record_alpr(started.elapsed().as_secs_f64());
        let (plate, score) = match read {
            Ok(Some(read)) => read,
            Ok(None) => return,
            Err(e) => {
                crate::warning!("License plate recognition failed: {e}");
                return;
            }
        };

        let now = now_unix_secs();

        // For dedicated LPR cameras, match against an active plate event by
        // Jaro-Winkler similarity (>= 0.8) or create a new event first via
        // `event_metadata/lpr_event_create`.
        let resolved_id = if dedicated {
            let matched = self
                .tracks
                .iter()
                .find(|(_, t)| {
                    t.dedicated
                        && t.camera == cam_cfg.name
                        && (now - t.last_seen) <= cam_cfg.lpr_expire_time
                        && jaro_winkler_similarity(&t.rep_plate, &plate, 0.1) >= 0.8
                })
                .map(|(id, _)| id.clone());

            if let Some(existing_id) = matched {
                existing_id
            } else {
                if !passes_plate_filters(
                    &plate,
                    self.config.min_plate_length,
                    self.config.format.as_deref(),
                ) {
                    return;
                }
                let new_id = generate_plate_event_id(now);
                ipc.publish_event_metadata(
                    "lpr_event_create",
                    json!([
                        now,
                        cam_cfg.name,
                        "license_plate",
                        new_id,
                        true,
                        score,
                        Value::Null,
                        plate,
                    ]),
                );
                new_id
            }
        } else {
            match object_id {
                Some(id) => id.to_string(),
                None => return,
            }
        };

        let track = self
            .tracks
            .entry(resolved_id.clone())
            .or_insert_with(|| PlateTrackState {
                camera: cam_cfg.name.clone(),
                rep_plate: plate.clone(),
                observations: Vec::new(),
                last_seen: now,
                dedicated,
            });
        track.last_seen = now;
        track.observations.push(PlateObservation { plate, score });
        let keep = ((cam_cfg.detect_fps * 5.0) as usize).max(1);
        let excess = track.observations.len().saturating_sub(keep);
        track.observations.drain(..excess);

        let Some(best) = cluster_representative(&track.observations, 0.85) else {
            return;
        };
        let (best, name) = (best.clone(), best.plate.clone());
        if !publish_plate(&self.config, cam_cfg, ipc, &resolved_id, &best, plate_box) {
            return;
        }
        track.rep_plate = name;

        if dedicated
            && !cam_cfg.objects_track.iter().any(|l| l == "license_plate")
            && let Some(mut frame) = full_frame
        {
            swap_red_blue(&mut frame);
            let (w, h) = (frame.width as u32, frame.height as u32);
            let Some(rgb) = RgbImage::from_raw(w, h, frame.data) else {
                return;
            };
            let mut jpeg_buf = std::io::Cursor::new(Vec::new());
            if rgb.write_to(&mut jpeg_buf, ImageFormat::Jpeg).is_ok() {
                let b64 = BASE64.encode(jpeg_buf.into_inner());
                ipc.publish_event_metadata(
                    "save_lpr_snapshot",
                    json!([b64, resolved_id, cam_cfg.name]),
                );
            }
        }
    }

    pub fn expire_dedicated(
        &mut self,
        cameras: &HashMap<String, CameraMaintainerConfig>,
        ipc: &MaintainerIpc,
    ) {
        let now = now_unix_secs();
        let mut to_remove = Vec::new();
        for (id, track) in &self.tracks {
            if !track.dedicated {
                continue;
            }
            let Some(cam) = cameras.get(&track.camera) else {
                to_remove.push(id.clone());
                continue;
            };
            if now - track.last_seen > cam.lpr_expire_time {
                to_remove.push(id.clone());
            }
        }
        for id in to_remove {
            ipc.publish_event_metadata("manual_event_end", json!([id, now]));
            self.tracks.remove(&id);
        }
    }

    pub fn expire_object(&mut self, object_id: &str) {
        self.tracks.remove(object_id);
    }
}

pub struct SemanticTriggerProcessor {
    db: Arc<EmbeddingsDb>,
    thumb_stats: ZScoreNormalization,
    desc_stats: ZScoreNormalization,
}

impl SemanticTriggerProcessor {
    pub fn new(db: Arc<EmbeddingsDb>, config_dir: &Path) -> Self {
        let mut thumb_stats = ZScoreNormalization::new(0.2, 0.5);
        let mut desc_stats = ZScoreNormalization::new(0.2, 0.5);
        if let Some(saved) = SearchStatsFile::load(config_dir) {
            thumb_stats.load_stats(&saved.thumb_stats);
            desc_stats.load_stats(&saved.desc_stats);
        }
        Self {
            db,
            thumb_stats,
            desc_stats,
        }
    }

    pub fn process_event(
        &mut self,
        event_id: &str,
        camera: &str,
        embed_type: &str,
        cam_cfg: &CameraMaintainerConfig,
        ipc: &MaintainerIpc,
    ) {
        let Ok(triggers) = self.db.select_triggers_for_camera(camera) else {
            return;
        };
        if triggers.is_empty() {
            return;
        }

        let (table, col) = if embed_type == "image" {
            ("vec_thumbnails", "thumbnail_embedding")
        } else {
            ("vec_descriptions", "description_embedding")
        };
        let Ok(Some(event_blob)) = self.db.get_embedding(table, col, event_id) else {
            return;
        };
        let event_vec = deserialize_f32_le(&event_blob);

        for trig in triggers {
            let Some(cfg) = cam_cfg.triggers.get(&trig.name) else {
                continue;
            };
            if !cfg.enabled {
                continue;
            }
            let expected = if embed_type == "image" {
                "thumbnail"
            } else {
                "description"
            };
            if trig.trigger_type != expected {
                continue;
            }
            let Some(trig_blob) = &trig.embedding else {
                continue;
            };
            if trig_blob.is_empty() {
                continue;
            }
            let trig_vec = deserialize_f32_le(trig_blob);
            let raw_dist = cosine_distance(&event_vec, &trig_vec);
            let norm_dist = if embed_type == "image" {
                self.thumb_stats.normalize(&[raw_dist], false)[0]
            } else {
                self.desc_stats.normalize(&[raw_dist], false)[0]
            };
            let score = 1.0 - norm_dist;

            if score >= trig.threshold {
                let now = now_unix_secs();
                let _ = self
                    .db
                    .update_trigger_fired(camera, &trig.name, event_id, now);
                let _ = ipc.send_comms(
                    "triggers",
                    json!({
                        "type": trig.trigger_type,
                        "name": trig.name,
                        "event_id": event_id,
                        "score": score,
                        "camera": camera,
                    }),
                );

                let label = cfg
                    .friendly_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&trig.name);
                for action in &cfg.actions {
                    match action.as_str() {
                        "sub_label" => {
                            ipc.publish_event_metadata(
                                "sub_label",
                                json!([event_id, label, score]),
                            );
                        }
                        "attribute" => {
                            ipc.publish_event_metadata(
                                "attribute",
                                json!([event_id, label, label, score]),
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

pub struct AudioTranscriptionProcessor {
    config: AudioTranscriptionGlobalConfig,
    cache_dir: PathBuf,
    ffmpeg_path: String,
    db: Arc<EmbeddingsDb>,
    whisper: Arc<dyn WhisperBackend>,
    embeddings: Option<Arc<EmbeddingsService>>,
    ipc: Arc<MaintainerIpc>,
    running: Arc<AtomicBool>,
}

impl AudioTranscriptionProcessor {
    pub fn new(
        config: AudioTranscriptionGlobalConfig,
        cache_dir: PathBuf,
        ffmpeg_path: String,
        db: Arc<EmbeddingsDb>,
        whisper: Arc<dyn WhisperBackend>,
        embeddings: Option<Arc<EmbeddingsService>>,
        ipc: Arc<MaintainerIpc>,
    ) -> Self {
        Self {
            config,
            cache_dir,
            ffmpeg_path,
            db,
            whisper,
            embeddings,
            ipc,
            running: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn handle_request(&self, data: &Value) -> Value {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Value::String("in_progress".to_string());
        }
        let Some(event) = data.get("event").cloned() else {
            self.running.store(false, Ordering::Release);
            return Value::String("failed".to_string());
        };

        let cfg = self.config.clone();
        let cache_dir = self.cache_dir.clone();
        let ffmpeg_path = self.ffmpeg_path.clone();
        let db = Arc::clone(&self.db);
        let whisper = Arc::clone(&self.whisper);
        let embeddings = self.embeddings.clone();
        let ipc = Arc::clone(&self.ipc);
        let running = Arc::clone(&self.running);

        std::thread::Builder::new()
            .name("audio_transcription".to_string())
            .spawn(move || {
                let _ = ipc.send_comms(
                    "update_audio_transcription_state",
                    Value::String("processing".to_string()),
                );
                transcribe_event_audio(
                    &cfg,
                    &cache_dir,
                    &ffmpeg_path,
                    &db,
                    &whisper,
                    embeddings.as_deref(),
                    &ipc,
                    &event,
                );
                let _ = ipc.send_comms(
                    "update_audio_transcription_state",
                    Value::String("idle".to_string()),
                );
                running.store(false, Ordering::Release);
            })
            .ok();

        Value::String("started".to_string())
    }
}

#[allow(clippy::too_many_arguments)]
fn transcribe_event_audio(
    cfg: &AudioTranscriptionGlobalConfig,
    cache_dir: &Path,
    ffmpeg_path: &str,
    db: &EmbeddingsDb,
    whisper: &Arc<dyn WhisperBackend>,
    embeddings: Option<&EmbeddingsService>,
    ipc: &MaintainerIpc,
    event: &Value,
) {
    let Some(event_id) = event.get("id").and_then(Value::as_str) else {
        return;
    };
    let Some(camera) = event.get("camera").and_then(Value::as_str) else {
        return;
    };
    let Some(start_time) = event.get("start_time").and_then(Value::as_f64) else {
        return;
    };
    let end_time = event
        .get("end_time")
        .and_then(Value::as_f64)
        .unwrap_or(start_time + 30.0);

    let Ok(recs) = db.query_recordings_for_audio(camera, start_time, end_time) else {
        return;
    };
    if recs.is_empty() {
        return;
    }

    let playlist_path = cache_dir.join(format!("audio_playlist_{event_id}.txt"));
    let mut playlist = String::new();
    for rec in &recs {
        playlist.push_str(&format!("file '{}'\n", rec.path));
    }
    if std::fs::write(&playlist_path, &playlist).is_err() {
        return;
    }

    let first_start = recs[0].start_time;
    let ss = (start_time - first_start).max(0.0);
    let dur = (end_time - start_time).clamp(1.0, 120.0);

    let output = Command::new(ffmpeg_path)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            &playlist_path.to_string_lossy(),
            "-ss",
            &format!("{ss:.3}"),
            "-t",
            &format!("{dur:.3}"),
            "-vn",
            "-acodec",
            "pcm_s16le",
            "-ar",
            "16000",
            "-ac",
            "1",
            "-f",
            "wav",
            "pipe:1",
        ])
        .output();
    let _ = std::fs::remove_file(&playlist_path);

    let Ok(out) = output else {
        return;
    };
    if !out.status.success() || out.stdout.len() < 44 {
        return;
    }
    let mut wav = out.stdout;
    patch_wav_sizes(&mut wav);

    let transcript = if cfg.use_genai {
        ipc.send_genai(
            "genai_transcribe",
            json!({"audio_b64": BASE64.encode(&wav), "language": cfg.language}),
        )
        .ok()
        .and_then(|v| v.as_str().map(ToString::to_string))
    } else {
        let req = WhisperWavRequest {
            wav: &wav,
            model_size: &cfg.model_size,
            device: &cfg.device,
            language: Some(cfg.language.as_str()).filter(|l| !l.is_empty()),
            model_dir: None,
        };
        whisper.transcribe_wav(req).ok().map(|r| r.text)
    };

    if let Some(text) = transcript
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = ipc.send_comms(
            "update_event_description",
            json!({"id": event_id, "description": text}),
        );
        if let Some(emb) = embeddings {
            let _ = emb.embed_description(Some(event_id), text, true);
        }
    }
}

fn patch_wav_sizes(wav: &mut [u8]) {
    if wav.len() < 44 {
        return;
    }
    let riff_size = (wav.len() - 8) as u32;
    wav[4..8].copy_from_slice(&riff_size.to_le_bytes());
    if let Some(pos) = wav.windows(4).position(|w| w == b"data")
        && pos + 8 <= wav.len()
    {
        let data_size = (wav.len() - pos - 8) as u32;
        wav[pos + 4..pos + 8].copy_from_slice(&data_size.to_le_bytes());
    }
}

fn generate_plate_event_id(now: f64) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut h = RandomState::new().build_hasher();
    h.write_u64(now.to_bits());
    let mut val = h.finish();
    let mut suffix = String::with_capacity(6);
    for _ in 0..6 {
        suffix.push(ALPHABET[(val % ALPHABET.len() as u64) as usize] as char);
        val /= ALPHABET.len() as u64;
    }
    format!("{now}-{suffix}")
}

fn parse_box(val: Option<&Value>) -> Option<[i32; 4]> {
    let arr = val?.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    Some([
        arr[0].as_f64()? as i32,
        arr[1].as_f64()? as i32,
        arr[2].as_f64()? as i32,
        arr[3].as_f64()? as i32,
    ])
}

fn boxes_overlap(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

fn square_region(bbox: [i32; 4], frame_w: i32, frame_h: i32, scale: f64) -> [i32; 4] {
    let bw = (bbox[2] - bbox[0]).max(1) as f64;
    let bh = (bbox[3] - bbox[1]).max(1) as f64;
    let side = (bw.max(bh) * scale).round() as i32;
    let cx = (bbox[0] + bbox[2]) / 2;
    let cy = (bbox[1] + bbox[3]) / 2;
    let half = side / 2;
    let x1 = (cx - half).clamp(0, frame_w.saturating_sub(1));
    let y1 = (cy - half).clamp(0, frame_h.saturating_sub(1));
    let x2 = (cx + half).clamp(x1 + 1, frame_w);
    let y2 = (cy + half).clamp(y1 + 1, frame_h);
    [x1, y1, x2, y2]
}

fn training_filename(event_id: &str, timestamp: f64, name: &str, score: f64) -> String {
    format!(
        "{event_id}-{timestamp:.6}-{}-{score:.2}.webp",
        training_label(name)
    )
}

fn save_training_webp(dir: &Path, filename: &str, rgb: &[u8], w: u32, h: u32, max_files: usize) {
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Some(img) = RgbImage::from_raw(w, h, rgb.to_vec()) {
        let _ = img.save_with_format(dir.join(filename), ImageFormat::WebP);
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut files: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                meta.is_file()
                    .then(|| (meta.modified().unwrap_or(UNIX_EPOCH), e.path()))
            })
            .collect();
        if files.len() > max_files {
            files.sort_by_key(|(t, _)| *t);
            let remove_count = files.len() - max_files;
            for (_, path) in files.into_iter().take(remove_count) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

const STATIONARY_SCAN_SECONDS: f64 = 5.0;

/// Skips moving objects that aren't confirmed yet, and parked ones after a
/// few seconds.
fn worth_reading(obj_data: &Value, cam_cfg: &CameraMaintainerConfig) -> bool {
    if !obj_data["stationary"].as_bool().unwrap_or(false) {
        return obj_data["position_changes"].as_i64().unwrap_or(0) != 0;
    }
    let still = obj_data["motionless_count"].as_i64().unwrap_or(0) - cam_cfg.stationary_threshold;
    still as f64 / cam_cfg.detect_fps.max(1.0) <= STATIONARY_SCAN_SECONDS
}

/// Returns false, publishing nothing, for a plate the filters leave out.
pub(super) fn publish_plate(
    config: &LprConfig,
    camera: &CameraMaintainerConfig,
    ipc: &MaintainerIpc,
    id: &str,
    PlateObservation { plate, score }: &PlateObservation,
    plate_box: [i32; 4],
) -> bool {
    if !passes_plate_filters(plate, config.min_plate_length, config.format.as_deref()) {
        return false;
    }
    let known = match_known_plate(plate, &config.known_plates, config.match_distance);
    if let Some(name) = &known {
        ipc.publish_event_metadata("sub_label", json!([id, name, score]));
    }
    let update = json!({
        "type": "lpr",
        "id": id,
        "camera": camera.name,
        "timestamp": now_unix_secs(),
        "name": known,
        "plate": plate,
        "score": score,
        "plate_box": plate_box,
    });
    let _ = ipc.send_comms("tracked_object_update", Value::String(update.to_string()));
    ipc.publish_event_metadata(
        "attribute",
        json!([id, "recognized_license_plate", plate, score]),
    );
    true
}

fn best_plate_attribute(obj_data: &Value) -> Option<[i32; 4]> {
    let score = |a: &&Value| a["score"].as_f64().unwrap_or(0.0);
    obj_data["current_attributes"]
        .as_array()?
        .iter()
        .filter(|a| a["label"] == "license_plate")
        .max_by(|a, b| score(a).total_cmp(&score(b)))
        .and_then(|a| parse_box(a.get("box")))
}

pub(super) fn box_area(b: [i32; 4]) -> i64 {
    i64::from((b[2] - b[0]).max(0)) * i64::from((b[3] - b[1]).max(0))
}

pub(super) fn doubled(image: &Image) -> Image {
    resize(
        image,
        image.width * 2,
        image.height * 2,
        Interpolation::Linear,
    )
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use serde_json::json;

    use super::super::config::{CameraMaintainerConfig, CustomModelConfig};
    use super::{
        CameraState, FaceHistory, best_plate_attribute, face_candidates, object_consensus,
        training_filename, weighted_face, worth_reading,
    };

    #[test]
    fn plates_are_read_while_a_vehicle_moves_and_shortly_after() {
        let cam = CameraMaintainerConfig {
            detect_fps: 5.0,
            stationary_threshold: 50,
            ..Default::default()
        };
        let read = |stationary: bool, changes: i64, motionless: i64| {
            let object = json!({
                "stationary": stationary,
                "position_changes": changes,
                "motionless_count": motionless,
            });
            worth_reading(&object, &cam)
        };
        assert!(!read(false, 0, 0));
        assert!(read(false, 1, 0));
        assert!(read(true, 1, 75));
        assert!(!read(true, 1, 76));
    }

    #[test]
    fn the_most_confident_plate_attribute_wins() {
        let object = json!({"current_attributes": [
            {"label": "license_plate", "score": 0.6, "box": [1, 1, 2, 2]},
            {"label": "license_plate", "score": 0.9, "box": [3, 3, 4, 4]},
            {"label": "ups", "score": 0.99, "box": [5, 5, 6, 6]},
        ]});
        assert_eq!(best_plate_attribute(&object), Some([3, 3, 4, 4]));
    }

    fn faces(list: &[(&str, f64, i64)]) -> FaceHistory {
        list.iter()
            .map(|(n, s, a)| (n.to_string(), *s, *a))
            .collect()
    }

    #[test]
    fn unknown_faces_do_not_lower_a_name() {
        let history = faces(&[
            ("ann", 0.95, 9000),
            ("unknown", 0.5, 9000),
            ("ann", 0.95, 100),
        ]);
        let (name, score) = weighted_face(&history, 0.8, 1).unwrap();
        assert_eq!(name, "ann");
        assert!((score - 0.95).abs() < 1e-9);
        assert_eq!(weighted_face(&history, 0.8, 3), None);
    }

    #[test]
    fn tied_names_are_not_trusted() {
        assert_eq!(
            weighted_face(&faces(&[("ann", 0.99, 4000), ("bob", 0.9, 4000)]), 0.8, 1),
            None
        );
        let history = faces(&[("ann", 0.99, 4000), ("bob", 0.9, 4000), ("ann", 0.9, 4000)]);
        assert_eq!(weighted_face(&history, 0.8, 1).unwrap().0, "ann");
    }

    #[test]
    fn candidates_average_over_every_face() {
        let guesses = [("Sam", 0.4), ("Alex", 0.9), ("", 0.0), ("Alex", 0.7)]
            .map(|(name, score)| (name.to_string(), score));
        let list = face_candidates(&guesses);
        assert_eq!(list[0].name, "Alex");
        assert!((list[0].likelihood - 0.4).abs() < 1e-9);
        assert!((list[1].likelihood - 0.1).abs() < 1e-9);
    }

    #[test]
    fn none_counts_against_an_object_label() {
        let results = |x: usize, none: usize| {
            let mut all = vec![("X".to_string(), 0.9); x];
            all.extend(vec![("none".to_string(), 0.9); none]);
            all
        };
        assert_eq!(object_consensus(&results(2, 0)), None);
        assert_eq!(object_consensus(&results(3, 7)), None);
        assert_eq!(object_consensus(&results(6, 4)).unwrap().0, "X");
    }

    #[test]
    fn states_change_after_three_results_and_run_once_a_second() {
        let mut state = CameraState::new();
        let start = Instant::now();
        let after = |ms| start + std::time::Duration::from_millis(ms);
        assert!(state.due(start, None, true));
        assert!(!state.due(start, None, false));
        state.last_run = Some(start);
        assert!(!state.due(after(600), None, true));
        assert!(state.due(after(1100), None, true));

        assert_eq!(state.verify("open", 1.0), None);
        assert!(state.due(after(600), None, false));
        assert_eq!(state.verify("open", 2.0), None);
        assert_eq!(state.verify("open", 3.0), Some((None, 1.0)));
        assert!(!state.worth_saving("open", 1.0));
        assert!(state.worth_saving("open", 0.99));
        for t in [4.0, 5.0] {
            assert_eq!(state.verify("closed", t), None);
        }
        assert_eq!(
            state.verify("closed", 6.0),
            Some((Some("open".to_string()), 4.0))
        );
    }

    #[test]
    fn custom_models_are_enabled_unless_turned_off() {
        let config: CustomModelConfig = serde_json::from_value(json!({"name": "Door"})).unwrap();
        assert!(config.enabled);
    }

    #[test]
    fn training_filename_matches_face_library_layout() {
        let name = training_filename("1765900000.123456-ab12cd", 1765900001.5, "unknown", 0.8765);
        let stem = name.strip_suffix(".webp").unwrap();
        let parts: Vec<&str> = stem.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(
            format!("{}-{}", parts[0], parts[1]),
            "1765900000.123456-ab12cd"
        );
        assert_eq!(parts[2].parse::<f64>().unwrap(), 1765900001.5);
        assert_eq!(parts[3], "unknown");
        assert_eq!(parts[4], "0.88");
    }
}
