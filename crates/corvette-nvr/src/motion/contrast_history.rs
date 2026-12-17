use crate::motion::blur::{level_table, truncated};
use crate::motion::contrast::contrast_bounds;
use crate::motion::plane::{Image, Plane};

const LENGTH: usize = 50;

/// The last 50 pairs of contrast bounds that the contrast stretch averages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContrastHistory {
    pairs: Vec<(u8, u8)>,
}

impl Default for ContrastHistory {
    fn default() -> Self {
        let mut pairs = Vec::with_capacity(LENGTH + 1);
        pairs.resize(LENGTH, (0, 255));
        Self { pairs }
    }
}

impl ContrastHistory {
    /// Returns the stretched picture, the unchanged picture when the bounds are equal, and `None` exactly when `contrast_bounds` does.
    pub fn normalise(&mut self, src: Plane<'_>) -> Option<Image> {
        let (min, max) = contrast_bounds(src)?;
        if min >= max {
            return Image::new(src.data().to_vec(), src.shape());
        }
        self.pairs.push((min, max));
        if self.pairs.len() > LENGTH {
            self.pairs.remove(0);
        }
        let (min_total, max_total) =
            self.pairs
                .iter()
                .fold((0_u32, 0_u32), |(min_total, max_total), &(low, high)| {
                    (
                        min_total.saturating_add(u32::from(low)),
                        max_total.saturating_add(u32::from(high)),
                    )
                });
        let divisor = f64::from(u8::try_from(LENGTH).unwrap_or(u8::MAX));
        let avg_min = f64::from(min_total) / divisor;
        let avg_max = f64::from(max_total) / divisor;
        let levels = level_table();
        let mut outputs = [0_u8; 256];
        for (output, pixel) in outputs.iter_mut().zip(0..=255_u8) {
            let x = f64::from(pixel);
            let clamped = if x < avg_min {
                avg_min
            } else if x > avg_max {
                avg_max
            } else {
                x
            };
            let shifted = clamped - avg_min;
            let spread = avg_max - avg_min;
            let scaled = shifted / spread;
            *output = truncated(&levels, scaled * 255.0);
        }
        let mut stretched = Image::zeroed(src.shape());
        for (out, &pixel) in stretched.data_mut().iter_mut().zip(src.data()) {
            if let Some(&mapped) = outputs.get(usize::from(pixel)) {
                *out = mapped;
            }
        }
        Some(stretched)
    }
}
