//! Plays a recording as a temporary camera, to see what detection makes of it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use frigate_config::types::{CameraConfig, CameraInputConfig, FrigateConfig, OnvifConfig};
use serde_json::{Value, json};

use crate::api::exporter::run_ffmpeg;
use crate::api::state::{ApiState, now_ts};
use crate::camera_cleanup::cleanup_camera;
use crate::config::CoreConfig;

pub const CAMERA_PREFIX: &str = "_replay_";
const JOB_TYPE: &str = "debug_replay";
const MAX_SESSION: Duration = Duration::from_secs(12 * 60 * 60);

/// Takes the status, step, percentage and error of the job.
type Report<'a> = dyn Fn(&str, &str, f64, Option<&str>) + 'a;

#[derive(Clone)]
pub struct Session {
    pub id: String,
    pub camera: String,
    pub source_camera: String,
    pub start_time: f64,
    pub end_time: f64,
    config: Option<CameraConfig>,
}

pub struct Source {
    pub camera: String,
    pub start_time: f64,
    pub end_time: f64,
    pub ffmpeg_args: Vec<String>,
}

#[derive(Default)]
pub struct DebugReplay {
    session: Mutex<Option<Session>>,
    /// Held while the camera is added or removed.
    changing: Mutex<()>,
}

fn dir(cfg: &CoreConfig) -> PathBuf {
    cfg.clips_dir.join("replay")
}

impl DebugReplay {
    pub fn session(&self) -> Option<Session> {
        self.session.lock().unwrap().clone()
    }

    fn is_current(&self, id: &str) -> bool {
        self.session().is_some_and(|session| session.id == id)
    }

    /// Put the camera of a running session into a new configuration.
    pub fn add_camera(&self, config: &mut FrigateConfig) {
        if let Some(Session {
            camera,
            config: Some(camera_config),
            ..
        }) = self.session()
        {
            config.cameras.insert(camera, camera_config);
        }
    }

    /// Returns nothing if there is a session already.
    pub fn start(&self, api: &ApiState, source: Source) -> Option<Session> {
        let session = Session {
            id: format!("{:012x}", rand::random::<u64>() >> 16),
            camera: format!("{CAMERA_PREFIX}{}", source.camera),
            source_camera: source.camera.clone(),
            start_time: source.start_time,
            end_time: source.end_time,
            config: None,
        };
        {
            let mut current = self.session.lock().unwrap();
            if current.is_some() {
                return None;
            }
            *current = Some(session.clone());
        }
        let (api, started) = (api.clone(), session.clone());
        std::thread::spawn(move || api.debug_replay.run(&api, &started, &source));
        Some(session)
    }

    fn run(&self, api: &ApiState, session: &Session, source: &Source) {
        let started = now_ts();
        let report = |status: &str, step: &str, percent: f64, error: Option<&str>| {
            let done = status != "running";
            api.dispatcher.update_job_state(json!({
                "id": session.id,
                "job_type": JOB_TYPE,
                "status": status,
                "start_time": started,
                "end_time": done.then(now_ts),
                "error_message": error,
                "results": {
                    "current_step": step,
                    "progress_percent": percent,
                    "source_camera": session.source_camera,
                    "replay_camera_name": session.camera,
                    "start_ts": session.start_time,
                    "end_ts": session.end_time,
                },
            }));
        };
        let clip = dir(&api.cfg()).join(format!("{}-{}.mp4", session.camera, session.id));
        let result = self.prepare(api, session, source, &clip, &report);
        match result {
            Ok(true) => {
                report("success", "starting_camera", 100.0, None);
                crate::info!("Replaying {} as {}", session.source_camera, session.camera);
                let until = Instant::now() + MAX_SESSION;
                while self.is_current(&session.id) {
                    if Instant::now() > until {
                        crate::info!("Stopping the debug replay, as it ran for 12 hours");
                        self.stop(api, Some(&session.id));
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
            Ok(false) => {}
            Err(e) => {
                crate::error!("Debug replay failed to start: {e}");
                report("failed", "preparing_clip", 0.0, Some(&e));
                let mut current = self.session.lock().unwrap();
                current.take_if(|current| current.id == session.id);
            }
        }
        let _ = std::fs::remove_file(&clip);
    }

    /// Returns false if the session was stopped meanwhile.
    fn prepare(
        &self,
        api: &ApiState,
        session: &Session,
        source: &Source,
        clip: &Path,
        report: &Report,
    ) -> Result<bool, String> {
        report("running", "preparing_clip", 0.0, None);
        std::fs::create_dir_all(dir(&api.cfg())).map_err(|e| e.to_string())?;
        let mut args = source.ffmpeg_args.clone();
        args.extend(["-c", "copy", "-movflags", "+faststart"].map(String::from));
        args.push(clip.to_string_lossy().into_owned());

        let stopped = AtomicBool::new(false);
        let last = Mutex::new(Instant::now());
        let progress = |percent: f64| {
            stopped.fetch_or(!self.is_current(&session.id), Ordering::Relaxed);
            let mut last = last.lock().unwrap();
            if last.elapsed() >= Duration::from_secs(1) && !stopped.load(Ordering::Relaxed) {
                *last = Instant::now();
                report("running", "preparing_clip", percent, None);
            }
        };
        let length = source.end_time - source.start_time;
        let copied = run_ffmpeg(&api.cfg(), &args, length, &progress, Some(&stopped));
        if !self.is_current(&session.id) {
            return Ok(false);
        }
        copied?;

        report("running", "starting_camera", 100.0, None);
        let _changing = self.changing.lock().unwrap();
        let config = {
            let full = api.full_config.read().unwrap();
            let original = full
                .cameras
                .get(&session.source_camera)
                .ok_or("the camera no longer exists")?;
            replay_camera(original, clip)
        };
        {
            let mut current = self.session.lock().unwrap();
            let Some(current) = current.as_mut().filter(|s| s.id == session.id) else {
                return Ok(false);
            };
            current.config = Some(config);
        }
        api.swap_frigate_config(api.base_config());
        Ok(true)
    }

    /// End the session, or only the one with this id, and remove what it left.
    pub fn stop(&self, api: &ApiState, id: Option<&str>) -> bool {
        let _changing = self.changing.lock().unwrap();
        let session = {
            let mut current = self.session.lock().unwrap();
            current.take_if(|session| id.is_none_or(|id| session.id == id))
        };
        let Some(session) = session else {
            return false;
        };
        if session.config.is_some() {
            let runtime_state = &api.dispatcher.runtime_state;
            runtime_state.read().unwrap().clear_camera(&session.camera);
            api.swap_frigate_config(api.base_config());
        }
        cleanup_camera(
            api.bookkeeping.db().as_ref(),
            &api.cfg(),
            &session.camera,
            true,
        );
        api.dispatcher.update_job_state(json!({
            "id": "stopped",
            "job_type": JOB_TYPE,
            "status": "cancelled",
            "start_time": null,
            "end_time": now_ts(),
            "error_message": null,
            "results": {
                "source_camera": session.source_camera,
                "replay_camera_name": session.camera,
            },
        }));
        true
    }
}

fn replay_camera(original: &CameraConfig, clip: &Path) -> CameraConfig {
    let mut camera = original.clone();
    camera.enabled = true;
    camera.friendly_name = None;
    camera.ffmpeg.inputs = vec![CameraInputConfig {
        path: clip.to_string_lossy().into_owned(),
        roles: vec!["detect".to_string()],
        ..Default::default()
    }];
    camera.record.enabled = false;
    camera.snapshots.enabled = false;
    camera.review.alerts.enabled = false;
    camera.review.detections.enabled = false;
    camera.review.genai.enabled = false;
    camera.objects.genai.enabled = false;
    camera.audio.enabled = false;
    camera.audio_transcription.enabled = false;
    camera.birdseye.enabled = false;
    camera.notifications.enabled = false;
    camera.live.streams.clear();
    camera.onvif = OnvifConfig::default();
    camera.profiles.clear();
    camera
}

/// Remove what a session left behind when Frigate stopped during it.
pub fn cleanup_stale(api: &ApiState) {
    let cfg = api.cfg();
    let names = |dir: &Path| -> Vec<String> {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        entries
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(CAMERA_PREFIX))
            .collect()
    };
    let mut cameras = names(&cfg.thumb_dir);
    cameras.extend(
        names(&dir(&cfg))
            .iter()
            .filter_map(|clip| Some(clip.rsplit_once('-')?.0.to_string())),
    );
    cameras.sort();
    cameras.dedup();
    for camera in cameras {
        crate::info!("Removing what the debug replay {camera} left behind");
        cleanup_camera(api.bookkeeping.db().as_ref(), &cfg, &camera, true);
    }
    let _ = std::fs::remove_dir_all(dir(&cfg));
}

pub fn status(session: Option<Session>, live_ready: bool) -> Value {
    json!({
        "active": session.is_some(),
        "replay_camera": session.as_ref().map(|s| &s.camera),
        "source_camera": session.as_ref().map(|s| &s.source_camera),
        "start_time": session.as_ref().map(|s| s.start_time),
        "end_time": session.as_ref().map(|s| s.end_time),
        "live_ready": live_ready,
    })
}
