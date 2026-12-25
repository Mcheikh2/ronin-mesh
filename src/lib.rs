//! Ronin Mesh: peer-to-peer folder synchronisation.
//!
//! The crate is the whole application: the daemon (`node`), its HTTP API and web UI (`api`), and the
//! pieces they are built from. Pure logic (version vectors, chunking, conflict rules, the token bucket,
//! path validation, the pairing computations) lives in small modules with their own unit tests.

pub mod api;
pub mod bucket;
pub mod chunker;
pub mod client;
pub mod config;
pub mod conflict;
pub mod db;
pub mod discovery;
pub mod ids;
pub mod node;
pub mod noise;
pub mod pairing;
pub mod pathsafe;
pub mod proto;
pub mod scan;
pub mod sync;
pub mod util;
pub mod vv;

/// The version of this build, from Cargo.toml.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
