use base64::Engine as _;
use serde_json::Value;

use super::matcher::{PlateObservation, cluster_representative, jaro_winkler_similarity};
use super::ocr::{
    Quad, boxes_from_bitmap, crop_license_plate, merge_nearby_boxes, preprocess_recognition_batch,
    sort_boxes,
};
use crate::track::image::Image;

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../tests/fixtures/lpr.json")).unwrap()
}

fn bytes(v: &Value) -> (usize, usize, Vec<u8>) {
    let data = base64::engine::general_purpose::STANDARD
        .decode(v["data"].as_str().unwrap())
        .unwrap();
    let side = |key: &str| v[key].as_u64().unwrap() as usize;
    (side("width"), side("height"), data)
}

fn quads(v: &Value) -> Vec<Quad> {
    serde_json::from_value(v.clone()).unwrap()
}

fn assert_close(ours: &[u8], theirs: &[u8], mean_limit: f64, what: &str) {
    assert_eq!(ours.len(), theirs.len(), "{what}");
    let total: u64 = ours
        .iter()
        .zip(theirs)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    let mean = total as f64 / ours.len() as f64;
    assert!(mean <= mean_limit, "{what} differs by {mean:.3} on average");
}

#[test]
fn text_boxes_match_python() {
    let fixture = fixture();
    let (w, h, prob) = bytes(&fixture["probabilities"]);
    let prob: Vec<f32> = prob.iter().map(|v| f32::from(*v) / 255.0).collect();
    let dest = |i: usize| fixture["dest"][i].as_u64().unwrap() as usize;
    let found = boxes_from_bitmap(&prob, h, w, dest(0), dest(1));
    let near = |ours: &[Quad], theirs: &[Quad]| {
        assert_eq!(ours.len(), theirs.len(), "{ours:?} {theirs:?}");
        for (a, b) in ours.iter().flatten().zip(theirs.iter().flatten()) {
            assert!(
                (a[0] - b[0]).abs() <= 1.0 && (a[1] - b[1]).abs() <= 1.0,
                "{ours:?} {theirs:?}"
            );
        }
    };
    let by_left = |mut boxes: Vec<Quad>| {
        boxes.sort_by(|a, b| a[0][0].total_cmp(&b[0][0]));
        boxes
    };
    near(&by_left(found.clone()), &by_left(quads(&fixture["boxes"])));
    let mut ordered = merge_nearby_boxes(found);
    sort_boxes(&mut ordered);
    near(&ordered, &quads(&fixture["ordered"]));
}

#[test]
fn plate_images_match_python() {
    let fixture = fixture();
    let (w, h, data) = bytes(&fixture["plate"]);
    let plate = Image::from_data(w, h, 3, data);
    let quad: Quad = serde_json::from_value(fixture["quad"].clone()).unwrap();
    let cropped = crop_license_plate(&plate, &quad).unwrap();
    let (cw, ch, expected) = bytes(&fixture["cropped"]);
    assert_eq!((cropped.width, cropped.height), (cw, ch));
    assert_close(&cropped.data, &expected, 0.6, "crop");

    for (level, expected) in fixture["recognition"].as_object().unwrap() {
        let (tensor, height, width) =
            preprocess_recognition_batch(std::slice::from_ref(&plate), level.parse().unwrap());
        assert_eq!((width, height), (320, 48));
        let ours: Vec<u8> = tensor[..width * height]
            .iter()
            .map(|v| ((v * 0.5 + 0.5) * 255.0).round_ties_even() as u8)
            .collect();
        assert_close(
            &ours,
            &bytes(expected).2,
            0.6,
            &format!("enhancement {level}"),
        );
    }
}

#[test]
fn clusters_match_python() {
    let fixture = fixture();
    for case in fixture["clusters"].as_array().unwrap() {
        let variants: Vec<(String, f64)> =
            serde_json::from_value(case["variants"].clone()).unwrap();
        let plates: Vec<PlateObservation> = variants
            .into_iter()
            .map(|(plate, score)| PlateObservation { plate, score })
            .collect();
        let rep = cluster_representative(&plates, 0.85).unwrap();
        assert_eq!(rep.plate, case["rep"].as_str().unwrap());
        assert_eq!(rep.score, case["conf"].as_f64().unwrap());
    }
    for case in fixture["similarity"].as_array().unwrap() {
        let ours =
            jaro_winkler_similarity(case[0].as_str().unwrap(), case[1].as_str().unwrap(), 0.1);
        assert!((ours - case[2].as_f64().unwrap()).abs() < 1e-9, "{case}");
    }
}
