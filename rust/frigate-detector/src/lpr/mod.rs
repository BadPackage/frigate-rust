pub mod detect;
pub mod matcher;
pub mod ocr;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::embeddings::downloader::{
    ensure_model_files, lpr_detector_urls, paddleocr_det_urls, paddleocr_rec_urls,
};
use crate::enrichment::{ModelRunner, NativeInput};
use crate::track::image::Image;

use self::detect::{LPR_EMBEDDING_SIZE, decode_yolov9, preprocess_yolov9};
use self::matcher::apply_replace_rules;
use self::ocr::{
    CtcDecoder, boxes_from_bitmap, crop_license_plate, group_boxes, merge_nearby_boxes,
    preprocess_detection_image, preprocess_recognition_batch, sort_boxes,
};

struct LoadedLprModels {
    yolov9_id: u64,
    det_id: u64,
    rec_id: u64,
    decoder: CtcDecoder,
    devices: Vec<(String, String, String)>,
}

pub struct LprEngine {
    runner: Arc<dyn ModelRunner>,
    model_cache_dir: PathBuf,
    model_size: String,
    device: String,
    models: Mutex<Option<LoadedLprModels>>,
}

impl LprEngine {
    pub fn new(
        runner: Arc<dyn ModelRunner>,
        model_cache_dir: PathBuf,
        model_size: String,
        device: String,
    ) -> Self {
        Self {
            runner,
            model_cache_dir,
            model_size,
            device,
            models: Mutex::new(None),
        }
    }

    pub fn ensure_loaded(&self) -> Result<Vec<(String, String, String)>, String> {
        let mut guard = self.models.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = guard.as_ref() {
            return Ok(m.devices.clone());
        }

        let yolo_dir = self.model_cache_dir.join("yolov9_license_plate");
        let (yolo_file, yolo_urls) = lpr_detector_urls();
        ensure_model_files("yolov9_license_plate", &yolo_dir, &yolo_urls, None)?;

        let ocr_dir = self.model_cache_dir.join("paddleocr-onnx");
        let (det_file, det_urls) = paddleocr_det_urls(&self.model_size);
        ensure_model_files("paddleocr-onnx", &ocr_dir, &det_urls, None)?;
        let (rec_file, rec_urls) = paddleocr_rec_urls();
        ensure_model_files("paddleocr-onnx", &ocr_dir, &rec_urls, None)?;

        let yolo_path = yolo_dir.join(&yolo_file);
        let det_path = ocr_dir.join(&det_file);
        let rec_path = ocr_dir.join(&rec_file);
        let keys_path = ocr_dir.join("ppocr_keys_v1.txt");

        let yolo = self.runner.load_model(
            yolo_path.clone(),
            self.device.clone(),
            "yolov9_license_plate".to_string(),
        )?;
        let det = self.runner.load_model(
            det_path.clone(),
            self.device.clone(),
            "paddleocr".to_string(),
        )?;
        let rec = self.runner.load_model(
            rec_path.clone(),
            self.device.clone(),
            "paddleocr".to_string(),
        )?;

        let devices = vec![
            (
                yolo_path.to_string_lossy().into_owned(),
                "yolov9_license_plate".to_string(),
                yolo.device,
            ),
            (
                det_path.to_string_lossy().into_owned(),
                "paddleocr".to_string(),
                det.device,
            ),
            (
                rec_path.to_string_lossy().into_owned(),
                "paddleocr".to_string(),
                rec.device,
            ),
        ];

        *guard = Some(LoadedLprModels {
            yolov9_id: yolo.model_id,
            det_id: det.model_id,
            rec_id: rec.model_id,
            decoder: CtcDecoder::from_file(Some(&keys_path)),
            devices: devices.clone(),
        });
        Ok(devices)
    }

    /// Run YOLOv9-256 to locate a license plate inside `image`.
    pub fn detect_plate_box(
        &self,
        image: &Image,
        threshold: f32,
    ) -> Result<Option<[i32; 4]>, String> {
        self.ensure_loaded()?;
        let model_id = {
            let guard = self.models.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().unwrap().yolov9_id
        };

        let (tensor, x_off, y_off, sx, sy) = preprocess_yolov9(image);
        let inputs = vec![NativeInput::F32 {
            name: "images".to_string(),
            shape: vec![1, 3, LPR_EMBEDDING_SIZE, LPR_EMBEDDING_SIZE],
            data: tensor,
        }];

        let outputs = self.runner.run_native(model_id, inputs)?;
        let Some(first) = outputs.first() else {
            return Ok(None);
        };
        Ok(decode_yolov9(
            &first.data,
            image.width,
            image.height,
            x_off,
            y_off,
            sx,
            sy,
            threshold,
        ))
    }

    /// Reads the text on a plate, leaving out any whose average confidence is
    /// below `options.threshold`, and returns it with that confidence.
    pub fn recognize_plate_crop(
        &self,
        plate: &Image,
        options: &OcrOptions,
    ) -> Result<Option<(String, f64)>, String> {
        self.ensure_loaded()?;
        let (det_id, rec_id) = {
            let guard = self.models.lock().unwrap_or_else(|e| e.into_inner());
            let m = guard.as_ref().unwrap();
            (m.det_id, m.rec_id)
        };

        let (data, rh, rw) = preprocess_detection_image(plate, 960);
        let inputs = vec![NativeInput::F32 {
            name: "x".to_string(),
            shape: vec![1, 3, rh, rw],
            data,
        }];
        let outputs = self.runner.run_native(det_id, inputs)?;
        let Some(probabilities) = outputs.first() else {
            return Ok(None);
        };
        let map_h = probabilities.shape.get(2).copied().unwrap_or(rh);
        let map_w = probabilities.shape.get(3).copied().unwrap_or(rw);
        if probabilities.data.len() < map_h * map_w {
            return Err("the text detector returned an incomplete map".to_string());
        }
        let found = boxes_from_bitmap(&probabilities.data, map_h, map_w, plate.width, plate.height);
        let mut boxes = merge_nearby_boxes(found);
        sort_boxes(&mut boxes);

        let mut plates: Vec<(usize, String, f64)> = Vec::new();
        for (group_index, group) in group_boxes(&boxes).iter().enumerate() {
            let crops: Vec<Image> = group
                .iter()
                .filter_map(|i| crop_license_plate(plate, &boxes[*i]))
                .collect();
            if crops.is_empty() {
                continue;
            }
            if let Some(dir) = options.save_dir {
                save_crops(dir, group_index, &crops);
            }
            let readings = self.read_text(rec_id, &crops, options.enhancement)?;
            let average = |c: &[f64]| c.iter().sum::<f64>() / c.len().max(1) as f64;
            let good: Vec<(&Image, &(String, Vec<f64>))> = crops
                .iter()
                .zip(&readings)
                .filter(|(_, (_, c))| average(c) >= options.threshold)
                .collect();
            if good.is_empty() {
                continue;
            }
            let texts: Vec<&str> = good.iter().map(|(_, (text, _))| text.as_str()).collect();
            let confidences: Vec<f64> = good.iter().flat_map(|(_, (_, c))| c.clone()).collect();
            plates.push((
                good.iter().map(|(crop, _)| crop.width * crop.height).sum(),
                apply_replace_rules(&texts.join(" "), options.replace_rules),
                average(&confidences),
            ));
        }

        plates.sort_by(|a, b| {
            (b.0, b.1.chars().count())
                .cmp(&(a.0, a.1.chars().count()))
                .then_with(|| b.2.total_cmp(&a.2))
        });
        Ok(plates
            .into_iter()
            .next()
            .map(|(_, text, score)| (text, score))
            .filter(|(_, score)| *score >= options.threshold))
    }

    fn read_text(
        &self,
        model_id: u64,
        crops: &[Image],
        enhancement: u32,
    ) -> Result<Vec<(String, Vec<f64>)>, String> {
        let (data, height, width) = preprocess_recognition_batch(crops, enhancement);
        let inputs = vec![NativeInput::F32 {
            name: "x".to_string(),
            shape: vec![crops.len(), 3, height, width],
            data,
        }];
        let outputs = self.runner.run_native(model_id, inputs)?;
        let Some(output) = outputs.first() else {
            return Ok(Vec::new());
        };
        let (Some(&steps), Some(&classes)) = (output.shape.get(1), output.shape.get(2)) else {
            return Ok(Vec::new());
        };
        if steps * classes == 0 {
            return Ok(Vec::new());
        }
        let guard = self.models.lock().unwrap_or_else(|e| e.into_inner());
        let decoder = &guard.as_ref().unwrap().decoder;
        Ok(output
            .data
            .chunks_exact(steps * classes)
            .map(|probs| decoder.decode_one(probs, steps, classes))
            .collect())
    }
}

pub struct OcrOptions<'a> {
    pub enhancement: u32,
    pub threshold: f64,
    pub replace_rules: &'a [(String, String)],
    pub save_dir: Option<&'a Path>,
}

pub fn swap_red_blue(image: &mut Image) {
    for px in image.data.as_chunks_mut::<3>().0 {
        px.swap(0, 2);
    }
}

fn save_crops(dir: &Path, group: usize, crops: &[Image]) {
    let time = (crate::embeddings::store::now_unix_secs() * 1000.0) as u64;
    if let Err(e) = std::fs::create_dir_all(dir) {
        crate::warning!("Can't create {}: {e}", dir.display());
        return;
    }
    for (i, crop) in crops.iter().enumerate() {
        let mut rgb = crop.clone();
        swap_red_blue(&mut rgb);
        let path = dir.join(format!("{time}_{}_{}.jpg", group + 1, i + 1));
        let (w, h) = (rgb.width as u32, rgb.height as u32);
        if let Some(rgb) = image::RgbImage::from_raw(w, h, rgb.data)
            && let Err(e) = rgb.save(&path)
        {
            crate::warning!("Can't save {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests;
