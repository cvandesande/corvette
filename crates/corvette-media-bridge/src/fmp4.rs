//! A minimal fragmented-MP4 (fMP4) muxer, video only.
//!
//! One initialization segment per camera plus one fragment per access unit.
//! It builds bytes and performs no I/O; both the WebSocket repackager and
//! the HLS packager drive it through this module's public API.

use crate::parameter_sets::{RawParameterSets, START_CODE_LEN};
use crate::rtp_clock::VIDEO_CLOCK_RATE_HZ;
use bytes::Bytes;
use corvette_rtsp_client::depacketize::{Codec as ClientCodec, Frame as ClientFrame};

/// One NAL per frame, so these coded slice types are each a full access
/// unit; all other NAL types carry no sample data.
const H264_NAL_TYPE_SLICE_NON_IDR: u8 = 1;
const H264_NAL_TYPE_SLICE_IDR: u8 = 5;

const H265_NAL_TYPE_VCL_MAX: u8 = 31;
const H265_NAL_TYPE_IRAP_MIN: u8 = 16;
const H265_NAL_TYPE_IRAP_MAX: u8 = 23;

/// Default first-sample duration; see docs/design/api-contracts.md.
const DEFAULT_FIRST_SAMPLE_DURATION_TICKS: u32 = VIDEO_CLOCK_RATE_HZ / 30;

const TRACK_ID: u32 = 1;

#[derive(Debug, Default)]
pub struct InitSegmentTracker {
    raw: RawParameterSets,
    last_emitted: Option<EmittedParameterSets>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EmittedParameterSets {
    H264 { sps: Bytes, pps: Bytes },
    H265 { vps: Bytes, sps: Bytes, pps: Bytes },
}

impl InitSegmentTracker {
    pub fn observe(&mut self, frame: &ClientFrame) -> Option<Bytes> {
        self.raw.observe(frame);
        match frame.codec {
            ClientCodec::H264 => {
                let (sps, pps) = self.raw.h264()?;
                let current = EmittedParameterSets::H264 {
                    sps: sps.clone(),
                    pps: pps.clone(),
                };
                if self.last_emitted.as_ref() == Some(&current) {
                    return None;
                }
                let segment = boxes::init_segment_h264(sps, pps)?;
                self.last_emitted = Some(current);
                Some(segment)
            }
            ClientCodec::H265 => {
                let (vps, sps, pps) = self.raw.h265()?;
                let current = EmittedParameterSets::H265 {
                    vps: vps.clone(),
                    sps: sps.clone(),
                    pps: pps.clone(),
                };
                if self.last_emitted.as_ref() == Some(&current) {
                    return None;
                }
                let segment = boxes::init_segment_h265(vps, sps, pps)?;
                self.last_emitted = Some(current);
                Some(segment)
            }
            // No camera's audio track is published on any live-view transport
            // yet: docs/design/api-contracts.md.
            ClientCodec::Aac => None,
        }
    }

    /// Returns the init segment for the parameter sets `observe` last emitted, or `None` before any.
    pub fn current_init(&self) -> Option<Bytes> {
        match self.last_emitted.as_ref()? {
            EmittedParameterSets::H264 { sps, pps } => boxes::init_segment_h264(sps, pps),
            EmittedParameterSets::H265 { vps, sps, pps } => boxes::init_segment_h265(vps, sps, pps),
        }
    }
}

/// Groups the frame stream into one `moof`/`mdat` fragment per access unit.
#[derive(Debug, Default)]
pub struct Fragmenter {
    sequence_number: u32,
    previous_timestamp: Option<u32>,
    time_mode: FragmentTimeMode,
    piece_decode_time: u64,
}

#[derive(Debug, Clone, Copy, Default)]
enum FragmentTimeMode {
    #[default]
    RawRtp,
    PieceRebased,
}

#[derive(Debug, Clone)]
pub struct Fragment {
    pub bytes: Bytes,
    pub is_keyframe: bool,
    pub duration_ticks: u32,
}

impl Fragmenter {
    /// Returns a fragmenter for stored pieces, stamping `tfdt` from a decode clock starting at 0.
    #[must_use]
    pub fn stored() -> Self {
        Self {
            time_mode: FragmentTimeMode::PieceRebased,
            ..Self::default()
        }
    }

    /// Returns a fragment only when the frame carries a video access unit.
    pub fn next(&mut self, frame: &ClientFrame) -> Option<Fragment> {
        let (_nal_type, is_keyframe) = classify(frame)?;

        let duration_ticks = self
            .previous_timestamp
            .map_or(DEFAULT_FIRST_SAMPLE_DURATION_TICKS, |previous| {
                frame.timestamp.wrapping_sub(previous).max(1)
            });
        self.previous_timestamp = Some(frame.timestamp);

        // mfhd sequence numbers must differ between neighbours: at u32::MAX (reached after
        // about 4.5 years at 30 fps) wrap to 1 instead of refusing and freezing a live task.
        self.sequence_number = self.sequence_number.wrapping_add(1).max(1);
        let base_time = match self.time_mode {
            FragmentTimeMode::RawRtp => u64::from(frame.timestamp),
            FragmentTimeMode::PieceRebased => {
                let base_time = self.piece_decode_time;
                self.piece_decode_time = self
                    .piece_decode_time
                    .saturating_add(u64::from(duration_ticks));
                base_time
            }
        };
        let bytes = boxes::fragment(
            self.sequence_number,
            base_time,
            duration_ticks,
            frame.payload.split_at(START_CODE_LEN).1,
            is_keyframe,
        )?;
        Some(Fragment {
            bytes,
            is_keyframe,
            duration_ticks,
        })
    }
}

fn classify(frame: &ClientFrame) -> Option<(u8, bool)> {
    match frame.codec {
        ClientCodec::H264 => {
            let nal_type = crate::parameter_sets::nal_type_h264(&frame.payload)?;
            match nal_type {
                H264_NAL_TYPE_SLICE_NON_IDR => Some((nal_type, false)),
                H264_NAL_TYPE_SLICE_IDR => Some((nal_type, true)),
                _ => None,
            }
        }
        ClientCodec::H265 => {
            let nal_type = crate::parameter_sets::nal_type_h265(&frame.payload)?;
            if nal_type > H265_NAL_TYPE_VCL_MAX {
                return None;
            }
            let is_keyframe = (H265_NAL_TYPE_IRAP_MIN..=H265_NAL_TYPE_IRAP_MAX).contains(&nal_type);
            Some((nal_type, is_keyframe))
        }
        ClientCodec::Aac => None,
    }
}

mod boxes {
    //! ISO/IEC 14496-12/14496-15 box construction, byte level.
    //!
    //! Writers below the entry points are infallible: every size they write is total.

    use super::{TRACK_ID, VIDEO_CLOCK_RATE_HZ};
    use bytes::{BufMut, Bytes, BytesMut};

    const BOX_HEADER_LEN: u32 = 8;
    const MVHD_BODY_LEN: u32 = 100;
    const TKHD_BODY_LEN: u32 = 84;
    const MDHD_BODY_LEN: u32 = 24;
    const HDLR_BODY_LEN: u32 = 46;
    const VMHD_BODY_LEN: u32 = 12;
    const DINF_BODY_LEN: u32 = 28;
    const MVEX_BODY_LEN: u32 = 32;
    const STSD_TABLE_BODY_LEN: u32 = 8; // stsd's version + flags and entry_count
    const SAMPLE_ENTRY_BODY_LEN: u32 = 78; // the fixed bytes `sample_entry_header` writes
    const STTS_BODY_LEN: u32 = 8;
    const STSC_BODY_LEN: u32 = 8;
    const STSZ_BODY_LEN: u32 = 12;
    const STCO_BODY_LEN: u32 = 8;

    const fn box_size(body_len: u32) -> u32 {
        body_len.saturating_add(BOX_HEADER_LEN)
    }

    /// Writes one box: a size for exactly `body_len` body bytes, its type, then the body.
    fn write_box(
        out: &mut BytesMut,
        box_type: [u8; 4],
        body_len: u32,
        body: impl FnOnce(&mut BytesMut),
    ) {
        out.put_u32(box_size(body_len));
        out.put_slice(&box_type);
        body(out);
    }

    fn ftyp(out: &mut BytesMut) {
        write_box(out, *b"ftyp", 24, |out| {
            out.put_slice(b"iso5"); // major_brand
            out.put_u32(0); // minor_version
            for brand in [b"iso5", b"iso6", b"isom", b"mp41"] {
                out.put_slice(brand);
            }
        });
    }

    fn mvhd(out: &mut BytesMut) {
        write_box(out, *b"mvhd", MVHD_BODY_LEN, |out| {
            out.put_u8(0); // version
            out.put_slice(&[0, 0, 0]); // flags
            out.put_u32(0); // creation_time
            out.put_u32(0); // modification_time
            out.put_u32(VIDEO_CLOCK_RATE_HZ); // timescale
            out.put_u32(0); // duration: unknown, fragmented
            out.put_i32(0x0001_0000); // rate: 1.0
            out.put_i16(0x0100); // volume: 1.0
            out.put_u16(0); // reserved
            out.put_u64(0); // reserved[2]
            for value in identity_matrix() {
                out.put_i32(value);
            }
            for _ in 0..6 {
                out.put_u32(0); // pre_defined
            }
            out.put_u32(TRACK_ID + 1); // next_track_ID
        });
    }

    fn tkhd(out: &mut BytesMut, width: u16, height: u16) {
        write_box(out, *b"tkhd", TKHD_BODY_LEN, |out| {
            out.put_u8(0); // version
            out.put_slice(&[0, 0, 0x07]); // flags: enabled | in_movie | in_preview
            out.put_u32(0); // creation_time
            out.put_u32(0); // modification_time
            out.put_u32(TRACK_ID);
            out.put_u32(0); // reserved
            out.put_u32(0); // duration
            out.put_u64(0); // reserved[2]
            out.put_i16(0); // layer
            out.put_i16(0); // alternate_group
            out.put_i16(0); // volume: 0 for a video track
            out.put_u16(0); // reserved
            for value in identity_matrix() {
                out.put_i32(value);
            }
            out.put_u32(u32::from(width) << 16); // width, 16.16 fixed point
            out.put_u32(u32::from(height) << 16); // height, 16.16 fixed point
        });
    }

    fn mdhd(out: &mut BytesMut) {
        write_box(out, *b"mdhd", MDHD_BODY_LEN, |out| {
            out.put_u8(0); // version
            out.put_slice(&[0, 0, 0]); // flags
            out.put_u32(0); // creation_time
            out.put_u32(0); // modification_time
            out.put_u32(VIDEO_CLOCK_RATE_HZ); // timescale
            out.put_u32(0); // duration: unknown, fragmented
            out.put_u16(0x55C4); // language: "und", ISO-639-2/T packed
            out.put_u16(0); // pre_defined
        });
    }

    fn hdlr(out: &mut BytesMut) {
        write_box(out, *b"hdlr", HDLR_BODY_LEN, |out| {
            out.put_u32(0); // version + flags
            out.put_u32(0); // pre_defined
            out.put_slice(b"vide"); // handler_type
            out.put_u64(0); // reserved[3] (first 8 of 12 bytes)
            out.put_u32(0); // reserved[3] (remaining 4 bytes)
            out.put_slice(b"corvette-media-bridge\0"); // name, null-terminated
        });
    }

    fn vmhd(out: &mut BytesMut) {
        write_box(out, *b"vmhd", VMHD_BODY_LEN, |out| {
            out.put_u32(1); // version 0, flags = 1 (required by the spec)
            out.put_u16(0); // graphicsmode
            out.put_u16(0); // opcolor[0]
            out.put_u16(0); // opcolor[1]
            out.put_u16(0); // opcolor[2]
        });
    }

    fn dinf(out: &mut BytesMut) {
        write_box(out, *b"dinf", DINF_BODY_LEN, |out| {
            write_box(out, *b"dref", 20, |out| {
                out.put_u32(0); // version + flags
                out.put_u32(1); // entry_count
                write_box(out, *b"url ", 4, |out| {
                    out.put_u32(1); // version 0, flags = 1: media is in this same file
                });
            });
        });
    }

    fn sample_entry_header(out: &mut BytesMut, width: u16, height: u16) {
        out.put_u32(0); // reserved[6] (first 4 of 6 bytes)
        out.put_u16(0); // reserved[6] (remaining 2 bytes)
        out.put_u16(1); // data_reference_index
        out.put_u16(0); // pre_defined
        out.put_u16(0); // reserved
        out.put_u32(0); // pre_defined[3] (first 4 of 12 bytes)
        out.put_u64(0); // pre_defined[3] (remaining 8 bytes)
        out.put_u16(width);
        out.put_u16(height);
        out.put_u32(0x0048_0000); // horizresolution: 72 dpi
        out.put_u32(0x0048_0000); // vertresolution: 72 dpi
        out.put_u32(0); // reserved
        out.put_u16(1); // frame_count
        out.put_slice(&[0u8; 32]); // compressorname: empty
        out.put_u16(0x0018); // depth: 24
        out.put_i16(-1); // pre_defined
    }

    fn stbl_tail(out: &mut BytesMut) {
        write_box(out, *b"stts", STTS_BODY_LEN, |out| {
            out.put_u32(0); // version + flags
            out.put_u32(0); // entry_count: empty, fragmented
        });
        write_box(out, *b"stsc", STSC_BODY_LEN, |out| {
            out.put_u32(0); // version + flags
            out.put_u32(0); // entry_count
        });
        write_box(out, *b"stsz", STSZ_BODY_LEN, |out| {
            out.put_u32(0); // version + flags
            out.put_u32(0); // sample_size
            out.put_u32(0); // sample_count: empty, fragmented
        });
        write_box(out, *b"stco", STCO_BODY_LEN, |out| {
            out.put_u32(0); // version + flags
            out.put_u32(0); // entry_count
        });
    }

    fn mvex(out: &mut BytesMut) {
        write_box(out, *b"mvex", MVEX_BODY_LEN, |out| {
            write_box(out, *b"trex", 24, |out| {
                out.put_u32(0); // version + flags
                out.put_u32(TRACK_ID);
                out.put_u32(1); // default_sample_description_index
                out.put_u32(0); // default_sample_duration: always explicit in trun
                out.put_u32(0); // default_sample_size: always explicit in trun
                out.put_u32(0); // default_sample_flags: always explicit in trun
            });
        });
    }

    const fn identity_matrix() -> [i32; 9] {
        [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000]
    }

    const PLACEHOLDER_DIMENSIONS: (u16, u16) = (1920, 1080);

    fn init_segment(
        sample_entry_type: [u8; 4],
        sample_entry_body_len: u32,
        config: impl FnOnce(&mut BytesMut),
    ) -> Bytes {
        let (width, height) = PLACEHOLDER_DIMENSIONS;
        let stsd_body_len = STSD_TABLE_BODY_LEN.saturating_add(box_size(sample_entry_body_len));
        let stbl_body_len = box_size(stsd_body_len)
            .saturating_add(box_size(STTS_BODY_LEN))
            .saturating_add(box_size(STSC_BODY_LEN))
            .saturating_add(box_size(STSZ_BODY_LEN))
            .saturating_add(box_size(STCO_BODY_LEN));
        let minf_body_len = box_size(VMHD_BODY_LEN)
            .saturating_add(box_size(DINF_BODY_LEN))
            .saturating_add(box_size(stbl_body_len));
        let mdia_body_len = box_size(MDHD_BODY_LEN)
            .saturating_add(box_size(HDLR_BODY_LEN))
            .saturating_add(box_size(minf_body_len));
        let trak_body_len = box_size(TKHD_BODY_LEN).saturating_add(box_size(mdia_body_len));
        let moov_body_len = box_size(MVHD_BODY_LEN)
            .saturating_add(box_size(trak_body_len))
            .saturating_add(box_size(MVEX_BODY_LEN));
        let mut out = BytesMut::new();
        ftyp(&mut out);
        write_box(&mut out, *b"moov", moov_body_len, |out| {
            mvhd(out);
            write_box(out, *b"trak", trak_body_len, |out| {
                tkhd(out, width, height);
                write_box(out, *b"mdia", mdia_body_len, |out| {
                    mdhd(out);
                    hdlr(out);
                    write_box(out, *b"minf", minf_body_len, |out| {
                        vmhd(out);
                        dinf(out);
                        write_box(out, *b"stbl", stbl_body_len, |out| {
                            write_box(out, *b"stsd", stsd_body_len, |out| {
                                out.put_u32(0); // version + flags
                                out.put_u32(1); // entry_count
                                write_box(out, sample_entry_type, sample_entry_body_len, |out| {
                                    sample_entry_header(out, width, height);
                                    config(out);
                                });
                            });
                            stbl_tail(out);
                        });
                    });
                });
            });
            mvex(out);
        });
        out.freeze()
    }

    /// Refuses parameter sets an `avcC` cannot describe: profile bytes it cannot read
    /// or sets longer than its declared length prefixes hold.
    pub(super) fn init_segment_h264(sps: &[u8], pps: &[u8]) -> Option<Bytes> {
        let profile = sps.get(1..4)?;
        let sps_len = u16::try_from(sps.len()).ok()?;
        if pps.len() < 4 {
            return None;
        }
        let pps_len = u16::try_from(pps.len()).ok()?;
        let config_body_len = 11u32
            .saturating_add(u32::from(sps_len))
            .saturating_add(u32::from(pps_len));
        Some(init_segment(
            *b"avc1",
            SAMPLE_ENTRY_BODY_LEN.saturating_add(box_size(config_body_len)),
            |out| {
                write_box(out, *b"avcC", config_body_len, |out| {
                    out.put_u8(1); // configurationVersion
                    // AVCProfileIndication, profile_compatibility, AVCLevelIndication
                    out.put_slice(profile);
                    out.put_u8(0xFC | 0x03); // reserved(6)=1 + lengthSizeMinusOne=3 (4-byte lengths)
                    out.put_u8(0xE0 | 0x01); // reserved(3)=1 + numOfSequenceParameterSets=1
                    out.put_u16(sps_len);
                    out.put_slice(sps);
                    out.put_u8(1); // numOfPictureParameterSets
                    out.put_u16(pps_len);
                    out.put_slice(pps);
                });
            },
        ))
    }

    /// Refuses parameter sets an `hvcC` cannot describe, by the same rule as H.264.
    pub(super) fn init_segment_h265(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Bytes> {
        let vps_len = u16::try_from(vps.len()).ok()?;
        let sps_len = u16::try_from(sps.len()).ok()?;
        let pps_len = u16::try_from(pps.len()).ok()?;
        if pps.len() < 4 {
            return None;
        }
        let ptl = sps.get(3..15)?; // profile_tier_level: 12 bytes past the NAL header and 1 SPS byte
        let config_body_len = 38u32
            .saturating_add(u32::from(vps_len))
            .saturating_add(u32::from(sps_len))
            .saturating_add(u32::from(pps_len));
        Some(init_segment(
            *b"hvc1",
            SAMPLE_ENTRY_BODY_LEN.saturating_add(box_size(config_body_len)),
            |out| {
                write_box(out, *b"hvcC", config_body_len, |out| {
                    out.put_u8(1); // configurationVersion
                    out.put_slice(ptl); // general_profile_space through general_level_idc
                    out.put_u16(0xF000); // reserved(4)=1 + min_spatial_segmentation_idc=0
                    out.put_u8(0xFC); // reserved(6)=1 + parallelismType=0
                    out.put_u8(0xFD); // reserved(6)=1 + chroma_format_idc=1 (4:2:0)
                    out.put_u8(0xF8); // reserved(5)=1 + bit_depth_luma_minus8=0
                    out.put_u8(0xF8); // reserved(5)=1 + bit_depth_chroma_minus8=0
                    out.put_u16(0); // avgFrameRate: unspecified
                    // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=0,
                    // lengthSizeMinusOne=3 (4-byte lengths).
                    out.put_u8(0b0000_1011);
                    out.put_u8(3); // numOfArrays: VPS, SPS, PPS
                    for (nal_unit_type, declared_len, unit) in [
                        (32u8, vps_len, vps),
                        (33u8, sps_len, sps),
                        (34u8, pps_len, pps),
                    ] {
                        out.put_u8(0x80 | nal_unit_type); // array_completeness=1, reserved=0
                        out.put_u16(1); // numNalus
                        out.put_u16(declared_len);
                        out.put_slice(unit);
                    }
                });
            },
        ))
    }

    pub(super) fn fragment(
        sequence_number: u32,
        base_media_decode_time: u64,
        sample_duration: u32,
        sample_payload: &[u8],
        is_keyframe: bool,
    ) -> Option<Bytes> {
        let payload_len = u32::try_from(sample_payload.len()).ok()?;
        let mdat_len = payload_len.checked_add(12)?; // mdat's header and length field must fit too
        let sample_size = mdat_len.saturating_sub(BOX_HEADER_LEN); // payload plus its length prefix

        let mfhd_body_len = 8u32;
        let tfhd_body_len = 8u32;
        let tfdt_body_len = 12u32;
        let trun_body_len = 24u32;
        let traf_body_len = box_size(tfhd_body_len)
            .saturating_add(box_size(tfdt_body_len))
            .saturating_add(box_size(trun_body_len));
        let moof_body_len = box_size(mfhd_body_len).saturating_add(box_size(traf_body_len));
        // docs/design/api-contracts.md explains how this offset is derived.
        let data_offset = box_size(moof_body_len)
            .saturating_add(BOX_HEADER_LEN)
            .cast_signed();

        let sample_flags: u32 = if is_keyframe {
            0x0200_0000 // sample_depends_on = 2 (I-frame; does not depend on others)
        } else {
            0x0101_0000 // sample_depends_on = 1, sample_is_non_sync_sample = 1
        };

        let mut out = BytesMut::new();
        write_box(&mut out, *b"moof", moof_body_len, |out| {
            write_box(out, *b"mfhd", mfhd_body_len, |out| {
                out.put_u32(0); // version + flags
                out.put_u32(sequence_number);
            });
            write_box(out, *b"traf", traf_body_len, |out| {
                write_box(out, *b"tfhd", tfhd_body_len, |out| {
                    out.put_u32(0x02_0000); // flags: default-base-is-moof
                    out.put_u32(TRACK_ID);
                });
                write_box(out, *b"tfdt", tfdt_body_len, |out| {
                    out.put_u32(1 << 24); // version 1 (64-bit base_media_decode_time)
                    out.put_u64(base_media_decode_time);
                });
                write_box(out, *b"trun", trun_body_len, |out| {
                    // data-offset | duration | size | sample-flags present.
                    out.put_u32(0x0000_0701);
                    out.put_u32(1); // sample_count
                    out.put_i32(data_offset);
                    out.put_u32(sample_duration);
                    out.put_u32(sample_size);
                    out.put_u32(sample_flags);
                });
            });
        });
        write_box(&mut out, *b"mdat", sample_size, |out| {
            out.put_u32(payload_len);
            out.put_slice(sample_payload);
        });
        Some(out.freeze())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xc0, 0x1f, 0xda, 0x01, 0x40, 0x16, 0xe9, 0xb8, 0x08, 0x08, 0x0a, 0x00, 0x00,
        0x07, 0xd0, 0x00, 0x01, 0xd4, 0xc0, 0x80,
    ];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];
    const NON_IDR: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];

    // An x265-style triple: long enough that every field the hvcC writer copies has a real byte.
    const H265_VPS: &[u8] = &[
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x21, 0x42, 0x01, 0xf9,
    ];
    const H265_SPS: &[u8] = &[
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x60, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x78,
    ];
    const H265_PPS: &[u8] = &[0x44, 0x01, 0xc0, 0xf0, 0x96, 0xc5];

    fn annex_b(nal: &[u8]) -> Bytes {
        let mut payload = Vec::with_capacity(nal.len().saturating_add(4));
        payload.extend_from_slice(&[0, 0, 0, 1]);
        payload.extend_from_slice(nal);
        Bytes::from(payload)
    }

    fn frame(codec: ClientCodec, timestamp: u32, nal: &[u8]) -> ClientFrame {
        ClientFrame {
            codec,
            timestamp,
            payload: annex_b(nal),
        }
    }

    fn read_box_header(bytes: &[u8], offset: usize) -> ([u8; 4], usize) {
        let kind_at = offset.saturating_add(4);
        let size = u32::from_be_bytes(bytes[offset..kind_at].try_into().unwrap());
        let mut box_type = [0u8; 4];
        box_type.copy_from_slice(&bytes[kind_at..kind_at.saturating_add(4)]);
        (box_type, size as usize)
    }

    fn sequence_number(fragment: &[u8]) -> u32 {
        // moof(8) + mfhd header(8) + version/flags(4) precede sequence_number.
        u32::from_be_bytes(fragment[20..24].try_into().unwrap())
    }

    #[test]
    fn init_segment_starts_with_ftyp_then_moov_and_carries_the_real_sps_pps() {
        let mut tracker = InitSegmentTracker::default();
        assert!(
            tracker.observe(&frame(ClientCodec::H264, 0, SPS)).is_none(),
            "SPS alone is not a complete set"
        );
        let segment = tracker
            .observe(&frame(ClientCodec::H264, 0, PPS))
            .expect("SPS+PPS complete the set");

        let (ftyp_type, ftyp_len) = read_box_header(&segment, 0);
        assert_eq!(&ftyp_type, b"ftyp");
        let (moov_type, moov_len) = read_box_header(&segment, ftyp_len);
        assert_eq!(&moov_type, b"moov");
        assert_eq!(ftyp_len + moov_len, segment.len());

        assert!(
            segment.windows(SPS.len()).any(|window| window == SPS),
            "the init segment must carry the real SPS bytes"
        );
        assert!(
            segment.windows(PPS.len()).any(|window| window == PPS),
            "the init segment must carry the real PPS bytes"
        );
    }

    #[test]
    fn init_segment_is_reemitted_only_when_parameter_sets_actually_change() {
        let mut tracker = InitSegmentTracker::default();
        tracker.observe(&frame(ClientCodec::H264, 0, SPS));
        let first = tracker
            .observe(&frame(ClientCodec::H264, 0, PPS))
            .expect("first resolution");

        assert!(
            tracker
                .observe(&frame(ClientCodec::H264, 1000, SPS))
                .is_none(),
            "a camera's own periodic re-announcement of the SAME SPS must not re-emit"
        );

        let changed_sps = &[0x67, 0x42, 0xc0, 0x28, 0xda, 0x01];
        let second = tracker
            .observe(&frame(ClientCodec::H264, 2000, changed_sps))
            .expect("a genuinely different SPS must re-emit the init segment");
        assert_ne!(first, second);
        assert!(second.windows(changed_sps.len()).any(|w| w == changed_sps));
    }

    #[test]
    fn fragmenter_produces_no_fragment_for_parameter_set_nals() {
        let mut fragmenter = Fragmenter::default();
        assert!(fragmenter.next(&frame(ClientCodec::H264, 0, SPS)).is_none());
        assert!(fragmenter.next(&frame(ClientCodec::H264, 0, PPS)).is_none());
    }

    #[test]
    fn fragmenter_emits_one_moof_mdat_pair_per_access_unit_in_avcc_framing() {
        let mut fragmenter = Fragmenter::default();
        let fragment = fragmenter
            .next(&frame(ClientCodec::H264, 0, IDR))
            .expect("a VCL slice NAL produces one fragment");

        let (moof_type, moof_len) = read_box_header(&fragment.bytes, 0);
        assert_eq!(&moof_type, b"moof");
        let (mdat_type, mdat_len) = read_box_header(&fragment.bytes, moof_len);
        assert_eq!(&mdat_type, b"mdat");
        assert_eq!(moof_len + mdat_len, fragment.bytes.len());

        let mdat_payload = &fragment.bytes[moof_len + 8..];
        let declared_len = u32::from_be_bytes(mdat_payload[0..4].try_into().unwrap()) as usize;
        assert_eq!(declared_len, IDR.len());
        assert_eq!(&mdat_payload[4..4 + declared_len], IDR);
    }

    #[test]
    fn fragmenter_reports_the_keyframe_flag_matching_the_nal_type() {
        let mut fragmenter = Fragmenter::default();
        let idr_fragment = fragmenter
            .next(&frame(ClientCodec::H264, 0, IDR))
            .expect("a VCL slice NAL produces one fragment");
        assert!(
            idr_fragment.is_keyframe,
            "an IDR slice is a keyframe/sync sample"
        );

        let non_idr_fragment = fragmenter
            .next(&frame(ClientCodec::H264, 3000, NON_IDR))
            .expect("a VCL slice NAL produces one fragment");
        assert!(
            !non_idr_fragment.is_keyframe,
            "a non-IDR slice is not a keyframe/sync sample"
        );
    }

    #[test]
    fn fragmenter_assigns_increasing_sequence_numbers() {
        let mut fragmenter = Fragmenter::default();
        let first = fragmenter.next(&frame(ClientCodec::H264, 0, IDR)).unwrap();
        let second = fragmenter
            .next(&frame(ClientCodec::H264, 3000, NON_IDR))
            .unwrap();

        assert_eq!(sequence_number(&first.bytes), 1);
        assert_eq!(sequence_number(&second.bytes), 2);
    }

    #[test]
    fn fragmenter_measures_sample_duration_from_the_real_timestamp_delta() {
        let mut fragmenter = Fragmenter::default();
        fragmenter.next(&frame(ClientCodec::H264, 0, IDR));
        let second = fragmenter
            .next(&frame(ClientCodec::H264, 3000, NON_IDR))
            .unwrap();

        assert_eq!(second.duration_ticks, 3000);

        // sample_duration sits at byte 88: trun's data_offset field ends at 84.
        let sample_duration = u32::from_be_bytes(second.bytes[88..92].try_into().unwrap());
        assert_eq!(sample_duration, 3000);
    }

    fn child_box(bytes: &[u8], parent: (usize, usize), wanted: [u8; 4]) -> (usize, usize) {
        let mut at = parent.0.saturating_add(8);
        while at < parent.1 {
            let (kind, size) = read_box_header(bytes, at);
            if kind == wanted {
                return (at, at.saturating_add(size));
            }
            at = at.saturating_add(size);
        }
        panic!(
            "fixture box has no {} child",
            String::from_utf8_lossy(&wanted)
        );
    }

    fn tfdt_base_time(fragment: &[u8]) -> u64 {
        let (moof_kind, moof_size) = read_box_header(fragment, 0);
        assert_eq!(&moof_kind, b"moof");
        let traf = child_box(fragment, (0, moof_size), *b"traf");
        let tfdt = child_box(fragment, traf, *b"tfdt");
        u64::from_be_bytes(
            fragment[tfdt.0.saturating_add(12)..tfdt.0.saturating_add(20)]
                .try_into()
                .unwrap(),
        )
    }

    #[test]
    fn stored_first_tfdt_is_zero_and_later_tfdt_values_run_the_duration_sum() {
        let mut fragmenter = Fragmenter::stored();
        let mut running_sum = 0u64;
        for (index, timestamp) in [3_600_000u32, 3_603_000, 3_606_000, 3_609_000]
            .iter()
            .enumerate()
        {
            let nal = if index == 0 { IDR } else { NON_IDR };
            let fragment = fragmenter
                .next(&frame(ClientCodec::H264, *timestamp, nal))
                .expect("each VCL slice yields one fragment");
            assert_eq!(tfdt_base_time(&fragment.bytes), running_sum);
            running_sum += u64::from(fragment.duration_ticks);
        }
        assert_eq!(running_sum, 3_000 * 4);
    }

    #[test]
    fn stored_tfdt_stays_monotonic_from_zero_across_the_clock_wrap() {
        let start = u32::MAX - 9_000;
        let timestamps = [
            start,
            start.wrapping_add(4_000),
            start.wrapping_add(10_000),
            start.wrapping_add(13_000),
        ];
        let expected_durations = [3_000u32, 4_000, 6_000, 3_000];

        let mut fragmenter = Fragmenter::stored();
        let mut running_sum = 0u64;
        for (index, timestamp) in timestamps.iter().enumerate() {
            let nal = if index == 0 { IDR } else { NON_IDR };
            let fragment = fragmenter
                .next(&frame(ClientCodec::H264, *timestamp, nal))
                .expect("each VCL slice yields one fragment");
            assert_eq!(tfdt_base_time(&fragment.bytes), running_sum);
            assert_eq!(fragment.duration_ticks, expected_durations[index]);
            running_sum += u64::from(fragment.duration_ticks);
        }
    }

    #[test]
    fn default_fragmenter_still_stamps_the_raw_timestamp_in_tfdt() {
        let mut fragmenter = Fragmenter::default();
        let first = fragmenter
            .next(&frame(ClientCodec::H264, 3_600_000, IDR))
            .expect("a VCL slice yields one fragment");
        assert_eq!(tfdt_base_time(&first.bytes), 3_600_000);
        let second = fragmenter
            .next(&frame(ClientCodec::H264, 3_603_000, NON_IDR))
            .expect("a VCL slice yields one fragment");
        assert_eq!(tfdt_base_time(&second.bytes), 3_603_000);
    }

    // The default mode's bytes for the three frames below, captured as-is.
    const DEFAULT_MODE_GOLDEN_HEX: &str = concat!(
        "000000646d6f6f66000000106d66686400000000000000010000004c7472616600000010746668640002000000000001",
        "0000001474666474010000000000000000000000000000207472756e00000701000000010000006c00000bb800000008",
        "02000000000000106d6461740000000465888421000000646d6f6f66000000106d66686400000000000000020000004c",
        "74726166000000107466686400020000000000010000001474666474010000000000000000000bb8000000207472756e",
        "00000701000000010000006c00000bb80000000801010000000000106d64617400000004419a246c000000646d6f6f66",
        "000000106d66686400000000000000030000004c74726166000000107466686400020000000000010000001474666474",
        "010000000000000000001770000000207472756e00000701000000010000006c00000bb8000000080101000000000010",
        "6d64617400000004419a246c",
    );

    #[test]
    fn default_mode_fragment_bytes_equal_the_pre_rebase_capture() {
        let mut fragmenter = Fragmenter::default();
        let mut actual: Vec<u8> = Vec::new();
        for (timestamp, nal) in [(0u32, IDR), (3_000, NON_IDR), (6_000, NON_IDR)] {
            let fragment = fragmenter
                .next(&frame(ClientCodec::H264, timestamp, nal))
                .expect("each VCL slice yields one fragment");
            actual.extend_from_slice(&fragment.bytes);
        }
        let captured: Vec<u8> = DEFAULT_MODE_GOLDEN_HEX
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        assert_eq!(actual, captured);
    }

    #[test]
    fn current_init_is_none_then_equals_what_observe_emitted_for_both_codecs() {
        let mut tracker = InitSegmentTracker::default();
        assert!(tracker.current_init().is_none(), "nothing emitted yet");

        tracker.observe(&frame(ClientCodec::H264, 0, SPS));
        let h264 = tracker
            .observe(&frame(ClientCodec::H264, 0, PPS))
            .expect("SPS+PPS complete the set");
        assert_eq!(tracker.current_init().expect("a set was emitted"), h264);

        tracker.observe(&frame(ClientCodec::H265, 0, H265_VPS));
        tracker.observe(&frame(ClientCodec::H265, 0, H265_SPS));
        let h265 = tracker
            .observe(&frame(ClientCodec::H265, 0, H265_PPS))
            .expect("VPS+SPS+PPS complete the set");
        assert_eq!(tracker.current_init().expect("a set was emitted"), h265);
    }

    #[test]
    fn a_stored_piece_walks_with_its_summed_durations_in_milliseconds() {
        let mut tracker = InitSegmentTracker::default();
        tracker.observe(&frame(ClientCodec::H264, 0, SPS));
        tracker.observe(&frame(ClientCodec::H264, 0, PPS));
        let mut piece = tracker
            .current_init()
            .expect("the seeded set yields an init segment")
            .to_vec();

        let mut fragmenter = Fragmenter::stored();
        let mut expected_ticks = 0u64;
        for (index, timestamp) in [3_600_000u32, 3_604_500, 3_609_000].iter().enumerate() {
            let nal = if index == 0 { IDR } else { NON_IDR };
            let fragment = fragmenter
                .next(&frame(ClientCodec::H264, *timestamp, nal))
                .expect("each VCL slice yields one fragment");
            expected_ticks += u64::from(fragment.duration_ticks);
            piece.extend_from_slice(&fragment.bytes);
        }

        let facts = crate::piece_walk::walk(&piece).expect("a stored piece walks");
        let expected_ms =
            i64::try_from(expected_ticks * 1_000 / u64::from(VIDEO_CLOCK_RATE_HZ)).unwrap();
        assert_eq!(facts.duration_ms, expected_ms);
        assert_eq!(facts.codec, "h264");
    }

    #[test]
    fn the_sequence_number_wraps_at_the_last_value_and_the_fragmenter_keeps_emitting() {
        let mut fragmenter = Fragmenter {
            sequence_number: u32::MAX,
            ..Fragmenter::default()
        };
        let wrapped = fragmenter
            .next(&frame(ClientCodec::H264, 0, IDR))
            .expect("reaching the last sequence number must not freeze a live task");
        assert_eq!(
            sequence_number(&wrapped.bytes),
            1,
            "the counter wraps to an unused value"
        );
        let (moof_kind, moof_len) = read_box_header(&wrapped.bytes, 0);
        assert_eq!(&moof_kind, b"moof");
        let (mdat_kind, mdat_len) = read_box_header(&wrapped.bytes, moof_len);
        assert_eq!(&mdat_kind, b"mdat");
        assert_eq!(
            moof_len + mdat_len,
            wrapped.bytes.len(),
            "moof and mdat tile the fragment"
        );
        let following = fragmenter
            .next(&frame(ClientCodec::H264, 3_000, NON_IDR))
            .expect("the fragmenter keeps emitting after the wrap");
        assert_eq!(sequence_number(&following.bytes), 2);
    }

    #[test]
    fn observe_refuses_an_sps_too_short_for_the_profile_fields_it_would_have_to_invent() {
        let mut tracker = InitSegmentTracker::default();
        tracker.observe(&frame(ClientCodec::H264, 0, &[0x67]));
        assert!(
            tracker.observe(&frame(ClientCodec::H264, 0, PPS)).is_none(),
            "a truncated SPS must refuse the init segment, not zero-fill the profile fields"
        );
        assert!(tracker.current_init().is_none());
    }

    #[test]
    fn observe_refuses_an_sps_too_long_for_its_own_declared_length() {
        let huge_sps = vec![0x67u8; 66_000];
        let mut tracker = InitSegmentTracker::default();
        tracker.observe(&frame(ClientCodec::H264, 0, &huge_sps));
        assert!(
            tracker.observe(&frame(ClientCodec::H264, 0, PPS)).is_none(),
            "an SPS past u16::MAX bytes must refuse, not declare a lying length prefix"
        );
        assert!(tracker.current_init().is_none());
    }

    #[test]
    fn observe_refuses_h265_parameter_sets_it_cannot_describe_honestly() {
        let mut short_sps = InitSegmentTracker::default();
        short_sps.observe(&frame(ClientCodec::H265, 0, H265_VPS));
        short_sps.observe(&frame(ClientCodec::H265, 0, &[0x42, 0x01]));
        assert!(
            short_sps
                .observe(&frame(ClientCodec::H265, 0, H265_PPS))
                .is_none(),
            "an SPS under 15 bytes must refuse, not zero-fill the profile_tier_level it copies"
        );
        assert!(short_sps.current_init().is_none());

        for huge in [
            vec![0x40u8; 66_000],
            vec![0x42u8; 66_000],
            vec![0x44u8; 66_000],
        ] {
            let mut tracker = InitSegmentTracker::default();
            tracker.observe(&frame(ClientCodec::H265, 0, H265_VPS));
            tracker.observe(&frame(ClientCodec::H265, 0, H265_SPS));
            tracker.observe(&frame(ClientCodec::H265, 0, H265_PPS));
            let kind = huge[0];
            assert!(
                tracker
                    .observe(&frame(ClientCodec::H265, 0, &huge))
                    .is_none(),
                "a {kind:#04x} set past u16::MAX bytes must refuse, not declare a lying length prefix"
            );
            assert!(
                tracker.current_init().is_some(),
                "a refused set must leave the last good init standing: {kind:#04x}"
            );
        }
    }

    #[test]
    fn a_refused_parameter_set_keeps_the_last_good_init_segment() {
        let mut tracker = InitSegmentTracker::default();
        tracker.observe(&frame(ClientCodec::H264, 0, SPS));
        assert!(tracker.observe(&frame(ClientCodec::H264, 0, PPS)).is_some());
        assert!(
            tracker
                .observe(&frame(ClientCodec::H264, 0, &[0x67]))
                .is_none()
        );
        assert!(
            tracker.current_init().is_some(),
            "a refused parameter set must not replace the init segment viewers already hold"
        );
    }
}
