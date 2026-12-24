use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::tz::TimeZone;
use rusqlite::params;
use serde::Deserialize;
use serde_json::Value;

use crate::config::CoreConfig;
use crate::db::CoreDb;
use crate::ownership::chown_to_runtime;

use super::coverage::{Coverage, Span, plan_clip};
use super::preview::camera_preview_frames;

/// Longest range fetched as one playlist.
const MAX_PLAYLIST_SECONDS: f64 = 7200.0;
/// Shared by staged files, so joining them never rescales timestamps.
const TRACK_TIMESCALE: &str = "90000";
const FILE_NAME_MAX_BYTES: usize = 255;
pub const TIMELAPSE_INPUT_ARGS: &str = "-an";
pub const TIMELAPSE_OUTPUT_ARGS: &str = "-vf setpts=0.04*PTS -r 30";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackSource {
    #[default]
    Recordings,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportStream {
    #[default]
    Auto,
    Main,
    Sub,
}

impl ExportStream {
    pub fn pinned(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Main => Some("main"),
            Self::Sub => Some("sub"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Chapters {
    None,
    RecordingSegments,
    #[default]
    ReviewItems,
}

#[derive(Debug, Clone, Default)]
pub struct ExportRequest {
    pub id: String,
    pub camera: String,
    pub name: Option<String>,
    pub image: Option<PathBuf>,
    pub case_id: Option<String>,
    pub start: f64,
    pub end: f64,
    pub source: PlaybackSource,
    pub stream: ExportStream,
    pub chapters: Chapters,
    /// Custom input and output arguments; `None` copies the streams.
    pub custom_args: Option<(String, String)>,
    pub cpu_fallback: bool,
    pub encoder: Encoder,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Encoder {
    #[default]
    Software,
    Nvidia {
        hevc: bool,
    },
    Vaapi {
        device: String,
    },
}

impl Encoder {
    fn input_args(&self) -> Vec<String> {
        match self {
            Self::Software => Vec::new(),
            Self::Nvidia { .. } => {
                split("-hwaccel cuda -hwaccel_output_format cuda -extra_hw_frames 8")
            }
            Self::Vaapi { device } => [
                split("-hwaccel vaapi -hwaccel_output_format vaapi -hwaccel_device"),
                vec![device.clone()],
            ]
            .concat(),
        }
    }

    fn output_args(&self) -> Vec<String> {
        split(match self {
            Self::Software => "-c:v libx264 -preset:v ultrafast -tune:v zerolatency",
            Self::Nvidia { hevc: false } => "-c:v h264_nvenc",
            Self::Nvidia { hevc: true } => "-c:v hevc_nvenc",
            Self::Vaapi { .. } => "-c:v h264_vaapi",
        })
    }
}

pub struct ExportFiles {
    pub video_path: String,
    pub thumb_path: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Run {
    is_main: bool,
    start: f64,
    end: f64,
    sample: String,
}

/// A recorded stretch in the output, with the footage played before `start`
/// because a clip begins on a keyframe.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    start: f64,
    end: f64,
    lead_in: f64,
}

pub struct Exporter<'a> {
    pub cfg: &'a CoreConfig,
    pub db: &'a CoreDb,
    pub req: &'a ExportRequest,
    pub on_progress: &'a dyn Fn(&str, f64),
}

impl Exporter<'_> {
    pub fn run(&self) -> Result<ExportFiles, String> {
        (self.on_progress)("preparing", 0.0);
        let req = self.req;
        let tz = timezone(self.cfg);
        let name = req.name.clone().unwrap_or_else(|| {
            format!(
                "{} {} {}",
                req.camera.replace('_', " "),
                format_time(req.start, &tz, "%Y-%m-%d %H:%M:%S"),
                format_time(req.end, &tz, "%Y-%m-%d %H:%M:%S"),
            )
        });
        let video = match &req.name {
            Some(name) => export_video_path(&self.cfg.export_dir, name, &req.id),
            None => {
                let local = TimeZone::system();
                self.cfg.export_dir.join(format!(
                    "{}_{}-{}_{}.mp4",
                    req.camera,
                    format_time(req.start, &local, "%Y%m%d_%H%M%S"),
                    format_time(req.end, &local, "%Y%m%d_%H%M%S"),
                    short_id(&req.id),
                ))
            }
        };

        fs::create_dir_all(&self.cfg.export_dir).map_err(|e| e.to_string())?;
        let thumb = self.save_thumbnail().unwrap_or_else(|e| {
            crate::warning!("No thumbnail for export {}: {e}", req.id);
            None
        });
        let files = ExportFiles {
            video_path: video.to_string_lossy().into_owned(),
            thumb_path: thumb
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        self.db
            .query(|conn| {
                conn.execute(
                    "INSERT INTO export (id, camera, name, date, video_path, thumb_path, in_progress, export_case_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
                    params![
                        req.id,
                        req.camera,
                        name,
                        req.start as i64,
                        files.video_path,
                        files.thumb_path,
                        req.case_id
                    ],
                )
            })
            .map_err(|e| e.to_string())?;

        let result = self.write_video(&video).and_then(|()| {
            chown_to_runtime(&video);
            (self.on_progress)("finalizing", 100.0);
            self.db
                .query(|conn| {
                    conn.execute(
                        "UPDATE export SET in_progress = 0 WHERE id = ?1",
                        params![req.id],
                    )
                })
                .map_err(|e| e.to_string())
        });
        self.remove_temp_files();
        if let Err(e) = result {
            let _ = fs::remove_file(&video);
            if !files.thumb_path.is_empty() {
                let _ = fs::remove_file(&files.thumb_path);
            }
            let _ = self
                .db
                .query(|conn| conn.execute("DELETE FROM export WHERE id = ?1", params![req.id]));
            return Err(e);
        }
        Ok(files)
    }

    fn write_video(&self, video: &Path) -> Result<(), String> {
        let (input, chapters, duration, staged) = match self.req.source {
            PlaybackSource::Recordings => self.recording_input()?,
            PlaybackSource::Preview => self.preview_input()?,
        };
        let step = match &self.req.custom_args {
            _ if staged => "merging",
            None => "copying",
            Some(_) => "encoding",
        };
        let first = self.encode(&input, chapters.as_deref(), duration, video, step, false);
        match first {
            Err(e) if self.req.cpu_fallback && self.req.custom_args.is_some() => {
                crate::warning!(
                    "Export {} failed with hardware acceleration, retrying without it: {e}",
                    self.req.id
                );
                self.encode(&input, None, duration, video, "encoding_retry", true)
            }
            other => other,
        }
    }

    fn encode(
        &self,
        input: &Input,
        chapters: Option<&Path>,
        duration: f64,
        video: &Path,
        step: &str,
        software: bool,
    ) -> Result<(), String> {
        let mut args = Vec::new();
        let mut expected = duration;
        match &self.req.custom_args {
            Some((custom_input, custom_output)) => {
                let encoder = if software {
                    &Encoder::Software
                } else {
                    &self.req.encoder
                };
                args.extend(encoder.input_args());
                args.extend(split(custom_input));
                if self.req.source == PlaybackSource::Preview {
                    args.extend(split("-skip_frame nokey"));
                }
                args.extend(input.args());
                args.extend(encoder.output_args());
                args.extend(split(custom_output));
                expected *= setpts_factor(custom_output);
            }
            None => {
                args.extend(input.args());
                if let Some(path) = chapters {
                    args.extend([
                        "-i".into(),
                        path.to_string_lossy().into_owned(),
                        "-map".into(),
                        "0".into(),
                        "-dn".into(),
                        "-map_metadata".into(),
                        "1".into(),
                    ]);
                }
                args.extend(split(if input.images {
                    "-c:v libx264"
                } else {
                    "-c copy"
                }));
            }
        }

        let tz = timezone(self.cfg);
        let kind = match self.req.source {
            PlaybackSource::Recordings => "Recording",
            PlaybackSource::Preview => "Preview",
        };
        args.extend(split("-movflags +faststart -metadata"));
        args.push(format!(
            "title=Frigate {kind} for {}, {} - {}",
            self.req.camera,
            format_time(self.req.start, &tz, "%Y-%m-%d %H:%M:%S"),
            format_time(self.req.end, &tz, "%Y-%m-%d %H:%M:%S"),
        ));
        args.push("-metadata".into());
        args.push(format!(
            "creation_time={}",
            format_time(self.req.start, &TimeZone::UTC, "%Y-%m-%dT%H:%M:%SZ")
        ));
        args.push("-metadata".into());
        args.push(format!("comment=Camera: {}", self.req.camera));
        args.push(video.to_string_lossy().into_owned());
        self.ffmpeg(&args, expected, &|p| (self.on_progress)(step, p))
    }

    fn recording_input(&self) -> Result<(Input, Option<PathBuf>, f64, bool), String> {
        let (start, end) = (self.req.start, self.req.end);
        let mut coverage = self
            .db
            .query(|conn| Coverage::load(conn, &self.req.camera, start, end))
            .map_err(|e| e.to_string())?;
        coverage.intervals = coverage.null_audio_glitches();
        let spans = coverage.build_spans(&coverage.intervals, self.req.stream.pinned());
        let runs = stream_runs(&coverage, &spans);
        if runs.is_empty() {
            return Err("No recordings found for time range".into());
        }
        let duration: f64 = runs.iter().map(|r| r.end - r.start).sum();
        let mixed = runs.iter().any(|r| r.is_main != runs[0].is_main);

        let windows = runs
            .iter()
            .flat_map(|run| run_windows(&coverage, &spans, run))
            .collect::<Vec<_>>();
        let chapters = match (&self.req.custom_args, self.req.chapters) {
            (Some(_), _) | (_, Chapters::None) => None,
            (None, Chapters::RecordingSegments) => Some(segment_chapters(&windows, self.cfg)),
            (None, Chapters::ReviewItems) => Some(self.review_chapters(&windows)?),
        }
        .filter(|c| !c.is_empty())
        .map(|c| self.write_temp("chapters", &format!(";FFMETADATA1\n{c}")))
        .transpose()?;

        let input = if mixed {
            Input::concat(self.stage_runs(&coverage, &runs, duration)?)
        } else if let [run] = runs.as_slice() {
            Input::single(self.vod_url(run))
        } else {
            Input::concat(runs.iter().map(|r| self.vod_url(r)).collect())
        };
        let input = self.prepare(input)?;
        Ok((input, chapters, duration, mixed))
    }

    /// FFmpeg reads a playlist with only its first set of codec parameters, so
    /// main and sub footage has to be written out separately before joining.
    fn stage_runs(
        &self,
        coverage: &Coverage,
        runs: &[Run],
        total: f64,
    ) -> Result<Vec<String>, String> {
        let dir = staging_dir(self.cfg);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let target = if coverage.known_video_codecs().len() > 1 {
            let sizes: Vec<(u32, u32)> = runs
                .iter()
                .filter_map(|r| probe_size(self.cfg, &r.sample))
                .collect();
            let width = sizes.iter().map(|s| s.0).max();
            let height = sizes.iter().map(|s| s.1).max();
            Some(
                width
                    .zip(height)
                    .ok_or("Could not read the recording size")?,
            )
        } else {
            None
        };
        let step = if target.is_some() {
            "encoding"
        } else {
            "copying"
        };

        let keep_audio = audio_is_uniform(&coverage.stream_media_summary());
        let mut paths = Vec::new();
        let mut done = 0.0;
        for (index, run) in runs.iter().enumerate() {
            let dest = dir
                .join(format!("{}_{index}.mp4", self.req.id))
                .to_string_lossy()
                .into_owned();
            let mut args = Input::single(self.vod_url(run)).args();
            args.extend(split(if keep_audio { "-c:a copy" } else { "-an" }));
            match target {
                Some((w, h)) => {
                    args.extend(Encoder::Software.output_args());
                    args.push("-vf".into());
                    args.push(format!(
                        "scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1"
                    ));
                }
                None => args.extend(split("-c:v copy")),
            }
            args.extend([
                "-video_track_timescale".into(),
                TRACK_TIMESCALE.into(),
                dest.clone(),
            ]);
            let length = run.end - run.start;
            self.ffmpeg(&args, length, &|p| {
                (self.on_progress)(step, (done * 100.0 + p * length) / total)
            })?;
            done += length;
            paths.push(dest);
        }
        Ok(paths)
    }

    fn vod_url(&self, run: &Run) -> String {
        vod_url(self.cfg, &self.req.camera, run.is_main, run.start, run.end)
    }

    fn preview_input(&self) -> Result<(Input, Option<PathBuf>, f64, bool), String> {
        let (start, end) = (self.req.start, self.req.end);
        let mut lines = Vec::new();
        let mut images = false;
        let mut duration = 0.0;
        if is_current_hour(start) {
            let frames: Vec<PathBuf> = camera_preview_frames(&self.cfg.cache_dir, &self.req.camera)
                .into_iter()
                .filter(|(time, _)| (start..=end).contains(time))
                .map(|(_, path)| path)
                .collect();
            for frame in &frames {
                lines.push(concat_file(&frame.to_string_lossy()));
                lines.push("duration 0.12".into());
                duration += 0.12;
            }
            if let Some(last) = frames.last() {
                lines.push(concat_file(&last.to_string_lossy()));
                images = true;
            }
        }
        for (path, p_start, p_end) in self.previews()? {
            lines.push(concat_file(&path));
            if p_start < start {
                lines.push(format!("inpoint {}", (start - p_start) as i64));
            }
            if p_end > end {
                lines.push(format!("outpoint {}", (end - p_start) as i64));
            }
            duration += p_end.min(end) - p_start.max(start);
        }
        if lines.is_empty() {
            return Err("No previews found for time range".into());
        }
        let mut input = Input::list(lines);
        input.images = images;
        Ok((self.prepare(input)?, None, duration, false))
    }

    fn previews(&self) -> Result<Vec<(String, f64, f64)>, String> {
        self.db
            .query(|conn| {
                conn.prepare(
                    "SELECT path, start_time, end_time FROM previews
                     WHERE camera = ?1 AND start_time <= ?3 AND end_time >= ?2
                     ORDER BY start_time ASC",
                )?
                .query_map(
                    params![self.req.camera, self.req.start, self.req.end],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?
                .collect()
            })
            .map_err(|e| e.to_string())
    }

    fn save_thumbnail(&self) -> Result<Option<PathBuf>, String> {
        let dir = self.cfg.clips_dir.join("export");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let dest = dir.join(format!("{}.webp", self.req.id));

        if let Some(image) = self.req.image.as_deref().filter(|p| p.is_file()) {
            fs::copy(image, &dest).map_err(|e| e.to_string())?;
        } else if is_current_hour(self.req.start) {
            let frames = camera_preview_frames(&self.cfg.cache_dir, &self.req.camera);
            let first = frames.partition_point(|(t, _)| *t < self.req.start);
            let in_range = frames.get(first).filter(|(t, _)| *t <= self.req.end);
            let Some((_, frame)) =
                in_range.or_else(|| first.checked_sub(1).and_then(|i| frames.get(i)))
            else {
                return Ok(None);
            };
            fs::copy(frame, &dest).map_err(|e| e.to_string())?;
        } else {
            let Some((preview, preview_start, _)) = self.previews()?.into_iter().next() else {
                return Ok(None);
            };
            let mut args = vec![
                "-ss".to_string(),
                format!("{:.3}", (self.req.start - preview_start).max(0.0)),
                "-i".to_string(),
                preview,
            ];
            args.extend(split("-frames:v 1 -c:v libwebp"));
            args.push(dest.to_string_lossy().into_owned());
            self.ffmpeg(&args, 0.0, &|_| {})?;
            if !dest.is_file() {
                return Ok(None);
            }
        }
        chown_to_runtime(&dest);
        Ok(Some(dest))
    }

    fn review_chapters(&self, windows: &[Window]) -> Result<String, String> {
        let reviews: Vec<(f64, Option<f64>, String, String)> = self
            .db
            .query(|conn| {
                conn.prepare(
                    "SELECT start_time, end_time, severity, data FROM reviewsegment
                     WHERE camera = ?1 AND start_time <= ?3
                       AND (end_time IS NULL OR end_time >= ?2)
                     ORDER BY start_time ASC",
                )?
                .query_map(
                    params![self.req.camera, self.req.start, self.req.end],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?
                .collect()
            })
            .map_err(|e| e.to_string())?;
        let last_end = windows.last().map_or(self.req.end, |w| w.end);
        let mut out = String::new();
        for (start, end, severity, data) in reviews {
            let from = output_offset(windows, start);
            let to = output_offset(windows, end.unwrap_or(last_end));
            if to - from >= 1.0 {
                // MP4 moves the first chapter to the start of the video.
                if out.is_empty() && from > 0.0 {
                    push_chapter(&mut out, 0.0, from, "Recording");
                }
                let data = serde_json::from_str(&data).unwrap_or(Value::Null);
                push_chapter(&mut out, from, to, &review_title(&severity, &data));
            }
        }
        Ok(out)
    }

    fn write_temp(&self, kind: &str, content: &str) -> Result<PathBuf, String> {
        let path = self.temp_path(kind);
        fs::write(&path, content).map_err(|e| format!("writing {}: {e}", path.display()))?;
        Ok(path)
    }

    fn temp_path(&self, kind: &str) -> PathBuf {
        self.cfg
            .cache_dir
            .join(format!("export_{kind}_{}.txt", self.req.id))
    }

    fn prepare(&self, mut input: Input) -> Result<Input, String> {
        if !input.lines.is_empty() {
            let path = self.write_temp("list", &format!("{}\n", input.lines.join("\n")))?;
            input.source = path.to_string_lossy().into_owned();
        }
        Ok(input)
    }

    fn remove_temp_files(&self) {
        for kind in ["list", "chapters"] {
            let _ = fs::remove_file(self.temp_path(kind));
        }
        let prefix = format!("{}_", self.req.id);
        for entry in fs::read_dir(staging_dir(self.cfg))
            .into_iter()
            .flatten()
            .flatten()
        {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn ffmpeg(
        &self,
        args: &[String],
        expected: f64,
        on_progress: &dyn Fn(f64),
    ) -> Result<(), String> {
        run_ffmpeg(self.cfg, args, expected, on_progress, None)
    }
}

/// Run FFmpeg at a low priority, ending it early once `stopped` is set.
pub fn run_ffmpeg(
    cfg: &CoreConfig,
    args: &[String],
    expected: f64,
    on_progress: &dyn Fn(f64),
    stopped: Option<&AtomicBool>,
) -> Result<(), String> {
    on_progress(0.0);
    let mut child = Command::new("nice")
        .args(["-n", "19", &cfg.ffmpeg_path])
        .args(split(
            "-hide_banner -loglevel warning -nostdin -nostats -progress pipe:2 -y",
        ))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting FFmpeg: {e}"))?;

    let mut log: Vec<String> = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        for line in BufReader::new(stderr).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line).trim().to_string();
            if let Some(us) = line.strip_prefix("out_time_us=") {
                let done = us.parse::<f64>().unwrap_or(0.0) / 1e4;
                if expected > 0.0 {
                    on_progress((done / expected).clamp(0.0, 100.0));
                }
                if stopped.is_some_and(|stopped| stopped.load(Ordering::Relaxed)) {
                    let _ = child.kill();
                }
            } else if !line.is_empty() && (line.contains(' ') || !line.contains('=')) {
                if log.len() == 20 {
                    log.remove(0);
                }
                log.push(line);
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        on_progress(100.0);
        return Ok(());
    }
    Err(format!("FFmpeg failed ({status}): {}", log.join("; ")))
}

pub fn vod_url(cfg: &CoreConfig, camera: &str, is_main: bool, start: f64, end: f64) -> String {
    format!(
        "http://127.0.0.1:{}/vod/{camera}/{}/start/{start}/end/{end}/index.m3u8",
        cfg.internal_port,
        if is_main { "main" } else { "sub" },
    )
}

pub(super) fn probe_duration(cfg: &CoreConfig, path: &str) -> Option<f64> {
    let out = Command::new(&cfg.ffprobe_path)
        .args(split("-v error -show_entries format=duration -of csv=p=0"))
        .arg(path)
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

struct Input {
    source: String,
    lines: Vec<String>,
    images: bool,
}

impl Input {
    fn single(url: String) -> Self {
        Self {
            source: url,
            lines: Vec::new(),
            images: false,
        }
    }

    fn list(lines: Vec<String>) -> Self {
        Self {
            source: String::new(),
            lines,
            images: false,
        }
    }

    fn concat(paths: Vec<String>) -> Self {
        Self::list(paths.iter().map(|p| concat_file(p)).collect())
    }

    fn args(&self) -> Vec<String> {
        let mut args = split("-protocol_whitelist pipe,file,http,tcp");
        if !self.lines.is_empty() {
            args.extend(split("-f concat -safe 0"));
        }
        args.push("-i".into());
        args.push(self.source.clone());
        args
    }
}

pub(super) fn probe_size(cfg: &CoreConfig, path: &str) -> Option<(u32, u32)> {
    let out = Command::new(&cfg.ffprobe_path)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0:s=x",
            path,
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let (w, h) = text.trim().trim_end_matches('x').split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

pub(super) fn concat_file(path: &str) -> String {
    format!("file '{}'", path.replace('\'', "'\\''"))
}

fn split(args: &str) -> Vec<String> {
    args.split_whitespace().map(String::from).collect()
}

pub fn staging_dir(cfg: &CoreConfig) -> PathBuf {
    cfg.export_dir.join("staging")
}

pub fn timezone(cfg: &CoreConfig) -> TimeZone {
    cfg.ui_timezone
        .as_deref()
        .and_then(|name| TimeZone::get(name).ok())
        .unwrap_or_else(TimeZone::system)
}

fn format_time(ts: f64, tz: &TimeZone, format: &str) -> String {
    jiff::Timestamp::from_second(ts as i64)
        .unwrap_or_default()
        .to_zoned_datetime(tz.clone())
        .strftime(format)
        .to_string()
}

pub fn is_current_hour(ts: f64) -> bool {
    let now = crate::db::now_unix_f64();
    ts >= now - now.rem_euclid(3600.0)
}

fn short_id(id: &str) -> &str {
    id.rsplit('_').next().unwrap_or(id)
}

/// Where a named export is stored. The id keeps equal names apart.
pub fn export_video_path(dir: &Path, name: &str, id: &str) -> PathBuf {
    let suffix = format!("_{}.mp4", short_id(id));
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !r#"<>:"/\|?*"#.contains(*c))
        .collect();
    let mut end = clean.len().min(FILE_NAME_MAX_BYTES - suffix.len());
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    let stem = clean[..end].trim_matches(['.', ' ']);
    let stem = if stem.is_empty() { "export" } else { stem };
    dir.join(format!("{stem}{suffix}"))
}

fn stream_runs(coverage: &Coverage, spans: &[Span]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for span in spans {
        if let Some(run) = runs.last_mut()
            && run.is_main == span.is_main
            && span.end - run.start <= MAX_PLAYLIST_SECONDS
        {
            run.end = span.end;
        } else {
            runs.push(Run {
                is_main: span.is_main,
                start: span.start,
                end: span.end,
                sample: coverage.row(span.is_main, span.row).path.clone(),
            });
        }
    }
    runs
}

fn run_windows(coverage: &Coverage, spans: &[Span], run: &Run) -> Vec<Window> {
    let spans: Vec<Span> = spans
        .iter()
        .filter(|s| s.is_main == run.is_main && s.start >= run.start && s.end <= run.end)
        .copied()
        .collect();
    let needs_audio = coverage.sequence_needs_audio(&spans);
    spans
        .iter()
        .filter_map(|s| {
            let row = coverage.row(s.is_main, s.row);
            let plan = plan_clip(row, s.start, s.end, needs_audio);
            (!plan.skipped).then(|| Window {
                start: s.start,
                end: s.end,
                lead_in: (plan.duration_ms as f64 / 1000.0 - (s.end - s.start)).max(0.0),
            })
        })
        .collect()
}

fn audio_is_uniform(summary: &serde_json::Map<String, Value>) -> bool {
    let mut streams = summary.values();
    let Some(first) = streams.next() else {
        return false;
    };
    summary.values().all(|s| s["has_audio"] == true)
        && streams.all(|s| {
            s["audio_codec"] == first["audio_codec"] && s["audio_rate"] == first["audio_rate"]
        })
}

fn output_offset(windows: &[Window], time: f64) -> f64 {
    let mut offset = 0.0;
    for w in windows {
        offset += w.lead_in;
        if time <= w.end {
            return offset + (time - w.start).max(0.0);
        }
        offset += w.end - w.start;
    }
    offset
}

fn push_chapter(out: &mut String, start: f64, end: f64, title: &str) {
    let mut escaped = String::new();
    for c in title.chars().filter(|c| !c.is_control()) {
        if matches!(c, '=' | ';' | '#' | '\\') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    out.push_str(&format!(
        "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={escaped}\n",
        (start * 1000.0) as i64,
        (end * 1000.0) as i64,
    ));
}

fn segment_chapters(windows: &[Window], cfg: &CoreConfig) -> String {
    let tz = cfg
        .ui_timezone
        .as_deref()
        .and_then(|name| TimeZone::get(name).ok())
        .unwrap_or(TimeZone::UTC);
    let mut out = String::new();
    let mut offset = 0.0;
    for w in windows {
        let length = w.end - w.start + w.lead_in;
        let title = format_time(w.start - w.lead_in, &tz, "%Y-%m-%dT%H:%M:%S%:z");
        push_chapter(&mut out, offset, offset + length, &title);
        offset += length;
    }
    out
}

fn review_title(severity: &str, data: &Value) -> String {
    if let Some(title) = data["metadata"]["title"].as_str().filter(|t| !t.is_empty()) {
        return title.to_string();
    }
    let mut labels: Vec<&str> = Vec::new();
    for label in data["objects"].as_array().into_iter().flatten() {
        let label = label.as_str().unwrap_or("").split('-').next().unwrap_or("");
        if !label.is_empty() && !labels.contains(&label) {
            labels.push(label);
        }
    }
    let mut title = severity.to_string();
    if let Some(first) = title.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    if !labels.is_empty() {
        title = format!("{title}: {}", labels.join(", "));
    }
    title
}

fn setpts_factor(args: &str) -> f64 {
    args.split_once("setpts=")
        .and_then(|(_, rest)| rest.split_once("*PTS"))
        .and_then(|(factor, _)| factor.parse::<f64>().ok())
        .filter(|f| *f > 0.0)
        .unwrap_or(1.0)
}

const VALUELESS_FLAGS: &[&str] = &["-an", "-sn", "-dn"];
const FILTER_FLAGS: &[&str] = &["-vf", "-af", "-filter"];
const VALUE_FLAGS: &[&str] = &[
    "-c",
    "-codec",
    "-b",
    "-crf",
    "-qp",
    "-q",
    "-qscale",
    "-preset",
    "-tune",
    "-profile",
    "-level",
    "-pix_fmt",
    "-r",
    "-g",
    "-keyint_min",
    "-sc_threshold",
    "-bf",
    "-refs",
    "-qmin",
    "-qmax",
    "-maxrate",
    "-minrate",
    "-bufsize",
    "-movflags",
    "-threads",
    "-aspect",
    "-fps_mode",
    "-vsync",
    "-skip_frame",
];
const SAFE_FILTERS: &[&str] = &[
    "setpts",
    "fps",
    "scale",
    "format",
    "transpose",
    "hflip",
    "vflip",
    "crop",
    "pad",
    "setsar",
    "setdar",
];

/// Allowlist for FFmpeg arguments from users who are not admins. Nothing in it
/// can name another input, output, file or URL.
pub fn validate_ffmpeg_args(args: &str) -> Result<(), String> {
    let mut tokens = args.split_whitespace();
    while let Some(token) = tokens.next() {
        if !token.starts_with('-') {
            return Err(format!(
                "Unexpected argument in custom ffmpeg arguments: {token}"
            ));
        }
        let lower = token.to_ascii_lowercase();
        let flag = lower.split(':').next().unwrap_or("");
        if VALUELESS_FLAGS.contains(&flag) {
            continue;
        }
        let is_filter = FILTER_FLAGS.contains(&flag);
        if !is_filter && !VALUE_FLAGS.contains(&flag) {
            return Err(format!("Forbidden ffmpeg argument: {token}"));
        }
        let value = tokens
            .next()
            .ok_or_else(|| format!("Missing value for ffmpeg argument: {token}"))?;
        if is_filter {
            validate_filters(value)?;
        } else if value.starts_with('-')
            || !value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.:+-".contains(c))
        {
            return Err(format!("Invalid value for {token}: {value}"));
        }
    }
    Ok(())
}

fn validate_filters(value: &str) -> Result<(), String> {
    if ["://", "..", "[", "]"].iter().any(|t| value.contains(t)) {
        return Err("Invalid filter graph in custom ffmpeg arguments".into());
    }
    let lower = value.to_ascii_lowercase();
    if ["movie=", "textfile=", "filename=", "fontfile="]
        .iter()
        .any(|t| lower.contains(t))
    {
        return Err("File-reading filters are not allowed in custom ffmpeg arguments".into());
    }
    for filter in lower.split([';', ',']).map(str::trim) {
        let name = filter.split('=').next().unwrap_or("").trim();
        if !filter.is_empty() && !SAFE_FILTERS.contains(&name) {
            return Err(format!(
                "Filter not allowed in custom ffmpeg arguments: {name}"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::coverage::Row;
    use super::*;

    fn rows(ranges: &[(f64, f64)]) -> Vec<Row> {
        ranges
            .iter()
            .map(|&(start_time, end_time)| Row {
                path: format!("{start_time}.mp4"),
                start_time,
                end_time,
                duration: end_time - start_time,
                ..Default::default()
            })
            .collect()
    }

    fn runs(main: &[(f64, f64)], sub: &[(f64, f64)], range: (f64, f64)) -> Vec<(bool, f64, f64)> {
        let cov = Coverage::resolve(rows(main), rows(sub), range.0, range.1);
        let spans = cov.build_spans(&cov.intervals, None);
        stream_runs(&cov, &spans)
            .into_iter()
            .map(|r| (r.is_main, r.start, r.end))
            .collect()
    }

    #[test]
    fn auto_exports_fill_main_gaps_and_keep_the_requested_range() {
        assert_eq!(
            runs(
                &[(0.0, 10.0), (20.0, 30.0)],
                &[(0.0, 10.0), (10.0, 20.0), (20.0, 30.0)],
                (4.0, 27.0)
            ),
            vec![(true, 4.0, 10.0), (false, 10.0, 20.0), (true, 20.0, 27.0)]
        );
    }

    #[test]
    fn long_ranges_split_between_segments() {
        let main: Vec<(f64, f64)> = (0..900)
            .map(|i| (f64::from(i) * 10.0, f64::from(i + 1) * 10.0))
            .collect();
        assert_eq!(
            runs(&main, &[], (0.0, 9000.0)),
            vec![(true, 0.0, 7200.0), (true, 7200.0, 9000.0)]
        );
    }

    #[test]
    fn chapters_follow_the_joined_footage() {
        let windows = [
            Window {
                start: 100.0,
                end: 110.0,
                lead_in: 2.0,
            },
            Window {
                start: 200.0,
                end: 210.0,
                lead_in: 0.0,
            },
        ];
        assert_eq!(output_offset(&windows, 105.0), 7.0);
        assert_eq!(output_offset(&windows, 150.0), 12.0);
        assert_eq!(output_offset(&windows, 204.0), 16.0);
        assert_eq!(output_offset(&windows, 999.0), 22.0);
        assert_eq!(
            review_title(
                "alert",
                &serde_json::json!({"objects": ["person-verified", "person", "car"]})
            ),
            "Alert: person, car"
        );
    }

    #[test]
    fn file_names_stay_inside_the_export_folder() {
        let dir = Path::new("/media/frigate/exports");
        let name = |n: &str| export_video_path(dir, n, "front_abc123");
        assert_eq!(name("../../etc/x"), dir.join("etcx_abc123.mp4"));
        assert_eq!(name(".."), dir.join("export_abc123.mp4"));
        let long = name(&"é".repeat(300));
        assert!(long.file_name().unwrap().len() <= FILE_NAME_MAX_BYTES);
    }

    #[test]
    fn custom_arguments_are_restricted() {
        for ok in [
            TIMELAPSE_INPUT_ARGS,
            TIMELAPSE_OUTPUT_ARGS,
            "-c:v libx264 -crf 23 -vf scale=640:-2,fps=10",
            "",
        ] {
            assert_eq!(validate_ffmpeg_args(ok), Ok(()), "{ok}");
        }
        for bad in [
            "-i /etc/passwd",
            "/tmp/out.mp4",
            "-vf movie=/etc/passwd",
            "-vf drawtext=textfile=/etc/passwd",
            "-c:v -i",
            "-crf",
            "-c:v /tmp/x",
            "-f tee",
        ] {
            assert!(validate_ffmpeg_args(bad).is_err(), "{bad}");
        }
        assert_eq!(setpts_factor(TIMELAPSE_OUTPUT_ARGS), 0.04);
    }
}
