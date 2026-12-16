//! AAC (RFC 3640, `mpeg4-generic`) RTP depacketization: raw access units exactly as declared, no ADTS header added.

use super::rtp_header::parse as parse_rtp_header;
use super::{Codec, DepacketizeError, Frame, Reader};

/// RFC 3640's `aac-hbr` defaults, used for any `a=fmtp` parameter a camera's SDP omits.
const DEFAULT_SIZE_LENGTH_BITS: u8 = 13;
const DEFAULT_INDEX_LENGTH_BITS: u8 = 3;
const DEFAULT_INDEX_DELTA_LENGTH_BITS: u8 = 3;

#[derive(Debug, Clone, Copy)]
struct AuHeaderBitWidths {
    size: u8,
    index: u8,
    index_delta: u8,
}

/// Extracts raw AAC access units from one track's `mpeg4-generic` RTP payloads; stateless between calls.
#[derive(Debug)]
pub struct AacDepacketizer {
    bit_widths: AuHeaderBitWidths,
}

impl AacDepacketizer {
    #[must_use]
    pub fn new(format_params: &[(String, Option<String>)]) -> Self {
        Self {
            bit_widths: AuHeaderBitWidths {
                size: read_bit_length(format_params, "sizelength")
                    .unwrap_or(DEFAULT_SIZE_LENGTH_BITS),
                index: read_bit_length(format_params, "indexlength")
                    .unwrap_or(DEFAULT_INDEX_LENGTH_BITS),
                index_delta: read_bit_length(format_params, "indexdeltalength")
                    .unwrap_or(DEFAULT_INDEX_DELTA_LENGTH_BITS),
            },
        }
    }

    /// Depacketizes one RTP payload into its raw access unit(s), in AU-header order.
    ///
    /// # Errors
    ///
    /// Malformed RTP header, truncated AU-headers section, or a declared size past the payload end.
    pub fn depacketize(&self, rtp_packet: &[u8]) -> Result<Vec<Frame>, DepacketizeError> {
        let header = parse_rtp_header(rtp_packet)?;
        let mut reader = Reader::new(header.payload);
        let au_headers_length_bits =
            usize::from(reader.u16().ok_or(DepacketizeError::TruncatedAccessUnit)?);
        let au_header_bytes = au_headers_length_bits.div_ceil(8);
        let header_bytes = reader
            .take(au_header_bytes)
            .ok_or(DepacketizeError::TruncatedAccessUnit)?;

        let sizes = self.read_access_unit_sizes(header_bytes, au_headers_length_bits)?;

        let mut frames = Vec::with_capacity(sizes.len());
        for size in sizes {
            let access_unit = reader
                .take(size)
                .ok_or(DepacketizeError::TruncatedAccessUnit)?;
            frames.push(Frame {
                codec: Codec::Aac,
                timestamp: header.timestamp,
                payload: bytes::Bytes::copy_from_slice(access_unit),
            });
        }
        Ok(frames)
    }

    fn read_access_unit_sizes(
        &self,
        header_bytes: &[u8],
        au_headers_length_bits: usize,
    ) -> Result<Vec<usize>, DepacketizeError> {
        let mut reader = BitReader::new(header_bytes);
        let mut sizes = Vec::new();
        while reader.bit_pos < au_headers_length_bits {
            let size = reader.read_bits(self.bit_widths.size)?;
            let index_bits = if sizes.is_empty() {
                self.bit_widths.index
            } else {
                self.bit_widths.index_delta
            };
            reader.read_bits(index_bits)?;
            sizes.push(size);
        }
        Ok(sizes)
    }
}

fn read_bit_length(format_params: &[(String, Option<String>)], name: &str) -> Option<u8> {
    format_params
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| value.as_deref())
        .and_then(|value| value.parse().ok())
}

/// Reads big-endian, MSB-first bit fields out of a byte slice.
struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bits(&mut self, count: u8) -> Result<usize, DepacketizeError> {
        let end = self
            .bit_pos
            .checked_add(usize::from(count))
            .ok_or(DepacketizeError::TruncatedAccessUnit)?;
        let mut value = 0usize;
        for pos in self.bit_pos..end {
            let byte = *self
                .bytes
                .get(pos >> 3)
                .ok_or(DepacketizeError::TruncatedAccessUnit)?;
            value = (value << 1) | usize::from((byte >> ((pos & 7) ^ 7)) & 1);
        }
        self.bit_pos = end;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp_packet(timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x80, 0xE0, 0, 1];
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&[0, 0, 0, 0]); // SSRC
        packet.extend_from_slice(payload);
        packet
    }

    fn single_au_payload(access_unit: &[u8]) -> Vec<u8> {
        let size = u16::try_from(access_unit.len()).expect("fits in 13 bits");
        let au_header: u16 = size << 3; // index = 0
        let mut payload = 16u16.to_be_bytes().to_vec();
        payload.extend_from_slice(&au_header.to_be_bytes());
        payload.extend_from_slice(access_unit);
        payload
    }

    #[test]
    fn a_single_access_unit_round_trips_with_no_adts_header() {
        let depacketizer = AacDepacketizer::new(&[]);
        let access_unit = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE];

        let frames = depacketizer
            .depacketize(&rtp_packet(1000, &single_au_payload(&access_unit)))
            .expect("depacketizes");

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].codec, Codec::Aac);
        assert_eq!(frames[0].timestamp, 1000);
        assert_eq!(frames[0].payload.as_ref(), &access_unit);
    }

    #[test]
    fn a_sequence_of_packets_each_produce_one_access_unit() {
        let depacketizer = AacDepacketizer::new(&[]);
        let access_units: [&[u8]; 2] = [&[0x01, 0x02], &[0x03, 0x04, 0x05]];

        for (index, access_unit) in access_units.into_iter().enumerate() {
            let timestamp = 1000 + u32::try_from(index).unwrap() * 1024;
            let frames = depacketizer
                .depacketize(&rtp_packet(timestamp, &single_au_payload(access_unit)))
                .expect("depacketizes");
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].payload.as_ref(), access_unit);
            assert_eq!(frames[0].timestamp, timestamp);
        }
    }

    #[test]
    fn two_access_units_aggregated_in_one_packet_each_produce_a_separate_frame() {
        let depacketizer = AacDepacketizer::new(&[]);
        let au_a = [0xAA, 0xBB];
        let au_b = [0xCC, 0xDD, 0xEE];
        let header_a: u16 = u16::try_from(au_a.len()).unwrap() << 3; // index = 0
        let header_b: u16 = u16::try_from(au_b.len()).unwrap() << 3; // index-delta = 0
        let mut payload = 32u16.to_be_bytes().to_vec(); // two 16-bit AU-headers
        payload.extend_from_slice(&header_a.to_be_bytes());
        payload.extend_from_slice(&header_b.to_be_bytes());
        payload.extend_from_slice(&au_a);
        payload.extend_from_slice(&au_b);

        let frames = depacketizer
            .depacketize(&rtp_packet(4000, &payload))
            .expect("depacketizes");

        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].payload.as_ref(), &au_a);
        assert_eq!(frames[1].payload.as_ref(), &au_b);
    }

    #[test]
    fn respects_a_custom_sizelength_from_format_params() {
        let format_params = vec![("sizelength".to_string(), Some("8".to_string()))];
        let depacketizer = AacDepacketizer::new(&format_params);
        let access_unit = [0x11, 0x22, 0x33];
        let size = u16::try_from(access_unit.len()).unwrap();
        let au_header_bits: u16 = size << 8;
        let mut payload = 11u16.to_be_bytes().to_vec();
        payload.extend_from_slice(&au_header_bits.to_be_bytes());
        payload.extend_from_slice(&access_unit);

        let frames = depacketizer
            .depacketize(&rtp_packet(2000, &payload))
            .expect("depacketizes");

        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].payload.as_ref(), &access_unit);
    }

    #[test]
    fn a_declared_size_past_the_payload_end_is_an_error() {
        let depacketizer = AacDepacketizer::new(&[]);
        let bogus_au_header: u16 = 100u16 << 3; // declares 100 bytes; payload has none
        let mut payload = 16u16.to_be_bytes().to_vec();
        payload.extend_from_slice(&bogus_au_header.to_be_bytes());

        let result = depacketizer.depacketize(&rtp_packet(3000, &payload));

        assert!(matches!(result, Err(DepacketizeError::TruncatedAccessUnit)));
    }

    #[test]
    fn every_truncation_of_an_aac_packet_is_rejected() {
        let depacketizer = AacDepacketizer::new(&[]);
        let full = rtp_packet(1000, &single_au_payload(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE]));
        for cut in 0..full.len() {
            let outcome = depacketizer.depacketize(full.get(..cut).unwrap_or(&[]));
            assert!(outcome.is_err(), "a {cut}-byte prefix must be rejected");
        }
    }
}
