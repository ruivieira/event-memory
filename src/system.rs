//! Composition of storage and policies into a [`MemorySystem`].

use crate::error::{Error, Result};
use crate::model::{
    Event, EventId, Hit, HotBlock, HotScope, NewEvent, NewView, QueryLimits, QueryResult,
    ReadRequest, ReadWindow, Scope, SearchRequest, View, ViewFilter, ViewHit, ViewId, ViewQuery,
};
use crate::traits::{Consolidation, EventLog, HotRenderer, ReadOnlySql, Retrieval, ViewStore};

/// A memory system composed of a log store, a retrieval policy, a
/// consolidation policy and a hot renderer.
#[derive(Clone)]
pub struct MemorySystem<L, R, C, H> {
    log: L,
    retrieval: R,
    consolidation: C,
    renderer: H,
}

impl<L, R, C, H> MemorySystem<L, R, C, H> {
    /// Compose a system from its parts.
    pub fn new(log: L, retrieval: R, consolidation: C, renderer: H) -> Self {
        Self {
            log,
            retrieval,
            consolidation,
            renderer,
        }
    }

    /// Return the underlying store.
    pub fn store(&self) -> &L {
        &self.log
    }

    /// Swap the retrieval policy.
    pub fn with_retrieval<R2>(self, retrieval: R2) -> MemorySystem<L, R2, C, H> {
        MemorySystem {
            log: self.log,
            retrieval,
            consolidation: self.consolidation,
            renderer: self.renderer,
        }
    }

    /// Swap the consolidation policy.
    pub fn with_consolidation<C2>(self, consolidation: C2) -> MemorySystem<L, R, C2, H> {
        MemorySystem {
            log: self.log,
            retrieval: self.retrieval,
            consolidation,
            renderer: self.renderer,
        }
    }

    /// Swap the hot renderer.
    pub fn with_hot_renderer<H2>(self, renderer: H2) -> MemorySystem<L, R, C, H2> {
        MemorySystem {
            log: self.log,
            retrieval: self.retrieval,
            consolidation: self.consolidation,
            renderer,
        }
    }
}

impl<L, R, C, H> MemorySystem<L, R, C, H>
where
    L: EventLog + ViewStore + 'static,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    /// Append an event to the log.
    pub fn append(&self, event: NewEvent) -> Result<Event> {
        self.log.append(event)
    }

    /// Look up a single event by id.
    pub fn get_event(&self, id: EventId) -> Result<Option<Event>> {
        self.log.get_event(id)
    }

    /// Read a bounded window of events.
    pub fn read_window(&self, request: &ReadRequest) -> Result<ReadWindow> {
        self.log.read_window(request)
    }

    /// Search events with the retrieval policy.
    pub fn search(&self, request: &SearchRequest) -> Result<Vec<Hit>> {
        self.retrieval.search(request)
    }

    /// Create or update a view.
    pub fn put_view(&self, view: NewView) -> Result<View> {
        self.log.put_view(view)
    }

    /// Look up a view by id.
    pub fn get_view(&self, id: &ViewId) -> Result<Option<View>> {
        self.log.get_view(id)
    }

    /// List views matching a filter.
    pub fn list_views(&self, filter: &ViewFilter) -> Result<Vec<View>> {
        self.log.list_views(filter)
    }

    /// Mark a view stale at a caller-supplied timestamp.
    pub fn mark_stale(&self, id: &ViewId, reason: &str, at_ms: i64) -> Result<()> {
        self.log.mark_stale(id, reason, at_ms)
    }

    /// Delete a view; returns true when a row was deleted.
    pub fn delete_view(&self, id: &ViewId) -> Result<bool> {
        self.log.delete_view(id)
    }

    /// Full-text search over views.
    pub fn search_views(&self, query: &ViewQuery) -> Result<Vec<ViewHit>> {
        self.log.search_views(query)
    }

    /// Run the consolidation policy and persist every returned view, in order.
    ///
    /// A rebuilt view whose id is already stored for a different session is
    /// rejected with [`Error::Conflict`]. Summary ids are derived from
    /// session keys: distinct keys can collide when a long key is truncated
    /// to a shared prefix plus a 64-bit hash, and persisting the rebuilt
    /// view anyway would replace the other session's stored view, session id
    /// and citations.
    pub fn consolidate(&self, scope: &Scope) -> Result<Vec<View>> {
        let rebuilt = self
            .consolidation
            .rebuild(scope, &self.log as &dyn EventLog)?;
        let mut persisted = Vec::with_capacity(rebuilt.len());
        for view in rebuilt {
            if let Some(existing) = self.log.get_view(&view.id)?
                && existing.session_id != view.session_id
            {
                return Err(Error::Conflict(format!(
                    "view {} is already stored for session {}, consolidating would overwrite it",
                    view.id,
                    existing
                        .session_id
                        .as_ref()
                        .map(|session| session.0.as_str())
                        .unwrap_or("<none>"),
                )));
            }
            persisted.push(self.log.put_view(NewView::from(view))?);
        }
        Ok(persisted)
    }

    /// Render the hot block for `scope` (ignoring view expiry).
    pub fn render_hot(&self, scope: &HotScope) -> Result<HotBlock> {
        self.render_hot_at(scope, None)
    }

    /// Render the hot block for `scope`, treating views with
    /// `expires_at <= now_ms` as expired when `now_ms` is supplied.
    ///
    /// No clock is read: when `now_ms` is `None`, `expires_at` is ignored.
    pub fn render_hot_at(&self, scope: &HotScope, now_ms: Option<i64>) -> Result<HotBlock> {
        let mut views: Vec<View> = Vec::new();

        if scope.user {
            let filter = ViewFilter {
                scope: Some(Scope::User),
                include_stale: false,
                ..ViewFilter::default()
            };
            views.extend(self.log.list_views(&filter)?);
        }

        if scope.project {
            let project_id = scope.project_id.clone().ok_or_else(|| {
                Error::InvalidInput("project scope requested without a project_id".to_owned())
            })?;
            let filter = ViewFilter {
                scope: Some(Scope::Project),
                project_id: Some(project_id),
                include_stale: false,
                ..ViewFilter::default()
            };
            views.extend(self.log.list_views(&filter)?);
        }

        if let Some(session_id) = &scope.session_id {
            let filter = ViewFilter {
                scope: Some(Scope::Session),
                session_id: Some(session_id.clone()),
                include_stale: false,
                ..ViewFilter::default()
            };
            views.extend(self.log.list_views(&filter)?);
        }

        if let Some(kinds) = &scope.kinds {
            views.retain(|view| kinds.contains(&view.kind));
        }

        if let Some(now) = now_ms {
            views.retain(|view| match view.expires_at {
                Some(expires_at) => expires_at > now,
                None => true,
            });
        }

        self.renderer.render(&views, usize::MAX)
    }
}

impl<L, R, C, H> MemorySystem<L, R, C, H>
where
    L: EventLog + ViewStore + ReadOnlySql + 'static,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    /// Forward a guarded read-only SQL query to the backing store.
    pub fn query_read_only(&self, sql: &str, limits: QueryLimits) -> Result<QueryResult> {
        ReadOnlySql::query_read_only(&self.log, sql, limits)
    }
}
