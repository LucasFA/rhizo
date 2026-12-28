//! The data model rhizo shares with Nix: store paths, derivations and NARs.
//!
//! Everything here is pure computation over bytes, except [`nar`] (which
//! reads the file system) and [`store`] (which reads `.drv` files from the
//! store). These definitions must match Nix bit for bit; the tests in
//! `tests/parity.rs` check them against a real `nix` when one is installed.

pub mod base64;
pub mod derivation;
pub mod drv_graph;
pub mod drv_json;
pub mod evaluated;
pub mod flake_lock;
pub mod flake_ref;
pub mod graph;
pub mod hash;
pub mod json;
pub mod nar;
pub mod narinfo;
pub mod nixbase32;
pub mod store;
pub mod store_path;
pub mod store_root;
pub mod tasks;
mod weak_hash;

pub use derivation::{Derivation, DrvError, DrvHasher};
pub use store_path::StorePath;
