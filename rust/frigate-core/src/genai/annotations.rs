//! Notes on what the tracker saw between the frames of a review item, so the
//! model is told of changes it could miss.

use serde_json::Value;

/// Shorter movement (in parts of the frame) is holding still.
const STILL: f64 = 0.02;
/// Shorter travel is milling about, which would read as turning around a lot.
const MIN_LEG: f64 = 0.08;
/// The cosine of the angle past which a step goes back instead of curving.
const REVERSAL: f64 = -0.3;
/// Movement this soon after the detection belongs to its note.
const MERGE_SECONDS: f64 = 2.0;
const STOPPED: &str = "has stopped moving";
const MOVES_AGAIN: &str = "starts moving again";

#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
    time: f64,
}

pub struct TrackedEvent {
    pub id: String,
    pub label: String,
    pub sub_label: Option<String>,
    pub start: f64,
    pub end: Option<f64>,
    pub path: Value,
}

/// When an object stopped or started moving, from the timeline.
pub struct Motion {
    pub event_id: String,
    pub time: f64,
    pub stationary: bool,
}

fn place(point: Point) -> String {
    let side = |v: f64, low, middle, high| match v {
        v if v < 0.34 => low,
        v if v > 0.66 => high,
        _ => middle,
    };
    let horizontal = side(point.x, "left", "", "right");
    let vertical = side(point.y, "top", "", "bottom");
    match (vertical, horizontal) {
        ("", "") => "the middle of the frame".to_string(),
        ("", one) | (one, "") => format!("the {one} of the frame"),
        (vertical, horizontal) => format!("the {vertical} {horizontal} of the frame"),
    }
}

fn heading(from: Point, to: Point) -> String {
    let (dx, dy) = (to.x - from.x, to.y - from.y);
    let mut parts = Vec::new();
    if dy.abs() > dx.abs() * 0.4 {
        parts.push(if dy > 0.0 { "down" } else { "up" });
    }
    if dx.abs() > dy.abs() * 0.4 {
        parts.push(if dx > 0.0 { "right" } else { "left" });
    }
    if parts.is_empty() {
        return "in place".to_string();
    }
    parts.join(" and ")
}

fn distance(a: Point, b: Point) -> f64 {
    (b.x - a.x).hypot(b.y - a.y)
}

pub fn title_case(text: &str) -> String {
    text.replace('_', " ")
        .split(' ')
        .map(|word| {
            let mut letters = word.chars();
            letters.next().map_or(String::new(), |first| {
                first.to_uppercase().collect::<String>() + letters.as_str()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn name(event: &TrackedEvent) -> String {
    let label = event.label.replace('_', " ").replace("-verified", "");
    if let Some(name) = event.sub_label.as_deref().filter(|s| !s.is_empty()) {
        return format!("{label} \"{}\"", title_case(name));
    }
    let vowel = label.to_lowercase().starts_with(['a', 'e', 'i', 'o', 'u']);
    format!("{} {label}", if vowel { "an" } else { "a" })
}

pub fn state_change(change: &Value) -> String {
    let text = |key: &str| change[key].as_str().unwrap_or("unknown").replace('_', " ");
    format!(
        "{} changed from {} to {}",
        text("model"),
        text("from"),
        text("to")
    )
}

fn points(path: &Value) -> Vec<Point> {
    let point = |p: &Value| {
        Some(Point {
            x: p[0][0].as_f64()?,
            y: p[0][1].as_f64()?,
            time: p[1].as_f64()?,
        })
    };
    let path = path.as_array().map_or(&[][..], Vec::as_slice);
    path.iter()
        .map(point)
        .collect::<Option<_>>()
        .unwrap_or_default()
}

/// Runs of travel in one direction, as the first and last point of each.
fn legs(points: &[Point]) -> Vec<&[Point]> {
    let mut legs = Vec::new();
    let mut start = 0;
    for i in 1..points.len() {
        let (origin, previous, point) = (points[start], points[i - 1], points[i]);
        let (leg, step) = (distance(origin, point), distance(previous, point));
        if leg < MIN_LEG || step < STILL {
            continue;
        }
        let cosine = ((point.x - origin.x) * (point.x - previous.x)
            + (point.y - origin.y) * (point.y - previous.y))
            / (leg * step);
        if cosine < REVERSAL {
            legs.push(&points[start..i]);
            start = i - 1;
        }
    }
    if start + 1 < points.len() {
        legs.push(&points[start..]);
    }
    legs.retain(|leg| distance(leg[0], leg[leg.len() - 1]) >= MIN_LEG);
    legs
}

/// Paths keep an object's first samples, which can be long before it moved.
fn moved_at(leg: &[Point]) -> f64 {
    leg.iter()
        .find(|p| distance(leg[0], **p) >= STILL)
        .unwrap_or(&leg[0])
        .time
}

fn notes(events: &[TrackedEvent], motions: &[Motion], first: f64, last: f64) -> Vec<(f64, String)> {
    let mut notes = Vec::new();
    for event in events {
        if event.start > last || event.end.is_some_and(|end| end < first) {
            continue;
        }
        let name = name(event);
        let points = points(&event.path);
        let legs = legs(&points);
        let mut moments: Vec<(f64, String)> = legs
            .iter()
            .enumerate()
            .map(|(index, leg)| {
                let (from, to) = (place(leg[0]), heading(leg[0], leg[leg.len() - 1]));
                let note = if index == 0 {
                    format!("starts moving {to} from {from}")
                } else {
                    format!("turns around at {from} and heads {to}")
                };
                (moved_at(leg), note)
            })
            .collect();
        let mut changes: Vec<(f64, bool)> = motions
            .iter()
            .filter(|m| m.event_id == event.id && m.time >= event.start)
            .map(|m| (m.time, m.stationary))
            .collect();
        changes.sort_by(|a, b| a.0.total_cmp(&b.0));

        if event.start < first {
            // what happened earlier would read as happening in the first frame
            let still = changes.iter().rfind(|(time, _)| *time < first);
            let still = if still.is_some_and(|(_, stationary)| *stationary) {
                ", not moving"
            } else {
                ""
            };
            notes.push((
                first,
                format!("{name} already in view when the sequence begins{still}"),
            ));
            moments.retain(|(time, _)| *time >= first);
            changes.retain(|(time, _)| *time >= first);
        } else {
            let at = points
                .first()
                .map_or("the frame".to_string(), |p| place(*p));
            let mut note = format!("{name} first detected at {at}");
            if let Some(leg) = legs
                .first()
                .filter(|leg| moved_at(leg) - event.start <= MERGE_SECONDS)
            {
                note.push_str(&format!(", moving {}", heading(leg[0], leg[leg.len() - 1])));
                moments.remove(0);
            }
            notes.push((event.start, note));
        }

        let changes = changes.into_iter().map(|(time, stationary)| {
            let phrase = if stationary { STOPPED } else { MOVES_AGAIN };
            (time, phrase.to_string())
        });
        notes.extend(
            moments
                .into_iter()
                .chain(changes)
                .filter(|(time, _)| *time <= last)
                .map(|(time, note)| (time, format!("{name} {note}"))),
        );
        if let Some(end) = event.end.filter(|end| *end <= last) {
            notes.push((end, format!("{name} is no longer detected")));
        }
    }
    notes
}

/// A caption for each frame, or none if there is nothing to tell.
pub fn frame_captions(
    events: &[TrackedEvent],
    motions: &[Motion],
    state_changes: &[Value],
    frames: &[f64],
) -> Vec<String> {
    let (Some(first), Some(last)) = (frames.first().copied(), frames.last().copied()) else {
        return Vec::new();
    };
    let mut all: Vec<(f64, String)> = notes(events, motions, first, last)
        .into_iter()
        .map(|(time, note)| (time, format!("[tracker] {note}")))
        .collect();
    all.extend(state_changes.iter().filter_map(|change| {
        let time = change["timestamp"].as_f64().filter(|t| *t <= last)?;
        Some((time, format!("[state] {}", state_change(change))))
    }));
    if all.is_empty() {
        return Vec::new();
    }
    all.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut captions: Vec<String> = frames
        .iter()
        .enumerate()
        .map(|(index, time)| {
            format!(
                "Frame {} of {} (+{:.1}s):",
                index + 1,
                frames.len(),
                time - first
            )
        })
        .collect();
    for (time, note) in all {
        let shown = frames.iter().position(|frame| *frame >= time);
        let caption = &mut captions[shown.unwrap_or(frames.len() - 1)];
        caption.push('\n');
        caption.push_str(&note);
    }
    captions
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn person(start: f64, end: f64, path: Value) -> TrackedEvent {
        TrackedEvent {
            id: "p".into(),
            label: "person".into(),
            sub_label: None,
            start,
            end: Some(end),
            path,
        }
    }

    #[test]
    fn a_walk_and_its_return_are_told_apart() {
        let path = json!([
            [[0.1, 0.5], 10.0],
            [[0.2, 0.5], 11.0],
            [[0.4, 0.5], 12.0],
            [[0.6, 0.5], 13.0],
            [[0.4, 0.5], 14.0],
            [[0.1, 0.5], 15.0],
        ]);
        let events = [person(10.0, 16.0, path)];
        let motions = [Motion {
            event_id: "p".into(),
            time: 15.5,
            stationary: true,
        }];
        let gate =
            json!({"timestamp": 12.5, "model": "front_gate", "from": "closed", "to": "open"});
        let frames = [9.0, 12.0, 14.0, 17.0];
        assert_eq!(
            frame_captions(&events, &motions, &[gate], &frames),
            [
                "Frame 1 of 4 (+0.0s):",
                "Frame 2 of 4 (+3.0s):\n[tracker] a person first detected at the left of the frame, moving right",
                "Frame 3 of 4 (+5.0s):\n[state] front gate changed from closed to open\n[tracker] a person turns around at the middle of the frame and heads left",
                "Frame 4 of 4 (+8.0s):\n[tracker] a person has stopped moving\n[tracker] a person is no longer detected",
            ]
        );
    }

    #[test]
    fn earlier_history_is_not_told_as_new() {
        let mut car = person(1.0, 99.0, json!([[[0.1, 0.1], 1.0], [[0.9, 0.9], 3.0]]));
        car.sub_label = Some("delivery_van".into());
        let motions = [Motion {
            event_id: "p".into(),
            time: 5.0,
            stationary: true,
        }];
        let captions = frame_captions(&[car], &motions, &[], &[10.0, 20.0]);
        assert_eq!(
            captions[0],
            "Frame 1 of 2 (+0.0s):\n[tracker] person \"Delivery Van\" already in view when the sequence begins, not moving"
        );
        assert_eq!(captions[1], "Frame 2 of 2 (+10.0s):");
        assert!(frame_captions(&[], &[], &[], &[1.0]).is_empty());
    }
}
