//! The signing half, the wire codecs, and the one-shot `https` client for putting
//! stored pieces to an s3-compatible object store: signer, request head writer,
//! response head parser, error body reader and a client over a hand-written TLS adapter.
pub mod client;
pub mod error_body;
pub mod request;
pub mod response;
pub mod signer;
pub mod tls;
