//! Keeps a face-confirmed name on a person after the tracker loses them, by
//! where and when they were last seen on the same camera.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::CameraStateConfig;
use super::tracked_object::TrackedObjectState;
use crate::track::BoxI;

pub type PathPoint = ([f64; 2], f64);

/// A carried name is applied as the sub label from here up, below it is only
/// a candidate.
const MIN_CARRY: f64 = 0.6;
const MIN_CANDIDATE: f64 = 0.2;
/// Only a new track can take over a name, not someone who was already there.
const CARRY_WINDOW: f64 = 2.0;
/// Someone who was walking when last seen has probably left the picture.
const MOVING_MEMORY: f64 = 60.0;
const SETTLED_SECONDS: f64 = 3.0;
const MAX_TRAIL: usize = 300;
const CONTRADICTING_FACES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentitySource {
    Face,
    Memory,
}

impl IdentitySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Face => "face",
            Self::Memory => "memory",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub name: String,
    pub likelihood: f64,
}

/// What the faces read so far say about a person.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FaceReading {
    pub name: Option<String>,
    pub score: f64,
    pub candidates: Vec<Candidate>,
    pub faces: usize,
    pub time: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Identity {
    pub name: Option<(String, IdentitySource)>,
    pub confidence: f64,
    pub candidates: Vec<Candidate>,
    pub face_time: Option<f64>,
    /// Where the person was before this track started.
    pub trail: Vec<PathPoint>,
    pub confirmed_at: Option<f64>,
    pub unpublished: bool,
}

impl Identity {
    pub fn source(&self) -> Option<IdentitySource> {
        self.name.as_ref().map(|(_, source)| *source)
    }

    fn known_as(&self) -> Option<&str> {
        self.name.as_ref().map(|(name, _)| name.as_str())
    }

    pub fn forget(&mut self) {
        self.name = None;
        self.confidence = 0.0;
        self.trail.clear();
        self.unpublished = true;
    }
}

#[derive(Debug, Clone)]
struct LastSeen {
    id: String,
    name: String,
    confidence: f64,
    bbox: BoxI,
    seen: f64,
    face_time: Option<f64>,
    trail: Vec<PathPoint>,
    memory: f64,
}

impl LastSeen {
    fn of(obj: &TrackedObjectState, cfg: &CameraStateConfig) -> Option<Self> {
        if obj.label != "person" || obj.false_positive {
            return None;
        }
        let name = obj.identity.known_as()?.to_string();
        let settled = obj.motionless_count as f64 >= SETTLED_SECONDS * cfg.detect_fps;
        let mut confidence = obj.identity.confidence;
        if !settled && at_edge(obj.bbox, cfg) {
            confidence *= 0.5;
        }
        Some(Self {
            id: obj.id.clone(),
            name,
            confidence,
            bbox: obj.bbox,
            seen: obj.frame_time,
            face_time: obj.identity.face_time,
            trail: full_trail(obj),
            memory: if settled {
                cfg.identity_memory
            } else {
                cfg.identity_memory.min(MOVING_MEMORY)
            },
        })
    }

    fn confidence_at(&self, now: f64) -> f64 {
        let gap = (now - self.seen).max(0.0);
        if gap > self.memory {
            return 0.0;
        }
        self.confidence * (1.0 - 0.5 * gap / self.memory)
    }
}

fn at_edge(b: BoxI, cfg: &CameraStateConfig) -> bool {
    let (mx, my) = (cfg.width / 50, cfg.height / 50);
    b[0] <= mx || b[1] <= my || b[2] >= cfg.width - mx
}

fn full_trail(obj: &TrackedObjectState) -> Vec<PathPoint> {
    let mut trail = obj.identity.trail.clone();
    trail.extend_from_slice(&obj.path_data);
    let excess = trail.len().saturating_sub(MAX_TRAIL);
    trail.drain(..excess);
    trail
}

/// 1 for the same place, 0 from one and a quarter box diagonals away.
fn proximity(a: BoxI, b: BoxI) -> f64 {
    let diagonal = |b: BoxI| ((b[2] - b[0]) as f64).hypot((b[3] - b[1]) as f64);
    let size = (diagonal(a) + diagonal(b)) / 2.0;
    if size <= 0.0 {
        return 0.0;
    }
    let dx = (a[0] + a[2] - b[0] - b[2]) as f64 / 2.0;
    let centers = (a[1] + a[3] - b[1] - b[3]) as f64 / 2.0;
    let feet = (a[3] - b[3]) as f64;
    let distance = dx.hypot(centers).min(dx.hypot(feet)) / size;
    (1.25 - distance).clamp(0.0, 1.0)
}

/// An object whose name changed without a new face: its id, and the name and
/// confidence it has now.
pub type NameChange = (String, Option<(String, f64)>);

#[derive(Debug, Default)]
pub struct IdentityMemory {
    lost: Vec<LastSeen>,
}

impl IdentityMemory {
    pub fn clear(&mut self) {
        self.lost.clear();
    }

    /// Call when a track ends, or when its face is read after that.
    pub fn remember(
        &mut self,
        id: &str,
        objects: &BTreeMap<String, TrackedObjectState>,
        cfg: &CameraStateConfig,
    ) {
        if cfg.identity_memory <= 0.0 {
            return;
        }
        let Some(last) = objects.get(id).and_then(|obj| LastSeen::of(obj, cfg)) else {
            return;
        };
        let still_here = objects.values().any(|o| {
            o.id != id && o.end_time.is_none() && o.identity.known_as() == Some(&last.name)
        });
        if !still_here {
            self.lost.retain(|l| l.name != last.name);
            self.lost.push(last);
        }
    }

    pub fn carry(
        &mut self,
        objects: &mut BTreeMap<String, TrackedObjectState>,
        cfg: &CameraStateConfig,
        now: f64,
    ) -> Vec<NameChange> {
        if cfg.identity_memory <= 0.0 {
            self.lost.clear();
            return Vec::new();
        }

        let mut changes = drop_duplicates(objects, now);

        let present: HashSet<String> = objects
            .values()
            .filter(|o| o.end_time.is_none() && o.frame_time == now)
            .filter_map(|o| o.identity.known_as().map(str::to_string))
            .collect();
        self.lost
            .retain(|l| now - l.seen <= l.memory && !present.contains(&l.name));

        let mut targets: Vec<(String, BoxI)> = Vec::new();
        for obj in objects.values_mut() {
            if obj.label != "person" || obj.false_positive || obj.end_time.is_some() {
                continue;
            }
            let confirmed = *obj.identity.confirmed_at.get_or_insert(now);
            if obj.sub_label.is_none() && obj.frame_time == now && now - confirmed <= CARRY_WINDOW {
                targets.push((obj.id.clone(), obj.bbox));
            }
        }
        if targets.is_empty() {
            return changes;
        }

        // The tracker keeps a lost person for a few seconds, and by then the
        // track that replaces it has already started.
        let known: Vec<LastSeen> = objects
            .values()
            .filter(|o| o.end_time.is_none() && o.frame_time < now)
            .filter_map(|o| LastSeen::of(o, cfg))
            .filter(|l| !present.contains(&l.name))
            .chain(self.lost.iter().cloned())
            .collect();

        let mut near = vec![vec![0.0; known.len()]; targets.len()];
        for (row, (_, bbox)) in near.iter_mut().zip(&targets) {
            for (cell, last) in row.iter_mut().zip(&known) {
                *cell = proximity(*bbox, last.bbox) * last.confidence_at(now);
            }
        }
        let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
        for t in 0..targets.len() {
            for k in 0..known.len() {
                let score = near[t][k];
                if score <= 0.0 {
                    continue;
                }
                let rivals: f64 = near[t]
                    .iter()
                    .zip(&known)
                    .filter(|(_, l)| l.name != known[k].name)
                    .map(|(s, _)| s)
                    .sum();
                let others: f64 = (0..targets.len())
                    .filter(|&o| o != t)
                    .map(|o| near[o][k])
                    .sum();
                let share = (score / (score + rivals)) * (score / (score + others));
                pairs.push((score * share, t, k));
            }
        }
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0));

        let mut guesses: HashMap<usize, Vec<Candidate>> = HashMap::new();
        let mut taken: HashSet<String> = HashSet::new();
        let mut named: HashSet<usize> = HashSet::new();
        for (score, t, k) in pairs {
            let last = &known[k];
            if score < MIN_CANDIDATE || taken.contains(&last.name) || named.contains(&t) {
                continue;
            }
            if score < MIN_CARRY {
                let list = guesses.entry(t).or_default();
                if !list.iter().any(|c| c.name == last.name) {
                    list.push(Candidate {
                        name: last.name.clone(),
                        likelihood: score,
                    });
                }
                continue;
            }
            taken.insert(last.name.clone());
            named.insert(t);
            let id = &targets[t].0;
            let obj = objects.get_mut(id).unwrap();
            obj.identity.name = Some((last.name.clone(), IdentitySource::Memory));
            obj.identity.confidence = score;
            obj.identity.face_time = last.face_time;
            obj.identity.trail = last.trail.clone();
            obj.identity.unpublished = true;
            obj.sub_label = Some((last.name.clone(), Some(score)));
            changes.push((id.clone(), Some((last.name.clone(), score))));
        }
        self.lost.retain(|l| !taken.contains(&l.name));

        for (t, list) in guesses {
            let identity = &mut objects.get_mut(&targets[t].0).unwrap().identity;
            if !named.contains(&t) && identity.face_time.is_none() {
                identity.candidates = list;
            }
        }
        changes
    }

    pub fn to_json(&self, cfg: &CameraStateConfig, now: f64) -> Vec<Value> {
        self.lost
            .iter()
            .filter(|l| l.confidence_at(now) > 0.0)
            .map(|l| {
                json!({
                    "id": l.id,
                    "name": l.name,
                    "confidence": l.confidence_at(now),
                    "box": relative_box(l.bbox, cfg),
                    "last_seen": l.seen,
                    "last_face_time": l.face_time,
                    "path": l.trail,
                })
            })
            .collect()
    }
}

/// Nobody is in two places: a remembered name yields to the person who has it
/// from their face, or who had it first.
fn drop_duplicates(
    objects: &mut BTreeMap<String, TrackedObjectState>,
    now: f64,
) -> Vec<NameChange> {
    let holders: Vec<(String, String, IdentitySource, f64)> = objects
        .values()
        .filter(|o| o.end_time.is_none() && o.frame_time == now)
        .filter_map(|o| {
            let (name, source) = o.identity.name.clone()?;
            Some((o.id.clone(), name, source, o.start_time))
        })
        .collect();
    let mut changes = Vec::new();
    for obj in objects.values_mut().filter(|o| o.end_time.is_none()) {
        let Some((name, IdentitySource::Memory)) = &obj.identity.name else {
            continue;
        };
        let beaten = holders.iter().any(|(id, held, source, start)| {
            *id != obj.id
                && held == name
                && (*source == IdentitySource::Face || *start < obj.start_time)
        });
        if beaten {
            obj.sub_label = None;
            obj.identity.forget();
            changes.push((obj.id.clone(), None));
        }
    }
    changes
}

/// Returns true when the faces contradict a remembered name and it was removed.
pub fn apply_face(obj: &mut TrackedObjectState, reading: FaceReading) -> bool {
    let identity = &mut obj.identity;
    identity.face_time = Some(reading.time);
    if let Some(name) = reading.name {
        if identity.known_as().is_some_and(|known| known != name) {
            identity.trail.clear();
        }
        let known = Some((name.clone(), IdentitySource::Face));
        identity.unpublished |= identity.name != known;
        identity.name = known;
        identity.confidence = reading.score;
        identity.candidates = reading.candidates;
        obj.sub_label = Some((name, Some(reading.score)));
        return false;
    }

    let contradicted = match &identity.name {
        Some((name, IdentitySource::Memory)) if reading.faces >= CONTRADICTING_FACES => {
            let own = reading
                .candidates
                .iter()
                .find(|c| &c.name == name)
                .map_or(0.0, |c| c.likelihood);
            own < MIN_CANDIDATE
                || reading
                    .candidates
                    .iter()
                    .any(|c| c.likelihood >= 0.5 && c.likelihood > own + 0.2)
        }
        _ => false,
    };
    identity.candidates = reading.candidates;
    if contradicted {
        identity.forget();
        obj.sub_label = None;
    }
    contradicted
}

pub fn person_json(obj: &TrackedObjectState, cfg: &CameraStateConfig) -> Value {
    let identity = &obj.identity;
    let source = match (identity.source(), &obj.sub_label) {
        (Some(source), _) => Some(source.as_str()),
        (None, Some(_)) => Some("label"),
        (None, None) => None,
    };
    let confidence = match (identity.source(), &obj.sub_label) {
        (Some(_), _) => Some(identity.confidence),
        (None, Some((_, score))) => *score,
        (None, None) => None,
    };
    json!({
        "id": obj.id,
        "name": obj.sub_label.as_ref().map(|(name, _)| name),
        "confidence": confidence,
        "source": source,
        "candidates": identity.candidates,
        "box": relative_box(obj.bbox, cfg),
        "stationary": !obj.active,
        "start_time": obj.start_time,
        "last_face_time": identity.face_time,
        "zones": obj.current_zones,
        "path": full_trail(obj),
    })
}

fn relative_box(b: BoxI, cfg: &CameraStateConfig) -> [f64; 4] {
    let (w, h) = (cfg.width.max(1) as f64, cfg.height.max(1) as f64);
    [
        b[0] as f64 / w,
        b[1] as f64 / h,
        b[2] as f64 / w,
        b[3] as f64 / h,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::camera_state::{CameraState, CameraStateOutputs};
    use crate::state::tracked_object::DetectionInput;

    const BED: BoxI = [300, 250, 460, 350];
    const NEXT_TO_BED: BoxI = [330, 150, 410, 350];
    const DOOR: BoxI = [560, 60, 620, 260];

    struct Room {
        state: CameraState,
        now: f64,
    }

    impl Room {
        fn new() -> Self {
            let config: CameraStateConfig = serde_json::from_value(json!({
                "detect_fps": 5.0,
                "width": 640,
                "height": 480,
                "identity_memory": 1800.0,
            }))
            .unwrap();
            Self {
                state: CameraState::new("room".to_string(), config),
                now: 1000.0,
            }
        }

        fn frame(&mut self, people: &[(&str, BoxI, i64)]) -> CameraStateOutputs {
            self.now += 0.2;
            let now = self.now;
            self.frame_seen(people.iter().map(|&(id, b, still)| (id, b, still, now)))
        }

        fn frame_seen<'a>(
            &mut self,
            people: impl Iterator<Item = (&'a str, BoxI, i64, f64)>,
        ) -> CameraStateOutputs {
            let detections = people
                .map(|(id, bbox, still, seen)| DetectionInput {
                    id: id.to_string(),
                    label: "person".to_string(),
                    score: 0.9,
                    bbox,
                    area: (bbox[2] - bbox[0]) * (bbox[3] - bbox[1]),
                    ratio: 1.0,
                    region: [0, 0, 640, 480],
                    frame_time: seen,
                    centroid: [(bbox[0] + bbox[2]) / 2, (bbox[1] + bbox[3]) / 2],
                    estimate: bbox,
                    estimate_velocity: [0.0; 4],
                    start_time: 1000.0,
                    motionless_count: still,
                    position_changes: 1,
                    score_history: vec![0.9],
                    attributes: Vec::new(),
                })
                .collect();
            self.state
                .update(
                    "f",
                    self.now,
                    Some(&[80; 640 * 480 * 3 / 2]),
                    detections,
                    Vec::new(),
                    Vec::new(),
                    Some(self.now),
                    false,
                )
                .unwrap()
        }

        fn recognized(&mut self, id: &str, name: &str) {
            let reading = FaceReading {
                name: Some(name.to_string()),
                score: 0.95,
                candidates: Vec::new(),
                faces: 1,
                time: self.now,
            };
            self.state.read_face(id, reading);
        }

        fn name(&self, id: &str) -> Option<(&str, IdentitySource)> {
            let (name, source) = self.state.tracked_objects[id].identity.name.as_ref()?;
            Some((name, *source))
        }

        fn settle_in_bed(&mut self, id: &str, name: &str) {
            for _ in 0..3 {
                self.frame(&[(id, BED, 20)]);
            }
            self.recognized(id, name);
            self.frame(&[(id, BED, 20)]);
        }
    }

    #[test]
    fn a_name_comes_back_with_the_person_in_bed() {
        let mut room = Room::new();
        room.settle_in_bed("a", "Alex");
        room.frame(&[]);
        room.now += 600.0;
        room.frame(&[("b", BED, 0)]);
        let out = room.frame(&[("b", BED, 0)]);

        assert_eq!(room.name("b"), Some(("Alex", IdentitySource::Memory)));
        assert_eq!(out.name_changes.len(), 1);
        let obj = &room.state.tracked_objects["b"];
        assert_eq!(obj.sub_label.as_ref().unwrap().0, "Alex");
        assert!((0.6..0.95).contains(&obj.identity.confidence));
        assert!(!obj.identity.trail.is_empty());
        let published = room.frame(&[("b", BED, 0)]).event_updates;
        assert_eq!(published[0].obj_json["sub_label_source"], "memory");
    }

    #[test]
    fn a_new_track_takes_over_before_the_old_one_ends() {
        let mut room = Room::new();
        for _ in 0..3 {
            room.frame(&[("a", NEXT_TO_BED, 0)]);
        }
        room.recognized("a", "Alex");
        let seen = room.now;
        for _ in 0..3 {
            room.now += 0.2;
            let now = room.now;
            room.frame_seen([("a", NEXT_TO_BED, 0, seen), ("b", BED, 0, now)].into_iter());
        }
        assert_eq!(room.name("b"), Some(("Alex", IdentitySource::Memory)));

        room.frame(&[("b", BED, 0)]);
        assert!(room.state.people().2.is_empty());
        assert_eq!(room.name("b"), Some(("Alex", IdentitySource::Memory)));
    }

    #[test]
    fn a_stranger_elsewhere_or_after_someone_walked_out_stays_unnamed() {
        let mut room = Room::new();
        room.settle_in_bed("a", "Alex");
        room.frame(&[]);
        room.frame(&[("b", DOOR, 0)]);
        room.frame(&[("b", DOOR, 0)]);
        assert_eq!(room.name("b"), None);

        let mut room = Room::new();
        for _ in 0..3 {
            room.frame(&[("a", DOOR, 0)]);
        }
        room.recognized("a", "Alex");
        room.frame(&[]);
        room.now += 120.0;
        room.frame(&[("b", DOOR, 0)]);
        room.frame(&[("b", DOOR, 0)]);
        assert_eq!(room.name("b"), None);
    }

    #[test]
    fn someone_already_in_the_room_does_not_take_the_name() {
        let mut room = Room::new();
        room.settle_in_bed("a", "Alex");
        for _ in 0..20 {
            room.frame(&[("a", BED, 20), ("b", DOOR, 0)]);
        }
        room.frame(&[("b", DOOR, 0)]);
        for _ in 0..3 {
            room.frame(&[("b", BED, 0)]);
        }
        assert_eq!(room.name("b"), None);
    }

    #[test]
    fn a_face_overrules_a_remembered_name() {
        let mut room = Room::new();
        room.settle_in_bed("a", "Alex");
        room.frame(&[]);
        for _ in 0..3 {
            room.frame(&[("b", BED, 0)]);
        }
        room.recognized("b", "Sam");
        assert_eq!(room.name("b"), Some(("Sam", IdentitySource::Face)));

        let mut room = Room::new();
        room.settle_in_bed("a", "Alex");
        room.frame(&[]);
        for _ in 0..3 {
            room.frame(&[("b", BED, 0)]);
        }
        for _ in 0..3 {
            room.frame(&[("b", BED, 0), ("c", DOOR, 0)]);
        }
        room.recognized("c", "Alex");
        let out = room.frame(&[("b", BED, 0), ("c", DOOR, 0)]);
        assert_eq!(room.name("b"), None);
        assert_eq!(out.name_changes, vec![("b".to_string(), None)]);
    }

    #[test]
    fn faces_that_look_like_someone_else_remove_a_remembered_name() {
        let mut room = Room::new();
        room.settle_in_bed("a", "Alex");
        room.frame(&[]);
        for _ in 0..3 {
            room.frame(&[("b", BED, 0)]);
        }
        let reading = |own: f64, other: f64| FaceReading {
            candidates: vec![
                Candidate {
                    name: "Alex".to_string(),
                    likelihood: own,
                },
                Candidate {
                    name: "Sam".to_string(),
                    likelihood: other,
                },
            ],
            faces: 3,
            ..Default::default()
        };
        assert!(!room.state.read_face("b", reading(0.4, 0.3)));
        assert!(room.state.read_face("b", reading(0.3, 0.6)));
        assert_eq!(room.name("b"), None);
    }

    #[test]
    fn two_people_who_could_be_the_same_person_are_only_guesses() {
        let mut room = Room::new();
        room.settle_in_bed("a", "Alex");
        room.frame(&[]);
        for _ in 0..3 {
            room.frame(&[("b", BED, 0), ("c", BED, 0)]);
        }
        assert_eq!(room.name("b"), None);
        assert_eq!(room.name("c"), None);
        let guess = &room.state.tracked_objects["b"].identity.candidates[0];
        assert_eq!(guess.name, "Alex");
        assert!(guess.likelihood < MIN_CARRY);
    }
}
