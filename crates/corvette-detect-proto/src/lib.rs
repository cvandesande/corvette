//! Byte layout, types and codecs for the frames exchanged with the Corvette inference worker.
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::missing_asserts_for_indexing,
    clippy::let_underscore_must_use,
    clippy::arithmetic_side_effects
)]

pub const VERSION: u8 = 3;
pub const HEADER_LEN: usize = 6;
pub const ID_LEN: usize = 8;
pub const DEADLINE_LEN: usize = 4;
// Sizes restate corvette-yolo's: 640 x 640 x 3 input bytes, 50 x 8,400 raw output values.
pub const TENSOR_BYTES: usize = 640 * 640 * 3;
pub const RAW_VALUES: usize = 50 * 8_400;
pub const MAX_ROWS: usize = 20;
pub const ROW_LEN: usize = 24;
pub const MAX_BODY: usize = ID_LEN + RAW_VALUES * 4;

mod header;
mod reply;
mod request;
mod track_events;

pub use header::{DecodeError, Header, HeaderError, Kind, parse_header};
pub use reply::{EncodeError, ErrorCode, Reply, Row};
pub use request::Request;
pub use track_events::{
    AliveLine, AliveState, LINE_VERSION, LineError, TrackFrame, TrackInfo, decode_alive_line,
    decode_track_line, encode_alive_line, encode_track_line, track_line_sequence,
};
