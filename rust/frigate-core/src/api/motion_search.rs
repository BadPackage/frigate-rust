use crate::config::SharedConfig;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::bookkeeping::BookkeepingManager;
use crate::config::CoreConfig;
use crate::dispatcher::CoreDispatcher;

use super::auth::{get_current_user, random_hex, require_camera_access};
use super::exporter::{concat_file, probe_size};
use super::state::{ApiState, json_error, now_ts};

const MAX_ACTIVE_JOBS: usize = 3;
const FINISHED_JOB_TTL: f64 = 600.0;
const HEATMAP_GRID: usize = 16;
const MAX_RUN_SECONDS: f64 = 600.0;
const RUN_GAP_SECONDS: f64 = 1.0;
/// Longest side of the frames that are compared.
const SCALE_TARGET: f64 = 400.0;
const KEYFRAME_MAX_GAP_MS: i64 = 2000;
const FALLBACK_FPS: f64 = 2.0;
const MIN_HIT_GAP: f64 = 1.0;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MotionSearchHit {
    pub timestamp: f64,
    pub change_percentage: f64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct MotionSearchMetrics {
    pub segments_scanned: usize,
    pub segments_processed: usize,
    pub metadata_inactive_segments: usize,
    pub heatmap_roi_skip_segments: usize,
    pub fallback_full_range_segments: usize,
    pub frames_decoded: usize,
    pub wall_time_seconds: f64,
    pub segments_with_errors: usize,
}

#[derive(Debug, Clone)]
pub struct MotionSearchJob {
    pub id: String,
    pub camera: String,
    pub username: String,
    pub status: &'static str,
    pub request: MotionSearchRequest,
    pub results: Vec<MotionSearchHit>,
    pub error_message: Option<String>,
    pub metrics: MotionSearchMetrics,
    pub scanning_timestamp: f64,
    pub progress: f64,
    pub start_time: Option<f64>,
    pub end_time: Option<f64>,
}

impl MotionSearchJob {
    fn payload(&self) -> Value {
        json!({
            "id": self.id,
            "job_type": "motion_search",
            "status": self.status,
            "camera": self.camera,
            "start_time_range": self.request.start_time,
            "end_time_range": self.request.end_time,
            "polygon_points": self.request.polygon_points,
            "threshold": self.request.threshold,
            "min_area": self.request.min_area,
            "parallel": self.request.parallel,
            "max_results": self.request.max_results,
            "total_frames_processed": self.metrics.frames_decoded,
            "scanning_timestamp": self.scanning_timestamp,
            "progress": self.progress,
            "metrics": self.metrics,
            "start_time": self.start_time,
            "end_time": self.end_time,
            "error_message": self.error_message,
            "results": {
                "results": self.results,
                "total_frames_processed": self.metrics.frames_decoded,
            },
        })
    }
}

struct Entry {
    job: MotionSearchJob,
    cancel: Arc<AtomicBool>,
}

pub struct MotionSearchManager {
    config: SharedConfig,
    bookkeeping: Arc<BookkeepingManager>,
    dispatcher: Arc<CoreDispatcher>,
    jobs: Mutex<HashMap<String, Entry>>,
}

#[derive(Debug, Clone)]
struct Segment {
    path: String,
    start: f64,
    end: f64,
    duration: f64,
    keyframes: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq)]
struct Region {
    crop: (u32, u32, u32, u32),
    width: usize,
    height: usize,
    mask: Vec<bool>,
}

impl MotionSearchManager {
    pub fn new(
        config: SharedConfig,
        bookkeeping: Arc<BookkeepingManager>,
        dispatcher: Arc<CoreDispatcher>,
    ) -> Self {
        Self {
            config,
            bookkeeping,
            dispatcher,
            jobs: Mutex::default(),
        }
    }

    pub fn start_job(
        self: &Arc<Self>,
        camera: String,
        username: String,
        request: MotionSearchRequest,
    ) -> Result<String, (StatusCode, &'static str)> {
        let id = format!("motion_{}", random_hex(8));
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut jobs = self.jobs.lock().unwrap();
            let expired = now_ts() - FINISHED_JOB_TTL;
            jobs.retain(|_, e| e.job.end_time.is_none_or(|t| t > expired));
            let mut active = 0;
            for entry in jobs.values().filter(|e| e.job.end_time.is_none()) {
                active += 1;
                if username != "anonymous"
                    && entry.job.username == username
                    && entry.job.status != "cancelled"
                {
                    return Err((
                        StatusCode::CONFLICT,
                        "A motion search is already running for this user",
                    ));
                }
            }
            if active >= MAX_ACTIVE_JOBS {
                return Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    "Too many motion searches are running",
                ));
            }
            jobs.insert(
                id.clone(),
                Entry {
                    job: MotionSearchJob {
                        id: id.clone(),
                        camera: camera.clone(),
                        username,
                        status: "queued",
                        scanning_timestamp: request.start_time,
                        request: request.clone(),
                        results: Vec::new(),
                        error_message: None,
                        metrics: MotionSearchMetrics::default(),
                        progress: 0.0,
                        start_time: None,
                        end_time: None,
                    },
                    cancel: cancel.clone(),
                },
            );
        }

        let manager = Arc::clone(self);
        let job_id = id.clone();
        tokio::task::spawn_blocking(move || {
            let started = now_ts();
            manager.update(&job_id, |job| {
                if job.status == "queued" {
                    job.status = "running";
                }
                job.start_time = Some(started);
            });
            let search = Search {
                manager: &manager,
                job_id: &job_id,
                camera: &camera,
                request: &request,
                cancel: &cancel,
                last_progress: Mutex::new(Instant::now()),
            };
            let result = search.run();
            manager.update(&job_id, |job| {
                let now = now_ts();
                job.end_time = Some(now);
                job.metrics.wall_time_seconds = now - started;
                if cancel.load(Ordering::Relaxed) {
                    job.status = "cancelled";
                    return;
                }
                match result {
                    Ok(()) => {
                        job.status = "success";
                        job.progress = 1.0;
                    }
                    Err(e) => {
                        crate::error!("Motion search {} failed: {e}", job.id);
                        job.status = "failed";
                        job.error_message = Some(e);
                    }
                }
            });
        });
        Ok(id)
    }

    fn update(&self, job_id: &str, change: impl FnOnce(&mut MotionSearchJob)) {
        let payload = {
            let mut jobs = self.jobs.lock().unwrap();
            let Some(entry) = jobs.get_mut(job_id) else {
                return;
            };
            change(&mut entry.job);
            entry.job.payload()
        };
        self.dispatcher.update_job_state(payload);
    }

    pub fn get_job(&self, camera: &str, job_id: &str) -> Option<MotionSearchJob> {
        let jobs = self.jobs.lock().unwrap();
        let job = &jobs.get(job_id)?.job;
        (job.camera == camera).then(|| job.clone())
    }

    pub fn cancel_job(&self, camera: &str, job_id: &str) -> Option<String> {
        {
            let jobs = self.jobs.lock().unwrap();
            let entry = jobs.get(job_id).filter(|e| e.job.camera == camera)?;
            if !matches!(entry.job.status, "queued" | "running") {
                return Some(entry.job.status.to_string());
            }
            entry.cancel.store(true, Ordering::Relaxed);
        }
        self.update(job_id, |job| job.status = "cancelled");
        Some("cancelled".to_string())
    }
}

struct Search<'a> {
    manager: &'a MotionSearchManager,
    job_id: &'a str,
    camera: &'a str,
    request: &'a MotionSearchRequest,
    cancel: &'a AtomicBool,
    last_progress: Mutex<Instant>,
}

impl Search<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn run(&self) -> Result<(), String> {
        let cfg = self
            .manager
            .config
            .read()
            .map(|c| c.clone())
            .unwrap_or_default();
        let segments = self.select_segments()?;
        let runs = coalesce(segments);
        let Some(first) = runs.first() else {
            return Ok(());
        };
        let (width, height) =
            probe_size(&cfg, &first[0].path).ok_or("Could not read the recording size")?;
        let region = Region::new(&self.request.polygon_points, width, height);
        if !region.mask.contains(&true) {
            return Ok(());
        }

        let workers = if self.request.parallel {
            std::thread::available_parallelism()
                .map_or(1, |n| n.get())
                .min(4)
        } else {
            1
        };
        let mut hits: Vec<MotionSearchHit> = Vec::new();
        let mut done = 0;
        for batch in runs.chunks(workers) {
            if self.cancelled() {
                return Ok(());
            }
            let outputs: Vec<_> = std::thread::scope(|scope| {
                let handles: Vec<_> = batch
                    .iter()
                    .map(|run| scope.spawn(|| self.search_run(&cfg, run, &region)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err("worker panicked".into())))
                    .collect()
            });
            for (run, output) in batch.iter().zip(outputs) {
                done += 1;
                let (mut frames, mut errors) = (0, 0);
                match output {
                    Ok((found, count)) => {
                        hits.extend(found);
                        frames = count;
                    }
                    Err(e) => {
                        crate::warning!("Motion search skipped a run of recordings: {e}");
                        errors = 1;
                    }
                }
                hits = separate_hits(hits);
                hits.truncate(self.request.max_results);
                self.manager.update(self.job_id, |job| {
                    job.results = hits.clone();
                    job.progress = done as f64 / runs.len() as f64;
                    job.metrics.frames_decoded += frames;
                    job.metrics.segments_processed += run.len();
                    job.metrics.segments_with_errors += errors;
                });
            }
            if hits.len() >= self.request.max_results {
                break;
            }
        }
        Ok(())
    }

    fn select_segments(&self) -> Result<Vec<Segment>, String> {
        let db = self
            .manager
            .bookkeeping
            .db()
            .ok_or("Database unavailable")?;
        let bounds = roi_cells(&self.request.polygon_points);
        type Activity = (Option<i64>, Option<i64>, Option<i64>);
        let rows: Vec<(Segment, Activity, Option<String>)> = db
            .query(|conn| {
                conn.prepare(
                    "SELECT path, start_time, end_time, duration, keyframes,
                            motion, objects, regions, motion_heatmap
                     FROM recordings
                     WHERE camera = ?1 AND stream_type = 'main'
                       AND start_time < ?3 AND end_time > ?2
                     ORDER BY start_time ASC",
                )?
                .query_map(
                    params![self.camera, self.request.start_time, self.request.end_time],
                    |r| {
                        let keyframes: Option<String> = r.get(4)?;
                        Ok((
                            Segment {
                                path: r.get(0)?,
                                start: r.get(1)?,
                                end: r.get(2)?,
                                duration: r.get(3)?,
                                keyframes: keyframes
                                    .and_then(|k| serde_json::from_str(&k).ok())
                                    .unwrap_or_default(),
                            },
                            (r.get(5)?, r.get(6)?, r.get(7)?),
                            r.get(8)?,
                        ))
                    },
                )?
                .collect()
            })
            .map_err(|e| e.to_string())?;

        let mut metrics = MotionSearchMetrics {
            segments_scanned: rows.len(),
            ..Default::default()
        };
        let mut all = Vec::new();
        let mut selected = Vec::new();
        for (segment, activity, heatmap) in rows {
            all.push(segment.clone());
            let inactive = activity != (None, None, None)
                && [activity.0, activity.1, activity.2]
                    .iter()
                    .all(|v| v.unwrap_or(0) == 0);
            if inactive {
                metrics.metadata_inactive_segments += 1;
            } else if heatmap.is_some_and(|h| !heatmap_overlaps(&h, bounds)) {
                metrics.heatmap_roi_skip_segments += 1;
            } else {
                selected.push(segment);
            }
        }
        metrics.segments_processed = all.len() - selected.len();
        // Nothing passed, so look for motion the detector missed.
        if selected.is_empty() {
            metrics.fallback_full_range_segments = all.len();
            metrics.segments_processed = 0;
            selected = all;
        }
        self.manager
            .update(self.job_id, |job| job.metrics = metrics);
        Ok(selected)
    }

    fn search_run(
        &self,
        cfg: &CoreConfig,
        run: &[Segment],
        region: &Region,
    ) -> Result<(Vec<MotionSearchHit>, usize), String> {
        if let Some(times) = keyframe_times(run) {
            let (hits, frames) = self.decode(cfg, run, region, true, &|i| times.get(i).copied())?;
            if frames == times.len() || self.cancelled() {
                return Ok((hits, frames));
            }
        }
        self.decode(cfg, run, region, false, &|i| {
            Some(run_time(run, i as f64 / FALLBACK_FPS))
        })
    }

    /// Compares consecutive frames of a run. `time` gives a frame's wall time
    /// or `None` when the decoder returned more frames than expected.
    fn decode(
        &self,
        cfg: &CoreConfig,
        run: &[Segment],
        region: &Region,
        keyframes: bool,
        time: &dyn Fn(usize) -> Option<f64>,
    ) -> Result<(Vec<MotionSearchHit>, usize), String> {
        let list = cfg
            .cache_dir
            .join(format!("motion_search_{}.txt", random_hex(8)));
        let mut lines = String::new();
        for s in run {
            lines.push_str(&format!(
                "{}\nduration {}\n",
                concat_file(&s.path),
                s.duration
            ));
        }
        std::fs::write(&list, lines).map_err(|e| e.to_string())?;

        let (cw, ch, cx, cy) = region.crop;
        let rate = if keyframes {
            String::new()
        } else {
            format!("fps={FALLBACK_FPS}:round=up:start_time=0,")
        };
        let filter = format!(
            "{rate}crop={cw}:{ch}:{cx}:{cy},scale={}:{},format=gray",
            region.width, region.height
        );
        let mut command = Command::new("nice");
        command.args(["-n", "19", &cfg.ffmpeg_path]).args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
        ]);
        if keyframes {
            command.args(["-skip_frame", "nokey"]);
        }
        let child = command
            .args(["-f", "concat", "-safe", "0", "-i"])
            .arg(&list)
            .args(["-an", "-sn", "-dn", "-vf", &filter])
            .args(["-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                let _ = std::fs::remove_file(&list);
                return Err(format!("starting FFmpeg: {e}"));
            }
        };

        let mut stdout = child.stdout.take().ok_or("FFmpeg has no output")?;
        let mut detector = MotionDetector::new(region, self.request);
        let mut frame = vec![0u8; region.width * region.height];
        let mut hits = Vec::new();
        let mut count = 0;
        let mut stopped = false;
        while stdout.read_exact(&mut frame).is_ok() {
            stopped = self.cancelled();
            if stopped {
                break;
            }
            let at = time(count);
            count += 1;
            let change = detector.next(&frame);
            if let Some(at) = at {
                self.report_progress(at);
                if let Some(change_percentage) = change
                    && (self.request.start_time..=self.request.end_time).contains(&at)
                {
                    hits.push(MotionSearchHit {
                        timestamp: at,
                        change_percentage,
                    });
                }
            }
        }
        if stopped {
            let _ = child.kill();
        }
        drop(stdout);
        let status = child.wait();
        let _ = std::fs::remove_file(&list);
        match status {
            Ok(status) if status.success() || stopped || count > 0 => Ok((hits, count)),
            Ok(status) => Err(format!("FFmpeg failed ({status})")),
            Err(e) => Err(e.to_string()),
        }
    }

    fn report_progress(&self, at: f64) {
        let Ok(mut last) = self.last_progress.try_lock() else {
            return;
        };
        if last.elapsed() >= PROGRESS_INTERVAL {
            *last = Instant::now();
            self.manager
                .update(self.job_id, |job| job.scanning_timestamp = at);
        }
    }
}

impl Region {
    fn new(points: &[[f64; 2]], frame_width: u32, frame_height: u32) -> Self {
        let (fw, fh) = (f64::from(frame_width), f64::from(frame_height));
        let (x0, y0, x1, y1) = bounds(points);
        let even = |v: f64| (v as u32) & !1;
        let crop_x = even(x0 * fw).min(frame_width.saturating_sub(2));
        let crop_y = even(y0 * fh).min(frame_height.saturating_sub(2));
        let crop_w = even(x1 * fw - f64::from(crop_x)).max(2);
        let crop_h = even(y1 * fh - f64::from(crop_y)).max(2);
        let scale = (SCALE_TARGET / f64::from(crop_w.max(crop_h))).min(1.0);
        let width = even((f64::from(crop_w) * scale).round()).max(2) as usize;
        let height = even((f64::from(crop_h) * scale).round()).max(2) as usize;
        let mask = (0..width * height)
            .map(|i| {
                let (x, y) = ((i % width) as f64 + 0.5, (i / width) as f64 + 0.5);
                let px = (f64::from(crop_x) + x / width as f64 * f64::from(crop_w)) / fw;
                let py = (f64::from(crop_y) + y / height as f64 * f64::from(crop_h)) / fh;
                contains(points, px, py)
            })
            .collect();
        Self {
            crop: (crop_w, crop_h, crop_x, crop_y),
            width,
            height,
            mask,
        }
    }
}

struct MotionDetector<'a> {
    region: &'a Region,
    threshold: u16,
    mask_area: usize,
    min_pixels: usize,
    previous: Option<Vec<u8>>,
}

impl<'a> MotionDetector<'a> {
    fn new(region: &'a Region, request: &MotionSearchRequest) -> Self {
        let mask_area = region.mask.iter().filter(|m| **m).count();
        Self {
            region,
            threshold: u16::from(request.threshold),
            mask_area,
            min_pixels: (request.min_area / 100.0 * mask_area as f64) as usize,
            previous: None,
        }
    }

    /// The share of the region that changed, when it is at least the minimum.
    fn next(&mut self, frame: &[u8]) -> Option<f64> {
        let masked: Vec<u8> = frame
            .iter()
            .zip(&self.region.mask)
            .map(|(v, inside)| if *inside { *v } else { 0 })
            .collect();
        let previous = self.previous.replace(masked)?;
        let current = self.previous.as_ref()?;
        let diff: Vec<u8> = current
            .iter()
            .zip(&previous)
            .map(|(a, b)| a.abs_diff(*b))
            .collect();

        let (w, h) = (self.region.width, self.region.height);
        let mut changed = vec![false; diff.len()];
        for y in 0..h {
            let rows = [y.saturating_sub(1), y, (y + 1).min(h - 1)];
            for x in 0..w {
                let columns = [x.saturating_sub(1), x, (x + 1).min(w - 1)];
                let mut sum = 0u16;
                for (row, wy) in rows.iter().zip([1u16, 2, 1]) {
                    for (column, wx) in columns.iter().zip([1u16, 2, 1]) {
                        sum += u16::from(diff[row * w + column]) * wx * wy;
                    }
                }
                if (sum + 8) / 16 > self.threshold {
                    for row in rows {
                        for column in columns {
                            changed[row * w + column] = true;
                        }
                    }
                }
            }
        }
        for (pixel, inside) in changed.iter_mut().zip(&self.region.mask) {
            *pixel &= inside;
        }

        let area: usize = blob_sizes(&mut changed, w)
            .into_iter()
            .filter(|size| *size > self.min_pixels)
            .sum();
        (area > 0).then(|| (area as f64 / self.mask_area as f64 * 10_000.0).round() / 100.0)
    }
}

fn blob_sizes(pixels: &mut [bool], width: usize) -> Vec<usize> {
    let height = pixels.len() / width;
    let mut sizes = Vec::new();
    let mut stack = Vec::new();
    for start in 0..pixels.len() {
        if !std::mem::take(&mut pixels[start]) {
            continue;
        }
        let mut size = 0;
        stack.push(start);
        while let Some(i) = stack.pop() {
            size += 1;
            let (x, y) = (i % width, i / width);
            for ny in y.saturating_sub(1)..=(y + 1).min(height - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                    let n = ny * width + nx;
                    if std::mem::take(&mut pixels[n]) {
                        stack.push(n);
                    }
                }
            }
        }
        sizes.push(size);
    }
    sizes
}

fn bounds(points: &[[f64; 2]]) -> (f64, f64, f64, f64) {
    points.iter().fold((1.0, 1.0, 0.0, 0.0), |b, [x, y]| {
        (
            f64::min(b.0, *x),
            f64::min(b.1, *y),
            f64::max(b.2, *x),
            f64::max(b.3, *y),
        )
    })
}

fn contains(points: &[[f64; 2]], x: f64, y: f64) -> bool {
    let mut inside = false;
    let mut previous = points[points.len() - 1];
    for &point in points {
        let ([x1, y1], [x2, y2]) = (point, previous);
        if (y1 > y) != (y2 > y) && x < (x2 - x1) * (y - y1) / (y2 - y1) + x1 {
            inside = !inside;
        }
        previous = point;
    }
    inside
}

fn roi_cells(points: &[[f64; 2]]) -> [usize; 4] {
    let (x0, y0, x1, y1) = bounds(points);
    [x0, y0, x1, y1].map(|v| ((v * HEATMAP_GRID as f64) as usize).min(HEATMAP_GRID - 1))
}

fn heatmap_overlaps(heatmap: &str, [x0, y0, x1, y1]: [usize; 4]) -> bool {
    let Ok(Value::Object(cells)) = serde_json::from_str(heatmap) else {
        return true;
    };
    (y0..=y1).any(|y| (x0..=x1).any(|x| cells.contains_key(&(y * HEATMAP_GRID + x).to_string())))
}

fn coalesce(segments: Vec<Segment>) -> Vec<Vec<Segment>> {
    let mut runs: Vec<Vec<Segment>> = Vec::new();
    for segment in segments {
        if let Some(run) = runs.last_mut()
            && let (Some(first), Some(last)) = (run.first(), run.last())
            && segment.start - last.end <= RUN_GAP_SECONDS
            && segment.end - first.start <= MAX_RUN_SECONDS
        {
            run.push(segment);
        } else {
            runs.push(vec![segment]);
        }
    }
    runs
}

/// Wall times of a run's keyframes, when they are close enough together to
/// stand in for the whole video.
fn keyframe_times(run: &[Segment]) -> Option<Vec<f64>> {
    let mut times = Vec::new();
    for s in run {
        if s.keyframes.is_empty()
            || s.keyframes
                .windows(2)
                .any(|w| w[1] - w[0] > KEYFRAME_MAX_GAP_MS)
        {
            return None;
        }
        let tail = (s.duration * 1000.0) as i64 - s.keyframes[s.keyframes.len() - 1];
        if tail > KEYFRAME_MAX_GAP_MS {
            return None;
        }
        times.extend(s.keyframes.iter().map(|k| s.start + *k as f64 / 1000.0));
    }
    (times.len() >= 2).then_some(times)
}

fn run_time(run: &[Segment], offset: f64) -> f64 {
    let mut left = offset;
    for s in run {
        if left < s.duration {
            return s.start + left;
        }
        left -= s.duration;
    }
    run.last().map_or(0.0, |s| s.end)
}

fn separate_hits(mut hits: Vec<MotionSearchHit>) -> Vec<MotionSearchHit> {
    hits.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
    let mut last = f64::NEG_INFINITY;
    hits.retain(|h| {
        let keep = h.timestamp - last >= MIN_HIT_GAP;
        if keep {
            last = h.timestamp;
        }
        keep
    });
    hits
}

#[derive(Debug, Clone, Deserialize)]
pub struct MotionSearchRequest {
    pub start_time: f64,
    pub end_time: f64,
    pub polygon_points: Vec<[f64; 2]>,
    #[serde(default = "default_threshold")]
    pub threshold: u8,
    #[serde(default = "default_min_area")]
    pub min_area: f64,
    #[serde(default)]
    pub parallel: bool,
    #[serde(default = "default_max_results")]
    pub max_results: usize,
}

impl MotionSearchRequest {
    fn is_valid(&self) -> bool {
        self.polygon_points.len() >= 3
            && self
                .polygon_points
                .iter()
                .flatten()
                .all(|v| (0.0..=1.0).contains(v))
            && self.start_time < self.end_time
            && self.threshold > 0
            && (0.0..=100.0).contains(&self.min_area)
            && (1..=1000).contains(&self.max_results)
    }
}

fn default_threshold() -> u8 {
    30
}

fn default_min_area() -> f64 {
    5.0
}

fn default_max_results() -> usize {
    25
}

pub fn router() -> Router<ApiState> {
    Router::new()
        .route("/{camera_name}/search/motion", post(start_motion_search))
        .route(
            "/{camera_name}/search/motion/{job_id}",
            get(get_motion_search),
        )
        .route(
            "/{camera_name}/search/motion/{job_id}/cancel",
            post(cancel_motion_search),
        )
}

async fn start_motion_search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath(camera_name): AxumPath<String>,
    Json(body): Json<MotionSearchRequest>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_camera_access(&headers, &cfg, &camera_name) {
        return resp;
    }
    if !cfg.cameras.contains_key(&camera_name) {
        return json_error(StatusCode::NOT_FOUND, "Camera not found");
    }
    if !body.is_valid() {
        return json_error(StatusCode::BAD_REQUEST, "Invalid motion search parameters");
    }
    let username = get_current_user(&headers)
        .map(|(u, _)| u)
        .unwrap_or_else(|_| "anonymous".to_string());

    match state.motion_search.start_job(camera_name, username, body) {
        Ok(job_id) => Json(json!({
            "success": true,
            "message": "Motion search started",
            "job_id": job_id,
        }))
        .into_response(),
        Err((status, msg)) => json_error(status, msg),
    }
}

async fn get_motion_search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath((camera_name, job_id)): AxumPath<(String, String)>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_camera_access(&headers, &cfg, &camera_name) {
        return resp;
    }
    if !cfg.cameras.contains_key(&camera_name) {
        return json_error(StatusCode::NOT_FOUND, "Camera not found");
    }
    let Some(job) = state.motion_search.get_job(&camera_name, &job_id) else {
        return json_error(StatusCode::NOT_FOUND, "Motion search job not found");
    };
    Json(json!({
        "success": job.status != "failed",
        "message": job.error_message.as_deref().unwrap_or("Motion search status"),
        "status": job.status,
        "results": job.results,
        "total_frames_processed": job.metrics.frames_decoded,
        "error_message": job.error_message,
        "metrics": job.metrics,
        "scanning_timestamp": job.scanning_timestamp,
        "progress": job.progress,
    }))
    .into_response()
}

async fn cancel_motion_search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    AxumPath((camera_name, job_id)): AxumPath<(String, String)>,
) -> Response {
    let cfg = state.cfg();
    if let Err(resp) = require_camera_access(&headers, &cfg, &camera_name) {
        return resp;
    }
    if !cfg.cameras.contains_key(&camera_name) {
        return json_error(StatusCode::NOT_FOUND, "Camera not found");
    }
    match state.motion_search.cancel_job(&camera_name, &job_id) {
        Some(status) => Json(json!({
            "success": true,
            "message": "Motion search cancelled",
            "status": status,
        }))
        .into_response(),
        None => json_error(StatusCode::NOT_FOUND, "Motion search job not found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: [[f64; 2]; 4] = [[0.25, 0.25], [0.75, 0.25], [0.75, 0.75], [0.25, 0.75]];

    fn request() -> MotionSearchRequest {
        serde_json::from_value(json!({
            "start_time": 0.0,
            "end_time": 100.0,
            "polygon_points": SQUARE,
        }))
        .unwrap()
    }

    fn segment(start: f64, keyframes: &[i64]) -> Segment {
        Segment {
            path: String::new(),
            start,
            end: start + 10.0,
            duration: 10.0,
            keyframes: keyframes.to_vec(),
        }
    }

    #[test]
    fn heatmap_cells_are_indexed_by_row() {
        let cells = roi_cells(&SQUARE);
        assert_eq!(cells, [4, 4, 12, 12]);
        assert!(heatmap_overlaps(r#"{"68": 5}"#, cells));
        assert!(!heatmap_overlaps(r#"{"4": 255, "240": 9}"#, cells));
        assert!(heatmap_overlaps("not json", cells));
    }

    #[test]
    fn only_changes_inside_the_region_count() {
        let region = Region::new(&SQUARE, 200, 100);
        assert_eq!(region.crop, (100, 50, 50, 24));
        let req = request();
        let mut detector = MotionDetector::new(&region, &req);
        let blank = vec![20u8; region.width * region.height];
        assert_eq!(detector.next(&blank), None);
        assert_eq!(detector.next(&blank), None);
        let mut moved = blank.clone();
        for y in 10..30 {
            for x in 10..40 {
                moved[y * region.width + x] = 200;
            }
        }
        let change = detector.next(&moved).unwrap();
        assert!((10.0..20.0).contains(&change), "{change}");
        let mut speck = moved.clone();
        speck[45 * region.width + 90] = 255;
        assert_eq!(detector.next(&speck), None);
    }

    #[test]
    fn frames_map_back_to_wall_time() {
        let every_two: Vec<i64> = (0..5).map(|i| i * 2000).collect();
        let runs = coalesce(vec![
            segment(0.0, &every_two),
            segment(10.2, &every_two),
            segment(60.0, &[0, 9000]),
        ]);
        assert_eq!(runs.len(), 2);
        let times = keyframe_times(&runs[0]).unwrap();
        assert_eq!((times.len(), times[5]), (10, 10.2));
        assert_eq!(keyframe_times(&runs[1]), None);
        assert_eq!(run_time(&runs[0], 12.0), 12.2);
    }
}
