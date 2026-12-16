//! RTSP client for dialing physical IP cameras: `session` speaks the protocol, `depacketize` yields codec access units, `client` supervises one task per camera.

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

pub mod client;
pub mod depacketize;
pub mod session;

#[cfg(feature = "mock-camera")]
pub mod mock_camera;
