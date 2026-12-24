//! Removes a deleted camera's database rows and media files.

use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::config::CoreConfig;
use crate::db::CoreDb;

pub struct Cleanup {
    pub counts: Map<String, Value>,
    pub complete: bool,
}

pub fn cleanup_camera(
    db: Option<&CoreDb>,
    cfg: &CoreConfig,
    camera: &str,
    delete_exports: bool,
) -> Cleanup {
    let (counts, exports, db_ok) = match db {
        Some(db) => match delete_rows(db, camera, delete_exports) {
            Ok((counts, exports)) => (counts, exports, true),
            Err(e) => {
                crate::error!("Failed deleting the database rows of camera {camera}: {e}");
                (Map::new(), Vec::new(), false)
            }
        },
        None => (Map::new(), Vec::new(), false),
    };
    // rows still need their files
    let complete = db_ok && delete_files(cfg, camera, &exports);
    Cleanup { counts, complete }
}

fn delete_rows(
    db: &CoreDb,
    camera: &str,
    delete_exports: bool,
) -> rusqlite::Result<(Map<String, Value>, Vec<PathBuf>)> {
    let (counts, exports, events) = db.query(|conn| {
        let tx = conn.unchecked_transaction()?;
        let events: Vec<String> = tx
            .prepare("SELECT id FROM event WHERE camera = ?1")?
            .query_map([camera], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut counts = Map::new();
        for (name, table) in [
            ("events", "event"),
            ("timeline", "timeline"),
            ("recordings", "recordings"),
            ("previews", "previews"),
            ("regions", "regions"),
            ("triggers", "trigger"),
        ] {
            let n = tx.execute(&format!("DELETE FROM {table} WHERE camera = ?1"), [camera])?;
            counts.insert(name.to_string(), json!(n));
        }
        tx.execute(
            "DELETE FROM userreviewstatus WHERE review_segment_id IN \
             (SELECT id FROM reviewsegment WHERE camera = ?1)",
            [camera],
        )?;
        let reviews = tx.execute("DELETE FROM reviewsegment WHERE camera = ?1", [camera])?;
        counts.insert("review_segments".to_string(), json!(reviews));
        let mut exports = Vec::new();
        if delete_exports {
            let rows: Vec<(Option<String>, Option<String>)> = tx
                .prepare("SELECT video_path, thumb_path FROM export WHERE camera = ?1")?
                .query_map([camera], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            exports = rows
                .into_iter()
                .flat_map(|(video, thumb)| [video, thumb])
                .flatten()
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .collect();
            let n = tx.execute("DELETE FROM export WHERE camera = ?1", [camera])?;
            counts.insert("exports".to_string(), json!(n));
        }
        tx.commit()?;
        Ok((counts, exports, events))
    })?;
    for ids in events.chunks(500) {
        db.delete_embeddings("vec_thumbnails", ids);
        db.delete_embeddings("vec_descriptions", ids);
    }
    Ok((counts, exports))
}

fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

fn removed(path: &Path, result: std::io::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => {
            crate::error!("Failed to remove {}: {e}", path.display());
            false
        }
    }
}

fn delete_files(cfg: &CoreConfig, camera: &str, exports: &[PathBuf]) -> bool {
    let clips = &cfg.clips_dir;
    let mut dirs: Vec<PathBuf> = ["thumbs", "previews", "lpr", "triggers"]
        .iter()
        .map(|d| clips.join(d).join(camera))
        .collect();
    // recordings are stored as <date>/<hour>/<camera>
    for hour in subdirectories(&cfg.record_dir)
        .iter()
        .flat_map(|day| subdirectories(day))
    {
        dirs.push(hour.join(camera));
        dirs.push(hour.join(format!("{camera}@sub")));
    }
    let mut ok = true;
    for dir in &dirs {
        ok &= removed(dir, std::fs::remove_dir_all(dir));
    }

    let name = regex::escape(camera);
    for (dir, pattern) in [
        (
            clips.clone(),
            format!(r"^{name}-[\d.]+-[a-z0-9]{{6}}(\.jpg|-clean\.webp|-clean\.png)$"),
        ),
        (
            clips.join("review"),
            format!(r"^thumb-{name}-[\d.]+-[a-z0-9]{{6}}\.webp$"),
        ),
    ] {
        let pattern = Regex::new(&pattern).expect("escaped camera pattern");
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|f| pattern.is_match(f))
            {
                ok &= removed(&entry.path(), std::fs::remove_file(entry.path()));
            }
        }
    }
    for path in exports {
        if crate::api::export::is_owned_export_file(cfg, path) {
            ok &= removed(path, std::fs::remove_file(path));
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_front_keeps_front_door() {
        let root = std::env::temp_dir().join(format!("frigate-camclean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cfg = CoreConfig {
            clips_dir: root.join("clips"),
            record_dir: root.join("recordings"),
            export_dir: root.join("exports"),
            ..CoreConfig::default()
        };
        let touch = |p: &str| {
            let p = root.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        };
        let gone = [
            "recordings/2026-01-01/05/front/00.00.mp4",
            "recordings/2026-01-01/05/front@sub/00.00.mp4",
            "clips/front-1700000000.123-abc123.jpg",
            "clips/front-1700000000.123-abc123-clean.webp",
            "clips/review/thumb-front-1700000000.123-abc123.webp",
            "clips/thumbs/front/a.webp",
        ];
        let kept = [
            "recordings/2026-01-01/05/front-door/00.00.mp4",
            "clips/front-door-1700000000.123-abc123.jpg",
            "clips/review/thumb-front-door-1700000000.123-abc123.webp",
            "clips/thumbs/front-door/a.webp",
        ];
        gone.iter().chain(&kept).for_each(|p| touch(p));
        assert!(delete_files(&cfg, "front", &[]));
        assert!(gone.iter().all(|p| !root.join(p).exists()));
        assert!(kept.iter().all(|p| root.join(p).exists()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
