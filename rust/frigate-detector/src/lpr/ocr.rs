//! PaddleOCR DBNet detection post-processing, perspective warp, grayscale
//! enhancement (bilateral + sharpen + CLAHE), and CTC greedy decoding.
//!
//! Images are BGR, which is what the models were always given.

use std::path::Path;

use crate::track::image::{Image, Interpolation, resize};

pub type Quad = [[f32; 2]; 4];

const REC_INPUT_H: usize = 48;
const REC_DEFAULT_W: usize = 320;
const TEXT_THRESHOLD: f32 = 0.6;
const MIN_TEXT_SIZE: f32 = 8.0;
const UNCLIP_RATIO: f32 = 1.5;
const DET_MEAN: [f32; 3] = [123.675, 116.28, 103.53];
const DET_INV_STD: [f32; 3] = [1.0 / 58.395, 1.0 / 57.12, 1.0 / 57.375];

/// CTC greedy decoder for PaddleOCR recognition output (`[T, C]` probabilities).
pub struct CtcDecoder {
    chars: Vec<String>,
}

impl CtcDecoder {
    pub fn from_file(path: Option<&Path>) -> Self {
        let mut chars = vec!["blank".to_string()];
        let loaded = path
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|content| {
                content
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            });

        if let Some(dict) = loaded
            && !dict.is_empty()
        {
            chars.extend(dict);
            chars.push(" ".to_string());
        } else {
            for ch in [
                "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", ":", ";", "<", "=", ">", "?",
                "@", "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O",
                "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z", "[", "\\", "]", "^", "_",
                "`", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o",
                "p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z", "{", "|", "}", "~", "!",
                "\"", "#", "$", "%", "&", "'", "(", ")", "*", "+", ",", "-", ".", "/", " ", " ",
            ] {
                chars.push(ch.to_string());
            }
        }
        Self { chars }
    }

    /// Decode a single sequence `[steps, num_classes]` into `(text, per_char_confidences)`.
    pub fn decode_one(
        &self,
        probs: &[f32],
        steps: usize,
        num_classes: usize,
    ) -> (String, Vec<f64>) {
        let mut text = String::new();
        let mut confs = Vec::new();
        let mut prev_idx = 0usize;

        for t in 0..steps {
            let row = &probs[t * num_classes..(t + 1) * num_classes];
            let mut best_idx = 0usize;
            let mut best_val = f32::NEG_INFINITY;
            for (c, &p) in row.iter().enumerate() {
                if p > best_val {
                    best_val = p;
                    best_idx = c;
                }
            }
            if best_idx != 0 && (t == 0 || best_idx != prev_idx) {
                if let Some(ch) = self.chars.get(best_idx) {
                    text.push_str(ch);
                }
                confs.push(f64::from(best_val).clamp(0.0, 1.0));
            }
            prev_idx = best_idx;
        }

        (text, confs)
    }
}

/// Resize an image for DBNet detection: longest side <= `max_size`, dims rounded to multiples of 32.
pub fn preprocess_detection_image(image: &Image, max_size: usize) -> (Vec<f32>, usize, usize) {
    let mut padded;
    let src = if image.width + image.height < 64 {
        padded = Image::new(image.width.max(32), image.height.max(32), 3);
        let stride = padded.width * 3;
        for y in 0..image.height {
            padded.data[y * stride..y * stride + image.width * 3].copy_from_slice(image.row(y));
        }
        &padded
    } else {
        image
    };

    let ratio = (max_size as f64 / src.width.max(src.height) as f64).min(1.0);
    let side = |v: usize| {
        let tiles = ((v as f64 * ratio).floor() / 32.0).round_ties_even() as usize;
        (tiles * 32).max(32)
    };
    let (rw, rh) = (side(src.width), side(src.height));
    let resized = resize(src, rw, rh, Interpolation::Linear);
    let plane = rw * rh;
    let mut out = vec![0.0f32; 3 * plane];
    for (i, px) in resized.data.as_chunks::<3>().0.iter().enumerate() {
        for c in 0..3 {
            out[c * plane + i] = (px[c] as f32 - DET_MEAN[c]) * DET_INV_STD[c];
        }
    }
    (out, rh, rw)
}

/// Extract text quadrilaterals from DBNet probability map `[map_h, map_w]` and map
/// them back to original image dimensions `(dest_w, dest_h)`.
pub fn boxes_from_bitmap(
    prob_map: &[f32],
    map_h: usize,
    map_w: usize,
    dest_w: usize,
    dest_h: usize,
) -> Vec<Quad> {
    let mut visited = vec![false; map_h * map_w];
    let mut boxes = Vec::new();
    let mut stack = Vec::new();

    for start in 0..map_h * map_w {
        if visited[start] || prob_map[start] <= TEXT_THRESHOLD {
            continue;
        }
        let mut pixels = Vec::new();
        visited[start] = true;
        stack.push((start % map_w, start / map_w));
        while let Some((x, y)) = stack.pop() {
            pixels.push((x, y));
            for ny in y.saturating_sub(1)..(y + 2).min(map_h) {
                for nx in x.saturating_sub(1)..(x + 2).min(map_w) {
                    let i = ny * map_w + nx;
                    if !visited[i] && prob_map[i] > TEXT_THRESHOLD {
                        visited[i] = true;
                        stack.push((nx, ny));
                    }
                }
            }
        }

        let points: Vec<[f32; 2]> = pixels.iter().map(|&(x, y)| [x as f32, y as f32]).collect();
        let (rect, side) = min_area_rect(&convex_hull(&points));
        if side < MIN_TEXT_SIZE || filled_score(prob_map, map_w, &pixels) < TEXT_THRESHOLD {
            continue;
        }
        let (expanded, side) = min_area_rect(&convex_hull(&expand_rect(&rect)));
        if side < MIN_TEXT_SIZE + 2.0 {
            continue;
        }

        let quad = expanded.map(|[x, y]| {
            [
                (x / map_w as f32 * dest_w as f32)
                    .round_ties_even()
                    .clamp(0.0, dest_w as f32),
                (y / map_h as f32 * dest_h as f32)
                    .round_ties_even()
                    .clamp(0.0, dest_h as f32),
            ]
        });
        let inside = quad
            .iter()
            .all(|p| p[0] < dest_w as f32 && p[1] < dest_h as f32);
        if inside && dist(quad[0], quad[1]) > 3.0 && dist(quad[0], quad[3]) > 3.0 {
            boxes.push(clockwise_order(quad));
        }
    }
    boxes
}

/// Mean probability inside a blob's outline, holes included.
fn filled_score(prob_map: &[f32], map_w: usize, pixels: &[(usize, usize)]) -> f32 {
    let x0 = pixels.iter().map(|p| p.0).min().unwrap_or(0);
    let y0 = pixels.iter().map(|p| p.1).min().unwrap_or(0);
    let w = pixels.iter().map(|p| p.0).max().unwrap_or(0) - x0 + 3;
    let h = pixels.iter().map(|p| p.1).max().unwrap_or(0) - y0 + 3;
    let mut blob = vec![false; w * h];
    for (x, y) in pixels {
        blob[(y - y0 + 1) * w + x - x0 + 1] = true;
    }
    let mut outside = vec![false; w * h];
    let mut stack = vec![0usize];
    outside[0] = true;
    while let Some(i) = stack.pop() {
        let (x, y) = (i % w, i / w);
        for (ok, n) in [
            (x > 0, i.wrapping_sub(1)),
            (x + 1 < w, i + 1),
            (y > 0, i.wrapping_sub(w)),
            (y + 1 < h, i + w),
        ] {
            if ok && !blob[n] && !outside[n] {
                outside[n] = true;
                stack.push(n);
            }
        }
    }
    let (mut sum, mut count) = (0.0f64, 0usize);
    for (i, _) in outside.iter().enumerate().filter(|(_, out)| !**out) {
        let (x, y) = (i % w + x0 - 1, i / w + y0 - 1);
        sum += prob_map[y * map_w + x] as f64;
        count += 1;
    }
    (sum / count.max(1) as f64) as f32
}

fn dist(a: [f32; 2], b: [f32; 2]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// Andrew's monotone chain convex hull.
fn convex_hull(points: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let mut pts = points.to_vec();
    pts.sort_by(|a, b| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    pts.dedup();
    if pts.len() <= 2 {
        return pts;
    }

    let cross = |o: [f32; 2], a: [f32; 2], b: [f32; 2]| -> f32 {
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };

    let mut lower = Vec::new();
    for &p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }

    let mut upper = Vec::new();
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }

    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Minimum-area bounding rectangle of a convex hull, returning `(corners, min_side)`.
fn min_area_rect(hull: &[[f32; 2]]) -> (Quad, f32) {
    if hull.is_empty() {
        return ([[0.0; 2]; 4], 0.0);
    }
    if hull.len() < 3 {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for p in hull {
            min_x = min_x.min(p[0]);
            max_x = max_x.max(p[0]);
            min_y = min_y.min(p[1]);
            max_y = max_y.max(p[1]);
        }
        let q = [
            [min_x, min_y],
            [max_x, min_y],
            [max_x, max_y],
            [min_x, max_y],
        ];
        return (q, (max_x - min_x).min(max_y - min_y));
    }

    let mut best_area = f32::INFINITY;
    let mut best_quad = [[0.0; 2]; 4];
    let mut best_min_side = 0.0f32;

    for i in 0..hull.len() {
        let p0 = hull[i];
        let p1 = hull[(i + 1) % hull.len()];
        let dx = p1[0] - p0[0];
        let dy = p1[1] - p0[1];
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-6 {
            continue;
        }
        let ux = dx / len;
        let uy = dy / len;
        let vx = -uy;
        let vy = ux;

        let mut min_u = f32::INFINITY;
        let mut max_u = f32::NEG_INFINITY;
        let mut min_v = f32::INFINITY;
        let mut max_v = f32::NEG_INFINITY;

        for p in hull {
            let u = p[0] * ux + p[1] * uy;
            let v = p[0] * vx + p[1] * vy;
            min_u = min_u.min(u);
            max_u = max_u.max(u);
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }

        let w = max_u - min_u;
        let h = max_v - min_v;
        let area = w * h;
        if area < best_area {
            best_area = area;
            best_min_side = w.min(h);
            best_quad = [
                [min_u * ux + min_v * vx, min_u * uy + min_v * vy],
                [max_u * ux + min_v * vx, max_u * uy + min_v * vy],
                [max_u * ux + max_v * vx, max_u * uy + max_v * vy],
                [min_u * ux + max_v * vx, min_u * uy + max_v * vy],
            ];
        }
    }

    (clockwise_order(best_quad), best_min_side)
}

/// Moves each side of a rectangle out by `area * UNCLIP_RATIO / perimeter`.
fn expand_rect(rect: &Quad) -> Quad {
    let (w, h) = (dist(rect[0], rect[1]), dist(rect[0], rect[3]));
    if w <= 0.0 || h <= 0.0 {
        return *rect;
    }
    let offset = w * h * UNCLIP_RATIO / (2.0 * (w + h));
    let u = [
        (rect[1][0] - rect[0][0]) / w * offset,
        (rect[1][1] - rect[0][1]) / w * offset,
    ];
    let v = [
        (rect[3][0] - rect[0][0]) / h * offset,
        (rect[3][1] - rect[0][1]) / h * offset,
    ];
    let signs = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)];
    std::array::from_fn(|i| {
        let (a, b) = signs[i];
        [
            rect[i][0] + a * u[0] + b * v[0],
            rect[i][1] + a * u[1] + b * v[1],
        ]
    })
}

/// Order 4 points as `[top-left, top-right, bottom-right, bottom-left]`.
pub fn clockwise_order(mut pts: Quad) -> Quad {
    pts.sort_by(|a, b| a[0].total_cmp(&b[0]));
    if pts[0][1] > pts[1][1] {
        pts.swap(0, 1);
    }
    if pts[2][1] > pts[3][1] {
        pts.swap(2, 3);
    }
    [pts[0], pts[2], pts[3], pts[1]]
}

/// Top to bottom, and left to right within 5 pixels of height.
pub fn sort_boxes(boxes: &mut [Quad]) {
    boxes.sort_by(|a, b| {
        a[0][1]
            .total_cmp(&b[0][1])
            .then_with(|| a[0][0].total_cmp(&b[0][0]))
    });
    for i in 1..boxes.len() {
        for j in (0..i).rev() {
            if (boxes[j + 1][0][1] - boxes[j][0][1]).abs() < 5.0
                && boxes[j + 1][0][0] < boxes[j][0][0]
            {
                boxes.swap(j, j + 1);
            } else {
                break;
            }
        }
    }
}

/// Merge boxes on the same text line separated by a small horizontal gap.
pub fn merge_nearby_boxes(mut boxes: Vec<Quad>) -> Vec<Quad> {
    let left = boxes
        .iter()
        .flatten()
        .map(|p| p[0])
        .fold(f32::INFINITY, f32::min);
    let right = boxes.iter().flatten().map(|p| p[0]).fold(0.0, f32::max);
    let plate_width = right - left;
    boxes.sort_by(|a, b| a[0][0].total_cmp(&b[0][0]));

    let mut merged: Vec<Quad> = Vec::new();
    for next in boxes {
        if let Some(current) = merged.last_mut() {
            let (cx1, cy1, cx2, cy2) = quad_bounds(current);
            let (nx1, ny1, nx2, ny2) = quad_bounds(&next);
            let gap = nx1 - cx2;
            if gap >= plate_width * -0.2 && gap <= plate_width * 0.1 && cy1.max(ny1) <= cy2.min(ny2)
            {
                let (x1, y1) = (cx1.min(nx1), cy1.min(ny1));
                let (x2, y2) = (cx2.max(nx2), cy2.max(ny2));
                *current = [[x1, y1], [x2, y1], [x2, y2], [x1, y2]];
                continue;
            }
        }
        merged.push(next);
    }
    merged
}

/// Boxes of similar height that follow each other down the plate, as indices.
pub fn group_boxes(boxes: &[Quad]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, quad) in boxes.iter().enumerate() {
        let (_, y1, _, y2) = quad_bounds(quad);
        if let Some(group) = groups.last_mut() {
            let (_, py1, _, py2) = quad_bounds(&boxes[group[group.len() - 1]]);
            let (height, prev) = (y2 - y1, py2 - py1);
            if y1 <= py2 + 0.1 * prev && height.min(prev) / height.max(prev) >= 0.75 {
                group.push(i);
                continue;
            }
        }
        groups.push(vec![i]);
    }
    for group in &mut groups {
        group.sort_by(|a, b| {
            quad_bounds(&boxes[*a])
                .1
                .total_cmp(&quad_bounds(&boxes[*b]).1)
        });
    }
    groups
}

fn quad_bounds(q: &Quad) -> (f32, f32, f32, f32) {
    let min_x = q.iter().map(|p| p[0]).fold(f32::INFINITY, f32::min);
    let min_y = q.iter().map(|p| p[1]).fold(f32::INFINITY, f32::min);
    let max_x = q.iter().map(|p| p[0]).fold(f32::NEG_INFINITY, f32::max);
    let max_y = q.iter().map(|p| p[1]).fold(f32::NEG_INFINITY, f32::max);
    (min_x, min_y, max_x, max_y)
}

/// Perspective-warp the quadrilateral out of `image` into an upright rectangular crop,
/// rotating 90 degrees clockwise if `height / width >= 1.5`.
pub fn crop_license_plate(image: &Image, points: &Quad) -> Option<Image> {
    let crop_w = dist(points[0], points[1]).max(dist(points[2], points[3])) as usize;
    let crop_h = dist(points[0], points[3]).max(dist(points[1], points[2])) as usize;
    if crop_w < 2 || crop_h < 2 {
        return None;
    }

    let dst = [
        [0.0f64, 0.0],
        [crop_w as f64, 0.0],
        [crop_w as f64, crop_h as f64],
        [0.0, crop_h as f64],
    ];
    let src = [
        [points[0][0] as f64, points[0][1] as f64],
        [points[1][0] as f64, points[1][1] as f64],
        [points[2][0] as f64, points[2][1] as f64],
        [points[3][0] as f64, points[3][1] as f64],
    ];
    // Solve inverse homography: dst -> src
    let h_inv = compute_homography(&dst, &src)?;

    let mut out = Image::new(crop_w, crop_h, 3);
    for (i, px) in out.data.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        let (x, y) = ((i % crop_w) as f64, (i / crop_w) as f64);
        let denom = h_inv[6] * x + h_inv[7] * y + 1.0;
        let sx = (h_inv[0] * x + h_inv[1] * y + h_inv[2]) / denom;
        let sy = (h_inv[3] * x + h_inv[4] * y + h_inv[5]) / denom;
        *px = sample_bicubic(image, sx, sy);
    }

    if crop_h as f64 / crop_w as f64 >= 1.5 {
        Some(rotate_clockwise(&out))
    } else {
        Some(out)
    }
}

fn rotate_clockwise(src: &Image) -> Image {
    let mut out = Image::new(src.height, src.width, 3);
    for y in 0..src.height {
        for (x, px) in src.row(y).as_chunks::<3>().0.iter().enumerate() {
            let at = (x * out.width + src.height - 1 - y) * 3;
            out.data[at..at + 3].copy_from_slice(px);
        }
    }
    out
}

fn cubic_weights(t: f64) -> [f64; 4] {
    const A: f64 = -0.75;
    let near = |d: f64| ((A + 2.0) * d - (A + 3.0)) * d * d + 1.0;
    let far = |d: f64| ((A * d - 5.0 * A) * d + 8.0 * A) * d - 4.0 * A;
    [far(t + 1.0), near(t), near(1.0 - t), far(2.0 - t)]
}

fn sample_bicubic(img: &Image, sx: f64, sy: f64) -> [u8; 3] {
    let (wx, wy) = (
        cubic_weights(sx - sx.floor()),
        cubic_weights(sy - sy.floor()),
    );
    let mut sum = [0.0f64; 3];
    for (j, wy) in wy.iter().enumerate() {
        let y = (sy.floor() as i64 + j as i64 - 1).clamp(0, img.height as i64 - 1) as usize;
        let row = img.row(y);
        for (i, wx) in wx.iter().enumerate() {
            let x = (sx.floor() as i64 + i as i64 - 1).clamp(0, img.width as i64 - 1) as usize;
            for c in 0..3 {
                sum[c] += wx * wy * row[x * 3 + c] as f64;
            }
        }
    }
    sum.map(|v| v.round().clamp(0.0, 255.0) as u8)
}

fn compute_homography(src: &[[f64; 2]; 4], dst: &[[f64; 2]; 4]) -> Option<[f64; 8]> {
    let mut a = [[0.0f64; 9]; 8];
    for i in 0..4 {
        let [x, y] = src[i];
        let [u, v] = dst[i];
        a[2 * i] = [x, y, 1.0, 0.0, 0.0, 0.0, -u * x, -u * y, u];
        a[2 * i + 1] = [0.0, 0.0, 0.0, x, y, 1.0, -v * x, -v * y, v];
    }

    // Gaussian elimination with partial pivoting
    for col in 0..8 {
        let mut pivot = col;
        let mut max_val = a[col][col].abs();
        for (row, item) in a.iter().enumerate().skip(col + 1) {
            if item[col].abs() > max_val {
                max_val = item[col].abs();
                pivot = row;
            }
        }
        if max_val < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        let div = a[col][col];
        for v in &mut a[col][col..9] {
            *v /= div;
        }
        for row in 0..8 {
            if row == col {
                continue;
            }
            let factor = a[row][col];
            for k in col..9 {
                a[row][k] -= factor * a[col][k];
            }
        }
    }

    let mut h = [0.0f64; 8];
    for i in 0..8 {
        h[i] = a[i][8];
    }
    Some(h)
}

/// Preprocess a batch of cropped plate images for PaddleOCR recognition (`[N, 3, 48, W]`).
pub fn preprocess_recognition_batch(crops: &[Image], enhancement: u32) -> (Vec<f32>, usize, usize) {
    let max_ratio = crops
        .iter()
        .map(|c| c.width as f64 / c.height.max(1) as f64)
        .fold(REC_DEFAULT_W as f64 / REC_INPUT_H as f64, f64::max);
    let input_w = (REC_INPUT_H as f64 * max_ratio) as usize;
    let mut batch = Vec::with_capacity(crops.len() * 3 * REC_INPUT_H * input_w);

    for crop in crops {
        let gray = enhance(crop, enhancement);
        let aspect = crop.width as f64 / crop.height.max(1) as f64;
        let width = ((REC_INPUT_H as f64 * aspect).ceil() as usize).clamp(1, input_w);
        let resized = resize(&gray, width, REC_INPUT_H, Interpolation::Linear);
        let normalized = |v: f64| ((v / 255.0 - 0.5) / 0.5) as f32;
        let total: u64 = resized.data.iter().map(|&v| u64::from(v)).sum();
        let mean = normalized(total as f64 / resized.data.len() as f64);
        for _ in 0..3 {
            for y in 0..REC_INPUT_H {
                batch.extend(resized.row(y).iter().map(|&v| normalized(f64::from(v))));
                batch.extend(std::iter::repeat_n(mean, input_w - width));
            }
        }
    }
    (batch, REC_INPUT_H, input_w)
}

fn enhance(crop: &Image, level: u32) -> Image {
    // the grayscale weights are RGB's, applied to BGR as they always were
    let gray: Vec<u8> = crop
        .data
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| {
            ((9798 * u32::from(p[0])
                + 19235 * u32::from(p[1])
                + 3735 * u32::from(p[2])
                + (1 << 14))
                >> 15) as u8
        })
        .collect();
    let mut gray = Image::gray(crop.width, crop.height, gray);
    if level > 3 {
        gray = sharpen(&bilateral_filter(
            &gray,
            5 + level as i64,
            10.0 * f64::from(level),
        ));
    }
    if level > 0 {
        gray = clahe(&gray, if level > 5 { 2.0 } else { 1.5 });
    }
    gray
}

/// Mirrors an out of range coordinate without repeating the edge pixel.
fn reflect(mut v: i64, len: usize) -> usize {
    let last = len as i64 - 1;
    if last == 0 {
        return 0;
    }
    while v < 0 || v > last {
        v = if v < 0 { -v } else { 2 * last - v };
    }
    v as usize
}

fn bilateral_filter(src: &Image, diameter: i64, sigma: f64) -> Image {
    let radius = (diameter / 2).max(1);
    let coefficient = -0.5 / (sigma * sigma);
    let kernel: Vec<(i64, i64, f64)> = (-radius..=radius)
        .flat_map(|dy| (-radius..=radius).map(move |dx| (dx, dy)))
        .filter(|(dx, dy)| dx * dx + dy * dy <= radius * radius)
        .map(|(dx, dy)| (dx, dy, ((dx * dx + dy * dy) as f64 * coefficient).exp()))
        .collect();
    let range: Vec<f64> = (0..256)
        .map(|d| (f64::from(d * d) * coefficient).exp())
        .collect();
    let mut out = src.clone();
    for y in 0..src.height {
        for x in 0..src.width {
            let center = src.at(x, y);
            let (mut sum, mut weights) = (0.0, 0.0);
            for (dx, dy, spatial) in &kernel {
                let value = src.at(
                    reflect(x as i64 + dx, src.width),
                    reflect(y as i64 + dy, src.height),
                );
                let weight = spatial * range[value.abs_diff(center) as usize];
                sum += weight * f64::from(value);
                weights += weight;
            }
            out.data[y * src.width + x] = (sum / weights).round() as u8;
        }
    }
    out
}

fn sharpen(src: &Image) -> Image {
    let mut out = src.clone();
    for y in 0..src.height {
        for x in 0..src.width {
            let mut sum = 10 * i32::from(src.at(x, y));
            for dy in -1..=1 {
                for dx in -1..=1 {
                    sum -= i32::from(src.at(
                        reflect(x as i64 + dx, src.width),
                        reflect(y as i64 + dy, src.height),
                    ));
                }
            }
            out.data[y * src.width + x] = sum.clamp(0, 255) as u8;
        }
    }
    out
}

/// OpenCV's contrast limited adaptive histogram equalization on 8x4 tiles.
fn clahe(src: &Image, clip: f64) -> Image {
    const TILES_X: usize = 8;
    const TILES_Y: usize = 4;
    let exact = src.width.is_multiple_of(TILES_X) && src.height.is_multiple_of(TILES_Y);
    let (tile_w, tile_h) = if exact {
        (src.width / TILES_X, src.height / TILES_Y)
    } else {
        (src.width / TILES_X + 1, src.height / TILES_Y + 1)
    };
    let area = tile_w * tile_h;
    let limit = ((clip * area as f64 / 256.0) as usize).max(1);

    let mut tables = Vec::with_capacity(TILES_X * TILES_Y);
    for tile in 0..TILES_X * TILES_Y {
        let (x0, y0) = (tile % TILES_X * tile_w, tile / TILES_X * tile_h);
        let mut histogram = [0usize; 256];
        for y in y0..y0 + tile_h {
            for x in x0..x0 + tile_w {
                let value = src.at(reflect(x as i64, src.width), reflect(y as i64, src.height));
                histogram[value as usize] += 1;
            }
        }
        let clipped: usize = histogram.iter().map(|n| n.saturating_sub(limit)).sum();
        for n in &mut histogram {
            *n = (*n).min(limit) + clipped / 256;
        }
        let residual = clipped % 256;
        if let Some(step) = 256usize.checked_div(residual) {
            for n in histogram.iter_mut().step_by(step).take(residual) {
                *n += 1;
            }
        }
        let mut sum = 0;
        tables.push(histogram.map(|n| {
            sum += n;
            (sum as f32 * (255.0 / area as f32))
                .round_ties_even()
                .min(255.0)
        }));
    }

    let neighbors = |v: usize, tile: usize, tiles: usize| {
        let at = v as f32 / tile as f32 - 0.5;
        let first = at.floor();
        let clamp = |t: f32| t.clamp(0.0, tiles as f32 - 1.0) as usize;
        (clamp(first), clamp(first + 1.0), at - first)
    };
    let mut out = src.clone();
    for y in 0..src.height {
        let (ty1, ty2, ya) = neighbors(y, tile_h, TILES_Y);
        for x in 0..src.width {
            let (tx1, tx2, xa) = neighbors(x, tile_w, TILES_X);
            let value = src.at(x, y) as usize;
            let at = |tx: usize, ty: usize| tables[ty * TILES_X + tx][value];
            let top = at(tx1, ty1) * (1.0 - xa) + at(tx2, ty1) * xa;
            let bottom = at(tx1, ty2) * (1.0 - xa) + at(tx2, ty2) * xa;
            out.data[y * src.width + x] = (top * (1.0 - ya) + bottom * ya)
                .round_ties_even()
                .clamp(0.0, 255.0) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctc_decoder_collapses_repeats_and_blanks() {
        let dec = CtcDecoder::from_file(None);
        // indices: 18='A', 19='B', 0=blank
        let num_classes = dec.chars.len();
        let steps = 5;
        let mut probs = vec![0.0f32; steps * num_classes];
        let seq = [18, 18, 0, 18, 19];
        for (t, &idx) in seq.iter().enumerate() {
            probs[t * num_classes + idx] = 0.9;
        }
        let (text, confs) = dec.decode_one(&probs, steps, num_classes);
        assert_eq!(text, "AAB");
        assert_eq!(confs.len(), 3);
    }
}
