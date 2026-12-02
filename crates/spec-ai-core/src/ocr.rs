use anyhow::{Context, Result, anyhow};
use ndarray::Array4;
use ort::{session::Session, value::TensorRef};
use serde::Deserialize;
use std::{
    cmp::Ordering,
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

const INPUT_SIZE: usize = 1024;
const DOWNSAMPLE: f32 = 4.0;
const DETECTION_THRESHOLD: f32 = 0.5;

static OCR: OnceLock<Mutex<NemotronOcr>> = OnceLock::new();

#[derive(Deserialize)]
struct ModelConfig {
    max_width: usize,
}

#[derive(Clone, Copy)]
struct Point {
    x: f32,
    y: f32,
}

type Quad = [Point; 4];

struct Detection {
    quad: Quad,
    confidence: f32,
}

struct NemotronOcr {
    detector: Session,
    recognizer: Session,
    charset: Vec<String>,
    config: ModelConfig,
}

impl NemotronOcr {
    fn load() -> Result<Self> {
        let model_dir = std::env::var_os("NEMOTRON_OCR_MODEL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/opt/nemotron-ocr"));
        ort::init().with_name("nemotron-ocr").commit()?;
        let detector = Session::builder()?
            .commit_from_file(model_dir.join("detector.onnx"))
            .context("Failed to load Nemotron detector.onnx")?;
        let recognizer = Session::builder()?
            .commit_from_file(model_dir.join("recognizer.onnx"))
            .context("Failed to load Nemotron recognizer.onnx")?;
        let charset = serde_json::from_str(
            &fs::read_to_string(model_dir.join("charset.txt"))
                .context("Failed to read Nemotron charset.txt")?,
        )?;
        let config = serde_json::from_str(
            &fs::read_to_string(model_dir.join("model_config.json"))
                .context("Failed to read Nemotron model_config.json")?,
        )?;
        Ok(Self {
            detector,
            recognizer,
            charset,
            config,
        })
    }

    fn extract(&mut self, path: &Path) -> Result<String> {
        let image = image::open(path)?.to_rgb8();
        let input = preprocess(&image);
        let outputs = self.detector.run(ort::inputs![
            "image" => TensorRef::from_array_view(&input)?
        ])?;
        let confidence = outputs["confidence"].try_extract_array::<f32>()?;
        let rboxes = outputs["rboxes"].try_extract_array::<f32>()?;
        let features = outputs["features"].try_extract_array::<f32>()?;
        let conf_shape = confidence.shape();
        if conf_shape.len() != 3 || rboxes.shape().len() != 4 || features.shape().len() != 4 {
            return Err(anyhow!("Unexpected Nemotron detector output shapes"));
        }
        let (height, width) = (conf_shape[1], conf_shape[2]);
        let channels = features.shape()[1];
        let mut detections = Vec::new();
        for y in 0..height {
            for x in 0..width {
                let score = sigmoid(confidence[[0, y, x]]);
                if score <= DETECTION_THRESHOLD {
                    continue;
                }
                let top = rboxes[[0, y, x, 0]];
                let right = rboxes[[0, y, x, 1]];
                let bottom = rboxes[[0, y, x, 2]];
                let left = rboxes[[0, y, x, 3]];
                let centerness = ((left.min(right) / left.max(right).max(1.0))
                    * (top.min(bottom) / top.max(bottom).max(1.0)))
                .sqrt();
                if score * centerness <= DETECTION_THRESHOLD
                    || !is_local_peak(&confidence, y, x, height, width)
                {
                    continue;
                }
                detections.push(Detection {
                    quad: rotated_box(x, y, top, right, bottom, left, rboxes[[0, y, x, 4]]),
                    confidence: score,
                });
            }
        }
        detections.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(Ordering::Equal)
        });
        let mut retained: Vec<Detection> = Vec::new();
        for candidate in detections {
            if retained
                .iter()
                .all(|other| intersection_over_union(&candidate.quad, &other.quad) < 0.5)
            {
                retained.push(candidate);
            }
            if retained.len() == 512 {
                break;
            }
        }
        if retained.is_empty() {
            return Ok(String::new());
        }
        retained.sort_by(|a, b| {
            let a_row = (center_y(&a.quad) / 20.0) as i32;
            let b_row = (center_y(&b.quad) / 20.0) as i32;
            a_row.cmp(&b_row).then_with(|| {
                center_x(&a.quad)
                    .partial_cmp(&center_x(&b.quad))
                    .unwrap_or(Ordering::Equal)
            })
        });

        let mut regions =
            Array4::<f32>::zeros((retained.len(), channels, 8, self.config.max_width));
        for (index, detection) in retained.iter().enumerate() {
            sample_region(
                &features,
                &detection.quad,
                self.config.max_width,
                &mut regions,
                index,
            );
        }
        let outputs = self.recognizer.run(ort::inputs![
            "region_features" => TensorRef::from_array_view(&regions)?
        ])?;
        let logits = outputs["logits"].try_extract_array::<f32>()?;
        let mut lines = Vec::new();
        for (index, detection) in retained.iter().enumerate() {
            let mut text = String::new();
            let mut log_probability = 0.0;
            let mut token_count = 0usize;
            for position in 0..self.config.max_width {
                let best = best_token(&logits, index, position);
                if best == 1 {
                    break;
                }
                if best == 0 {
                    continue;
                }
                let max = logits[[index, position, best]];
                let normalizer: f32 = (0..logits.shape()[2])
                    .map(|token| (logits[[index, position, token]] - max).exp())
                    .sum();
                log_probability += (1.0 / normalizer).max(1e-8).ln();
                token_count += 1;
                if best == 2 {
                    text.push('^');
                } else if let Some(character) = self.charset.get(best - 3) {
                    text.push_str(character);
                }
            }
            let text_confidence = (log_probability / token_count.max(1) as f32).exp();
            let combined = 2.0 * detection.confidence * text_confidence
                / (detection.confidence + text_confidence).max(f32::EPSILON);
            if !text.is_empty() && combined > 0.5 {
                lines.push(text);
            }
        }
        Ok(lines.join("\n"))
    }
}

pub fn extract_image(path: &Path) -> Result<String> {
    // A32/A45: local ONNX OCR latency, load cost, and yield.
    let started = std::time::Instant::now();
    if OCR.get().is_none() {
        let load_result = NemotronOcr::load();
        crate::agent::telemetry::record_ocr_load(if load_result.is_ok() {
            spec_ai_otel::Outcome::Success
        } else {
            spec_ai_otel::Outcome::Error
        });
        let engine = load_result?;
        let _ = OCR.set(Mutex::new(engine));
    }
    let result = OCR
        .get()
        .expect("OCR initialized")
        .lock()
        .map_err(|_| anyhow!("OCR lock poisoned"))?
        .extract(path);
    let outcome = if result.is_ok() {
        spec_ai_otel::Outcome::Success
    } else {
        spec_ai_otel::Outcome::Error
    };
    crate::agent::telemetry::record_ocr("image", started.elapsed().as_secs_f64() * 1000.0, outcome);
    result
}

fn preprocess(image: &image::RgbImage) -> Array4<f32> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let square = width.max(height);
    let mut result = Array4::ones((1, 3, INPUT_SIZE, INPUT_SIZE));
    for y in 0..INPUT_SIZE {
        let source_y = y as f32 * (square - 1) as f32 / (INPUT_SIZE - 1) as f32;
        for x in 0..INPUT_SIZE {
            let source_x = x as f32 * (square - 1) as f32 / (INPUT_SIZE - 1) as f32;
            if source_x >= width as f32 || source_y >= height as f32 {
                continue;
            }
            for channel in 0..3 {
                result[[0, channel, y, x]] =
                    bilinear_pixel(image, source_x, source_y, channel) / 255.0;
            }
        }
    }
    result
}

fn bilinear_pixel(image: &image::RgbImage, x: f32, y: f32, channel: usize) -> f32 {
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(image.width() - 1);
    let y1 = (y0 + 1).min(image.height() - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let top = image.get_pixel(x0, y0)[channel] as f32 * (1.0 - fx)
        + image.get_pixel(x1, y0)[channel] as f32 * fx;
    let bottom = image.get_pixel(x0, y1)[channel] as f32 * (1.0 - fx)
        + image.get_pixel(x1, y1)[channel] as f32 * fx;
    top * (1.0 - fy) + bottom * fy
}

fn sigmoid(value: f32) -> f32 {
    1.0 / (1.0 + (-value).exp())
}

fn is_local_peak(
    values: &ndarray::ArrayViewD<'_, f32>,
    y: usize,
    x: usize,
    height: usize,
    width: usize,
) -> bool {
    let value = values[[0, y, x]];
    (y.saturating_sub(1)..=(y + 1).min(height - 1)).all(|other_y| {
        (x.saturating_sub(1)..=(x + 1).min(width - 1))
            .all(|other_x| values[[0, other_y, other_x]] <= value)
    })
}

fn rotated_box(
    x: usize,
    y: usize,
    top: f32,
    right: f32,
    bottom: f32,
    left: f32,
    theta: f32,
) -> Quad {
    let px = DOWNSAMPLE * x as f32 + 2.0;
    let py = DOWNSAMPLE * y as f32 + 2.0;
    let (sin, cos) = theta.sin_cos();
    let vx = Point { x: cos, y: sin };
    let vy = Point { x: sin, y: -cos };
    let point = |horizontal: f32, vertical: f32| Point {
        x: px + vx.x * horizontal + vy.x * vertical,
        y: py + vx.y * horizontal + vy.y * vertical,
    };
    [
        point(-left, top),
        point(right, top),
        point(right, -bottom),
        point(-left, -bottom),
    ]
}

fn bounds(quad: &Quad) -> (f32, f32, f32, f32) {
    (
        quad.iter().map(|p| p.x).fold(f32::INFINITY, f32::min),
        quad.iter().map(|p| p.y).fold(f32::INFINITY, f32::min),
        quad.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max),
        quad.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max),
    )
}
fn intersection_over_union(a: &Quad, b: &Quad) -> f32 {
    let a = bounds(a);
    let b = bounds(b);
    let intersection =
        ((a.2.min(b.2) - a.0.max(b.0)).max(0.0)) * ((a.3.min(b.3) - a.1.max(b.1)).max(0.0));
    intersection
        / ((a.2 - a.0) * (a.3 - a.1) + (b.2 - b.0) * (b.3 - b.1) - intersection).max(f32::EPSILON)
}
fn center_x(quad: &Quad) -> f32 {
    quad.iter().map(|p| p.x).sum::<f32>() / 4.0
}
fn center_y(quad: &Quad) -> f32 {
    quad.iter().map(|p| p.y).sum::<f32>() / 4.0
}

fn sample_region(
    features: &ndarray::ArrayViewD<'_, f32>,
    quad: &Quad,
    output_width: usize,
    output: &mut Array4<f32>,
    index: usize,
) {
    let height = ((distance(quad[3], quad[0]) + distance(quad[2], quad[1])) / 2.0).max(2.0);
    let width = (distance(quad[1], quad[0]) * 8.0 / height)
        .ceil()
        .clamp(1.0, output_width as f32) as usize;
    let channels = features.shape()[1];
    for y in 0..8 {
        let row = (y as f32 + 0.5) / 8.0;
        for x in 0..width {
            let col = (x as f32 + 0.5) / width as f32;
            let px = quad[0].x
                + col * (quad[1].x - quad[0].x)
                + row * (quad[3].x - quad[0].x)
                + col * row * ((quad[2].x - quad[1].x) - (quad[3].x - quad[0].x));
            let py = quad[0].y
                + col * (quad[1].y - quad[0].y)
                + row * (quad[3].y - quad[0].y)
                + col * row * ((quad[2].y - quad[1].y) - (quad[3].y - quad[0].y));
            let sx =
                (px / INPUT_SIZE as f32 * 2.0 - 1.0 + 1.0) * (features.shape()[3] - 1) as f32 / 2.0;
            let sy =
                (py / INPUT_SIZE as f32 * 2.0 - 1.0 + 1.0) * (features.shape()[2] - 1) as f32 / 2.0;
            if sx < 0.0
                || sy < 0.0
                || sx > (features.shape()[3] - 1) as f32
                || sy > (features.shape()[2] - 1) as f32
            {
                continue;
            }
            let x0 = sx.floor() as usize;
            let y0 = sy.floor() as usize;
            let x1 = (x0 + 1).min(features.shape()[3] - 1);
            let y1 = (y0 + 1).min(features.shape()[2] - 1);
            let fx = sx - x0 as f32;
            let fy = sy - y0 as f32;
            for channel in 0..channels {
                let top = features[[0, channel, y0, x0]] * (1.0 - fx)
                    + features[[0, channel, y0, x1]] * fx;
                let bottom = features[[0, channel, y1, x0]] * (1.0 - fx)
                    + features[[0, channel, y1, x1]] * fx;
                output[[index, channel, y, x]] = top * (1.0 - fy) + bottom * fy;
            }
        }
    }
}
fn distance(a: Point, b: Point) -> f32 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

fn best_token(logits: &ndarray::ArrayViewD<'_, f32>, index: usize, position: usize) -> usize {
    let mut best = 0usize;
    for token in 1..logits.shape()[2] {
        if logits[[index, position, token]] > logits[[index, position, best]] {
            best = token;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires exported Nemotron models and NEMOTRON_OCR_TEST_IMAGE"]
    fn extracts_reference_image() {
        let image = std::env::var("NEMOTRON_OCR_TEST_IMAGE").expect("NEMOTRON_OCR_TEST_IMAGE");
        let text = extract_image(Path::new(&image)).unwrap();
        assert!(text.starts_with("Trunch\nParish\nCouncil"), "{text}");
        assert!(text.contains("BANK\nRECONCILIATION"), "{text}");
        assert!(text.contains("f14,389.43"), "{text}");
    }
}
