//! Thin re-export of [`longhouse_core::plaintext_http`].
//!
//! Kept at `engine/src/plaintext_http.rs` so `ARCHITECTURE.md`, `longhouse`,
//! `longhouse-normalizer`, and internal `crate::plaintext_http::*` callers
//! keep a single stable module path.

pub use longhouse_core::plaintext_http::*;
