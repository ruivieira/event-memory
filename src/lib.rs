//! # event-memory
//!
//! A layered agent memory library built on an invariant substrate:
//!
//! - **L2**: an append-only event log (searchable with FTS5 and guarded
//!   read-only SQL in the SQLite backend).
//! - **L1**: derived, citable [`View`]s with [`Citation`]s into L2.
//! - **L0**: deterministic, budgeted hot rendering of views into a prompt
//!   block.
//!
//! Storage, retrieval, consolidation and rendering are replaceable policies
//! composed into a [`MemorySystem`].

#![deny(rust_2018_idioms)]

pub mod error;
pub mod ingest;
pub mod model;
pub mod render;
pub mod system;
pub mod traits;

#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(feature = "sqlite")]
pub mod presets;

#[cfg(feature = "harness")]
pub mod harness;

pub use error::{Error, Result};
pub use model::*;
pub use render::*;
pub use system::*;

#[cfg(feature = "sqlite")]
pub use sqlite::SqliteEventLog;

#[cfg(feature = "sqlite")]
pub use presets::*;
