use crate::motion::blur::{combine_rows, combine_within_rows};
use crate::motion::plane::{Image, Plane};

/// Returns the picture grown by one pixel in all eight directions: each byte is the maximum of the 3x3 window centred on it, counting only the pixels inside the picture.
#[must_use]
pub fn dilate_3x3(src: Plane<'_>) -> Image {
    let shape = src.shape();
    let max_of_three = |centre: u8, before: u8, after: u8| centre.max(before).max(after);
    let mut rows = Image::zeroed(shape);
    combine_within_rows(src.data(), rows.data_mut(), shape.width(), max_of_three);
    let mut grown = Image::zeroed(shape);
    combine_rows(rows.data(), grown.data_mut(), shape.width(), max_of_three);
    grown
}
