//! H.265 (RFC 7798) RTP packetization: one RTP packet per small NAL, FU fragments for large ones.

use super::annex_b::split_nal_units;
use super::rtp_header::{RtpHeaderFields, build_packet, scale_timestamp};
use super::{MAX_SINGLE_NAL_SIZE, PacketizeError};
use crate::provider::Frame;

const NAL_TYPE_FU: u8 = 49;

/// Fixed by RFC 7798 §5.1, matching `sdp::VIDEO_CLOCK_RATE_HZ`.
const CLOCK_RATE_HZ: u32 = 90_000;

/// One per track; sequence numbers increment across every packet, fragments included (RFC 7798).
#[derive(Debug)]
pub struct H265Packetizer {
    payload_type: u8,
    ssrc: u32,
    next_sequence_number: u16,
}

impl H265Packetizer {
    #[must_use]
    pub const fn new(payload_type: u8, ssrc: u32) -> Self {
        Self {
            payload_type,
            ssrc,
            next_sequence_number: 0,
        }
    }

    /// Packetizes one access unit into RTP packets in wire order, marker on the last NAL's last packet.
    ///
    /// # Errors
    ///
    /// Errors when the payload has no start code or a zero-length NAL unit.
    pub fn packetize(&mut self, frame: &Frame) -> Result<Vec<Vec<u8>>, PacketizeError> {
        let nal_units = split_nal_units(&frame.payload)?;
        let timestamp = scale_timestamp(frame.timestamp, CLOCK_RATE_HZ);

        let mut packets = Vec::new();
        let mut nal_iter = nal_units.into_iter().peekable();
        while let Some(nal) = nal_iter.next() {
            let is_last_nal = nal_iter.peek().is_none();
            if nal.len() <= MAX_SINGLE_NAL_SIZE {
                packets.push(self.single_nal_packet(nal, timestamp, is_last_nal));
            } else {
                self.fragment_nal(nal, timestamp, is_last_nal, &mut packets);
            }
        }
        Ok(packets)
    }

    fn single_nal_packet(&mut self, nal: &[u8], timestamp: u32, marker: bool) -> Vec<u8> {
        let packet = build_packet(&self.header_fields(timestamp, marker), nal);
        self.next_sequence_number = self.next_sequence_number.wrapping_add(1);
        packet
    }

    fn fragment_nal(
        &mut self,
        nal: &[u8],
        timestamp: u32,
        marker: bool,
        packets: &mut Vec<Vec<u8>>,
    ) {
        // packetize() only routes nal.len() > MAX_SINGLE_NAL_SIZE here, so reads are Some.
        let original_byte0 = nal.first().copied().unwrap_or_default();
        let original_byte1 = nal.get(1).copied().unwrap_or_default();
        let original_type = (original_byte0 >> 1) & 0x3F;
        let fu_payload_header = [
            (original_byte0 & 0b1000_0001) | (NAL_TYPE_FU << 1),
            original_byte1,
        ]; // type becomes 49: the inverse of depacketize::h265::reassemble_fu
        let fragment_payload_size = MAX_SINGLE_NAL_SIZE - 3; // FU payload header (2) + FU header (1)

        let mut fragments = nal
            .get(2..)
            .unwrap_or_default()
            .chunks(fragment_payload_size)
            .peekable();
        let mut is_start = true;
        while let Some(chunk) = fragments.next() {
            let is_end = fragments.peek().is_none();
            let fu_header = (u8::from(is_start) << 7) | (u8::from(is_end) << 6) | original_type;
            is_start = false;

            let mut payload = Vec::with_capacity(chunk.len().saturating_add(3));
            payload.extend_from_slice(&fu_payload_header);
            payload.push(fu_header);
            payload.extend_from_slice(chunk);

            let packet_marker = marker && is_end;
            packets.push(build_packet(
                &self.header_fields(timestamp, packet_marker),
                &payload,
            ));
            self.next_sequence_number = self.next_sequence_number.wrapping_add(1);
        }
    }

    const fn header_fields(&self, timestamp: u32, marker: bool) -> RtpHeaderFields {
        RtpHeaderFields {
            sequence_number: self.next_sequence_number,
            timestamp,
            ssrc: self.ssrc,
            marker,
            payload_type: self.payload_type,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn header(packet: &[u8]) -> (u16, u32, bool) {
        assert!(packet.len() >= 8, "an RTP header has 8 leading bytes");
        let sequence_number = u16::from_be_bytes([packet[2], packet[3]]);
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let marker = packet[1] & 0x80 != 0;
        (sequence_number, timestamp, marker)
    }

    #[test]
    fn a_small_single_nal_frame_emits_one_marked_packet() {
        let mut packetizer = H265Packetizer::new(96, 0xDEAD_BEEF);
        let frame = Frame {
            track_index: 0,
            timestamp: Duration::from_secs(1),
            payload: [&[0, 0, 0, 1][..], &[0x26, 0x01, 0xDE, 0xAD]].concat(),
        };

        let packets = packetizer.packetize(&frame).expect("packetizes");

        assert_eq!(packets.len(), 1);
        assert_eq!(&packets[0][12..], &[0x26, 0x01, 0xDE, 0xAD]);
        let (sequence_number, timestamp, marker) = header(&packets[0]);
        assert_eq!(sequence_number, 0);
        assert_eq!(timestamp, 90_000);
        assert!(marker);
    }

    #[test]
    fn multiple_small_nals_in_one_frame_each_become_their_own_single_nal_packet() {
        let mut packetizer = H265Packetizer::new(96, 1);
        let frame = Frame {
            track_index: 0,
            timestamp: Duration::ZERO,
            payload: [
                &[0, 0, 0, 1][..],
                &[0x40, 0x01, 0x0C],
                &[0, 0, 0, 1],
                &[0x42, 0x01, 0x02],
                &[0, 0, 0, 1],
                &[0x26, 0x01, 0xAA],
            ]
            .concat(),
        };

        let packets = packetizer.packetize(&frame).expect("packetizes");

        assert_eq!(packets.len(), 3);
        assert_eq!(&packets[0][12..], &[0x40, 0x01, 0x0C]);
        assert_eq!(&packets[1][12..], &[0x42, 0x01, 0x02]);
        assert_eq!(&packets[2][12..], &[0x26, 0x01, 0xAA]);
        assert!(!header(&packets[0]).2);
        assert!(!header(&packets[1]).2);
        assert!(header(&packets[2]).2);
    }

    #[test]
    fn a_nal_larger_than_the_threshold_is_fu_fragmented() {
        let mut packetizer = H265Packetizer::new(96, 1);
        let mut nal = vec![0x26, 0x01]; // 2-byte H.265 NAL header, type 19
        nal.extend(std::iter::repeat_n(0xABu8, MAX_SINGLE_NAL_SIZE + 100));
        let frame = Frame {
            track_index: 0,
            timestamp: Duration::ZERO,
            payload: [&[0, 0, 0, 1][..], &nal].concat(),
        };

        let packets = packetizer.packetize(&frame).expect("packetizes");

        assert!(packets.len() > 1, "must fragment: {}", packets.len());
        for packet in &packets {
            assert!(packet.len() - 12 <= MAX_SINGLE_NAL_SIZE);
        }

        let first_payload = &packets[0][12..];
        assert!(
            first_payload.len() >= 3,
            "an H.265 FU payload header is 3 bytes"
        );
        assert_eq!((first_payload[0] >> 1) & 0x3F, NAL_TYPE_FU);
        assert_eq!(first_payload[2] & 0x80, 0x80, "S bit set on first fragment");
        assert_eq!(first_payload[2] & 0x40, 0, "E bit clear on first fragment");
        assert_eq!(
            first_payload[2] & 0x3F,
            19,
            "FU header carries the original type"
        );

        let last_payload = &packets[packets.len() - 1][12..];
        assert!(
            last_payload.len() >= 3,
            "an H.265 FU payload header is 3 bytes"
        );
        assert_eq!(last_payload[2] & 0x80, 0, "S bit clear on last fragment");
        assert_eq!(last_payload[2] & 0x40, 0x40, "E bit set on last fragment");
        assert!(header(&packets[packets.len() - 1]).2);
        assert!(!header(&packets[0]).2);
    }

    #[test]
    fn rejects_a_payload_with_no_start_code() {
        let mut packetizer = H265Packetizer::new(96, 1);
        let frame = Frame {
            track_index: 0,
            timestamp: Duration::ZERO,
            payload: vec![0x26, 0x01],
        };
        assert!(matches!(
            packetizer.packetize(&frame),
            Err(PacketizeError::NoStartCode)
        ));
    }

    #[test]
    fn every_prefix_of_a_valid_access_unit_packetizes_or_errors_without_panicking() {
        let valid: Vec<u8> = [
            &[0, 0, 0, 1][..],
            &[0x26, 0x01, 0xDE, 0xAD],
            &[0, 0, 1],
            &[0x40, 0x01, 0x0C],
        ]
        .concat();
        for len in 0..valid.len() {
            let mut packetizer = H265Packetizer::new(96, 1);
            let frame = Frame {
                track_index: 0,
                timestamp: Duration::ZERO,
                payload: valid[..len].to_vec(),
            };
            match packetizer.packetize(&frame) {
                Ok(packets) => assert!(!packets.is_empty(), "prefix of {len} gave no packet"),
                Err(PacketizeError::NoStartCode | PacketizeError::EmptyNalUnit) => {}
                Err(other) => panic!("prefix of {len}: unexpected error {other:?}"),
            }
        }
    }
}
