use std::path::Path;
use std::process::{Command, Stdio};

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, Rgb, RgbImage};

/// Part of an I420 (YUV420p) frame in RGB.
pub fn rgb_region(
    yuv: &[u8],
    frame_w: u32,
    frame_h: u32,
    crop: Option<(u32, u32, u32, u32)>,
) -> Option<RgbImage> {
    let y_plane_len = (frame_w as usize) * (frame_h as usize);
    let uv_plane_len = y_plane_len / 4;
    if yuv.len() < y_plane_len + 2 * uv_plane_len || frame_w < 2 || frame_h < 2 {
        return None;
    }

    let (x1, y1, x2, y2) = crop.unwrap_or((0, 0, frame_w, frame_h));
    let cw = x2.saturating_sub(x1).max(1);
    let ch = y2.saturating_sub(y1).max(1);

    let y_plane = &yuv[..y_plane_len];
    let u_plane = &yuv[y_plane_len..y_plane_len + uv_plane_len];
    let v_plane = &yuv[y_plane_len + uv_plane_len..y_plane_len + 2 * uv_plane_len];
    let half_w = (frame_w / 2) as usize;

    let mut rgb = RgbImage::new(cw, ch);
    for dy in 0..ch {
        let sy = (y1 + dy).min(frame_h - 1) as usize;
        let uv_row = (sy / 2) * half_w;
        let y_row = sy * frame_w as usize;
        for dx in 0..cw {
            let sx = (x1 + dx).min(frame_w - 1) as usize;
            let yv = y_plane[y_row + sx] as f32;
            let uv_idx = uv_row + (sx / 2);
            let u = u_plane[uv_idx] as f32 - 128.0;
            let v = v_plane[uv_idx] as f32 - 128.0;
            let r = (yv + 1.402 * v).clamp(0.0, 255.0) as u8;
            let g = (yv - 0.344_136 * u - 0.714_136 * v).clamp(0.0, 255.0) as u8;
            let b = (yv + 1.772 * u).clamp(0.0, 255.0) as u8;
            rgb.put_pixel(dx, dy, Rgb([r, g, b]));
        }
    }
    Some(rgb)
}

/// The square (left, top, right, bottom) around a box, moved into the frame.
pub fn square_around(
    [x1, y1, x2, y2]: [f64; 4],
    margin: f64,
    smallest: u32,
    (width, height): (u32, u32),
) -> (u32, u32, u32, u32) {
    let longest = (x2 - x1).max(y2 - y1) * margin;
    let size = (longest as u32).max(smallest);
    let range = |low: f64, high: f64, limit: u32| {
        let start = ((low + high - f64::from(size)) / 2.0).max(0.0) as u32;
        let start = start.min(limit.saturating_sub(size));
        (start, (start + size).min(limit))
    };
    let (left, right) = range(x1, x2, width);
    let (top, bottom) = range(y1, y2, height);
    (left, top, right, bottom)
}

pub fn jpeg(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(&image.to_rgb8())
        .ok()?;
    Some(out)
}

/// `quality` is libwebp's, turned into the encoder's for the same quantizer.
pub fn webp(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let q = f64::from(quality.min(100)) / 100.0;
    let linear = if q < 0.75 {
        q * 2.0 / 3.0
    } else {
        2.0 * q - 1.0
    };
    let mut params = image_webp::EncoderParams::default();
    params.use_lossy = true;
    params.lossy_quality = (linear.cbrt() * 100.0).round() as u8;
    let rgb = image.to_rgb8();
    let mut out = Vec::new();
    let mut encoder = image_webp::WebPEncoder::new(&mut out);
    encoder.set_params(params);
    encoder
        .encode(&rgb, rgb.width(), rgb.height(), image_webp::ColorType::Rgb8)
        .ok()?;
    Some(out)
}

/// `image` as JPEG, which it may be already.
pub fn to_jpeg(image: Vec<u8>) -> Option<Vec<u8>> {
    if image.starts_with(&[0xff, 0xd8]) {
        return Some(image);
    }
    jpeg(&image::load_from_memory(&image).ok()?, 95)
}

/// One frame of a video file, encoded with `codec`.
pub fn video_frame(
    ffmpeg: impl AsRef<Path>,
    video: &str,
    seconds: f64,
    height: Option<u32>,
    codec: &str,
) -> Option<Vec<u8>> {
    let mut command = Command::new(ffmpeg.as_ref());
    command.args(["-hide_banner", "-loglevel", "error", "-ss"]);
    command.args([&format!("{seconds:.3}"), "-i", video, "-frames:v", "1"]);
    if let Some(height) = height.filter(|h| *h > 0) {
        command.args(["-vf", &format!("scale=-1:min({height}\\,ih)")]);
    }
    command.args(["-c:v", codec, "-f", "image2pipe", "pipe:1"]);
    let output = command.stdin(Stdio::null()).output().ok()?;
    (output.status.success() && !output.stdout.is_empty()).then_some(output.stdout)
}
