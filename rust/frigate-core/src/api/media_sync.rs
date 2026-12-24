use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::{Value, json};

use crate::config::CoreConfig;
use crate::db::CoreDb;

const SAFETY_THRESHOLD: f64 = 0.5;
/// Files this new may not have their database row yet.
const NEW_FILE_GRACE: Duration = Duration::from_secs(600);

pub const MEDIA_TYPES: [&str; 6] = [
    "event_snapshots",
    "event_thumbnails",
    "review_thumbnails",
    "previews",
    "exports",
    "recordings",
];

#[derive(Debug, Default, Serialize)]
pub struct SyncStats {
    pub files_checked: usize,
    pub orphans_found: usize,
    pub orphans_deleted: usize,
    pub bytes_reclaimed: u64,
    pub aborted: bool,
    pub error: Option<String>,
    #[serde(skip)]
    pub orphan_paths: Vec<PathBuf>,
    #[serde(skip)]
    pub orphan_db_paths: Vec<String>,
}

pub type SyncResults = BTreeMap<&'static str, SyncStats>;

#[derive(Debug, Clone, Copy)]
pub struct SyncOptions {
    pub dry_run: bool,
    pub force: bool,
}

pub fn sync_media(
    cfg: &CoreConfig,
    db: &CoreDb,
    media_types: &[String],
    opts: SyncOptions,
) -> SyncResults {
    let all = media_types.iter().any(|m| m == "all");
    let mut results = SyncResults::new();
    for media_type in MEDIA_TYPES {
        if !all && !media_types.iter().any(|m| m == media_type) {
            continue;
        }
        let mut stats = SyncStats::default();
        if let Err(e) = sync_one(media_type, cfg, db, opts, &mut stats) {
            crate::error!("Error syncing {media_type}: {e}");
            stats.error = Some(e);
        }
        results.insert(media_type, stats);
    }
    results
}

pub fn results_json(results: &SyncResults) -> Value {
    let mut out = json!(results);
    out["totals"] = json!({
        "files_checked": results.values().map(|s| s.files_checked).sum::<usize>(),
        "orphans_found": results.values().map(|s| s.orphans_found).sum::<usize>(),
        "orphans_deleted": results.values().map(|s| s.orphans_deleted).sum::<usize>(),
        "bytes_reclaimed": results.values().map(|s| s.bytes_reclaimed).sum::<u64>(),
    });
    out
}

pub fn write_report(
    results: &SyncResults,
    path: &Path,
    job_id: &str,
    dry_run: bool,
) -> std::io::Result<()> {
    use std::fmt::Write;
    let mut out = format!(
        "# Media Sync Orphan Report\n# Job: {job_id}\n# Date: {}\n# Mode: dry_run={dry_run}\n\n",
        jiff::Timestamp::now()
    );
    for (name, stats) in results {
        if !stats.orphan_db_paths.is_empty() {
            let _ = writeln!(
                out,
                "## {name} - orphaned db entries ({})\n{}\n",
                stats.orphan_db_paths.len(),
                stats.orphan_db_paths.join("\n")
            );
        }
        if !stats.orphan_paths.is_empty() {
            let _ = writeln!(
                out,
                "## {name} - orphaned files ({})",
                stats.orphan_paths.len()
            );
            for p in &stats.orphan_paths {
                let _ = writeln!(out, "{}", p.display());
            }
            out.push('\n');
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, out)
}

fn sync_one(
    media_type: &str,
    cfg: &CoreConfig,
    db: &CoreDb,
    opts: SyncOptions,
    stats: &mut SyncStats,
) -> Result<(), String> {
    if media_type == "recordings" {
        return sync_recordings(cfg, db, opts, stats);
    }

    // List files before reading the database, so a row added in between only
    // makes a file look used.
    let clips = &cfg.clips_dir;
    let files: Vec<PathBuf> = match media_type {
        "event_snapshots" => list_dir(clips, &[".jpg", "-clean.webp", "-clean.png"])?,
        "event_thumbnails" => list_camera_dirs(&cfg.thumb_dir, &[".webp"])?,
        "review_thumbnails" => list_dir(&clips.join("review"), &[".webp"])?
            .into_iter()
            .filter(|p| file_name(p).starts_with("thumb-"))
            .collect(),
        "previews" => list_camera_dirs(&clips.join("previews"), &[".mp4"])?,
        "exports" => {
            let mut files = list_dir(&cfg.export_dir, &[".mp4"])?;
            files.extend(list_dir(&clips.join("export"), &[".webp", ".jpg"])?);
            files
        }
        other => return Err(format!("unknown media type {other}")),
    };

    let used = match media_type {
        "event_snapshots" => strings(
            db,
            "SELECT camera || '-' || id FROM event WHERE has_snapshot = 1 OR end_time IS NULL",
        )?,
        "event_thumbnails" => strings(
            db,
            "SELECT camera || '/' || id FROM event WHERE thumbnail IS NULL OR thumbnail = ''",
        )?,
        "review_thumbnails" => strings(db, "SELECT thumb_path FROM reviewsegment")?,
        "previews" => strings(db, "SELECT path FROM previews")?,
        _ => strings(
            db,
            "SELECT video_path FROM export UNION SELECT thumb_path FROM export",
        )?,
    };

    let key = |p: &Path| match media_type {
        "event_snapshots" => {
            let name = file_name(p);
            ["-clean.webp", "-clean.png", ".jpg"]
                .iter()
                .find_map(|s| name.strip_suffix(s))
                .unwrap_or(&name)
                .to_string()
        }
        "event_thumbnails" => format!(
            "{}/{}",
            p.parent().map(file_name).unwrap_or_default(),
            p.file_stem().unwrap_or_default().to_string_lossy()
        ),
        _ => p.to_string_lossy().into_owned(),
    };

    stats.files_checked = files.len();
    let orphans = files
        .into_iter()
        .filter(|p| !used.contains(&key(p)) && !is_new(p))
        .collect();
    remove_orphans(media_type, orphans, opts, stats);
    Ok(())
}

fn sync_recordings(
    cfg: &CoreConfig,
    db: &CoreDb,
    opts: SyncOptions,
    stats: &mut SyncStats,
) -> Result<(), String> {
    if !cfg.record_dir.is_dir() {
        return Err(format!("{} is not available", cfg.record_dir.display()));
    }

    let rows: Vec<(String, String)> = db
        .query(|conn| {
            conn.prepare("SELECT id, path FROM recordings")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .map_err(|e| e.to_string())?;
    let total = rows.len();
    let missing: Vec<(String, String)> = rows
        .into_iter()
        .filter(|(_, p)| matches!(Path::new(p).try_exists(), Ok(false)))
        .collect();
    stats.orphans_found += missing.len();
    stats.orphan_db_paths = missing.iter().map(|(_, p)| p.clone()).collect();
    if over_threshold("recordings rows", missing.len(), total, opts.force) {
        stats.aborted = true;
        return Ok(());
    }
    if !opts.dry_run && !missing.is_empty() {
        crate::info!(
            "Deleting {} recording rows with missing files",
            missing.len()
        );
        for chunk in missing.chunks(500) {
            let sql = format!(
                "DELETE FROM recordings WHERE id IN ({})",
                vec!["?"; chunk.len()].join(",")
            );
            stats.orphans_deleted += db
                .query(|conn| {
                    conn.execute(
                        &sql,
                        rusqlite::params_from_iter(chunk.iter().map(|(id, _)| id)),
                    )
                })
                .map_err(|e| e.to_string())?;
        }
    }

    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(&cfg.record_dir) {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().is_file() {
            files.push(entry.into_path());
        }
    }
    let used = strings(db, "SELECT path FROM recordings")?;
    stats.files_checked = files.len();
    let orphans = files
        .into_iter()
        .filter(|p| !used.contains(p.to_string_lossy().as_ref()) && !is_new(p))
        .collect();
    remove_orphans("recordings", orphans, opts, stats);
    Ok(())
}

fn remove_orphans(name: &str, orphans: Vec<PathBuf>, opts: SyncOptions, stats: &mut SyncStats) {
    stats.orphans_found += orphans.len();
    stats.orphan_paths = orphans;
    if over_threshold(
        name,
        stats.orphan_paths.len(),
        stats.files_checked,
        opts.force,
    ) {
        stats.aborted = true;
        return;
    }
    for path in &stats.orphan_paths {
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if !opts.dry_run {
            if let Err(e) = fs::remove_file(path) {
                crate::error!("Failed to delete {}: {e}", path.display());
                continue;
            }
            stats.orphans_deleted += 1;
        }
        stats.bytes_reclaimed += size;
    }
}

fn over_threshold(name: &str, orphans: usize, total: usize, force: bool) -> bool {
    if total == 0 || orphans as f64 / total as f64 <= SAFETY_THRESHOLD {
        return false;
    }
    if force {
        crate::warning!("{name} sync: {orphans} of {total} are orphaned, continuing (force)");
        return false;
    }
    crate::warning!(
        "{name} sync: {orphans} of {total} are orphaned, aborting because this could be a configuration error"
    );
    true
}

fn strings(db: &CoreDb, sql: &str) -> Result<HashSet<String>, String> {
    db.query(|conn| {
        conn.prepare(sql)?
            .query_map([], |r| {
                Ok(r.get::<_, Option<String>>(0)?.unwrap_or_default())
            })?
            .collect()
    })
    .map_err(|e| e.to_string())
}

fn is_new(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| {
            SystemTime::now()
                .duration_since(t)
                .is_ok_and(|age| age < NEW_FILE_GRACE)
        })
        .unwrap_or(true)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn list_dir(dir: &Path, suffixes: &[&str]) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for path in entries(dir)? {
        let name = file_name(&path);
        if suffixes.iter().any(|s| name.ends_with(s)) && path.is_file() {
            out.push(path);
        }
    }
    Ok(out)
}

fn list_camera_dirs(root: &Path, suffixes: &[&str]) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for dir in entries(root)? {
        if dir.is_dir() {
            out.extend(list_dir(&dir, suffixes)?);
        }
    }
    Ok(out)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>, String> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    fs::read_dir(dir)
        .and_then(|it| it.map(|e| e.map(|e| e.path())).collect())
        .map_err(|e| format!("reading {}: {e}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aged(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"data").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(7200))
            .unwrap();
    }

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup() -> (TempDir, CoreConfig, CoreDb) {
        let tmp = TempDir(std::env::temp_dir().join(format!(
            "frigate-media-sync-{}",
            crate::api::auth::random_hex(8)
        )));
        let cfg = CoreConfig {
            record_dir: tmp.0.join("recordings"),
            clips_dir: tmp.0.join("clips"),
            thumb_dir: tmp.0.join("clips/thumbs"),
            export_dir: tmp.0.join("exports"),
            ..Default::default()
        };
        fs::create_dir_all(&cfg.record_dir).unwrap();
        (tmp, cfg, CoreDb::open_in_memory().unwrap())
    }

    fn add_recording(db: &CoreDb, id: &str, path: &Path) {
        db.query(|c| {
            c.execute(
                "INSERT INTO recordings (id, camera, path, start_time, end_time, duration, segment_size)
                 VALUES (?1, 'front', ?2, 1, 2, 1, 0)",
                rusqlite::params![id, path.to_string_lossy()],
            )
        })
        .unwrap();
    }

    fn run(cfg: &CoreConfig, db: &CoreDb, kind: &str, dry_run: bool, force: bool) -> SyncStats {
        sync_media(cfg, db, &[kind.to_string()], SyncOptions { dry_run, force })
            .remove(kind)
            .unwrap()
    }

    #[test]
    fn recordings_stop_at_the_safety_threshold() {
        let (_tmp, cfg, db) = setup();
        add_recording(&db, "a", &cfg.record_dir.join("gone.mp4"));
        let stats = run(&cfg, &db, "recordings", false, false);
        assert!(stats.aborted);
        assert_eq!(stats.orphans_deleted, 0);
        let stats = run(&cfg, &db, "recordings", false, true);
        assert!(!stats.aborted);
        assert_eq!(stats.orphans_deleted, 1);
    }

    #[test]
    fn a_missing_recordings_folder_never_deletes_rows() {
        let (_tmp, mut cfg, db) = setup();
        add_recording(&db, "a", &cfg.record_dir.join("gone.mp4"));
        cfg.record_dir = cfg.record_dir.join("unmounted");
        let stats = run(&cfg, &db, "recordings", false, true);
        assert!(stats.error.is_some());
        assert_eq!(stats.orphans_deleted, 0);
    }

    #[test]
    fn removes_only_old_unused_files() {
        let (_tmp, cfg, db) = setup();
        let [used, used2, orphan, fresh] =
            ["used.mp4", "used2.mp4", "orphan.mp4", "fresh.mp4"].map(|n| cfg.record_dir.join(n));
        for p in [&used, &used2, &orphan] {
            aged(p);
        }
        fs::write(&fresh, b"new").unwrap();
        add_recording(&db, "a", &used);
        add_recording(&db, "b", &used2);

        let dry = run(&cfg, &db, "recordings", true, false);
        assert_eq!((dry.orphans_found, dry.orphans_deleted), (1, 0));
        assert_eq!(dry.bytes_reclaimed, 4);
        assert!(orphan.exists());

        let stats = run(&cfg, &db, "recordings", false, false);
        assert_eq!(stats.orphans_deleted, 1);
        assert!(!orphan.exists());
        assert!(used.exists() && used2.exists() && fresh.exists());
    }

    #[test]
    fn a_database_error_deletes_nothing() {
        let (_tmp, cfg, db) = setup();
        let preview = cfg.clips_dir.join("previews/front/1-2.mp4");
        aged(&preview);
        db.query(|c| c.execute("DROP TABLE previews", [])).unwrap();
        let stats = run(&cfg, &db, "previews", false, true);
        assert!(stats.error.is_some());
        assert!(preview.exists());
    }

    #[test]
    fn results_have_the_shape_the_ui_reads() {
        let (_tmp, cfg, db) = setup();
        let results = sync_media(
            &cfg,
            &db,
            &["all".to_string()],
            SyncOptions {
                dry_run: true,
                force: false,
            },
        );
        let out = results_json(&results);
        for kind in MEDIA_TYPES {
            assert_eq!(out[kind]["orphans_found"], 0, "{kind}: {}", out[kind]);
            assert_eq!(out[kind]["error"], Value::Null);
        }
        assert_eq!(out["totals"]["files_checked"], 0);
    }
}
