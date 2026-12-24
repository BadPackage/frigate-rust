use crate::track::image::{Image, Interpolation, resize};

pub const LPR_EMBEDDING_SIZE: usize = 256;

/// Letterbox a BGR image into a `[1, 3, 256, 256]` float32 NCHW tensor normalized to `[0, 1]`.
/// Returns `(tensor_nchw, x_offset, y_offset, scale_x, scale_y)`.
pub fn preprocess_yolov9(image: &Image) -> (Vec<f32>, f32, f32, f32, f32) {
    let size = LPR_EMBEDDING_SIZE;
    let short = |a: usize, b: usize| {
        (((a as f64 / b as f64 * size as f64) / 4.0).floor() as usize * 4).max(4)
    };
    let (width, height) = if image.width > image.height {
        (size, short(image.height, image.width))
    } else {
        (short(image.width, image.height), size)
    };
    let resized = resize(image, width, height, Interpolation::Linear);
    let (x_offset, y_offset) = ((size - width) / 2, (size - height) / 2);

    let plane = size * size;
    let mut tensor = vec![0.0f32; 3 * plane];
    for (i, px) in resized.data.as_chunks::<3>().0.iter().enumerate() {
        let at = (i / width + y_offset) * size + i % width + x_offset;
        for c in 0..3 {
            tensor[c * plane + at] = f32::from(px[c]) / 255.0;
        }
    }
    (
        tensor,
        x_offset as f32,
        y_offset as f32,
        image.width as f32 / width as f32,
        image.height as f32 / height as f32,
    )
}

/// Decode YOLOv9-256 predictions (`[N, 7]` where `pred[1..5]` is bbox and `pred[6]` is score).
/// Returns the highest-scoring box expanded by 5% and clipped to `(img_w, img_h)`.
#[allow(clippy::too_many_arguments)]
pub fn decode_yolov9(
    predictions: &[f32],
    img_w: usize,
    img_h: usize,
    x_offset: f32,
    y_offset: f32,
    scale_x: f32,
    scale_y: f32,
    threshold: f32,
) -> Option<[i32; 4]> {
    let mut top_score = -1.0f32;
    let mut top_box: Option<[f32; 4]> = None;

    for pred in predictions.as_chunks::<7>().0 {
        let score = pred[6];
        if score >= threshold && score > top_score {
            let x1 = (pred[1] - x_offset) * scale_x;
            let y1 = (pred[2] - y_offset) * scale_y;
            let x2 = (pred[3] - x_offset) * scale_x;
            let y2 = (pred[4] - y_offset) * scale_y;
            top_score = score;
            top_box = Some([x1, y1, x2, y2]);
        }
    }

    let b = top_box?;
    let ex = (b[2] - b[0]) * 0.05;
    let ey = (b[3] - b[1]) * 0.05;
    let x1 = (b[0] - ex).clamp(0.0, img_w as f32) as i32;
    let y1 = (b[1] - ey).clamp(0.0, img_h as f32) as i32;
    let x2 = (b[2] + ex).clamp(0.0, img_w as f32) as i32;
    let y2 = (b[3] + ey).clamp(0.0, img_h as f32) as i32;
    Some([x1, y1, x2, y2])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_yolov9_selects_best_and_expands() {
        let preds = [
            0.0, 10.0, 20.0, 110.0, 70.0, 0.0, 0.5, // below threshold
            0.0, 50.0, 50.0, 150.0, 100.0, 0.0, 0.9, // winner
        ];
        let b = decode_yolov9(&preds, 256, 256, 0.0, 0.0, 1.0, 1.0, 0.7).unwrap();
        assert_eq!(b, [45, 47, 155, 102]);
    }
}
