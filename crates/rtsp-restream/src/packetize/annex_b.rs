//! Splits an Annex-B stream (ITU-T H.264/H.265 Annex B) into NAL units.

use super::PacketizeError;

struct StartCode {
    marker_begin: usize,
    data_begin: usize,
}

fn find_start_codes(annex_b: &[u8]) -> Vec<StartCode> {
    let mut start_codes = Vec::new();
    let mut offset = 0_usize;
    let mut rest = annex_b;
    loop {
        let (marker_len, tail) = match rest {
            [0, 0, 1, tail @ ..] => (3_usize, tail),
            [0, 0, 0, 1, tail @ ..] => (4_usize, tail),
            [_, tail @ ..] => {
                offset = offset.saturating_add(1);
                rest = tail;
                continue;
            }
            [] => break,
        };
        start_codes.push(StartCode {
            marker_begin: offset,
            data_begin: offset.saturating_add(marker_len),
        });
        offset = offset.saturating_add(marker_len);
        rest = tail;
    }
    start_codes
}

/// Splits `annex_b` into its NAL units in order, each start code stripped.
///
/// Err [`PacketizeError::NoStartCode`] with none; [`PacketizeError::EmptyNalUnit`] for a zero-length unit.
pub(super) fn split_nal_units(annex_b: &[u8]) -> Result<Vec<&[u8]>, PacketizeError> {
    let start_codes = find_start_codes(annex_b);
    if start_codes.is_empty() {
        return Err(PacketizeError::NoStartCode);
    }

    let mut units = Vec::with_capacity(start_codes.len());
    let mut pending = start_codes.iter().peekable();
    while let Some(start_code) = pending.next() {
        let end = pending
            .peek()
            .map_or(annex_b.len(), |next| next.marker_begin);
        let unit = annex_b.get(start_code.data_begin..end).unwrap_or(&[]);
        if unit.is_empty() {
            return Err(PacketizeError::EmptyNalUnit);
        }
        units.push(unit);
    }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_single_four_byte_start_coded_nal() {
        let annex_b = [0, 0, 0, 1, 0x67, 0xAA, 0xBB];
        let units = split_nal_units(&annex_b).expect("splits");
        assert_eq!(units, vec![&[0x67, 0xAA, 0xBB][..]]);
    }

    #[test]
    fn splits_a_single_three_byte_start_coded_nal() {
        let annex_b = [0, 0, 1, 0x68, 0xCC];
        let units = split_nal_units(&annex_b).expect("splits");
        assert_eq!(units, vec![&[0x68, 0xCC][..]]);
    }

    #[test]
    fn splits_multiple_nals_mixing_three_and_four_byte_start_codes() {
        let annex_b = [
            0, 0, 0, 1, 0x67, 0x01, // 4-byte start code, NAL "67 01"
            0, 0, 1, 0x68, 0x02, // 3-byte start code, NAL "68 02"
            0, 0, 0, 1, 0x65, 0x03, 0x04, // 4-byte start code, NAL "65 03 04"
        ];
        let units = split_nal_units(&annex_b).expect("splits");
        assert_eq!(
            units,
            vec![
                &[0x67, 0x01][..],
                &[0x68, 0x02][..],
                &[0x65, 0x03, 0x04][..],
            ]
        );
    }

    #[test]
    fn rejects_a_payload_with_no_start_code() {
        let annex_b = [0x67, 0xAA, 0xBB];
        assert!(matches!(
            split_nal_units(&annex_b),
            Err(PacketizeError::NoStartCode)
        ));
    }

    #[test]
    fn rejects_a_zero_length_nal_between_adjacent_start_codes() {
        let annex_b = [0, 0, 0, 1, 0, 0, 0, 1, 0x67, 0xAA];
        assert!(matches!(
            split_nal_units(&annex_b),
            Err(PacketizeError::EmptyNalUnit)
        ));
    }

    #[test]
    fn rejects_a_zero_length_nal_at_the_end_of_the_payload() {
        let annex_b = [0x67, 0xAA, 0, 0, 0, 1];
        assert!(matches!(
            split_nal_units(&annex_b),
            Err(PacketizeError::EmptyNalUnit)
        ));
    }
}
