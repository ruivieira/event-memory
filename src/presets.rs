//! Ready-made policies and configured [`MemorySystem`] presets.
//!
//! Presets only wire policies together; every policy remains replaceable via
//! the `with_*` builders on [`MemorySystem`].

use std::fmt;

use crate::error::{Error, Result};
use crate::model::{
    Citation, Hit, ProjectId, ReadRequest, ReadTarget, Scope, SearchRequest, SessionKey, View,
    ViewId, ViewKind, ViewSource,
};
use crate::render::{BudgetedRenderer, DEFAULT_PROJECT_CHARS, DEFAULT_USER_CHARS, NoHotRenderer};
use crate::sqlite::SqliteEventLog;
use crate::system::MemorySystem;
use crate::traits::{Consolidation, EventLog, Retrieval};

/// Retrieval policy backed by the SQLite FTS5 event search.
#[derive(Clone, Debug)]
pub struct Fts5Retrieval {
    log: SqliteEventLog,
}

impl Fts5Retrieval {
    /// Wrap a cloned log handle for search.
    pub fn new(log: SqliteEventLog) -> Self {
        Self { log }
    }
}

impl Retrieval for Fts5Retrieval {
    fn search(&self, request: &SearchRequest) -> Result<Vec<Hit>> {
        self.log.search_events(request)
    }
}

/// Consolidation policy that produces no views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoConsolidation;

impl Consolidation for NoConsolidation {
    fn rebuild(&self, _scope: &Scope, _log: &dyn EventLog) -> Result<Vec<View>> {
        Ok(Vec::new())
    }
}

/// Consolidation policy building one deterministic `summary` view per
/// configured session from event metadata.
///
/// The produced summary cites the session's sequence range and one concrete
/// event id read during the rebuild. A summary rebuilt from a session that is
/// then forgotten and replayed fails to publish, because the original event id
/// no longer exists.
///
/// The `rebuild` scope argument is ignored: this consolidator always rebuilds
/// the summary for the session it was constructed with (returning no views
/// when the session has no events). All events are read through
/// [`EventLog::read_window`] using sequence ranges.
#[derive(Clone, Debug)]
pub struct SessionSummaryConsolidator {
    session_id: SessionKey,
    project_id: Option<ProjectId>,
}

impl SessionSummaryConsolidator {
    /// Build a consolidator for `session_id`.
    pub fn new(session_id: impl Into<SessionKey>) -> Self {
        Self {
            session_id: session_id.into(),
            project_id: None,
        }
    }

    /// Attach a project id to the produced summary view.
    pub fn with_project_id(mut self, project_id: impl Into<ProjectId>) -> Self {
        self.project_id = Some(project_id.into());
        self
    }
}

impl Consolidation for SessionSummaryConsolidator {
    fn rebuild(&self, _scope: &Scope, log: &dyn EventLog) -> Result<Vec<View>> {
        let events = match read_all_session_events(log, &self.session_id) {
            Ok(events) => events,
            Err(Error::NotFound(_)) => return Ok(Vec::new()),
            Err(other) => return Err(other),
        };
        if events.is_empty() {
            return Ok(Vec::new());
        }

        let count = events.len();
        let min_seq = events
            .iter()
            .map(|event| event.seq)
            .min()
            .unwrap_or_default();
        let max_seq = events
            .iter()
            .map(|event| event.seq)
            .max()
            .unwrap_or_default();
        let first_ts = events.iter().map(|event| event.ts_ms).min().unwrap_or(0);
        let last_ts = events.iter().map(|event| event.ts_ms).max().unwrap_or(0);

        let title = summary_title(&self.session_id, &events);
        let body = summary_body(
            &self.session_id,
            &events,
            count,
            min_seq,
            max_seq,
            first_ts,
            last_ts,
        );

        let id = summary_view_id(&self.session_id);
        let view = View {
            id,
            scope: Scope::Session,
            project_id: self.project_id.clone(),
            session_id: Some(self.session_id.clone()),
            kind: ViewKind::SUMMARY,
            title,
            body,
            tags: Vec::new(),
            // Anchor the summary to a concrete event id from the rebuild so a
            // stale summary cannot be published over a forgotten and replayed
            // session whose sequence range happens to match.
            citations: vec![
                Citation::event(events[0].id),
                Citation::range(self.session_id.clone(), min_seq, max_seq),
            ],
            source: ViewSource::AGENT,
            version: 1,
            created_at_ms: first_ts,
            updated_at_ms: last_ts,
            stale_since: None,
            stale_reason: None,
            expires_at: None,
        };
        Ok(vec![view])
    }
}

/// Read every event of a session using only `read_window` sequence ranges.
fn read_all_session_events(
    log: &dyn EventLog,
    session_id: &SessionKey,
) -> Result<Vec<crate::model::Event>> {
    // `has_more` is local to the requested sequence range, so find the
    // session's last sequence first and page until that sequence is covered.
    let latest = log.read_window(&ReadRequest {
        target: ReadTarget::Recent {
            session_id: session_id.clone(),
            limit: 1,
        },
        max_events: Some(1),
        max_bytes: None,
    })?;
    let Some(max_seq) = latest.events.last().map(|event| event.seq) else {
        return Ok(Vec::new());
    };

    let mut events = Vec::new();
    let mut start: u64 = 0;
    while start <= max_seq {
        // Request the remaining range in one window and let the backend's
        // event and byte caps bound each page. Advancing from the last
        // returned event skips absent sequence numbers instead of scanning
        // them, so sparse sessions cost one page per batch of events rather
        // than one read per window-sized gap.
        let request = ReadRequest {
            target: ReadTarget::Range {
                session_id: session_id.clone(),
                from_seq: start,
                to_seq: max_seq,
            },
            max_events: None,
            max_bytes: None,
        };
        let window = log.read_window(&request)?;
        let Some(last_seq) = window.events.last().map(|event| event.seq) else {
            break;
        };
        events.extend(window.events);
        if last_seq >= max_seq {
            break;
        }
        start = last_seq.saturating_add(1);
    }
    Ok(events)
}

fn summary_view_id(session_id: &SessionKey) -> ViewId {
    const MAX_VIEW_ID_CHARS: usize = 128;
    const PREFIX: &str = "summary:";
    // `_` always starts a two-digit hex escape in encoded session keys, so the
    // `_z` marker (z is not a hex digit) cannot occur in an untruncated key.
    const HASH_MARKER: &str = "_z";

    let mut encoded = String::new();
    for ch in session_id.0.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | ':' | '-') {
            encoded.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for byte in ch.encode_utf8(&mut buf).as_bytes() {
                encoded.push_str(&format!("_{byte:02x}"));
            }
        }
    }

    let raw_len = PREFIX.len() + encoded.chars().count();
    let sanitized = if raw_len <= MAX_VIEW_ID_CHARS {
        format!("{PREFIX}{encoded}")
    } else {
        let suffix = format!(
            "{HASH_MARKER}{}",
            crate::ingest::fnv64_hex(crate::ingest::fnv64(session_id.0.as_bytes()))
        );
        let budget = MAX_VIEW_ID_CHARS - PREFIX.len() - suffix.len();
        let prefix_part: String = encoded.chars().take(budget).collect();
        format!("{PREFIX}{prefix_part}{suffix}")
    };
    ViewId::new(sanitized)
}

fn summary_title(session_id: &SessionKey, events: &[crate::model::Event]) -> String {
    for event in events {
        if let Some(title) = &event.title {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    for event in events {
        let collapsed = event.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            return collapsed.chars().take(80).collect();
        }
    }
    format!("session {session_id}")
}

fn summary_body(
    session_id: &SessionKey,
    events: &[crate::model::Event],
    count: usize,
    min_seq: u64,
    max_seq: u64,
    first_ts: i64,
    last_ts: i64,
) -> String {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for event in events {
        let key = event.kind.as_str().to_owned();
        if let Some(entry) = counts.iter_mut().find(|(kind, _)| *kind == key) {
            entry.1 += 1;
        } else {
            counts.push((key, 1));
        }
    }
    counts.sort_by(|a, b| a.0.cmp(&b.0));
    let kinds = counts
        .iter()
        .map(|(kind, n)| format!("{kind}={n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut body = format!(
        "Session {session_id}: {count} events, seq {min_seq}..{max_seq}, ts {first_ts}..{last_ts}"
    );
    if !kinds.is_empty() {
        body.push_str("; kinds: ");
        body.push_str(&kinds);
    }
    body
}

/// Consolidation policy wrapping a host callback (for example an LLM-backed
/// review or dreaming pass). The crate itself makes no model calls.
pub struct CallbackConsolidator<F> {
    callback: F,
}

impl<F> CallbackConsolidator<F> {
    /// Wrap a callback `Fn(&Scope, &dyn EventLog) -> Result<Vec<View>, Error>`.
    pub fn new(callback: F) -> Self {
        Self { callback }
    }
}

impl<F: Clone> Clone for CallbackConsolidator<F> {
    fn clone(&self) -> Self {
        Self {
            callback: self.callback.clone(),
        }
    }
}

impl<F> fmt::Debug for CallbackConsolidator<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallbackConsolidator").finish()
    }
}

impl<F> Consolidation for CallbackConsolidator<F>
where
    F: Fn(&Scope, &dyn EventLog) -> Result<Vec<View>> + Send + Sync,
{
    fn rebuild(&self, scope: &Scope, log: &dyn EventLog) -> Result<Vec<View>> {
        (self.callback)(scope, log)
    }
}

/// Preset: a searchable raw event log with no hot rendering.
pub fn raw_log(
    log: SqliteEventLog,
) -> MemorySystem<SqliteEventLog, Fts5Retrieval, NoConsolidation, NoHotRenderer> {
    MemorySystem::new(
        log.clone(),
        Fts5Retrieval::new(log),
        NoConsolidation,
        NoHotRenderer,
    )
}

/// Preset: raw log plus budgeted hot rendering of `fact` views.
pub fn fact_store(
    log: SqliteEventLog,
) -> MemorySystem<SqliteEventLog, Fts5Retrieval, NoConsolidation, BudgetedRenderer> {
    raw_log(log).with_hot_renderer(BudgetedRenderer::new(
        DEFAULT_PROJECT_CHARS,
        DEFAULT_USER_CHARS,
    ))
}

/// Preset: raw log plus the host's chosen consolidator and budgeted hot
/// rendering. No background work is scheduled by default.
pub fn layered<C: Consolidation + 'static>(
    log: SqliteEventLog,
    consolidator: C,
) -> MemorySystem<SqliteEventLog, Fts5Retrieval, C, BudgetedRenderer> {
    raw_log(log)
        .with_consolidation(consolidator)
        .with_hot_renderer(BudgetedRenderer::new(
            DEFAULT_PROJECT_CHARS,
            DEFAULT_USER_CHARS,
        ))
}
