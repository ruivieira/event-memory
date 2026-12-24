//! Backend and policy traits.

use crate::error::Result;
use crate::model::Scope;
use crate::model::{
    Config, Event, EventId, Hit, HotBlock, NewEvent, NewView, QueryLimits, QueryResult,
    ReadRequest, ReadWindow, SearchRequest, View, ViewFilter, ViewHit, ViewId, ViewQuery,
};

/// Append-only event log (L2).
pub trait EventLog: Send + Sync {
    /// Append one event, returning the stored event with its assigned id.
    fn append(&self, event: NewEvent) -> Result<Event>;

    /// Read a bounded window of events.
    fn read_window(&self, request: &ReadRequest) -> Result<ReadWindow>;

    /// Look up a single event by id.
    fn get_event(&self, id: EventId) -> Result<Option<Event>>;
}

/// Store of derived, citable views (L1).
pub trait ViewStore: Send + Sync {
    /// Create or update a view.
    fn put_view(&self, view: NewView) -> Result<View>;

    /// Publish a rebuilt view, creating it or updating it only while the
    /// stored view belongs to the same session.
    ///
    /// The ownership check must run inside the same write transaction as the
    /// write itself, so concurrent publications of one id to different
    /// sessions cannot both succeed. Returns
    /// [`Error::Conflict`](crate::error::Error::Conflict) when the id is
    /// already stored for a different session.
    fn publish_view(&self, view: NewView) -> Result<View>;

    /// Look up a view by id.
    fn get_view(&self, id: &ViewId) -> Result<Option<View>>;

    /// List views matching a filter, ordered by `(updated_at_ms DESC, id ASC)`.
    fn list_views(&self, filter: &ViewFilter) -> Result<Vec<View>>;

    /// Full-text search over views.
    fn search_views(&self, query: &ViewQuery) -> Result<Vec<ViewHit>>;

    /// Mark a view stale at a caller-supplied timestamp.
    fn mark_stale(&self, id: &ViewId, reason: &str, at_ms: i64) -> Result<()>;

    /// Delete a view and its citations; returns true if a row was deleted.
    fn delete_view(&self, id: &ViewId) -> Result<bool>;
}

/// Retrieval policy over the event log.
pub trait Retrieval: Send + Sync {
    /// Search events.
    fn search(&self, request: &SearchRequest) -> Result<Vec<Hit>>;
}

/// Consolidation policy producing L1 views from L2.
pub trait Consolidation: Send + Sync {
    /// Rebuild derived views for a scope against the log.
    fn rebuild(&self, scope: &Scope, log: &dyn EventLog) -> Result<Vec<View>>;
}

/// Policy rendering L0 hot views under a character budget.
pub trait HotRenderer: Send + Sync {
    /// Render the supplied views within `budget` characters.
    fn render(&self, hot: &[View], budget: usize) -> Result<HotBlock>;
}

/// Optional backend capability: guarded read-only SQL over documented views.
pub trait ReadOnlySql {
    /// Run a single read-only query against the documented views.
    fn query_read_only(&self, sql: &str, limits: QueryLimits) -> Result<QueryResult>;
}

/// Backend configuration accessor used by presets and harnesses.
pub trait HasConfig {
    /// Return the backend configuration.
    fn config(&self) -> &Config;
}
