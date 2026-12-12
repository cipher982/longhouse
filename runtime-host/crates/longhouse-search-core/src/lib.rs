#![forbid(unsafe_code)]
//! Pure Functional Core for Longhouse `searchd`.
//!
//! Zero SQLite, zero Tokio, zero filesystem, zero network. Every domain rule,
//! key layout, visibility predicate, FTS query compiler, excerpt windowing,
//! dense vector scorer, and byte-budget policy lives here as pure functions.

pub mod budget;
pub mod episodes;
pub mod excerpt;
pub mod fts_query;
pub mod fts_structure;
pub mod key;
pub mod publish;
pub mod ranking;
pub mod recall;
pub mod visibility;
