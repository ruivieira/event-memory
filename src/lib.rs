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
//!
//! ## Example
//!
#![cfg_attr(feature = "sqlite", doc = "```")]
#![cfg_attr(not(feature = "sqlite"), doc = "```ignore")]
//! use event_memory::{
//!     BudgetedRenderer, Config, EventLog, Fts5Retrieval, HotScope, MemorySystem, NewEvent, NewView,
//!     NoConsolidation, SqliteEventLog, ViewKind, ViewStore,
//! };
//!
//! # fn main() -> event_memory::Result<()> {
//! let dir = tempfile::tempdir()?;
//! let log = SqliteEventLog::open(dir.path().join("memory.db"), Config::default())?;
//! log.append(
//!     NewEvent::new()
//!         .session_id("s1")
//!         .ts_ms(1_000)
//!         .title("Fix build")
//!         .text("The build failed because the cache was stale."),
//! )?;
//! let view = log.put_view(
//!     NewView::new("fact:build", ViewKind::FACT, "Build cache")
//!         .body("Clear the cache when builds fail.")
//!         .created_at_ms(1_000)
//!         .updated_at_ms(1_000),
//! )?;
//! let system = MemorySystem::new(
//!     log.clone(),
//!     Fts5Retrieval::new(log),
//!     NoConsolidation,
//!     BudgetedRenderer::new(2_200, 1_375),
//! );
//! let block = system.render_hot(&HotScope { user: true, ..HotScope::default() })?;
//! assert_eq!(block.included, vec![view.id]);
//! # Ok(())
//! # }
//! ```
//!
//! The `sqlite` feature (on by default) provides [`SqliteEventLog`]; the
//! optional `harness` feature adds deterministic experiment fixtures and
//! invariant checks.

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
pub use ingest::{IngestReport, JsonlMapper, JsonlRecord, JsonlSource};
pub use model::*;
pub use render::*;
pub use system::*;
pub use traits::*;

#[cfg(feature = "sqlite")]
pub use presets::*;

#[cfg(feature = "sqlite")]
pub use sqlite::{SqliteEventLog, read_only_sql_help};
