//! Detection-model support for the Corvette worker: input normalisation and a port of `OpenCV`'s non-maximum suppression.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::missing_asserts_for_indexing,
    clippy::let_underscore_must_use
)]

pub const WIDTH: usize = 640;
pub const HEIGHT: usize = 640;
pub const CHANNELS: usize = 3;
pub const RGB_BYTES: usize = WIDTH * HEIGHT * CHANNELS;
pub const TENSOR_ELEMENTS: usize = RGB_BYTES;
pub const SCALE: f32 = 255.0;

/// Row-major RGB bytes become three channel planes, each byte divided by `SCALE`.
#[must_use]
pub fn normalize(rgb: &[u8; RGB_BYTES]) -> Vec<f32> {
    let plane = HEIGHT * WIDTH;
    let mut tensor = vec![0.0; TENSOR_ELEMENTS];
    for (pixel, pixel_rgb) in rgb.chunks_exact(CHANNELS).enumerate() {
        for (channel, &byte) in pixel_rgb.iter().enumerate() {
            if let Some(slot) = tensor.get_mut(channel * plane + pixel) {
                *slot = f32::from(byte) / SCALE;
            }
        }
    }
    tensor
}
pub mod decode;
pub use decode::{Detection, decode};
pub mod nms;
pub use nms::{Candidate, Rect, nms_boxes, round_f64_to_f32};
