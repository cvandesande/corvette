//! Fabricated RTP packets and RTSP interleaved-frame ($-prefixed) framing; only structural validity matters here.

const RTP_VERSION_2_NO_PADDING_NO_EXTENSION: u8 = 0x80;
const MARKER_SET_PAYLOAD_TYPE_96: u8 = 0xE0;

pub(super) fn fabricate_h264_packet(
    sequence_number: u16,
    timestamp: u32,
    ssrc: u32,
    frame_index: u64,
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(12 + 1 + 8);
    packet.push(RTP_VERSION_2_NO_PADDING_NO_EXTENSION);
    packet.push(MARKER_SET_PAYLOAD_TYPE_96);
    packet.extend_from_slice(&sequence_number.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    // NAL header: forbidden_zero_bit=0, nal_ref_idc=3, nal_unit_type=5 (IDR slice).
    packet.push(0x65);
    packet.extend_from_slice(&frame_index.to_be_bytes());
    packet
}

/// Lengths longer than [`u16::MAX`] bytes clamp to that bound, never a panic.
pub(super) fn interleave(channel: u8, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).unwrap_or(u16::MAX);
    let mut framed = Vec::with_capacity(payload.len().saturating_add(4));
    framed.push(b'$');
    framed.push(channel);
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(payload);
    framed
}
