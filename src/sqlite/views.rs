//! Views, citations, stale marking, session forgetting and citation
//! verification.
//!
//! # Timestamp policy
//!
//! The crate never reads the wall clock; callers supply timestamps.
//!
//! - **New view**: `created_at_ms = created_at_ms.or(updated_at_ms).unwrap_or(0)`
//!   and `updated_at_ms = updated_at_ms.or(created_at_ms).unwrap_or(0)`.
//! - **Updated view**: `created_at_ms` is always preserved from the existing
//!   row (a caller-supplied `created_at_ms` on update is ignored), and
//!   `updated_at_ms = updated_at_ms.or(created_at_ms).unwrap_or(existing.updated_at_ms)`.
//!
//! Updating an existing view increments `version`, updates `updated_at_ms`,
//! replaces its citations, clears `stale_since`/`stale_reason`, and stores
//! `source` and `tags` verbatim (tags as a JSON array string).
//!
//! # Citations
//!
//! A citation is either a **single-event citation** (`event_id` set, optional
//! `span_start`/`span_end`, no range fields) or a **sequence range**
//! (`session_id`, `from_seq` and `to_seq` all set, no `event_id` or span
//! fields). Mixed or incomplete shapes are rejected with
//! [`Error::InvalidCitation`]; citations whose target does not exist are
//! rejected with [`Error::CitationMissing`]. Event-citation spans are
//! character offsets into the event `text` and must satisfy
//! `span_start <= span_end <= text.chars().count()`.

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use crate::error::{Error, Result};
use crate::model::{
    Citation, EventId, ForgetMode, ForgetReport, NewView, ProjectId, Scope, SessionKey, View,
    ViewFilter, ViewHit, ViewId, ViewQuery, is_valid_view_id,
};
use crate::traits::ViewStore;

use super::SqliteEventLog;
use super::search::{
    SnippetMatcher, build_fts_query, clamp_search_limit, like_pattern, make_snippet,
};

const VIEW_COLUMNS: &str = "v.id, v.scope, v.project_id, v.session_id, v.kind, v.title, \
     v.body, v.tags, v.source, v.version, v.created_at_ms, v.updated_at_ms, v.stale_since, \
     v.stale_reason, v.expires_at";

fn view_from_row(row: &Row<'_>) -> rusqlite::Result<View> {
    let scope_text: String = row.get(1)?;
    let scope = scope_text.parse::<Scope>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
    })?;
    let tags_text: String = row.get(7)?;
    let tags: Vec<String> = serde_json::from_str(&tags_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(View {
        id: ViewId(row.get(0)?),
        scope,
        project_id: row.get::<_, Option<String>>(2)?.map(ProjectId),
        session_id: row.get::<_, Option<String>>(3)?.map(SessionKey),
        kind: row.get::<_, String>(4)?.into(),
        title: row.get(5)?,
        body: row.get(6)?,
        tags,
        citations: Vec::new(),
        source: row.get::<_, String>(8)?.into(),
        version: row.get::<_, i64>(9)? as u64,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
        stale_since: row.get(12)?,
        stale_reason: row.get(13)?,
        expires_at: row.get(14)?,
    })
}

fn citation_from_row(row: &Row<'_>) -> rusqlite::Result<Citation> {
    Ok(Citation {
        event_id: row.get::<_, Option<i64>>(0)?.map(EventId),
        session_id: row.get::<_, Option<String>>(1)?.map(SessionKey),
        from_seq: row.get::<_, Option<i64>>(2)?.map(|value| value as u64),
        to_seq: row.get::<_, Option<i64>>(3)?.map(|value| value as u64),
        span_start: row.get::<_, Option<i64>>(4)?.map(|value| value as u32),
        span_end: row.get::<_, Option<i64>>(5)?.map(|value| value as u32),
    })
}

fn load_citations(conn: &Connection, view_id: &str) -> Result<Vec<Citation>> {
    let mut stmt = conn.prepare(
        "SELECT event_id, session_id, from_seq, to_seq, span_start, span_end
         FROM citations WHERE view_id = ?1 ORDER BY idx ASC",
    )?;
    let rows = stmt.query_map(params![view_id], citation_from_row)?;
    let mut citations = Vec::new();
    for row in rows {
        citations.push(row?);
    }
    Ok(citations)
}

fn load_view(conn: &Connection, id: &str) -> Result<Option<View>> {
    let sql = format!("SELECT {VIEW_COLUMNS} FROM views v WHERE v.id = ?1");
    let mut view = conn
        .query_row(&sql, params![id], view_from_row)
        .optional()?;
    if let Some(view) = &mut view {
        view.citations = load_citations(conn, id)?;
    }
    Ok(view)
}

fn validate_view_shape(view: &NewView) -> Result<()> {
    if !is_valid_view_id(&view.id.0) {
        return Err(Error::InvalidInput(format!(
            "invalid view id `{}`: expected [A-Za-z0-9._:-]{{1,128}}",
            view.id
        )));
    }
    match view.scope {
        Scope::Project => {
            if view.project_id.is_none() {
                return Err(Error::InvalidInput(
                    "project-scoped view requires a project_id".to_owned(),
                ));
            }
        }
        Scope::Session => {
            if view.session_id.is_none() {
                return Err(Error::InvalidInput(
                    "session-scoped view requires a session_id".to_owned(),
                ));
            }
        }
        Scope::User => {
            if view.project_id.is_some() || view.session_id.is_some() {
                return Err(Error::InvalidInput(
                    "user-scoped view must not set project_id or session_id".to_owned(),
                ));
            }
        }
    }
    Ok(())
}

fn validate_citation(conn: &Connection, citation: &Citation, index: usize) -> Result<()> {
    let has_range =
        citation.session_id.is_some() || citation.from_seq.is_some() || citation.to_seq.is_some();
    let has_span = citation.span_start.is_some() || citation.span_end.is_some();

    if let Some(event_id) = citation.event_id {
        if has_range {
            return Err(Error::InvalidCitation(format!(
                "citation #{index}: single-event citation must not set session_id, from_seq or to_seq"
            )));
        }
        let text: Option<String> = conn
            .query_row(
                "SELECT text FROM events WHERE id = ?1",
                params![event_id.0],
                |row| row.get(0),
            )
            .optional()?;
        let Some(text) = text else {
            return Err(Error::CitationMissing(format!(
                "citation #{index}: event {event_id} does not exist"
            )));
        };
        match (citation.span_start, citation.span_end) {
            (None, None) => {}
            (Some(start), Some(end)) => {
                if start > end {
                    return Err(Error::InvalidCitation(format!(
                        "citation #{index}: span start {start} is after span end {end}"
                    )));
                }
                let chars = text.chars().count();
                if end as usize > chars {
                    return Err(Error::InvalidCitation(format!(
                        "citation #{index}: span end {end} exceeds event text length {chars}"
                    )));
                }
            }
            _ => {
                return Err(Error::InvalidCitation(format!(
                    "citation #{index}: span_start and span_end must be set together"
                )));
            }
        }
        return Ok(());
    }

    // No event id: only a complete session sequence range is valid.
    match (
        citation.session_id.as_ref(),
        citation.from_seq,
        citation.to_seq,
    ) {
        (Some(session_id), Some(from_seq), Some(to_seq)) => {
            if has_span {
                return Err(Error::InvalidCitation(format!(
                    "citation #{index}: range citation must not set span_start or span_end"
                )));
            }
            if from_seq > to_seq {
                return Err(Error::InvalidCitation(format!(
                    "citation #{index}: range start {from_seq} is after end {to_seq}"
                )));
            }
            let Some((from_seq_db, to_seq_db)) = super::seq_range_bounds(from_seq, to_seq) else {
                return Err(Error::CitationMissing(format!(
                    "citation #{index}: no events in session {session_id} between seq {from_seq} and {to_seq}"
                )));
            };
            let exists: i64 = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM events
                 WHERE session_id = ?1 AND seq >= ?2 AND seq <= ?3)",
                params![session_id.0, from_seq_db, to_seq_db],
                |row| row.get(0),
            )?;
            if exists == 0 {
                return Err(Error::CitationMissing(format!(
                    "citation #{index}: no events in session {session_id} between seq {from_seq} and {to_seq}"
                )));
            }
            Ok(())
        }
        _ => Err(Error::InvalidCitation(format!(
            "citation #{index}: citation must cite either one event or a complete session range"
        ))),
    }
}

/// Clamp accepted citation bounds to SQLite's signed storage domain once, so
/// a view returned by `put_view` reports exactly what is stored and later
/// reads return the same citations.
fn normalize_citation(citation: &Citation) -> Citation {
    Citation {
        event_id: citation.event_id,
        session_id: citation.session_id.clone(),
        from_seq: citation.from_seq.map(|seq| super::stored_seq(seq) as u64),
        to_seq: citation.to_seq.map(|seq| super::stored_seq(seq) as u64),
        span_start: citation.span_start,
        span_end: citation.span_end,
    }
}

/// Ownership rule applied when the target id is already stored.
enum Ownership {
    /// Replace whatever is stored: `put_view` update semantics.
    Any,
    /// Update only while the stored session matches, failing with
    /// [`Error::Conflict`] otherwise: `publish_view` semantics.
    SameSession,
}

fn put_view_impl(log: &SqliteEventLog, view: NewView, ownership: Ownership) -> Result<View> {
    validate_view_shape(&view)?;
    let tags_json = serde_json::to_string(&view.tags)?;

    let (version, created_at_ms, updated_at_ms, citations) = log.with_transaction(|tx| {
        for (index, citation) in view.citations.iter().enumerate() {
            validate_citation(tx, citation, index)?;
        }
        let citations: Vec<Citation> = view.citations.iter().map(normalize_citation).collect();

        let existing: Option<(i64, i64, i64, Option<String>)> = tx
            .query_row(
                "SELECT version, created_at_ms, updated_at_ms, session_id FROM views WHERE id = ?1",
                params![view.id.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;

        // The ownership check runs inside the same transaction as the write
        // below, so two concurrent publications of one id to different
        // sessions cannot both pass it: whichever transaction runs second
        // sees the winner's session and conflicts instead of overwriting.
        if let Ownership::SameSession = ownership
            && let Some((_, _, _, stored_session)) = &existing
            && stored_session.as_deref()
                != view.session_id.as_ref().map(|session| session.0.as_str())
        {
            return Err(Error::Conflict(format!(
                "view {} is already stored for session {}, publishing would overwrite it",
                view.id,
                stored_session.as_deref().unwrap_or("<none>"),
            )));
        }

        let (version, created_at_ms, updated_at_ms) = match existing {
            Some((existing_version, existing_created, existing_updated, _)) => {
                let version = existing_version as u64 + 1;
                let updated = view
                    .updated_at_ms
                    .or(view.created_at_ms)
                    .unwrap_or(existing_updated);
                tx.execute(
                    "UPDATE views
                     SET scope = ?1, project_id = ?2, session_id = ?3, kind = ?4, title = ?5,
                         body = ?6, tags = ?7, source = ?8, version = ?9, created_at_ms = ?10,
                         updated_at_ms = ?11, stale_since = NULL, stale_reason = NULL,
                         expires_at = ?12
                     WHERE id = ?13",
                    params![
                        view.scope.as_str(),
                        view.project_id.as_ref().map(|p| p.0.as_str()),
                        view.session_id.as_ref().map(|s| s.0.as_str()),
                        view.kind.as_str(),
                        view.title,
                        view.body,
                        tags_json,
                        view.source.as_str(),
                        version as i64,
                        existing_created,
                        updated,
                        view.expires_at,
                        view.id.0,
                    ],
                )?;
                tx.execute(
                    "DELETE FROM citations WHERE view_id = ?1",
                    params![view.id.0],
                )?;
                (version, existing_created, updated)
            }
            None => {
                let version = 1u64;
                let created = view.created_at_ms.or(view.updated_at_ms).unwrap_or(0);
                let updated = view.updated_at_ms.or(view.created_at_ms).unwrap_or(0);
                tx.execute(
                    "INSERT INTO views
                        (id, scope, project_id, session_id, kind, title, body, tags, source,
                         version, created_at_ms, updated_at_ms, stale_since, stale_reason,
                         expires_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, NULL, ?13)",
                    params![
                        view.id.0,
                        view.scope.as_str(),
                        view.project_id.as_ref().map(|p| p.0.as_str()),
                        view.session_id.as_ref().map(|s| s.0.as_str()),
                        view.kind.as_str(),
                        view.title,
                        view.body,
                        tags_json,
                        view.source.as_str(),
                        version as i64,
                        created,
                        updated,
                        view.expires_at,
                    ],
                )?;
                (version, created, updated)
            }
        };

        for (index, citation) in citations.iter().enumerate() {
            tx.execute(
                "INSERT INTO citations
                    (view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    view.id.0,
                    index as i64,
                    citation.event_id.map(|id| id.0),
                    citation.session_id.as_ref().map(|s| s.0.as_str()),
                    citation.from_seq.map(super::stored_seq),
                    citation.to_seq.map(super::stored_seq),
                    citation.span_start.map(|value| value as i64),
                    citation.span_end.map(|value| value as i64),
                ],
            )?;
        }

        Ok((version, created_at_ms, updated_at_ms, citations))
    })?;

    Ok(View {
        id: view.id,
        scope: view.scope,
        project_id: view.project_id,
        session_id: view.session_id,
        kind: view.kind,
        title: view.title,
        body: view.body,
        tags: view.tags,
        citations,
        source: view.source,
        version,
        created_at_ms,
        updated_at_ms,
        stale_since: None,
        stale_reason: None,
        expires_at: view.expires_at,
    })
}

fn push_view_filters(sql: &mut String, params: &mut Vec<Value>, filter: &ViewFilter) {
    if let Some(scope) = filter.scope {
        params.push(Value::Text(scope.as_str().to_owned()));
        sql.push_str(&format!(" AND v.scope = ?{}", params.len()));
    }
    if let Some(project_id) = &filter.project_id {
        params.push(Value::Text(project_id.0.clone()));
        sql.push_str(&format!(" AND v.project_id = ?{}", params.len()));
    }
    if let Some(session_id) = &filter.session_id {
        params.push(Value::Text(session_id.0.clone()));
        sql.push_str(&format!(" AND v.session_id = ?{}", params.len()));
    }
    if let Some(kind) = &filter.kind {
        params.push(Value::Text(kind.as_str().to_owned()));
        sql.push_str(&format!(" AND v.kind = ?{}", params.len()));
    }
    if let Some(source) = &filter.source {
        params.push(Value::Text(source.as_str().to_owned()));
        sql.push_str(&format!(" AND v.source = ?{}", params.len()));
    }
    if !filter.include_stale {
        sql.push_str(" AND v.stale_since IS NULL");
    }
}

fn list_views_impl(log: &SqliteEventLog, filter: &ViewFilter) -> Result<Vec<View>> {
    let mut sql = format!("SELECT {VIEW_COLUMNS} FROM views v WHERE 1 = 1");
    let mut params = Vec::new();
    push_view_filters(&mut sql, &mut params, filter);
    sql.push_str(" ORDER BY v.updated_at_ms DESC, v.id ASC");

    log.with_transaction(|tx| {
        let mut stmt = tx.prepare(&sql)?;
        let mut views = stmt
            .query_map(params_from_iter(params), view_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for view in &mut views {
            view.citations = load_citations(tx, &view.id.0)?;
        }
        Ok(views)
    })
}

fn search_views_impl(log: &SqliteEventLog, query: &ViewQuery) -> Result<Vec<ViewHit>> {
    let query_text = query.text.trim();
    if query_text.is_empty() {
        return Ok(Vec::new());
    }
    if query_text.contains('\0') {
        return Err(Error::InvalidInput(
            "search text must not contain NUL".to_owned(),
        ));
    }
    let limit = clamp_search_limit(query.limit, log.config());
    if limit == 0 {
        return Ok(Vec::new());
    }
    let snippet_chars = log.config().snippet_chars;
    let conn = log.lock();
    let mut hits = Vec::new();
    if let Some(fts_query) = build_fts_query(query_text) {
        hits = query_views_fts(&conn, &fts_query, query, query_text, limit, snippet_chars)?;
    }
    if hits.is_empty() {
        hits = query_views_like(&conn, query_text, query, limit, snippet_chars)?;
    }
    Ok(hits)
}

struct RawViewHit {
    id: String,
    scope: String,
    project_id: Option<String>,
    kind: String,
    title: String,
    body: String,
    version: i64,
    stale_since: Option<i64>,
    score: f64,
}

fn query_views_fts(
    conn: &Connection,
    fts_query: &str,
    query: &ViewQuery,
    query_text: &str,
    limit: usize,
    snippet_chars: usize,
) -> Result<Vec<ViewHit>> {
    let mut sql = String::from(
        "SELECT v.id, v.scope, v.project_id, v.kind, v.title, v.body, v.version, v.stale_since, \
                -bm25(view_fts, 10.0, 1.0, 3.0) AS score \
         FROM view_fts JOIN views v ON v.rowid = view_fts.rowid \
         WHERE view_fts MATCH ?1",
    );
    let mut params = vec![Value::Text(fts_query.to_owned())];
    push_view_filters(&mut sql, &mut params, &query.filter);
    sql.push_str(" ORDER BY score DESC, v.updated_at_ms DESC, v.id ASC");
    params.push(Value::Integer(limit as i64));
    sql.push_str(&format!(" LIMIT ?{}", params.len()));

    let mut stmt = conn.prepare(&sql)?;
    let raw = stmt
        .query_map(params_from_iter(params), |row| {
            Ok(RawViewHit {
                id: row.get(0)?,
                scope: row.get(1)?,
                project_id: row.get(2)?,
                kind: row.get(3)?,
                title: row.get(4)?,
                body: row.get(5)?,
                version: row.get(6)?,
                stale_since: row.get(7)?,
                score: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    convert_view_hits(raw, query_text, snippet_chars, SnippetMatcher::Fts)
}

fn query_views_like(
    conn: &Connection,
    query_text: &str,
    query: &ViewQuery,
    limit: usize,
    snippet_chars: usize,
) -> Result<Vec<ViewHit>> {
    let mut sql = String::from(
        "SELECT v.id, v.scope, v.project_id, v.kind, v.title, v.body, v.version, \
                v.stale_since, 0.0 AS score \
         FROM views v \
         WHERE (v.title LIKE ?1 ESCAPE '\\' OR v.body LIKE ?1 ESCAPE '\\' \
                OR v.tags LIKE ?1 ESCAPE '\\')",
    );
    let mut params = vec![Value::Text(like_pattern(query_text))];
    push_view_filters(&mut sql, &mut params, &query.filter);
    sql.push_str(" ORDER BY v.updated_at_ms DESC, v.id ASC");
    params.push(Value::Integer(limit as i64));
    sql.push_str(&format!(" LIMIT ?{}", params.len()));

    let mut stmt = conn.prepare(&sql)?;
    let raw = stmt
        .query_map(params_from_iter(params), |row| {
            Ok(RawViewHit {
                id: row.get(0)?,
                scope: row.get(1)?,
                project_id: row.get(2)?,
                kind: row.get(3)?,
                title: row.get(4)?,
                body: row.get(5)?,
                version: row.get(6)?,
                stale_since: row.get(7)?,
                score: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    convert_view_hits(raw, query_text, snippet_chars, SnippetMatcher::Literal)
}

fn convert_view_hits(
    raw: Vec<RawViewHit>,
    query_text: &str,
    snippet_chars: usize,
    matcher: SnippetMatcher,
) -> Result<Vec<ViewHit>> {
    raw.into_iter()
        .map(|row| {
            let snippet = make_snippet(
                Some(&row.title),
                &row.body,
                query_text,
                snippet_chars,
                matcher,
            );
            Ok(ViewHit {
                id: ViewId(row.id),
                scope: row.scope.parse::<Scope>()?,
                project_id: row.project_id.map(ProjectId),
                kind: row.kind.into(),
                title: row.title,
                snippet,
                score: row.score,
                version: row.version as u64,
                stale: row.stale_since.is_some(),
            })
        })
        .collect()
}

impl ViewStore for SqliteEventLog {
    fn put_view(&self, view: NewView) -> Result<View> {
        put_view_impl(self, view, Ownership::Any)
    }

    fn publish_view(&self, view: NewView) -> Result<View> {
        put_view_impl(self, view, Ownership::SameSession)
    }

    fn get_view(&self, id: &ViewId) -> Result<Option<View>> {
        self.with_transaction(|tx| load_view(tx, &id.0))
    }

    fn list_views(&self, filter: &ViewFilter) -> Result<Vec<View>> {
        list_views_impl(self, filter)
    }

    fn search_views(&self, query: &ViewQuery) -> Result<Vec<ViewHit>> {
        search_views_impl(self, query)
    }

    fn mark_stale(&self, id: &ViewId, reason: &str, at_ms: i64) -> Result<()> {
        let conn = self.lock();
        let changed = conn.execute(
            "UPDATE views SET stale_since = ?1, stale_reason = ?2 WHERE id = ?3",
            params![at_ms, reason, id.0],
        )?;
        if changed == 0 {
            Err(Error::NotFound(format!("view {id}")))
        } else {
            Ok(())
        }
    }

    fn delete_view(&self, id: &ViewId) -> Result<bool> {
        let conn = self.lock();
        let changed = conn.execute("DELETE FROM views WHERE id = ?1", params![id.0])?;
        Ok(changed > 0)
    }
}

struct RawCitation {
    view_id: String,
    idx: i64,
    event_id: Option<i64>,
    session_id: Option<String>,
    from_seq: Option<i64>,
    to_seq: Option<i64>,
    span_start: Option<i64>,
    span_end: Option<i64>,
}

impl SqliteEventLog {
    /// Forget a session: delete its events and citation rows (event citations
    /// cascade with the events; range citations with `session_id` are removed
    /// explicitly).
    ///
    /// In [`ForgetMode::MarkStale`], views that cited the session's events,
    /// whose citation `session_id` matches, or that are session-scoped for the
    /// session are marked stale with the deterministic timestamp
    /// `MAX(ts_ms)` of the session's events (or `0` when there are none) and
    /// reason `session {session_id} forgotten`. In [`ForgetMode::DeleteViews`]
    /// those views are deleted instead (their citations cascade).
    ///
    /// `ForgetReport::citations` counts every citation row removed, whether
    /// directly, via event deletion or via view deletion. A session with no
    /// events, no citations with that `session_id` and no session-scoped views
    /// yields [`Error::NotFound`].
    pub fn forget_session(
        &self,
        session_id: &SessionKey,
        mode: ForgetMode,
    ) -> Result<ForgetReport> {
        self.with_transaction(|tx| {
            let exists: i64 = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1)
                    OR EXISTS(SELECT 1 FROM citations WHERE session_id = ?1)
                    OR EXISTS(SELECT 1 FROM views WHERE scope = 'session' AND session_id = ?1)",
                params![session_id.0],
                |row| row.get(0),
            )?;
            if exists == 0 {
                return Err(Error::NotFound(format!("session {session_id}")));
            }

            let stale_at: i64 = tx.query_row(
                "SELECT COALESCE(MAX(ts_ms), 0) FROM events WHERE session_id = ?1",
                params![session_id.0],
                |row| row.get(0),
            )?;
            let reason = format!("session {session_id} forgotten");

            let affected: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT v.id
                     FROM views v
                     LEFT JOIN citations c ON c.view_id = v.id
                     LEFT JOIN events e ON e.id = c.event_id
                     WHERE e.session_id = ?1
                        OR c.session_id = ?1
                        OR (v.scope = 'session' AND v.session_id = ?1)",
                )?;
                let rows = stmt.query_map(params![session_id.0], |row| row.get::<_, String>(0))?;
                let mut ids = Vec::new();
                for row in rows {
                    ids.push(row?);
                }
                ids
            };

            let citations_before: i64 =
                tx.query_row("SELECT COUNT(*) FROM citations", [], |row| row.get(0))?;

            let events_deleted = tx.execute(
                "DELETE FROM events WHERE session_id = ?1",
                params![session_id.0],
            )?;
            tx.execute(
                "DELETE FROM citations WHERE session_id = ?1",
                params![session_id.0],
            )?;

            let (views_staled, views_deleted) = match mode {
                ForgetMode::MarkStale => {
                    let mut staled = 0usize;
                    for id in &affected {
                        staled += tx.execute(
                            "UPDATE views SET stale_since = ?1, stale_reason = ?2 WHERE id = ?3",
                            params![stale_at, reason, id],
                        )?;
                    }
                    (staled, 0)
                }
                ForgetMode::DeleteViews => {
                    let mut deleted = 0usize;
                    for id in &affected {
                        deleted += tx.execute("DELETE FROM views WHERE id = ?1", params![id])?;
                    }
                    (0, deleted)
                }
            };

            let citations_after: i64 =
                tx.query_row("SELECT COUNT(*) FROM citations", [], |row| row.get(0))?;
            let citations_deleted = citations_before.saturating_sub(citations_after) as usize;

            Ok(ForgetReport {
                events: events_deleted,
                citations: citations_deleted,
                views_staled,
                views_deleted,
            })
        })
    }

    /// Verify every citation row resolves against the event log.
    ///
    /// Returns human-readable descriptions of dangling or malformed citations
    /// (missing events, ranges with no matching events, incomplete or mixed
    /// citation shapes, and out-of-bounds spans), ordered by `(view_id, idx)`.
    /// An empty vector means every citation is healthy.
    pub fn verify_citations(&self) -> Result<Vec<String>> {
        let conn = self.lock();
        let raw: Vec<RawCitation> = {
            let mut stmt = conn.prepare(
                "SELECT view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end
                 FROM citations ORDER BY view_id ASC, idx ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok(RawCitation {
                    view_id: row.get(0)?,
                    idx: row.get(1)?,
                    event_id: row.get(2)?,
                    session_id: row.get(3)?,
                    from_seq: row.get(4)?,
                    to_seq: row.get(5)?,
                    span_start: row.get(6)?,
                    span_end: row.get(7)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };

        let mut problems = Vec::new();
        for citation in raw {
            let label = format!("view {} citation #{}", citation.view_id, citation.idx);
            let has_range_fields = citation.session_id.is_some()
                || citation.from_seq.is_some()
                || citation.to_seq.is_some();
            let has_span = citation.span_start.is_some() || citation.span_end.is_some();

            if let Some(event_id) = citation.event_id {
                if has_range_fields {
                    problems.push(format!(
                        "{label}: event citation also sets session_id/from_seq/to_seq"
                    ));
                    continue;
                }
                match (citation.span_start, citation.span_end) {
                    (Some(start), Some(end)) if start < 0 || end < 0 => {
                        problems.push(format!(
                            "{label}: span offsets must be nonnegative (start {start}, end {end})"
                        ));
                    }
                    (Some(start), Some(end)) if start > end => {
                        problems.push(format!(
                            "{label}: span start {start} is after span end {end}"
                        ));
                    }
                    (Some(_), None) | (None, Some(_)) => {
                        problems.push(format!("{label}: incomplete span"));
                    }
                    _ => {}
                }
                let text: Option<String> = conn
                    .query_row(
                        "SELECT text FROM events WHERE id = ?1",
                        params![event_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                match text {
                    None => problems.push(format!("{label}: event {event_id} is missing")),
                    Some(text) => {
                        if let (Some(start), Some(end)) = (citation.span_start, citation.span_end)
                            && start >= 0
                            && end >= 0
                            && start <= end
                        {
                            let chars = text.chars().count() as i64;
                            if end > chars {
                                problems.push(format!(
                                    "{label}: span end {end} exceeds event text length {chars}"
                                ));
                            }
                        }
                    }
                }
            } else {
                match (citation.session_id, citation.from_seq, citation.to_seq) {
                    (Some(session_id), Some(from_seq), Some(to_seq)) => {
                        if has_span {
                            problems.push(format!(
                                "{label}: range citation also sets span_start/span_end"
                            ));
                            continue;
                        }
                        if from_seq < 0 || to_seq < 0 {
                            problems.push(format!(
                                "{label}: range bounds must be nonnegative (from {from_seq}, to {to_seq})"
                            ));
                            continue;
                        }
                        if from_seq > to_seq {
                            problems.push(format!(
                                "{label}: range start {from_seq} is after end {to_seq}"
                            ));
                            continue;
                        }
                        let exists: i64 = conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM events
                             WHERE session_id = ?1 AND seq >= ?2 AND seq <= ?3)",
                            params![session_id, from_seq, to_seq],
                            |row| row.get(0),
                        )?;
                        if exists == 0 {
                            problems.push(format!(
                                "{label}: range {session_id}:{from_seq}..{to_seq} has no events"
                            ));
                        }
                    }
                    _ => problems.push(format!("{label}: citation has no valid target")),
                }
            }
        }
        Ok(problems)
    }
}
