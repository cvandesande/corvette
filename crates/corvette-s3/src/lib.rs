//! The signing half, the wire codecs, and the one-shot `https` client for putting
//! stored pieces to an s3-compatible object store: signer, request head writer,
//! response head parser, error body reader and a client over a hand-written TLS adapter.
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
pub mod error_body;
pub mod request;
pub mod response;
pub mod signer;
pub mod tls;
