//! The credential store and password hashing behind Corvette's own login.
//!
//! Users live in `users.toml` in the operator's config folder and exist only as
//! password hashes; the hashing and store primitives here are the only writers.

pub mod hash;
pub mod session;
pub mod store;
