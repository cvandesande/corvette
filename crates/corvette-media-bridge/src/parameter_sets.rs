//! Shared Annex-B parameter-set NAL scanning: the latest bytes seen for each parameter-set NAL type, per codec; each caller decides when a set is complete or changed.

use bytes::Bytes;
use corvette_rtsp_client::depacketize::{Codec as ClientCodec, Frame as ClientFrame};

pub const START_CODE_LEN: usize = 4;

pub const H264_NAL_TYPE_SPS: u8 = 7;
pub const H264_NAL_TYPE_PPS: u8 = 8;
pub const H265_NAL_TYPE_VPS: u8 = 32;
pub const H265_NAL_TYPE_SPS: u8 = 33;
pub const H265_NAL_TYPE_PPS: u8 = 34;

#[derive(Debug, Default, Clone)]
pub struct RawParameterSets {
    h264_sps: Option<Bytes>,
    h264_pps: Option<Bytes>,
    h265_vps: Option<Bytes>,
    h265_sps: Option<Bytes>,
    h265_pps: Option<Bytes>,
}

impl RawParameterSets {
    pub fn observe(&mut self, frame: &ClientFrame) {
        match frame.codec {
            ClientCodec::H264 => {
                if let Some(nal_type) = nal_type_h264(&frame.payload) {
                    match nal_type {
                        H264_NAL_TYPE_SPS => {
                            self.h264_sps = Some(parameter_set_bytes(&frame.payload));
                        }
                        H264_NAL_TYPE_PPS => {
                            self.h264_pps = Some(parameter_set_bytes(&frame.payload));
                        }
                        _ => {}
                    }
                }
            }
            ClientCodec::H265 => {
                if let Some(nal_type) = nal_type_h265(&frame.payload) {
                    match nal_type {
                        H265_NAL_TYPE_VPS => {
                            self.h265_vps = Some(parameter_set_bytes(&frame.payload));
                        }
                        H265_NAL_TYPE_SPS => {
                            self.h265_sps = Some(parameter_set_bytes(&frame.payload));
                        }
                        H265_NAL_TYPE_PPS => {
                            self.h265_pps = Some(parameter_set_bytes(&frame.payload));
                        }
                        _ => {}
                    }
                }
            }
            ClientCodec::Aac => {}
        }
    }

    #[must_use]
    pub fn h264(&self) -> Option<(&Bytes, &Bytes)> {
        Some((self.h264_sps.as_ref()?, self.h264_pps.as_ref()?))
    }

    #[must_use]
    pub fn h265(&self) -> Option<(&Bytes, &Bytes, &Bytes)> {
        Some((
            self.h265_vps.as_ref()?,
            self.h265_sps.as_ref()?,
            self.h265_pps.as_ref()?,
        ))
    }
}

/// H.264 NAL type: the low 5 bits of the header byte after the Annex-B start code (RFC 6184 section 1.3).
#[must_use]
pub fn nal_type_h264(payload: &[u8]) -> Option<u8> {
    payload.get(START_CODE_LEN).map(|header| header & 0x1F)
}

/// H.265 NAL type: bits 1-6 of the first header byte after the Annex-B start code (RFC 7798 section 1.1.4).
#[must_use]
pub fn nal_type_h265(payload: &[u8]) -> Option<u8> {
    payload
        .get(START_CODE_LEN)
        .map(|header| (header >> 1) & 0x3F)
}

#[must_use]
pub fn parameter_set_bytes(payload: &Bytes) -> Bytes {
    payload.slice(START_CODE_LEN..)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annex_b(nal: &[u8]) -> Bytes {
        let mut payload = Vec::with_capacity(nal.len().saturating_add(START_CODE_LEN));
        payload.extend_from_slice(&[0, 0, 0, 1]);
        payload.extend_from_slice(nal);
        Bytes::from(payload)
    }

    fn frame(codec: ClientCodec, nal: &[u8]) -> ClientFrame {
        ClientFrame {
            codec,
            timestamp: 0,
            payload: annex_b(nal),
        }
    }

    #[test]
    fn h264_is_none_until_both_sps_and_pps_are_seen() {
        let mut sets = RawParameterSets::default();
        let sps = [0x67, 0x42, 0xc0, 0x1f];
        let pps = [0x68, 0xce, 0x3c, 0x80];

        sets.observe(&frame(ClientCodec::H264, &sps));
        assert!(sets.h264().is_none(), "SPS alone is not a complete set");

        sets.observe(&frame(ClientCodec::H264, &pps));
        let (sps_out, pps_out) = sets.h264().expect("SPS+PPS complete the set");
        assert_eq!(sps_out, &sps[..]);
        assert_eq!(pps_out, &pps[..]);
    }

    #[test]
    fn h264_tracks_a_later_parameter_set_change() {
        let mut sets = RawParameterSets::default();
        let sps_v1 = [0x67, 0x42, 0xc0, 0x1f];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let sps_v2 = [0x67, 0x42, 0xc0, 0x28];

        sets.observe(&frame(ClientCodec::H264, &sps_v1));
        sets.observe(&frame(ClientCodec::H264, &pps));
        sets.observe(&frame(ClientCodec::H264, &sps_v2));

        let (sps_out, _) = sets.h264().expect("still complete");
        assert_eq!(
            sps_out,
            &sps_v2[..],
            "a later SPS NAL replaces the cached one"
        );
    }

    #[test]
    fn h265_is_none_until_vps_sps_and_pps_are_all_seen() {
        let mut sets = RawParameterSets::default();
        sets.observe(&frame(ClientCodec::H265, &[0x40, 0x01]));
        assert!(sets.h265().is_none());
        sets.observe(&frame(ClientCodec::H265, &[0x42, 0x01]));
        assert!(sets.h265().is_none());
        sets.observe(&frame(ClientCodec::H265, &[0x44, 0x01]));
        assert!(sets.h265().is_some());
    }

    #[test]
    fn a_non_parameter_set_nal_leaves_the_cache_unchanged() {
        let mut sets = RawParameterSets::default();
        sets.observe(&frame(ClientCodec::H264, &[0x65, 0x88]));
        assert!(sets.h264().is_none());
    }
}
