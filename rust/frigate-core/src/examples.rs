//! Picks varied training images for a new classification model.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::imageops::FilterType;
use image::{DynamicImage, RgbImage};
use rand::seq::{IndexedRandom, SliceRandom};
use rusqlite::params;
use serde_json::Value;

use crate::config::CoreConfig;
use crate::db::CoreDb;
use crate::images;

const CANDIDATES: usize = 100;
const EXAMPLES: usize = 24;
const SIZE: u32 = 224;
const WORKERS: usize = 5;
const BLOCK_SECONDS: f64 = 6.0 * 3600.0;

pub fn from_recordings(
    cfg: &CoreConfig,
    db: &CoreDb,
    model: &str,
    crops: &BTreeMap<String, [f64; 4]>,
) -> Result<usize, String> {
    let reviews = db
        .query(|conn| {
            conn.prepare(
                "SELECT camera, start_time, end_time FROM reviewsegment
                 WHERE end_time > start_time ORDER BY start_time",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<Result<Vec<(String, f64, f64)>, _>>()
        })
        .map_err(|e| e.to_string())?;
    let reviews: Vec<_> = reviews
        .into_iter()
        .filter(|(camera, ..)| crops.contains_key(camera))
        .collect();
    if reviews.is_empty() {
        crate::warning!("No review items to take examples for {model} from");
    }
    let mut times: Vec<(&str, f64)> = Vec::new();
    for _ in 0..10 {
        for index in balanced(&reviews, |(camera, start, _)| (camera.clone(), *start)) {
            let (camera, start, end) = &reviews[index];
            let time = start + (end - start) * rand::random_range(0.1..0.9);
            if times.len() < CANDIDATES && times.iter().all(|(_, t)| (t - time).abs() >= 1.0) {
                times.push((camera, time));
            }
        }
        if times.len() >= CANDIDATES.min(reviews.len()) {
            break;
        }
    }
    let images = collect(&times, usize::MAX, |(camera, time)| {
        let (path, start): (String, f64) = db
            .query(|conn| {
                conn.query_row(
                    "SELECT path, start_time FROM recordings
                     WHERE camera = ?1 AND stream_type = 'main' AND start_time <= ?2 AND end_time >= ?2
                     ORDER BY start_time DESC LIMIT 1",
                    params![camera, time],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
            })
            .ok()?;
        let frame = images::video_frame(&cfg.ffmpeg_path, &path, time - start, None, "mjpeg")?;
        let frame = image::load_from_memory(&frame).ok()?;
        let [x1, y1, x2, y2] = crops[*camera];
        let at = |part: f64, side: u32| (part.clamp(0.0, 1.0) * f64::from(side)) as u32;
        let (left, right) = (at(x1, frame.width()), at(x2, frame.width()));
        let (top, bottom) = (at(y1, frame.height()), at(y2, frame.height()));
        (right > left && bottom > top)
            .then(|| resize(&frame.crop_imm(left, top, right - left, bottom - top)))
    });
    save(cfg, model, distinct(images))
}

struct Event {
    camera: String,
    id: String,
    start: f64,
    score: f64,
    thumbnail: String,
    data: Value,
}

pub fn from_objects(
    cfg: &CoreConfig,
    db: &CoreDb,
    model: &str,
    label: &str,
) -> Result<usize, String> {
    let events = db
        .query(|conn| {
            conn.prepare(
                "SELECT camera, id, start_time, thumbnail, data FROM event
                 WHERE label = ?1 ORDER BY start_time",
            )?
            .query_map([label], |row| {
                let data: Option<String> = row.get(4)?;
                let data: Value = data
                    .and_then(|d| serde_json::from_str(&d).ok())
                    .unwrap_or_default();
                Ok(Event {
                    camera: row.get(0)?,
                    id: row.get(1)?,
                    start: row.get(2)?,
                    score: data["score"].as_f64().unwrap_or(0.0),
                    thumbnail: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    data,
                })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(|e| e.to_string())?;
    if events.is_empty() {
        crate::warning!("No {label} was seen to take examples for {model} from");
    }
    let mut rng = rand::rng();
    let mut by_score: Vec<&Event> = events.iter().collect();
    by_score.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut order = balanced(&by_score, |event| (event.camera.clone(), event.start));
    order.shuffle(&mut rng);
    let chosen: HashSet<usize> = order.iter().copied().collect();
    let mut rest: Vec<usize> = (0..by_score.len())
        .filter(|i| !chosen.contains(i))
        .collect();
    rest.shuffle(&mut rng);
    order.extend(rest);
    let images = collect(&order, CANDIDATES, |index| {
        object_crop(cfg, by_score[*index]).map(|image| resize(&image))
    });
    save(cfg, model, distinct(images))
}

/// Up to `CANDIDATES` items, evenly from every camera and part of the day and
/// preferring the first ones of each.
fn balanced<T>(items: &[T], group: impl Fn(&T) -> (String, f64)) -> Vec<usize> {
    let mut groups: HashMap<(String, i64), Vec<usize>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        let (camera, start) = group(item);
        let block = (start / BLOCK_SECONDS) as i64;
        groups.entry((camera, block)).or_default().push(index);
    }
    let mut rng = rand::rng();
    let each = (CANDIDATES / groups.len().max(1)).max(1);
    let mut chosen: Vec<usize> = groups
        .values()
        .flat_map(|group| {
            let pool = &group[..group.len().min(each * 3)];
            pool.sample(&mut rng, each).copied().collect::<Vec<_>>()
        })
        .collect();
    if chosen.len() < CANDIDATES {
        let taken: HashSet<usize> = chosen.iter().copied().collect();
        let rest: Vec<usize> = (0..items.len()).filter(|i| !taken.contains(i)).collect();
        chosen.extend(rest.sample(&mut rng, CANDIDATES - chosen.len()));
    }
    chosen.shuffle(&mut rng);
    chosen.truncate(CANDIDATES);
    chosen
}

/// The first `limit` images that `load` finds, a few at a time.
fn collect<T: Sync>(
    items: &[T],
    limit: usize,
    load: impl Fn(&T) -> Option<RgbImage> + Sync,
) -> Vec<RgbImage> {
    let next = AtomicUsize::new(0);
    let found = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(items.len()) {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    if found.lock().unwrap().len() >= limit {
                        return;
                    }
                    if let Some(image) = load(item) {
                        found.lock().unwrap().push(image);
                    }
                }
            });
        }
    });
    found.into_inner().unwrap()
}

fn resize(image: &DynamicImage) -> RgbImage {
    image
        .resize_exact(SIZE, SIZE, FilterType::Triangle)
        .into_rgb8()
}

fn object_crop(cfg: &CoreConfig, event: &Event) -> Option<DynamicImage> {
    let (camera, id) = (&event.camera, &event.id);
    let numbers = |key: &str| -> Option<[f64; 4]> {
        let list = event.data[key].as_array()?;
        let list: Vec<f64> = list.iter().filter_map(Value::as_f64).collect();
        list.try_into().ok()
    };
    let area = numbers("box");
    let snapshot = ["webp", "png"].iter().find_map(|kind| {
        let file = cfg.clips_dir.join(format!("{camera}-{id}-clean.{kind}"));
        image::load_from_memory(&std::fs::read(file).ok()?).ok()
    });
    if let (Some(snapshot), Some([x, y, w, h])) = (snapshot, area)
        && w > 0.0
        && h > 0.0
    {
        let size = (snapshot.width(), snapshot.height());
        let (width, height) = (f64::from(size.0), f64::from(size.1));
        let area = [x * width, y * height, (x + w) * width, (y + h) * height];
        let (left, top, right, bottom) = images::square_around(area, 1.0, 1, size);
        if right > left && bottom > top {
            return Some(snapshot.crop_imm(left, top, right - left, bottom - top));
        }
    }

    use base64::Engine;
    let file = cfg.thumb_dir.join(camera).join(format!("{id}.webp"));
    let stored = &event.thumbnail;
    let thumbnail = std::fs::read(file).ok().or_else(|| {
        let engine = base64::engine::general_purpose::STANDARD;
        engine.decode(stored).ok().filter(|t| !t.is_empty())
    })?;
    let thumbnail = image::load_from_memory(&thumbnail).ok()?;
    let part = match (area, numbers("region")) {
        (Some(area), Some(region)) => match (area[2] * area[3]) / (region[2] * region[3]) {
            share if share < 0.05 => 0.4,
            share if share < 0.10 => 0.5,
            share if share < 0.20 => 0.65,
            share if share < 0.35 => 0.8,
            _ => 0.95,
        },
        _ => 1.0,
    };
    let (width, height) = (thumbnail.width(), thumbnail.height());
    let shrink = |side: u32| ((f64::from(side) * part) as u32).max(1);
    let (w, h) = (shrink(width), shrink(height));
    Some(thumbnail.crop_imm((width - w) / 2, (height - h) / 2, w, h))
}

/// Square roots of the shares of 8x8x8 HSV bins, so that the dot product of two
/// is their Bhattacharyya coefficient.
fn histogram(image: &RgbImage) -> Vec<f32> {
    let mut bins = vec![0f32; 512];
    for pixel in image.pixels() {
        let [r, g, b] = pixel.0.map(f32::from);
        let (high, low) = (r.max(g).max(b), r.min(g).min(b));
        let range = high - low;
        let hue = if range == 0.0 {
            0.0
        } else if high == r {
            ((g - b) / range).rem_euclid(6.0)
        } else if high == g {
            (b - r) / range + 2.0
        } else {
            (r - g) / range + 4.0
        };
        let saturation = if high == 0.0 { 0.0 } else { range / high };
        let bin = |share: f32| ((share * 8.0) as usize).min(7);
        bins[bin(hue / 6.0) * 64 + bin(saturation) * 8 + bin(high / 256.0)] += 1.0;
    }
    let total = (image.width() * image.height()) as f32;
    bins.iter().map(|count| (count / total).sqrt()).collect()
}

/// The `EXAMPLES` images that look least like each other.
fn distinct(images: Vec<RgbImage>) -> Vec<RgbImage> {
    if images.len() <= EXAMPLES {
        return images;
    }
    let mut left: Vec<(RgbImage, Vec<f32>, f32)> = images
        .into_iter()
        .map(|image| {
            let histogram = histogram(&image);
            (image, histogram, 0.0)
        })
        .collect();
    let mut selected = Vec::with_capacity(EXAMPLES);
    let mut next = rand::random_range(0..left.len());
    loop {
        let (image, histogram, _) = left.swap_remove(next);
        selected.push(image);
        if selected.len() == EXAMPLES {
            return selected;
        }
        for (_, other, likeness) in &mut left {
            let same: f32 = histogram.iter().zip(other.iter()).map(|(a, b)| a * b).sum();
            *likeness = likeness.max(same);
        }
        let least = left
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.2.total_cmp(&b.1.2));
        let Some((index, _)) = least else {
            return selected;
        };
        next = index;
    }
}

fn save(cfg: &CoreConfig, model: &str, images: Vec<RgbImage>) -> Result<usize, String> {
    let dir = cfg.clips_dir.join(model).join("train");
    replace_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let count = images.len();
    for (index, image) in images.into_iter().enumerate() {
        let jpeg = images::jpeg(&image.into(), 95).ok_or("an example can't be encoded")?;
        std::fs::write(dir.join(format!("example_{index:03}.jpg")), jpeg)
            .map_err(|e| e.to_string())?;
    }
    Ok(count)
}

fn replace_dir(dir: &Path) -> std::io::Result<()> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_images_are_preferred_over_copies() {
        let solid = |r, g, b| RgbImage::from_pixel(4, 4, image::Rgb([r, g, b]));
        let mut images = vec![solid(10, 10, 10); 60];
        images.push(solid(250, 0, 0));
        images.push(solid(0, 0, 250));
        let chosen = distinct(images);
        assert_eq!(chosen.len(), EXAMPLES);
        let has = |r, b| chosen.iter().any(|i| i.get_pixel(0, 0).0 == [r, 0, b]);
        assert!(has(250, 0) && has(0, 250));
    }

    #[test]
    fn every_camera_and_part_of_the_day_is_sampled() {
        let mut items: Vec<(String, f64)> =
            (0..500).map(|i| ("busy".into(), f64::from(i))).collect();
        items.push(("quiet".into(), 5.0));
        items.push(("busy".into(), 10.0 * BLOCK_SECONDS));
        let chosen = balanced(&items, Clone::clone);
        assert_eq!(chosen.len(), CANDIDATES);
        assert_eq!(chosen.iter().collect::<HashSet<_>>().len(), CANDIDATES);
        assert!(chosen.contains(&500) && chosen.contains(&501));
        assert!(balanced(&[] as &[(String, f64)], Clone::clone).is_empty());
    }
}
