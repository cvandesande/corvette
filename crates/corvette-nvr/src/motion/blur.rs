use crate::motion::plane::{Image, Plane};

/// Weight of the two neighbours of the centre pixel in the reference 3-tap blur kernel.
pub const GAUSSIAN_OUTER_WEIGHT: f64 = 0.274_068_619_061_197;

/// Weight of the centre pixel in the reference 3-tap blur kernel, one normalisation with the outer weight.
pub const GAUSSIAN_CENTRE_WEIGHT: f64 = 0.451_862_761_877_606_05;

/// Blurs with the reference 3-tap kernel at sigma 1 and radius 1: a vertical pass then a horizontal pass, each stored in 8 bits before the next reads it.
#[must_use]
pub fn gaussian_blur(src: Plane<'_>) -> Image {
    let shape = src.shape();
    let levels = level_table();
    let kernel = |centre: u8, before: u8, after: u8| -> u8 {
        let centre_term = f64::from(centre) * GAUSSIAN_CENTRE_WEIGHT;
        let neighbour_term = (f64::from(before) + f64::from(after)) * GAUSSIAN_OUTER_WEIGHT;
        truncated(&levels, centre_term + neighbour_term)
    };
    let mut first = Image::zeroed(shape);
    combine_rows(src.data(), first.data_mut(), shape.width(), kernel);
    let mut blurred = Image::zeroed(shape);
    combine_within_rows(first.data(), blurred.data_mut(), shape.width(), kernel);
    blurred
}

#[inline]
pub(crate) fn combine_rows(
    src: &[u8],
    dst: &mut [u8],
    row_len: usize,
    combine: impl Fn(u8, u8, u8) -> u8 + Copy,
) {
    let rows = src.chunks_exact(row_len);
    let last = rows.len().saturating_sub(1);
    let before = rows.clone().take(1).chain(rows.clone().take(last));
    let centre = rows.clone();
    let after = rows.clone().skip(1).chain(rows.clone().skip(last));
    for (((prev_row, centre_row), next_row), out_row) in before
        .zip(centre)
        .zip(after)
        .zip(dst.chunks_exact_mut(row_len))
    {
        fold_triples(
            prev_row.iter(),
            centre_row.iter(),
            next_row.iter(),
            out_row.iter_mut(),
            combine,
        );
    }
}

#[inline]
pub(crate) fn combine_within_rows(
    src: &[u8],
    dst: &mut [u8],
    row_len: usize,
    combine: impl Fn(u8, u8, u8) -> u8 + Copy,
) {
    for (row, out) in src.chunks_exact(row_len).zip(dst.chunks_exact_mut(row_len)) {
        let last = row.len().saturating_sub(1);
        fold_triples(
            row.iter().take(1).chain(row.iter().take(last)),
            row.iter(),
            row.iter().skip(1).chain(row.iter().skip(last)),
            out.iter_mut(),
            combine,
        );
    }
}

#[inline]
fn fold_triples<'a>(
    before_iter: impl Iterator<Item = &'a u8>,
    centre_iter: impl Iterator<Item = &'a u8>,
    after_iter: impl Iterator<Item = &'a u8>,
    slots: impl Iterator<Item = &'a mut u8>,
    combine: impl Fn(u8, u8, u8) -> u8,
) {
    for (slot, ((before, centre), after)) in slots.zip(before_iter.zip(centre_iter).zip(after_iter))
    {
        *slot = combine(*centre, *before, *after);
    }
}

pub(crate) fn level_table() -> Vec<f64> {
    (0..=255_u8).map(f64::from).collect()
}

pub(crate) fn truncated(levels: &[f64], value: f64) -> u8 {
    let at_or_below = levels.partition_point(|&level| level <= value);
    u8::try_from(at_or_below.saturating_sub(1)).unwrap_or(255)
}
