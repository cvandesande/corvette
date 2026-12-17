use crate::motion::crop::RegionError;
use crate::motion::plane::Plane;

const CY: i32 = 1_220_542;
const CUB: i32 = 2_116_026;
const CUG: i32 = -409_993;
const CVG: i32 = -852_492;
const CVR: i32 = 1_673_527;
const ROUND: i32 = 1 << 19;
const SHIFT: u32 = 20;

/// The bytes `cv2.cvtColor(canvas, cv2.COLOR_YUV2RGB_I420)` returns: `side * side * 3`, rows top to bottom, each pixel R, G, B.
///
/// # Errors
/// - `CanvasShape` unless the plane is `side` columns by `side + side / 2` rows with `side` a multiple of 4 and at least 4.
pub fn i420_to_rgb(canvas: Plane<'_>) -> Result<Vec<u8>, RegionError> {
    let side = canvas.shape().width();
    let rows = canvas.shape().height();
    let expected_rows = side.checked_add(side / 2).ok_or(RegionError::CanvasShape)?;
    if !side.is_multiple_of(4) || side < 4 || rows != expected_rows {
        return Err(RegionError::CanvasShape);
    }
    let y_bytes = side.checked_mul(side).ok_or(RegionError::CanvasShape)?;
    let out_len = y_bytes.checked_mul(3).ok_or(RegionError::CanvasShape)?;
    let data = canvas.data();
    let mut rgb = vec![0u8; out_len];
    let half = side / 2;
    for y in 0..side {
        let row = y.checked_mul(side).ok_or(RegionError::CanvasShape)?;
        let quarter_rows = (y / 4).checked_mul(side).ok_or(RegionError::CanvasShape)?;
        let pair_bias = (y / 2 % 2).saturating_mul(half);
        let packed = y_bytes
            .checked_add(quarter_rows)
            .and_then(|base| base.checked_add(pair_bias))
            .ok_or(RegionError::CanvasShape)?;
        let v_base = packed
            .checked_add(y_bytes / 4)
            .ok_or(RegionError::CanvasShape)?;
        let (Some(luma), Some(u_row), Some(v_row)) = (
            data.get(row..row.saturating_add(side)),
            data.get(packed..packed.checked_add(half).ok_or(RegionError::CanvasShape)?),
            data.get(v_base..v_base.checked_add(half).ok_or(RegionError::CanvasShape)?),
        ) else {
            return Err(RegionError::CanvasShape);
        };
        for pair in 0..half {
            let (Some(&u), Some(&v)) = (u_row.get(pair), v_row.get(pair)) else {
                return Err(RegionError::CanvasShape);
            };
            let (uu, vv) = (
                i32::from(u).saturating_sub(128),
                i32::from(v).saturating_sub(128),
            );
            let ruv = ROUND.saturating_add(CVR.saturating_mul(vv));
            let guv = ROUND
                .saturating_add(CVG.saturating_mul(vv))
                .saturating_add(CUG.saturating_mul(uu));
            let buv = ROUND.saturating_add(CUB.saturating_mul(uu));
            for column in 0..2 {
                let x = pair.saturating_mul(2).saturating_add(column);
                let Some(&luma_byte) = luma.get(x) else {
                    return Err(RegionError::CanvasShape);
                };
                let yy = i32::from(luma_byte)
                    .saturating_sub(16)
                    .max(0)
                    .saturating_mul(CY);
                let offset = row.saturating_add(x).saturating_mul(3);
                let Some(pixel) = rgb.get_mut(offset..offset.saturating_add(3)) else {
                    return Err(RegionError::CanvasShape);
                };
                pixel.copy_from_slice(&[
                    channel(yy.saturating_add(ruv)),
                    channel(yy.saturating_add(guv)),
                    channel(yy.saturating_add(buv)),
                ]);
            }
        }
    }
    Ok(rgb)
}

fn channel(sum: i32) -> u8 {
    let value = sum >> SHIFT;
    u8::try_from(value.clamp(0, 255)).unwrap_or(u8::MAX)
}
