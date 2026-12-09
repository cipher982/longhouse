//! Thin re-export of [`longhouse_core::import_scope`].
//!
//! Kept at `engine/src/import_scope.rs` so `ARCHITECTURE.md`, `longhouse`,
//! `longhouse-normalizer`, and internal `crate::import_scope::*` callers
//! keep a single stable module path.

pub use longhouse_core::import_scope::*;
