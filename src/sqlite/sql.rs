//! Guarded read-only SQL: a single `SELECT` over the documented `v_*` views.
//!
//! Every call opens a fresh `SQLITE_OPEN_READ_ONLY` connection, enables
//! `PRAGMA query_only`, installs an allowlisting authorizer and a progress
//! handler enforcing `timeout_ms`, and then prepares and runs exactly one
//! read-only statement.
//!
//! Error mapping:
//! - empty SQL, multiple statements, non-read-only statements, direct
//!   references to raw backing tables, authorizer denials and SQL syntax
//!   errors are [`Error::QueryRejected`];
//! - a statement interrupted by the timeout progress handler is
//!   [`Error::QueryTimeout`];
//! - any other runtime SQLite failure while stepping rows is reported as
//!   [`Error::QueryRejected`] with the SQLite message;
//! - failures to open the read-only connection itself surface as the
//!   underlying [`Error::Sqlite`].
//!
//! # Synthetic `SQLITE_READ` requests
//!
//! SQLite reports an unreferenced `FROM` table (for example `SELECT count(*)`
//! or a query that only reads a rowid-alias column) as a `SQLITE_READ` with an
//! empty column name and no accessor. When a simple view is flattened, that
//! request names the view's backing table. To keep such queries working over
//! the documented views while denying raw tables, the backing tables of the
//! allowed views are discovered at connect time; an empty-column read is
//! allowed only for them, and any direct reference to such a raw table name in
//! the SQL text is rejected before preparing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde_json::Value;

use super::{SqliteEventLog, open_with_pinned_vfs};
use crate::error::{Error, Result};
use crate::model::{QueryLimits, QueryResult};
use crate::traits::ReadOnlySql;

/// Functions the authorizer permits inside read-only queries.
///
/// Names are compared case-insensitively. Everything else (including
/// `load_extension`, `readfile`, `writefile`, `edit`, `fts3_tokenizer` and
/// unknown functions) is denied.
const SAFE_FUNCTIONS: &[&str] = &[
    "abs",
    "avg",
    "char",
    "coalesce",
    "count",
    "format",
    "group_concat",
    "hex",
    "ifnull",
    "instr",
    "json_array",
    "json_array_length",
    "json_extract",
    "json_object",
    "json_quote",
    "json_type",
    "json_valid",
    "length",
    "like",
    "lower",
    "ltrim",
    "max",
    "min",
    "nullif",
    "printf",
    "quote",
    "replace",
    "round",
    "rtrim",
    "substr",
    "substring",
    "sum",
    "total",
    "trim",
    "typeof",
    "unicode",
    "upper",
];

/// Minimum engine-side ceiling for any single SQLite value produced while
/// running a guarded query. This bounds allocations made inside one function
/// evaluation (for example `printf`/`replace`) independently of the response
/// byte budget, while remaining above typical response budgets so stored
/// values above the response cap still truncate normally.
const MIN_SQL_VALUE_LENGTH_LIMIT: i32 = 16 * 1024 * 1024;

/// Schema help text for the documented views and query limits.
///
/// The text is deterministic: view names, columns, defaults, config caps and
/// disallowed operations.
pub fn read_only_sql_help() -> String {
    format!(
        "\
event-memory guarded read-only SQL

Allowed views and columns (names are case-insensitive):
  v_events(id, session_id, project_id, seq, ts_ms, kind, role, title, text, payload, dedupe_key)
  v_sessions(session_id, project_id, first_ts_ms, last_ts_ms, event_count, min_seq, max_seq)
  v_views(id, scope, project_id, session_id, kind, title, body, tags, source, version, created_at_ms, updated_at_ms, stale_since, stale_reason, expires_at)
  v_citations(view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end)

Allowed statements:
  Exactly one SELECT statement (optionally WITH ... SELECT ...) that reads only
  the views above. Joins, WHERE, GROUP BY, ORDER BY, LIMIT, subqueries, CTEs
  and aggregate functions (for example COUNT(*), SUM, MIN, MAX) are allowed.
  No parameter binding is supported: inline literals instead.
  BLOB values are returned as lowercase hex strings; NULL as JSON null;
  INTEGER as a JSON number, REAL as a JSON number, TEXT as a JSON string.

Limits (per query; explicit limits are capped by config.query):
  max_rows  : 100 rows (default)
  max_bytes : 65536 serialized bytes (default)
  timeout_ms: 1000 milliseconds (default)
  Rows beyond max_rows or max_bytes are dropped and `truncated` is true.

Allowed functions:
  {}

Disallowed:
  INSERT, UPDATE, DELETE, REPLACE, DROP, CREATE, ALTER, ATTACH, DETACH,
  PRAGMA, BEGIN/COMMIT/ROLLBACK, SAVEPOINT, REINDEX, ANALYZE, VACUUM and all
  other non-SELECT actions.
  Direct references to raw tables (events, views, citations, ingest_cursors,
  schema_version), FTS shadow tables (events_fts*, view_fts*) and
  sqlite_master/sqlite_schema are rejected by the authorizer; naming a raw
  backing table directly in the SQL text is rejected before preparing.
  Multiple statements in one call, non-read-only statements, and functions
  outside the allowlist (including load_extension, readfile, writefile, edit
  and fts3_tokenizer).",
        SAFE_FUNCTIONS.join(", ")
    )
}

impl SqliteEventLog {
    /// Run a single guarded read-only query against the documented views.
    ///
    /// Opens a fresh read-only connection (in-memory databases return
    /// [`Error::Unsupported`]), applies `limits.capped(&self.config().query)`
    /// and enforces the allowlist, row/byte limits and timeout described in
    /// [`read_only_sql_help`].
    pub fn query_read_only(&self, sql: &str, limits: QueryLimits) -> Result<QueryResult> {
        if self.is_memory() {
            return Err(Error::Unsupported(
                "guarded read-only SQL is not available for in-memory databases".to_owned(),
            ));
        }

        let config = self.config();
        let effective = limits.capped(&config.query);
        let allowed_views: Vec<String> = config
            .allowed_sql_views
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect();
        let sql = sql.trim();
        if sql.is_empty() {
            return Err(Error::QueryRejected("empty SQL query".to_owned()));
        }

        let read_path = self.verified_read_only_path()?;
        let mut conn = open_with_pinned_vfs(
            &read_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_millis(config.busy_timeout_ms))?;
        // Set query_only before installing the authorizer; the pragma runs on a
        // read-only connection so it cannot write anything.
        conn.execute_batch("PRAGMA query_only=ON;")?;
        // Bind validation to the file this connection actually opened, not
        // only to the pathname checked before opening it.
        self.verify_opened_read_connection(&conn)?;
        // Bound value materialization in SQLite before preparing the query. The
        // ceiling is at least the configured response budget and never below
        // MIN_SQL_VALUE_LENGTH_LIMIT, so stored values above the per-query byte
        // cap still follow the normal truncation path.
        let value_limit = i32::try_from(config.query.max_bytes)
            .unwrap_or(i32::MAX)
            .max(MIN_SQL_VALUE_LENGTH_LIMIT);
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, value_limit)?;

        let backing_tables = discover_backing_tables(&mut conn, &allowed_views);
        let tokens = lex_sql(sql);
        if let Some(raw_table) = raw_table_reference(&tokens, &backing_tables) {
            return Err(Error::QueryRejected(format!(
                "raw table `{raw_table}` is not accessible; query the documented views"
            )));
        }
        let cte_names = cte_names(&tokens);
        if let Some(name) = cte_names
            .iter()
            .find(|name| is_allowed(name, &allowed_views) || is_allowed(name, &backing_tables))
        {
            return Err(Error::QueryRejected(format!(
                "CTE name `{name}` shadows a documented view or raw table"
            )));
        }

        conn.authorizer(Some(move |ctx: AuthContext<'_>| -> Authorization {
            authorize(&ctx, &allowed_views, &backing_tables, &cte_names)
        }))?;

        let start = Instant::now();
        let timed_out = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&timed_out);
        let timeout_ms = effective.timeout_ms;
        conn.progress_handler(
            1000,
            Some(move || {
                if start.elapsed().as_millis() as u64 > timeout_ms {
                    flag.store(true, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            }),
        )?;

        let mut stmt = conn.prepare(sql).map_err(map_prepare_error)?;
        if !stmt.readonly() {
            return Err(Error::QueryRejected(
                "only read-only SELECT statements are allowed".to_owned(),
            ));
        }
        let columns: Vec<String> = stmt.column_names().map(str::to_owned).collect();

        let max_rows = effective.max_rows;
        let max_bytes = effective.max_bytes;
        let mut rows_out: Vec<Vec<Value>> = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;

        let mut rows = stmt
            .query([])
            .map_err(|err| map_runtime_error(err, &timed_out, timeout_ms))?;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(err) => return Err(map_runtime_error(err, &timed_out, timeout_ms)),
            };
            if timed_out.load(Ordering::SeqCst) {
                return Err(Error::QueryTimeout(timeout_ms));
            }
            if rows_out.len() >= max_rows {
                truncated = true;
                break;
            }
            let values =
                row_values(row).map_err(|err| map_runtime_error(err, &timed_out, timeout_ms))?;
            let row_bytes = serde_json::to_string(&values)?.len();
            if bytes + row_bytes > max_bytes {
                truncated = true;
                break;
            }
            bytes += row_bytes;
            rows_out.push(values);
        }

        if timed_out.load(Ordering::SeqCst) {
            return Err(Error::QueryTimeout(timeout_ms));
        }

        Ok(QueryResult {
            columns,
            rows: rows_out,
            truncated,
            bytes,
        })
    }
}

impl ReadOnlySql for SqliteEventLog {
    fn query_read_only(&self, sql: &str, limits: QueryLimits) -> Result<QueryResult> {
        SqliteEventLog::query_read_only(self, sql, limits)
    }
}

fn authorize(
    ctx: &AuthContext<'_>,
    allowed_views: &[String],
    backing_tables: &[String],
    cte_names: &[String],
) -> Authorization {
    match ctx.action {
        AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Read {
            table_name,
            column_name,
        } => {
            // Reads issued while expanding a view carry the view as `accessor`
            // and the base table as `table_name`. Top-level reads have no
            // accessor and must name an allowed view themselves. SQLite also
            // emits synthetic empty-column reads for unreferenced tables (for
            // example `SELECT count(*)`) or for CTE references; those are
            // allowed for tables backing an allowed view and for CTE names.
            let permitted = match ctx.accessor {
                Some(accessor) => {
                    is_allowed(table_name, allowed_views)
                        || (is_allowed(accessor, allowed_views)
                            && is_allowed(table_name, backing_tables))
                }
                None => is_allowed(table_name, allowed_views),
            } || (column_name.is_empty()
                && (is_allowed(table_name, backing_tables) || is_allowed(table_name, cte_names)));
            if permitted {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        AuthAction::Function { function_name } => {
            let name = function_name.to_ascii_lowercase();
            if SAFE_FUNCTIONS.contains(&name.as_str()) {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        _ => Authorization::Deny,
    }
}

fn is_allowed(name: &str, names: &[String]) -> bool {
    names
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(name))
}

/// Discover the base tables behind the allowed views by preparing
/// `SELECT * FROM <view>` under a temporary permissive authorizer and
/// recording every `Read` performed with a view accessor.
fn discover_backing_tables(conn: &mut Connection, allowed_views: &[String]) -> Vec<String> {
    let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&recorded);
    let installed = conn.authorizer(Some(move |ctx: AuthContext<'_>| -> Authorization {
        if let AuthAction::Read { table_name, .. } = ctx.action
            && ctx.accessor.is_some()
            && let Ok(mut names) = recorder.lock()
        {
            names.push(table_name.to_ascii_lowercase());
        }
        Authorization::Allow
    }));
    if installed.is_err() {
        return Vec::new();
    }

    for view in allowed_views {
        let quoted = view.replace('"', "\"\"");
        let probe = format!("SELECT * FROM \"{quoted}\"");
        if let Ok(stmt) = conn.prepare(&probe) {
            // Force view expansion during prepare; the statement is dropped
            // without stepping.
            let _ = stmt.column_count();
        }
    }

    let mut tables = recorded
        .lock()
        .map(|mut names| std::mem::take(&mut *names))
        .unwrap_or_default();
    tables.sort();
    tables.dedup();
    tables.retain(|table| !table.is_empty() && !is_allowed(table, allowed_views));
    tables
}

/// Minimal SQL token used by the raw-table guard and CTE name extraction.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SqlToken {
    /// Identifier or keyword, lowercased (quotes removed).
    Word(String),
    Open,
    Close,
    Comma,
    Dot,
    Other,
}

/// Lex `sql` into words and the punctuation needed by the guards. Single
/// quoted string literals and comments are skipped; quoted identifiers
/// (`"..."`, `` `...` `` and `[...]`) become [`SqlToken::Word`] with the quotes
/// removed.
fn lex_sql(sql: &str) -> Vec<SqlToken> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            byte if byte.is_ascii_whitespace() => i += 1,
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            quote @ (b'"' | b'`' | b'[') => {
                let close = if quote == b'[' { b']' } else { quote };
                i += 1;
                let mut word = Vec::new();
                while i < bytes.len() {
                    if bytes[i] == close {
                        if close != b']' && i + 1 < bytes.len() && bytes[i + 1] == close {
                            word.push(close);
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    word.push(bytes[i]);
                    i += 1;
                }
                let text = String::from_utf8_lossy(&word).to_ascii_lowercase();
                tokens.push(SqlToken::Word(text));
            }
            byte if is_ident_start(byte) => {
                let start = i;
                i += 1;
                while i < bytes.len() && is_ident_continue(bytes[i]) {
                    i += 1;
                }
                tokens.push(SqlToken::Word(sql[start..i].to_ascii_lowercase()));
            }
            b'(' => {
                tokens.push(SqlToken::Open);
                i += 1;
            }
            b')' => {
                tokens.push(SqlToken::Close);
                i += 1;
            }
            b',' => {
                tokens.push(SqlToken::Comma);
                i += 1;
            }
            b'.' => {
                tokens.push(SqlToken::Dot);
                i += 1;
            }
            _ => {
                tokens.push(SqlToken::Other);
                i += 1;
            }
        }
    }
    tokens
}

/// Return the first raw backing-table identifier referenced in a table
/// position by the token stream, if any.
///
/// Only table positions are inspected (after `FROM`/`JOIN`, after a comma
/// inside a `FROM` clause, and schema-qualified names), so column aliases such
/// as `AS events` are not mistaken for table references.
fn raw_table_reference(tokens: &[SqlToken], forbidden: &[String]) -> Option<String> {
    if forbidden.is_empty() {
        return None;
    }
    let mut in_from: Vec<bool> = vec![false];
    let mut expect_table = false;
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            SqlToken::Open => {
                in_from.push(false);
                expect_table = false;
                i += 1;
            }
            SqlToken::Close => {
                if in_from.len() > 1 {
                    in_from.pop();
                }
                expect_table = false;
                i += 1;
            }
            SqlToken::Comma => {
                if in_from.last().copied().unwrap_or(false) {
                    expect_table = true;
                }
                i += 1;
            }
            SqlToken::Word(word) if expect_table => {
                let mut current = word.as_str();
                loop {
                    if let Some(found) = forbidden
                        .iter()
                        .find(|name| name.eq_ignore_ascii_case(current))
                    {
                        return Some(found.clone());
                    }
                    // Consume a schema qualifier (`main.events`).
                    if matches!(tokens.get(i + 1), Some(SqlToken::Dot))
                        && let Some(SqlToken::Word(next)) = tokens.get(i + 2)
                    {
                        current = next.as_str();
                        i += 2;
                        continue;
                    }
                    break;
                }
                expect_table = false;
                i += 1;
            }
            SqlToken::Word(word) => {
                match word.as_str() {
                    "from" => {
                        if let Some(last) = in_from.last_mut() {
                            *last = true;
                        }
                        expect_table = true;
                    }
                    "join" => {
                        expect_table = true;
                    }
                    "where" | "group" | "having" | "order" | "limit" | "union" | "intersect"
                    | "except" | "window" | "returning" => {
                        if let Some(last) = in_from.last_mut() {
                            *last = false;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Extract the CTE names declared by a leading `WITH [RECURSIVE]` clause.
///
/// SQLite emits synthetic empty-column reads for CTE references (for example
/// `SELECT count(*) FROM c` over a recursive CTE), so the authorizer needs to
/// recognize declared CTE names.
fn cte_names(tokens: &[SqlToken]) -> Vec<String> {
    let mut names = Vec::new();
    let mut i = 0usize;
    if !matches!(tokens.get(i), Some(SqlToken::Word(word)) if word == "with") {
        return names;
    }
    i += 1;
    if matches!(tokens.get(i), Some(SqlToken::Word(word)) if word == "recursive") {
        i += 1;
    }
    while let Some(SqlToken::Word(name)) = tokens.get(i) {
        if matches!(name.as_str(), "select" | "values") {
            break;
        }
        let name = name.clone();
        i += 1;
        if matches!(tokens.get(i), Some(SqlToken::Open)) {
            i = skip_balanced(tokens, i);
        }
        if !matches!(tokens.get(i), Some(SqlToken::Word(word)) if word == "as") {
            break;
        }
        i += 1;
        if matches!(tokens.get(i), Some(SqlToken::Word(word)) if word == "not") {
            i += 1;
        }
        if matches!(tokens.get(i), Some(SqlToken::Word(word)) if word == "materialized") {
            i += 1;
        }
        if !matches!(tokens.get(i), Some(SqlToken::Open)) {
            break;
        }
        i = skip_balanced(tokens, i);
        names.push(name);
        if matches!(tokens.get(i), Some(SqlToken::Comma)) {
            i += 1;
            continue;
        }
        break;
    }
    names
}

/// Return the index just past the parenthesized group starting at `start`.
fn skip_balanced(tokens: &[SqlToken], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens.len() {
        match tokens[i] {
            SqlToken::Open => depth += 1,
            SqlToken::Close => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    i
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$') || byte >= 0x80
}

fn map_prepare_error(err: rusqlite::Error) -> Error {
    match err {
        rusqlite::Error::MultipleStatement => {
            Error::QueryRejected("multiple SQL statements are not allowed".to_owned())
        }
        other if is_authorization_error(&other) => {
            Error::QueryRejected(format!("not authorized: {other}"))
        }
        other if is_oversized_value_error(&other) => {
            Error::QueryRejected(format!("query value exceeds the size limit: {other}"))
        }
        other => Error::QueryRejected(format!("invalid query: {other}")),
    }
}

fn map_runtime_error(err: rusqlite::Error, timed_out: &AtomicBool, timeout_ms: u64) -> Error {
    if timed_out.load(Ordering::SeqCst) {
        return Error::QueryTimeout(timeout_ms);
    }
    if is_interrupt_error(&err) {
        return Error::QueryTimeout(timeout_ms);
    }
    if is_authorization_error(&err) {
        return Error::QueryRejected(format!("not authorized: {err}"));
    }
    if is_oversized_value_error(&err) {
        return Error::QueryRejected(format!("query value exceeds the size limit: {err}"));
    }
    Error::QueryRejected(format!("query failed: {err}"))
}

fn is_oversized_value_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(code, _) if code.code == ErrorCode::TooBig
    )
}

fn is_authorization_error(err: &rusqlite::Error) -> bool {
    if let rusqlite::Error::SqliteFailure(code, message) = err {
        if code.code == ErrorCode::AuthorizationForStatementDenied {
            return true;
        }
        if let Some(message) = message {
            let lower = message.to_ascii_lowercase();
            if lower.contains("not authorized") || lower.contains("authorization denied") {
                return true;
            }
        }
    }
    let rendered = err.to_string().to_ascii_lowercase();
    rendered.contains("not authorized") || rendered.contains("authorization denied")
}

fn is_interrupt_error(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(code, _) if code.code == ErrorCode::OperationInterrupted
    )
}

fn row_values(row: &rusqlite::Row<'_>) -> rusqlite::Result<Vec<Value>> {
    let count = row.as_ref().column_count();
    let mut values = Vec::with_capacity(count);
    for idx in 0..count {
        values.push(match row.get_ref(idx)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => Value::from(value),
            ValueRef::Real(value) => serde_json::Number::from_f64(value)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
            ValueRef::Blob(bytes) => Value::String(hex_lower(bytes)),
        });
    }
    Ok(values)
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}
