use crate::nms::{Candidate, Rect, nms_boxes};

pub const ANCHORS: usize = 8400;
pub const CLASSES: usize = 46;
pub const BOX_ROWS: usize = 4;
pub const ROWS: usize = BOX_ROWS + CLASSES;
pub const RAW_LEN: usize = ROWS * ANCHORS;
pub const MAX_DETECTIONS: usize = 20;
pub const DEFAULT_SCORE_THRESHOLD: f32 = 0.4;
pub const DEFAULT_NMS_THRESHOLD: f32 = 0.4;

const _: () = assert!(crate::WIDTH == 640 && crate::HEIGHT == 640);
const INPUT_PX: f32 = 640.0;

// `raw` is row-major at `raw[row * ANCHORS + anchor]`: rows 0 to 3 are centre x, centre y, width, height; rows 4 to 49 the class scores.
const ROW_CX: usize = 0;
const ROW_CY: usize = 1;
const ROW_W: usize = 2;
const ROW_H: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Detection {
    pub class_id: u32,
    pub score: f32,
    pub y_min: f32,
    pub x_min: f32,
    pub y_max: f32,
    pub x_max: f32,
}

fn corners(raw: &[f32; RAW_LEN], anchor: usize) -> Option<[f32; 4]> {
    let cx = raw.get(ROW_CX * ANCHORS + anchor).copied()?;
    let cy = raw.get(ROW_CY * ANCHORS + anchor).copied()?;
    let w = raw.get(ROW_W * ANCHORS + anchor).copied()?;
    let h = raw.get(ROW_H * ANCHORS + anchor).copied()?;
    Some([cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0])
}

/// Up to `MAX_DETECTIONS` rows, best score first, corners as fractions of the input.
#[must_use]
pub fn decode(raw: &[f32; RAW_LEN], score_threshold: f32, nms_threshold: f32) -> Vec<Detection> {
    let mut best = vec![f32::MIN; ANCHORS];
    let mut class_of = vec![0u32; ANCHORS];
    for (class, scores) in raw[BOX_ROWS * ANCHORS..].chunks_exact(ANCHORS).enumerate() {
        let class_id = u32::try_from(class).unwrap_or(u32::MAX);
        for ((&score, best_slot), class_slot) in scores.iter().zip(&mut best).zip(&mut class_of) {
            if best_slot.is_nan() {
                continue;
            }
            if score.is_nan() {
                *best_slot = f32::NAN;
            } else if score > *best_slot {
                *best_slot = score;
                *class_slot = class_id;
            }
        }
    }
    let anchors: Vec<(usize, f32, u32)> = best
        .into_iter()
        .zip(class_of)
        .enumerate()
        .filter(|(_, (score, _))| *score > score_threshold)
        .map(|(anchor, (score, class_id))| (anchor, score, class_id))
        .collect();
    // The suppression call receives the corners (x1, y1, x2, y2) in the x, y, width, height fields because Frigate does.
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut kept_by: Vec<(usize, u32)> = Vec::new();
    for &(anchor, score, class_id) in &anchors {
        if let Some([x1, y1, x2, y2]) = corners(raw, anchor) {
            candidates.push(Candidate {
                rect: Rect {
                    x: f64::from(x1),
                    y: f64::from(y1),
                    width: f64::from(x2),
                    height: f64::from(y2),
                },
                score,
            });
            kept_by.push((anchor, class_id));
        }
    }
    let kept = nms_boxes(&candidates, score_threshold, nms_threshold);
    kept.iter()
        .take(MAX_DETECTIONS)
        .filter_map(|&kept_index| {
            let score = candidates.get(kept_index)?.score;
            let (anchor, class_id) = *kept_by.get(kept_index)?;
            let [x1, y1, x2, y2] = corners(raw, anchor)?;
            Some(Detection {
                class_id,
                score,
                y_min: y1 / INPUT_PX,
                x_min: x1 / INPUT_PX,
                y_max: y2 / INPUT_PX,
                x_max: x2 / INPUT_PX,
            })
        })
        .collect()
}
