//! Reads the plate of a finished event again, from its recording: the record
//! stream usually has far more pixels than the frames plates are read from
//! while the event is live.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::embeddings::EmbeddingsDb;
use crate::face::crop_rgb;
use crate::lpr::matcher::{PlateObservation, cluster_representative};
use crate::lpr::{LprEngine, OcrOptions, swap_red_blue};
use crate::track::image::Image;

use super::config::{CameraMaintainerConfig, LprConfig};
use super::ipc::MaintainerIpc;
use super::processors::{box_area, doubled, publish_plate};

/// Moments tried besides the one the snapshot is from.
const MORE_MOMENTS: usize = 4;
/// The detect and record streams can be apart a little.
const ENLARGE: f64 = 0.3;

/// Left, top, right and bottom, as parts of the frame.
type Region = [f64; 4];

pub struct PlateReader {
    pub engine: Arc<LprEngine>,
    pub db: Arc<EmbeddingsDb>,
    pub ffmpeg_path: String,
    pub clips_dir: PathBuf,
    pub running: Arc<AtomicBool>,
}

impl PlateReader {
    pub fn start(
        &self,
        event: &Value,
        config: &LprConfig,
        camera: Option<&CameraMaintainerConfig>,
        ipc: &Arc<MaintainerIpc>,
    ) -> &'static str {
        let (Some(id), Some(camera)) = (event["id"].as_str(), camera) else {
            return "failed";
        };
        if self.running.swap(true, Ordering::AcqRel) {
            return "in_progress";
        }
        let job = Job {
            id: id.to_string(),
            native: event["label"] == "license_plate",
            moments: moments(event),
            config: config.clone(),
            camera: camera.clone(),
            engine: Arc::clone(&self.engine),
            db: Arc::clone(&self.db),
            ffmpeg_path: self.ffmpeg_path.clone(),
            clips_dir: self.clips_dir.clone(),
        };
        let (ipc, running) = (Arc::clone(ipc), Arc::clone(&self.running));
        let thread = std::thread::Builder::new().name("plate_reader".to_string());
        let started = thread.spawn(move || {
            job.run(&ipc);
            running.store(false, Ordering::Release);
        });
        if started.is_err() {
            self.running.store(false, Ordering::Release);
            return "failed";
        }
        "started"
    }
}

/// When and where to look for the object: at its snapshot first, then at
/// points of its path, spread over the event.
fn moments(event: &Value) -> Vec<(f64, Region)> {
    let data = &event["data"];
    let Ok([x, y, w, h]) = serde_json::from_value::<[f64; 4]>(data["box"].clone()) else {
        return Vec::new();
    };
    let time = ["snapshot_frame_time", "frame_time"]
        .iter()
        .find_map(|key| data[*key].as_f64())
        .or_else(|| event["start_time"].as_f64());
    let Some(time) = time else {
        return Vec::new();
    };
    let around = |x: f64, bottom: f64| {
        let (dx, dy) = (w * (1.0 + ENLARGE) / 2.0, h * ENLARGE / 2.0);
        [
            (x - dx).max(0.0),
            (bottom - h - dy).max(0.0),
            (x + dx).min(1.0),
            (bottom + dy).min(1.0),
        ]
    };
    let mut found = vec![(time, around(x + w / 2.0, y + h))];

    let path: Vec<([f64; 2], f64)> =
        serde_json::from_value(data["path_data"].clone()).unwrap_or_default();
    let others: Vec<_> = path
        .iter()
        .filter(|(_, at)| (at - time).abs() > 0.5)
        .collect();
    let count = others.len().min(MORE_MOMENTS);
    for i in 0..count {
        let ([x, bottom], at) = others[(2 * i + 1) * others.len() / (2 * count)];
        found.push((*at, around(*x, *bottom)));
    }
    found
}

fn pixels(region: Region, width: usize, height: usize) -> [i32; 4] {
    let (w, h) = (width as f64, height as f64);
    let [left, top, right, bottom] = region;
    [
        (left * w).round() as i32,
        (top * h).round() as i32,
        (right * w).round() as i32,
        (bottom * h).round() as i32,
    ]
}

struct Job {
    id: String,
    native: bool,
    moments: Vec<(f64, Region)>,
    config: LprConfig,
    camera: CameraMaintainerConfig,
    engine: Arc<LprEngine>,
    db: Arc<EmbeddingsDb>,
    ffmpeg_path: String,
    clips_dir: PathBuf,
}

impl Job {
    fn run(&self, ipc: &MaintainerIpc) {
        let mut readings = Vec::new();
        let mut plate_box = None;
        for (time, region) in &self.moments {
            let Some(frame) = self.frame_at(*time) else {
                continue;
            };
            match self.read(&frame, *region) {
                Ok(Some((reading, found))) => {
                    readings.push(reading);
                    plate_box.get_or_insert(found);
                }
                Ok(None) => {}
                Err(e) => {
                    crate::warning!("Can't read the plate of {}: {e}", self.id);
                    return;
                }
            }
        }
        let published = plate_box
            .zip(cluster_representative(&readings, 0.85))
            .is_some_and(|(plate_box, best)| {
                publish_plate(&self.config, &self.camera, ipc, &self.id, best, plate_box)
            });
        if published {
            crate::info!("Read the plate of {} from its recording", self.id);
        } else {
            crate::info!("Found no readable plate in the recording of {}", self.id);
        }
    }

    /// The recorded frame in BGR, which the models were trained on.
    fn frame_at(&self, time: f64) -> Option<Image> {
        let found = self
            .db
            .query_recordings_for_audio(&self.camera.name, time, time);
        let recording = found.ok()?.into_iter().next()?;
        let seconds = (time - recording.start_time).max(0.0);
        let output = Command::new(&self.ffmpeg_path)
            .args(["-hide_banner", "-loglevel", "error", "-ss"])
            .args([&format!("{seconds:.3}"), "-i", &recording.path])
            .args(["-frames:v", "1", "-q:v", "2", "-c:v", "mjpeg"])
            .args(["-f", "image2pipe", "pipe:1"])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let rgb = image::load_from_memory(&output.stdout).ok()?.to_rgb8();
        let mut frame = Image::new(rgb.width() as usize, rgb.height() as usize, 3);
        frame.data = rgb.into_raw();
        swap_red_blue(&mut frame);
        Some(frame)
    }

    /// The plate in `region` and its box in the detect stream.
    fn read(
        &self,
        frame: &Image,
        region: Region,
    ) -> Result<Option<(PlateObservation, [i32; 4])>, String> {
        let [left, top, right, bottom] = pixels(region, frame.width, frame.height);
        let mut object = crop_rgb(frame, [left, top, right, bottom]);
        if object.data.is_empty() {
            return Ok(None);
        }
        self.black_out_masked(&mut object, (left, top), frame);
        let found = self
            .engine
            .detect_plate_box(&object, self.config.detection_threshold)?;
        let whole = [0, 0, object.width as i32, object.height as i32];
        let Some(found) = found.or(self.native.then_some(whole)) else {
            return Ok(None);
        };
        let plate = crop_rgb(&object, found);
        if box_area(found) < self.camera.lpr_min_area || plate.data.is_empty() {
            return Ok(None);
        }
        let save_dir = self.config.debug_save_plates.then(|| {
            let dir = self.clips_dir.join("lpr").join(&self.camera.name);
            dir.join(&self.id)
        });
        let read = self.engine.recognize_plate_crop(
            &doubled(&plate),
            &OcrOptions {
                enhancement: self.camera.lpr_enhancement,
                threshold: self.config.recognition_threshold,
                replace_rules: &self.config.replace_rules,
                save_dir: save_dir.as_deref(),
            },
        )?;
        let across = |x: i32| (left + x) as usize * self.camera.detect_width / frame.width;
        let down = |y: i32| (top + y) as usize * self.camera.detect_height / frame.height;
        let plate_box = [
            across(found[0]) as i32,
            down(found[1]) as i32,
            across(found[2]) as i32,
            down(found[3]) as i32,
        ];
        Ok(read.map(|(plate, score)| (PlateObservation { plate, score }, plate_box)))
    }

    fn black_out_masked(&self, object: &mut Image, (left, top): (i32, i32), frame: &Image) {
        let Some(mask) = &self.camera.motion_mask else {
            return;
        };
        let (width, height) = (self.camera.detect_width, self.camera.detect_height);
        let masked = mask.decode(width * height);
        for (i, px) in object.data.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let x = (left as usize + i % object.width) * width / frame.width;
            let y = (top as usize + i / object.width) * height / frame.height;
            if masked.get(y * width + x) == Some(&true) {
                *px = [0; 3];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_event_is_looked_at_where_its_object_was() {
        let path: Vec<Value> = (0..20)
            .map(|i| json!([[0.1 + f64::from(i) * 0.04, 0.8], 100.0 + f64::from(i)]))
            .collect();
        let found = moments(&json!({
            "start_time": 100.0,
            "data": {
                "box": [0.4, 0.4, 0.2, 0.2],
                "snapshot_frame_time": 110.0,
                "path_data": path,
            },
        }));
        let times: Vec<f64> = found.iter().map(|(time, _)| *time).collect();
        assert_eq!(times, [110.0, 102.0, 107.0, 112.0, 117.0]);
        let close = |region: Region, expected: Region| {
            let mut pairs = region.iter().zip(expected);
            assert!(pairs.all(|(a, b)| (a - b).abs() < 1e-9), "{region:?}");
        };
        close(found[0].1, [0.37, 0.37, 0.63, 0.63]);
        close(found[1].1, [0.05, 0.57, 0.31, 0.83]);
        assert_eq!(pixels(found[0].1, 1000, 100), [370, 37, 630, 63]);
    }

    #[test]
    fn an_event_without_a_box_has_nowhere_to_look() {
        assert!(moments(&json!({ "start_time": 1.0, "data": {} })).is_empty());
        let still = json!({ "start_time": 1.0, "data": { "box": [0.0, 0.0, 0.5, 0.5] } });
        assert_eq!(moments(&still).len(), 1);
    }
}
