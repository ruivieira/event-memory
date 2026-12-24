//! Event search over FTS5 with a literal `LIKE` fallback, plus query helpers
//! shared with view search.
//!
//! The FTS query is built from user text by quoting and escaping every token
//! (`"` is doubled, each token becomes an FTS phrase, phrases are joined with
//! `OR`), so raw FTS5 syntax from the caller is never evaluated. Queries with
//! no tokenizable content, and queries whose FTS search returns no rows, fall
//! back to a literal substring scan over `title`/`text` with `%`, `_` and `\`
//! escaped.

use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};

use crate::error::{Error, Result};
use crate::model::{Config, EventId, EventKind, Hit, ProjectId, Role, SearchRequest, SessionKey};

use super::SqliteEventLog;

/// Clamp a caller-supplied search limit by the backend configuration.
///
/// The default (when `limit` is `None`) is `default_search_limit`, itself
/// clamped to `max_search_limit` so a misconfigured default can never exceed
/// the configured maximum.
pub(super) fn clamp_search_limit(limit: Option<usize>, config: &Config) -> usize {
    let max = config.max_search_limit;
    let default = config.default_search_limit.min(max);
    limit.unwrap_or(default).min(max)
}

/// Build a safe FTS5 MATCH expression from arbitrary user text.
///
/// Returns `None` when the text has no tokenizable (alphanumeric) content, in
/// which case callers should use the `LIKE` fallback.
pub(super) fn build_fts_query(text: &str) -> Option<String> {
    let mut phrases = Vec::new();
    for raw in text.split_whitespace() {
        let token = raw.trim_matches('"');
        if token.is_empty() || !token.chars().any(char::is_alphanumeric) {
            continue;
        }
        let escaped = token.replace('"', "\"\"");
        phrases.push(format!("\"{escaped}\""));
    }
    if phrases.is_empty() {
        None
    } else {
        Some(phrases.join(" OR "))
    }
}

/// Escape `LIKE` metacharacters (and the escape character itself) using `\`.
pub(super) fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Build a `LIKE` pattern matching `query_text` as a literal substring.
pub(super) fn like_pattern(query_text: &str) -> String {
    format!("%{}%", escape_like(query_text))
}

/// How snippet matches are located.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SnippetMatcher {
    /// Match with FTS5 `unicode61` tokenization (case- and diacritic-folded
    /// tokens, with source character offsets).
    Fts,
    /// Match literal substrings, as the `LIKE` fallback does.
    Literal,
}

/// Build a deterministic excerpt bounded to `max_chars` characters.
///
/// The snippet is centered on the earliest match of any query token in the
/// event text (falling back to the title, then to the leading characters of
/// the text). FTS hits use tokenizer-compatible matching; `LIKE` hits use
/// literal substring matching. Truncation is char-based and adds `…` markers
/// on truncated sides.
pub(super) fn make_snippet(
    title: Option<&str>,
    text: &str,
    query_text: &str,
    max_chars: usize,
    matcher: SnippetMatcher,
) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let tokens = snippet_tokens(query_text);
    for source in [Some(text), title]
        .into_iter()
        .flatten()
        .filter(|source| !source.is_empty())
    {
        let found = match matcher {
            SnippetMatcher::Fts => find_first_fts_span(source, query_text),
            SnippetMatcher::Literal => find_first_token(source, &tokens),
        };
        if let Some((start, len)) = found {
            return snippet_window(source, start, len, max_chars);
        }
    }
    let source = if text.is_empty() {
        title.unwrap_or("")
    } else {
        text
    };
    leading_snippet(source, max_chars)
}

#[derive(Debug)]
struct FtsToken {
    start: usize,
    end: usize,
    normalized: String,
}

/// Locate the earliest contiguous query-token sequence using FTS5-style
/// tokenization, returning `(char_index, char_len)`.
fn find_first_fts_span(source: &str, query_text: &str) -> Option<(usize, usize)> {
    let source_tokens = fts_tokenize(source);
    if source_tokens.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    let mut seen: Vec<Vec<String>> = Vec::new();
    for raw in query_text.split_whitespace() {
        let phrase = raw.trim_matches('"');
        if phrase.is_empty() {
            continue;
        }
        let phrase_tokens: Vec<String> = fts_tokenize(phrase)
            .into_iter()
            .map(|token| token.normalized)
            .collect();
        if phrase_tokens.is_empty() || phrase_tokens.len() > source_tokens.len() {
            continue;
        }
        // Identical normalized phrases scan identical windows; keep only the
        // first occurrence.
        if seen.contains(&phrase_tokens) {
            continue;
        }
        seen.push(phrase_tokens.clone());
        let window_len = phrase_tokens.len();
        for index in 0..=(source_tokens.len() - window_len) {
            let matches = source_tokens[index..index + window_len]
                .iter()
                .zip(&phrase_tokens)
                .all(|(token, needle)| token.normalized == *needle);
            if matches {
                let start = source_tokens[index].start;
                let end = source_tokens[index + window_len - 1].end;
                match best {
                    Some((best_start, _)) if best_start <= start => {}
                    _ => best = Some((start, end - start)),
                }
                break;
            }
        }
        // Zero is the earliest possible start, so no later phrase can improve
        // on it; stop instead of scanning the source for every remaining
        // query token.
        if best.is_some_and(|(start, _)| start == 0) {
            return best;
        }
    }
    best
}

fn fts_tokenize(text: &str) -> Vec<FtsToken> {
    let mut tokens = Vec::new();
    let mut current: Option<FtsToken> = None;
    for (index, ch) in text.chars().enumerate() {
        if is_fts_token_char(ch) {
            let folded = fold_fts_char(ch);
            match &mut current {
                Some(token) => {
                    token.end = index + 1;
                    token.normalized.push_str(&folded);
                }
                None => {
                    current = Some(FtsToken {
                        start: index,
                        end: index + 1,
                        normalized: folded,
                    });
                }
            }
        } else if let Some(token) = current.take()
            && !token.normalized.is_empty()
        {
            tokens.push(token);
        }
    }
    if let Some(token) = current
        && !token.normalized.is_empty()
    {
        tokens.push(token);
    }
    tokens
}

fn is_fts_token_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || is_combining_mark(ch)
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch as u32,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
    )
}

fn fold_fts_char(ch: char) -> String {
    if is_combining_mark(ch) {
        return String::new();
    }
    let mut folded = String::new();
    for lower in ch.to_lowercase() {
        match fold_latin_diacritic(lower) {
            Some(replacement) => folded.push_str(replacement),
            None => folded.push(lower),
        }
    }
    folded
}

fn fold_latin_diacritic(ch: char) -> Option<&'static str> {
    Some(match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => "a",
        'æ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' => "d",
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' => "n",
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' => "t",
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ý' | 'ÿ' | 'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        _ => return None,
    })
}

/// Candidate needles for snippet centering: query tokens in order, then the
/// full trimmed query text.
fn snippet_tokens(query_text: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for raw in query_text.split_whitespace() {
        let token = raw.trim_matches('"');
        if token.is_empty() || tokens.iter().any(|existing| existing == token) {
            continue;
        }
        tokens.push(token.to_owned());
    }
    let trimmed = query_text.trim();
    if !trimmed.is_empty() && !tokens.iter().any(|existing| existing == trimmed) {
        tokens.push(trimmed.to_owned());
    }
    tokens
}

/// Earliest match of any token in `source`, as `(char_index, char_len)`.
fn find_first_token(source: &str, tokens: &[String]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for token in tokens {
        if let Some(found) = find_ci(source, token) {
            match best {
                Some((start, _)) if start <= found.0 => {}
                _ => best = Some(found),
            }
        }
    }
    best
}

/// Case-insensitive substring search returning a char index and char length.
fn find_ci(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    if needle.is_empty() || haystack.is_empty() {
        return None;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let lower_haystack = haystack.to_ascii_lowercase();
        let lower_needle = needle.to_ascii_lowercase();
        let byte_idx = lower_haystack.find(&lower_needle)?;
        let char_idx = haystack[..byte_idx].chars().count();
        return Some((char_idx, needle.chars().count()));
    }
    let hay: Vec<char> = haystack.chars().collect();
    let needle_chars: Vec<char> = needle.chars().collect();
    if needle_chars.len() > hay.len() {
        return None;
    }
    for start in 0..=(hay.len() - needle_chars.len()) {
        let matched = needle_chars
            .iter()
            .enumerate()
            .all(|(offset, needle_char)| {
                hay[start + offset]
                    .to_lowercase()
                    .eq(needle_char.to_lowercase())
            });
        if matched {
            return Some((start, needle_chars.len()));
        }
    }
    None
}

/// Truncate `source` to `max_chars` chars, centered around a match.
fn snippet_window(source: &str, match_start: usize, match_len: usize, max_chars: usize) -> String {
    let chars: Vec<char> = source.chars().collect();
    let total = chars.len();
    if total <= max_chars {
        return source.to_owned();
    }
    if max_chars <= 2 {
        return "…".chars().take(max_chars).collect();
    }
    let inner = max_chars - 2;
    let match_end = match_start + match_len;
    let (start, end) = if match_len >= inner {
        let start = match_start.min(total.saturating_sub(1));
        (start, (start + inner).min(total))
    } else {
        let context = inner - match_len;
        let mut start = match_start.saturating_sub(context / 2);
        let mut end = start + inner;
        if end > total {
            end = total;
            start = end.saturating_sub(inner);
        }
        if end < match_end {
            end = match_end.min(total);
            start = end.saturating_sub(inner);
        }
        (start, end)
    };
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end].iter());
    if end < total {
        out.push('…');
    }
    out
}

/// Leading snippet (no match to center on).
fn leading_snippet(source: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = source.chars().count();
    if total <= max_chars {
        return source.to_owned();
    }
    let mut out: String = source.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

impl SqliteEventLog {
    /// Search events with FTS5 (`bm25` with the title weighted 10x), falling
    /// back to a literal `LIKE` scan.
    ///
    /// SQL filters (`session_id`, `project_id`, `kind`, `role`, `since_ms`,
    /// `until_ms`) apply to both paths. The limit defaults to
    /// [`Config::default_search_limit`] and is clamped to
    /// [`Config::max_search_limit`]. An empty or whitespace-only query returns
    /// an empty vector. FTS hits are ordered by descending score with
    /// `(ts_ms DESC, id DESC)` tie-breaks; `LIKE` hits have score `0.0` and are
    /// ordered newest first (`ts_ms DESC, id DESC`).
    pub fn search_events(&self, request: &SearchRequest) -> Result<Vec<Hit>> {
        let query_text = request.text.trim();
        if query_text.is_empty() {
            return Ok(Vec::new());
        }
        if query_text.contains('\0') {
            return Err(Error::InvalidInput(
                "search text must not contain NUL".to_owned(),
            ));
        }
        let limit = clamp_search_limit(request.limit, self.config());
        if limit == 0 {
            return Ok(Vec::new());
        }
        let snippet_chars = request.snippet_chars.unwrap_or(self.config().snippet_chars);
        let conn = self.lock();
        let mut hits = Vec::new();
        if let Some(fts_query) = build_fts_query(query_text) {
            hits = query_events_fts(&conn, &fts_query, request, query_text, limit, snippet_chars)?;
        }
        if hits.is_empty() {
            hits = query_events_like(&conn, query_text, request, limit, snippet_chars)?;
        }
        Ok(hits)
    }
}

struct RawEventHit {
    event_id: i64,
    session_id: String,
    project_id: Option<String>,
    seq: i64,
    ts_ms: i64,
    kind: String,
    role: Option<String>,
    title: Option<String>,
    text: String,
    score: f64,
}

fn push_event_filters(sql: &mut String, params: &mut Vec<Value>, request: &SearchRequest) {
    if let Some(session_id) = &request.session_id {
        params.push(Value::Text(session_id.0.clone()));
        sql.push_str(&format!(" AND e.session_id = ?{}", params.len()));
    }
    if let Some(project_id) = &request.project_id {
        params.push(Value::Text(project_id.0.clone()));
        sql.push_str(&format!(" AND e.project_id = ?{}", params.len()));
    }
    if let Some(kind) = &request.kind {
        params.push(Value::Text(kind.as_str().to_owned()));
        sql.push_str(&format!(" AND e.kind = ?{}", params.len()));
    }
    if let Some(role) = &request.role {
        params.push(Value::Text(role.as_str().to_owned()));
        sql.push_str(&format!(" AND e.role = ?{}", params.len()));
    }
    if let Some(since_ms) = request.since_ms {
        params.push(Value::Integer(since_ms));
        sql.push_str(&format!(" AND e.ts_ms >= ?{}", params.len()));
    }
    if let Some(until_ms) = request.until_ms {
        params.push(Value::Integer(until_ms));
        sql.push_str(&format!(" AND e.ts_ms <= ?{}", params.len()));
    }
}

fn query_events_fts(
    conn: &Connection,
    fts_query: &str,
    request: &SearchRequest,
    query_text: &str,
    limit: usize,
    snippet_chars: usize,
) -> Result<Vec<Hit>> {
    let mut sql = String::from(
        "SELECT e.id, e.session_id, e.project_id, e.seq, e.ts_ms, e.kind, e.role, e.title, \
                e.text, -bm25(events_fts, 10.0, 1.0) AS score \
         FROM events_fts JOIN events e ON e.id = events_fts.rowid \
         WHERE events_fts MATCH ?1",
    );
    let mut params = vec![Value::Text(fts_query.to_owned())];
    push_event_filters(&mut sql, &mut params, request);
    sql.push_str(" ORDER BY score DESC, e.ts_ms DESC, e.id DESC");
    params.push(Value::Integer(limit as i64));
    sql.push_str(&format!(" LIMIT ?{}", params.len()));

    let mut stmt = conn.prepare(&sql)?;
    let raw = stmt
        .query_map(params_from_iter(params), |row| {
            Ok(RawEventHit {
                event_id: row.get(0)?,
                session_id: row.get(1)?,
                project_id: row.get(2)?,
                seq: row.get(3)?,
                ts_ms: row.get(4)?,
                kind: row.get(5)?,
                role: row.get(6)?,
                title: row.get(7)?,
                text: row.get(8)?,
                score: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    convert_event_hits(raw, query_text, snippet_chars, SnippetMatcher::Fts)
}

fn query_events_like(
    conn: &Connection,
    query_text: &str,
    request: &SearchRequest,
    limit: usize,
    snippet_chars: usize,
) -> Result<Vec<Hit>> {
    let mut sql = String::from(
        "SELECT e.id, e.session_id, e.project_id, e.seq, e.ts_ms, e.kind, e.role, e.title, \
                e.text, 0.0 AS score \
         FROM events e \
         WHERE (e.title LIKE ?1 ESCAPE '\\' OR e.text LIKE ?1 ESCAPE '\\')",
    );
    let mut params = vec![Value::Text(like_pattern(query_text))];
    push_event_filters(&mut sql, &mut params, request);
    sql.push_str(" ORDER BY e.ts_ms DESC, e.id DESC");
    params.push(Value::Integer(limit as i64));
    sql.push_str(&format!(" LIMIT ?{}", params.len()));

    let mut stmt = conn.prepare(&sql)?;
    let raw = stmt
        .query_map(params_from_iter(params), |row| {
            Ok(RawEventHit {
                event_id: row.get(0)?,
                session_id: row.get(1)?,
                project_id: row.get(2)?,
                seq: row.get(3)?,
                ts_ms: row.get(4)?,
                kind: row.get(5)?,
                role: row.get(6)?,
                title: row.get(7)?,
                text: row.get(8)?,
                score: row.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    convert_event_hits(raw, query_text, snippet_chars, SnippetMatcher::Literal)
}

fn convert_event_hits(
    raw: Vec<RawEventHit>,
    query_text: &str,
    snippet_chars: usize,
    matcher: SnippetMatcher,
) -> Result<Vec<Hit>> {
    raw.into_iter()
        .map(|row| {
            let role = match row.role {
                Some(value) => Some(value.parse::<Role>()?),
                None => None,
            };
            let snippet = make_snippet(
                row.title.as_deref(),
                &row.text,
                query_text,
                snippet_chars,
                matcher,
            );
            Ok(Hit {
                event_id: EventId(row.event_id),
                session_id: SessionKey(row.session_id),
                project_id: row.project_id.map(ProjectId),
                seq: row.seq as u64,
                ts_ms: row.ts_ms,
                kind: EventKind::from(row.kind),
                role,
                title: row.title,
                snippet,
                score: row.score,
            })
        })
        .collect()
}
