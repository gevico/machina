//! Minimal host OS FFI boundary for Machina.
//!
//! Together with `machina-accel` (DBT/JIT) and `machina-memory` (guest RAM),
//! this crate forms the narrow trusted core that encapsulates required
//! `unsafe` host OS calls so upper-layer crates enforce
//! `#![forbid(unsafe_code)]`.

pub mod mmap;
pub mod signal;
pub mod tap;
pub mod term;
