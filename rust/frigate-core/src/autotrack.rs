//! Moves PTZ cameras after the objects `frigate-detector` follows. The detector
//! decides on the moves; this sends them, reports when the camera moves through
//! shared memory, and returns the camera to its preset.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use frigate_config::types::AutotrackingConfig;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::state::ApiState;
use crate::config::edit_config;
use crate::onvif::CameraOnvifState;

// the layout of `PtzMetrics` in frigate-detector's host.rs
const START: u64 = 0;
const STOP: u64 = 8;
const FRAME_TIME: u64 = 16;
const ZOOM_LEVEL: u64 = 24;
const MAX_ZOOM: u64 = 32;
const MIN_ZOOM: u64 = 40;
const MOTOR_STOPPED: u64 = 48;
const RESET: u64 = 49;
const SIZE: usize = 64;

const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
const STATUS_INTERVAL: Duration = Duration::from_millis(100);
const MAX_MOVE_TIME: Duration = Duration::from_secs(30);
const CALIBRATION_STEPS: usize = 30;
const MAX_MOVE_METRICS: usize = 500;

pub fn metrics_path(camera: &str) -> PathBuf {
    let path = PathBuf::from(format!("/dev/shm/frigate_ptz_{camera}"));
    if std::fs::metadata(&path).map_or(0, |m| m.len()) < SIZE as u64
        && let Err(e) = Metrics::create(&path)
    {
        crate::error!("Failed creating the PTZ metrics of {camera}: {e}");
    }
    path
}

struct Metrics(File);

impl Metrics {
    fn create(path: &PathBuf) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        let mut empty = [0u8; SIZE];
        empty[MOTOR_STOPPED as usize] = 1;
        empty[RESET as usize] = 1;
        file.write_all_at(&empty, 0)?;
        Ok(Self(file))
    }

    fn get(&self, at: u64) -> f64 {
        let mut bytes = [0; 8];
        let _ = self.0.read_exact_at(&mut bytes, at);
        f64::from_le_bytes(bytes)
    }

    fn set(&self, at: u64, value: f64) {
        let _ = self.0.write_all_at(&value.to_le_bytes(), at);
    }

    fn flag(&self, at: u64) -> bool {
        let mut byte = [0];
        let _ = self.0.read_exact_at(&mut byte, at);
        byte[0] != 0
    }

    fn set_flag(&self, at: u64, value: bool) {
        let _ = self.0.write_all_at(&[u8::from(value)], at);
    }

    fn started(&self) {
        self.set(START, self.get(FRAME_TIME));
        self.set(STOP, 0.0);
        self.set_flag(MOTOR_STOPPED, false);
    }

    fn stopped(&self) {
        if !self.flag(MOTOR_STOPPED) {
            self.set(STOP, self.get(FRAME_TIME));
            self.set_flag(MOTOR_STOPPED, true);
        }
    }

    fn was_moving_at(&self, frame_time: f64) -> bool {
        let (start, stop) = (self.get(START), self.get(STOP));
        start != 0.0 && frame_time > start && (stop == 0.0 || frame_time <= stop)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Action {
    InitRequest,
    Active {
        #[serde(rename = "object_id")]
        _object_id: String,
    },
    Move {
        frame_time: f64,
        pan: f64,
        tilt: f64,
        zoom: f64,
    },
    End {
        #[serde(rename = "object_id")]
        _object_id: String,
    },
}

#[derive(Default)]
pub struct AutoTracker {
    queues: Mutex<HashMap<String, Sender<Action>>>,
}

impl AutoTracker {
    /// Set up the cameras that track from the start, which may calibrate them.
    pub fn start(&self, api: &ApiState) {
        let cameras: Vec<String> = api
            .full_config
            .read()
            .unwrap()
            .cameras
            .iter()
            .filter(|(_, c)| c.enabled && c.onvif.autotracking.enabled)
            .map(|(name, _)| name.clone())
            .collect();
        for camera in cameras {
            self.queue(api, &camera, true);
        }
    }

    pub fn handle(&self, api: &ApiState, data: &Value) {
        let Some(camera) = data["camera"].as_str() else {
            return;
        };
        if tracking_config(api, camera).is_none() {
            return;
        }
        let queue = self.queue(api, camera, false);
        for action in data["actions"].as_array().into_iter().flatten() {
            match serde_json::from_value(action.clone()) {
                Ok(action) => {
                    let _ = queue.send(action);
                }
                Err(e) => crate::warning!("Ignoring an unknown PTZ action for {camera}: {e}"),
            }
        }
    }

    fn queue(&self, api: &ApiState, camera: &str, startup: bool) -> Sender<Action> {
        let mut queues = self.queues.lock().unwrap();
        if let Some(queue) = queues.get(camera) {
            return queue.clone();
        }
        let (queue, actions) = channel();
        queues.insert(camera.to_string(), queue.clone());
        let (api, camera) = (api.clone(), camera.to_string());
        std::thread::spawn(move || {
            match Tracker::set_up(&api, &camera, startup) {
                Ok(mut tracker) => tracker.run(&actions),
                Err(reason) => disable(&api, &camera, &reason),
            }
            api.autotracker.queues.lock().unwrap().remove(&camera);
        });
        queue
    }
}

fn tracking_config(api: &ApiState, camera: &str) -> Option<AutotrackingConfig> {
    let config = api.full_config.read().unwrap();
    let camera = config.cameras.get(camera)?;
    (camera.enabled && camera.onvif.autotracking.enabled).then(|| camera.onvif.autotracking.clone())
}

fn disable(api: &ApiState, camera: &str, reason: &str) {
    crate::warning!("Disabling autotracking for {camera}: {reason}");
    edit_config(&api.config, |c| {
        if let Some(cam) = c.cameras.get_mut(camera) {
            cam.ptz_autotracker.enabled = false;
        }
    });
    api.apply_camera_runtime_command(camera, "ptz_autotracker", &Value::Bool(false));
    let topic = format!("{camera}/ptz_autotracker/state");
    api.dispatcher
        .publish(&topic, json!("OFF"), true, false, false);
}

struct Timing {
    distance: f64,
    seconds: f64,
}

struct Tracker<'a> {
    api: &'a ApiState,
    camera: &'a str,
    config: AutotrackingConfig,
    metrics: Metrics,
    calibrating: bool,
    intercept: Option<f64>,
    coefficients: Vec<f64>,
    zoom_time: f64,
    timings: Vec<Timing>,
    tracking: bool,
    /// When the last object was lost, until the camera is back at its preset.
    lost_at: Option<f64>,
    active: bool,
    sent_at: Instant,
}

impl<'a> Tracker<'a> {
    fn set_up(api: &'a ApiState, camera: &'a str, startup: bool) -> Result<Self, String> {
        let config = tracking_config(api, camera).ok_or("autotracking is off")?;
        let onvif = api.onvif.ensure_initialized(camera)?;
        if onvif.fov_range.is_none() {
            return Err("FOV relative movement not supported".to_string());
        }
        if !onvif.reports_move_status() {
            return Err("ONVIF MoveStatus not supported".to_string());
        }
        let metrics = Metrics::create(&metrics_path(camera))
            .map_err(|e| format!("the PTZ metrics can't be opened: {e}"))?;

        let mut tracker = Self {
            api,
            camera,
            config,
            metrics,
            calibrating: false,
            intercept: None,
            coefficients: Vec::new(),
            zoom_time: 0.0,
            timings: Vec::new(),
            tracking: false,
            lost_at: None,
            active: false,
            sent_at: Instant::now(),
        };
        if tracker.zooming() != "disabled" && onvif.zoom_range.is_none() {
            crate::warning!("{camera} will not zoom while tracking: its zoom range is unavailable");
        }
        if let [min_zoom, max_zoom, intercept, a, b, zoom_time] = tracker.config.weights()[..] {
            tracker.metrics.set(MIN_ZOOM, min_zoom);
            tracker.metrics.set(MAX_ZOOM, max_zoom);
            tracker.intercept = Some(intercept);
            tracker.coefficients = vec![a, b];
            tracker.zoom_time = zoom_time;
        }
        tracker.update_status()?;
        if startup && tracker.config.calibrate_on_startup {
            tracker.calibrating = true;
            tracker.send_runtime(false);
            tracker
                .calibrate()
                .map_err(|e| format!("calibration failed: {e}"))?;
            tracker.calibrating = false;
        }
        tracker.publish_active(false);
        tracker.send_runtime(false);
        Ok(tracker)
    }

    fn run(&mut self, actions: &Receiver<Action>) {
        let mut maintained = Instant::now();
        loop {
            let action = match actions.recv_timeout(MAINTENANCE_INTERVAL) {
                Ok(action) => Some(action),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let Some(config) = tracking_config(self.api, self.camera) else {
                break;
            };
            self.config = config;
            if let Some(action) = action {
                self.act(action);
            }
            if maintained.elapsed() >= MAINTENANCE_INTERVAL {
                if let Err(e) = self.maintain() {
                    crate::warning!("Autotracking {} failed: {e}", self.camera);
                }
                maintained = Instant::now();
            }
        }
        if self.active {
            self.publish_active(false);
        }
    }

    fn act(&mut self, action: Action) {
        match action {
            Action::InitRequest => {
                if self.sent_at.elapsed() > MAINTENANCE_INTERVAL {
                    self.send_runtime(false);
                }
            }
            Action::Active { .. } => {
                self.tracking = true;
                self.lost_at = None;
                if !self.active {
                    self.publish_active(true);
                }
            }
            Action::Move {
                frame_time,
                pan,
                tilt,
                zoom,
            } => {
                if !self.metrics.was_moving_at(frame_time)
                    && let Err(e) = self.follow(pan, tilt, zoom)
                {
                    crate::warning!("Failed moving {}: {e}", self.camera);
                    self.metrics.stopped();
                }
            }
            Action::End { .. } => {
                self.tracking = false;
                self.lost_at = Some(self.metrics.get(FRAME_TIME));
            }
        }
    }

    fn follow(&mut self, pan: f64, tilt: f64, zoom: f64) -> Result<(), String> {
        let moves = pan != 0.0 || tilt != 0.0;
        let relative = self.zooming() == "relative";
        if moves || (relative && zoom != 0.0) {
            self.move_relative(pan, tilt, if relative { zoom } else { 0.0 })?;
        }
        let seconds = self.metrics.get(STOP) - self.metrics.get(START);
        if self.zooming() == "absolute" && zoom > 0.0 && zoom != self.metrics.get(ZOOM_LEVEL) {
            let start = moves.then(|| self.metrics.get(START));
            self.zoom_to(zoom, start)?;
        }

        if moves
            && self.intercept.is_some()
            && self.config.calibrate_on_startup
            && self.timings.len() < MAX_MOVE_METRICS
        {
            self.timings.push(Timing {
                distance: pan.abs() + tilt.abs(),
                seconds,
            });
            if self.timings.len().is_multiple_of(50) {
                self.learn(false)?;
            }
        }
        Ok(())
    }

    fn maintain(&mut self) -> Result<(), String> {
        if self.tracking {
            return Ok(());
        }
        if !self.metrics.flag(MOTOR_STOPPED) {
            self.update_status()?;
        }
        let Some(lost_at) = self.lost_at else {
            return Ok(());
        };
        if self.metrics.get(FRAME_TIME) - lost_at < self.config.timeout as f64 {
            return Ok(());
        }
        self.lost_at = None;
        self.send_runtime(true);
        self.wait_until_stopped()?;
        let returned = self.return_to_preset();
        self.publish_active(false);
        returned
    }

    fn onvif(&self) -> Result<CameraOnvifState, String> {
        self.api.onvif.ensure_initialized(self.camera)
    }

    fn zooming(&self) -> &str {
        self.config.zooming.as_deref().unwrap_or("disabled")
    }

    fn update_status(&self) -> Result<bool, String> {
        let status = self.onvif()?.status()?;
        let was_stopped = self.metrics.flag(MOTOR_STOPPED);
        if !status.moving {
            self.metrics.stopped();
        } else if was_stopped {
            self.metrics.started();
        }
        if let Some(zoom) = status.zoom.filter(|_| self.zooming() != "disabled") {
            self.metrics.set(ZOOM_LEVEL, zoom);
        }
        Ok(status.moving)
    }

    fn wait_until_stopped(&self) -> Result<(), String> {
        let deadline = Instant::now() + MAX_MOVE_TIME;
        while self.update_status()? {
            if Instant::now() > deadline {
                self.metrics.stopped();
                return Err("the camera keeps reporting that it is moving".to_string());
            }
            std::thread::sleep(STATUS_INTERVAL);
        }
        Ok(())
    }

    fn move_relative(&self, pan: f64, tilt: f64, zoom: f64) -> Result<(), String> {
        let onvif = self.onvif()?;
        self.metrics.started();
        onvif.relative_move(pan, tilt, zoom)?;
        self.wait_until_stopped()
    }

    /// `start` is when the move this zoom belongs to began.
    fn zoom_to(&self, level: f64, start: Option<f64>) -> Result<(), String> {
        let onvif = self.onvif()?;
        self.metrics.started();
        if let Some(start) = start {
            self.metrics.set(START, start);
        }
        onvif.zoom_to(level)?;
        self.wait_until_stopped()
    }

    fn return_to_preset(&self) -> Result<(), String> {
        let preset = self.config.return_preset.as_deref().unwrap_or("home");
        self.metrics.set(START, 0.0);
        self.metrics.set(STOP, 0.0);
        let sent = self.onvif()?.goto_preset(preset);
        self.metrics.set_flag(RESET, true);
        sent
    }

    fn calibrate(&mut self) -> Result<(), String> {
        let camera = self.camera;
        crate::info!("Camera calibration for {camera} in progress");
        self.zoom_time = 0.0;
        let relative = self.zooming() == "relative";
        if self.zooming() != "disabled" && self.onvif()?.zoom_range.is_some() {
            let (mut min_zoom, mut max_zoom) = (f64::MAX, f64::MIN);
            for _ in 0..2 {
                self.zoom_to(0.0, None)?;
                min_zoom = min_zoom.min(self.metrics.get(ZOOM_LEVEL));
                self.zoom_to(1.0, None)?;
                max_zoom = max_zoom.max(self.metrics.get(ZOOM_LEVEL));
                if relative {
                    self.move_relative(0.0, 0.0, -0.01)?;
                    min_zoom = min_zoom.min(self.metrics.get(ZOOM_LEVEL));
                    let zoom = Instant::now();
                    self.move_relative(0.0, 0.0, 0.01)?;
                    let zoom = zoom.elapsed();
                    let full = Instant::now();
                    self.move_relative(-1.0, -1.0, -0.01)?;
                    let full = full.elapsed();
                    self.move_relative(1.0, 1.0, 0.01)?;
                    self.zoom_time = full.as_secs_f64() - zoom.as_secs_f64();
                    max_zoom = max_zoom.max(self.metrics.get(ZOOM_LEVEL));
                }
            }
            self.metrics.set(MIN_ZOOM, min_zoom);
            self.metrics.set(MAX_ZOOM, max_zoom);
        } else {
            self.metrics.set(MIN_ZOOM, 0.0);
            self.metrics.set(MAX_ZOOM, 1.0);
        }

        self.settle_at_preset()?;
        self.timings.clear();
        for step in 0..CALIBRATION_STEPS {
            let size = step as f64 / (CALIBRATION_STEPS - 1) as f64;
            let started = Instant::now();
            self.move_relative(size, size, 0.0)?;
            self.timings.push(Timing {
                distance: 2.0 * size,
                seconds: started.elapsed().as_secs_f64(),
            });
            self.settle_at_preset()?;
            crate::info!(
                "Calibration for {camera} in progress: {}% complete",
                (step + 1) * 100 / CALIBRATION_STEPS
            );
            if tracking_config(self.api, camera).is_none() {
                return Err("autotracking was turned off".to_string());
            }
        }
        self.learn(true)
    }

    fn settle_at_preset(&self) -> Result<(), String> {
        self.return_to_preset()?;
        self.metrics.set_flag(MOTOR_STOPPED, false);
        self.wait_until_stopped()
    }

    fn learn(&mut self, calibration: bool) -> Result<(), String> {
        let Some((intercept, slope)) = fit(&self.timings) else {
            crate::warning!(
                "{}: Autotracking calibration failed. See the Frigate documentation",
                self.camera
            );
            return Ok(());
        };
        self.coefficients = vec![intercept, slope];
        if calibration {
            self.intercept = self.timings.first().map(|t| t.seconds);
        }
        self.send_runtime(false);

        let weights: Vec<String> = [
            self.metrics.get(MIN_ZOOM),
            self.metrics.get(MAX_ZOOM),
            self.intercept.unwrap_or(intercept),
            intercept,
            slope,
            self.zoom_time,
        ]
        .iter()
        .map(f64::to_string)
        .collect();
        self.config.movement_weights = weights.clone();
        self.api.save_movement_weights(self.camera, weights)
    }

    fn send_runtime(&mut self, clear_tracking: bool) {
        self.sent_at = Instant::now();
        let supervision = self.api.supervision.read().unwrap().clone();
        if let Some(supervision) = supervision {
            supervision.inference.send_command(json!({
                "command": "ptz_runtime",
                "name": self.camera,
                "status": {
                    "initialized": true,
                    "calibrating": self.calibrating,
                    "intercept": self.intercept,
                    "move_coefficients": self.coefficients,
                    "zoom_time": self.zoom_time,
                },
                "clear_tracking": clear_tracking,
            }));
        }
    }

    fn publish_active(&mut self, active: bool) {
        self.active = active;
        let state = if active { "ON" } else { "OFF" };
        let topic = format!("{}/ptz_autotracker/active", self.camera);
        self.api
            .dispatcher
            .publish(&topic, json!(state), false, false, false);
    }
}

/// How long moves take as `intercept + slope * distance`, if that is plausible.
fn fit(timings: &[Timing]) -> Option<(f64, f64)> {
    let count = timings.len() as f64;
    let mean = |value: fn(&Timing) -> f64| timings.iter().map(value).sum::<f64>() / count;
    let (x, y) = (mean(|t| t.distance), mean(|t| t.seconds));
    let variance: f64 = timings.iter().map(|t| (t.distance - x).powi(2)).sum();
    let covariance: f64 = timings
        .iter()
        .map(|t| (t.distance - x) * (t.seconds - y))
        .sum();
    let slope = covariance / variance;
    let intercept = y - slope * x;
    ((0.1..=10.0).contains(&intercept) && slope > 0.0 && slope <= 2.0).then_some((intercept, slope))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_times_fit_a_line() {
        let timings = |slope: f64| -> Vec<Timing> {
            (0..30)
                .map(|i| Timing {
                    distance: i as f64 / 15.0,
                    seconds: 0.5 + slope * i as f64 / 15.0,
                })
                .collect()
        };
        let (intercept, slope) = fit(&timings(1.2)).unwrap();
        assert!((intercept - 0.5).abs() < 1e-9 && (slope - 1.2).abs() < 1e-9);
        assert!(fit(&timings(-0.1)).is_none());
        assert!(fit(&timings(3.0)).is_none());
        assert!(fit(&[]).is_none());
    }

    #[test]
    fn metrics_tell_which_frames_were_taken_while_moving() {
        let path = std::env::temp_dir().join(format!("ptz-metrics-{}", std::process::id()));
        let metrics = Metrics::create(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), SIZE as u64);
        assert!(metrics.flag(MOTOR_STOPPED) && !metrics.was_moving_at(5.0));
        metrics.set(FRAME_TIME, 10.0);
        metrics.started();
        assert!(!metrics.was_moving_at(9.0) && metrics.was_moving_at(11.0));
        metrics.set(FRAME_TIME, 12.0);
        metrics.stopped();
        assert!(metrics.was_moving_at(12.0) && !metrics.was_moving_at(12.5));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_detector_actions_are_understood() {
        let actions: Vec<Action> = serde_json::from_value(json!([
            {"kind": "init_request"},
            {"kind": "active", "object_id": "a"},
            {"kind": "move", "frame_time": 1.0, "pan": 0.1, "tilt": 0.2, "zoom": 0.0},
            {"kind": "end", "object_id": "a"},
        ]))
        .unwrap();
        assert_eq!(actions.len(), 4);
    }
}
