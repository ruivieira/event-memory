#![cfg(feature = "sqlite")]

use event_memory::traits::EventLog;
use event_memory::{Config, Error, EventKind, NewEvent, Role, SearchRequest, SqliteEventLog};
use tempfile::TempDir;

fn open() -> (TempDir, SqliteEventLog) {
    open_with(Config::default())
}

fn open_with(config: Config) -> (TempDir, SqliteEventLog) {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(dir.path().join("memory.db"), config).unwrap();
    (dir, log)
}

fn request(text: &str) -> SearchRequest {
    SearchRequest {
        text: text.to_owned(),
        ..SearchRequest::default()
    }
}

#[test]
fn fts_ranks_title_matches_above_text_matches() {
    let (_dir, log) = open();
    let text_hit = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(100)
                .text("some mention of alpha deep in the body"),
        )
        .unwrap();
    let title_hit = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(200)
                .title("alpha in the title")
                .text("unrelated body words"),
        )
        .unwrap();

    let hits = log.search_events(&request("alpha")).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].event_id, title_hit.id);
    assert_eq!(hits[1].event_id, text_hit.id);
    assert!(hits[0].score > hits[1].score);
    assert!(hits[0].score > 0.0);
    assert!(hits[1].score > 0.0);
    assert_eq!(hits[0].title.as_deref(), Some("alpha in the title"));
    assert_eq!(hits[0].seq, 2);
    assert_eq!(hits[0].session_id.as_str(), "s1");
    assert_eq!(hits[0].ts_ms, 200);
}

#[test]
fn filters_apply_to_every_field() {
    let (_dir, log) = open();
    let first = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .project_id("p1")
                .ts_ms(100)
                .kind(EventKind::MESSAGE)
                .role(Role::User)
                .text("shared needle one"),
        )
        .unwrap();
    let second = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .project_id("p1")
                .ts_ms(200)
                .kind(EventKind::MESSAGE)
                .role(Role::Assistant)
                .text("shared needle two"),
        )
        .unwrap();
    let third = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .project_id("p2")
                .ts_ms(300)
                .kind(EventKind::TOOL_CALL)
                .role(Role::Tool)
                .text("shared needle three"),
        )
        .unwrap();
    let fourth = log
        .append(
            NewEvent::new()
                .session_id("s2")
                .project_id("p1")
                .ts_ms(400)
                .kind(EventKind::MESSAGE)
                .role(Role::User)
                .text("shared needle four"),
        )
        .unwrap();

    let ids = |request: SearchRequest| -> Vec<i64> {
        let mut ids: Vec<i64> = log
            .search_events(&request)
            .unwrap()
            .into_iter()
            .map(|hit| hit.event_id.0)
            .collect();
        ids.sort_unstable();
        ids
    };

    let mut req = request("needle");
    req.session_id = Some("s1".into());
    assert_eq!(ids(req), vec![first.id.0, second.id.0, third.id.0]);

    let mut req = request("needle");
    req.project_id = Some("p1".into());
    assert_eq!(ids(req), vec![first.id.0, second.id.0, fourth.id.0]);

    let mut req = request("needle");
    req.kind = Some(EventKind::TOOL_CALL);
    assert_eq!(ids(req), vec![third.id.0]);

    let mut req = request("needle");
    req.role = Some(Role::User);
    assert_eq!(ids(req), vec![first.id.0, fourth.id.0]);

    let mut req = request("needle");
    req.since_ms = Some(200);
    assert_eq!(ids(req), vec![second.id.0, third.id.0, fourth.id.0]);

    let mut req = request("needle");
    req.until_ms = Some(200);
    assert_eq!(ids(req), vec![first.id.0, second.id.0]);

    let mut req = request("needle");
    req.session_id = Some("s1".into());
    req.role = Some(Role::Assistant);
    assert_eq!(ids(req), vec![second.id.0]);

    let _ = fourth;
}

#[test]
fn limit_defaults_to_config_and_clamps_to_max() {
    let (_dir, log) = open_with(Config {
        default_search_limit: 2,
        max_search_limit: 3,
        ..Config::default()
    });
    for i in 1..=5 {
        log.append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(i * 100)
                .text(format!("clampword {i}")),
        )
        .unwrap();
    }

    let default_hits = log.search_events(&request("clampword")).unwrap();
    assert_eq!(default_hits.len(), 2);

    let mut req = request("clampword");
    req.limit = Some(1);
    assert_eq!(log.search_events(&req).unwrap().len(), 1);

    let mut req = request("clampword");
    req.limit = Some(500);
    assert_eq!(log.search_events(&req).unwrap().len(), 3);

    // A configured default larger than max is still clamped to max.
    let (_dir2, log2) = open_with(Config {
        default_search_limit: 50,
        max_search_limit: 2,
        ..Config::default()
    });
    for i in 1..=5 {
        log2.append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(i * 100)
                .text(format!("clampword {i}")),
        )
        .unwrap();
    }
    assert_eq!(log2.search_events(&request("clampword")).unwrap().len(), 2);
}

#[test]
fn user_text_cannot_inject_fts_syntax() {
    let (_dir, log) = open();
    let event = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .title("alpha document")
                .text("ordinary content"),
        )
        .unwrap();

    for query in [
        "\"",
        "\"\"",
        "foo\" OR \"bar",
        "NEAR(a b)",
        "title:secret",
        "*",
        "AND OR NOT",
        "alpha OR 1=1 --",
        "alpha\")\"",
        "((((",
        "^alpha$",
    ] {
        let hits = log.search_events(&request(query)).unwrap();
        // None of these may error; those containing `alpha` should still match.
        if query.to_lowercase().contains("alpha") {
            assert!(
                hits.iter().any(|hit| hit.event_id == event.id),
                "query {query:?} should match the alpha event"
            );
        }
    }

    // Quoted user input is trimmed and matched as a plain token.
    let hits = log.search_events(&request("\"alpha\"")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, event.id);
}

#[test]
fn punctuation_only_query_falls_back_to_like() {
    let (_dir, log) = open();
    let path_event = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .text("path src/foo::bar baz"),
        )
        .unwrap();
    log.append(
        NewEvent::new()
            .session_id("s1")
            .text("no matching punctuation here"),
    )
    .unwrap();

    let hits = log.search_events(&request("::")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, path_event.id);
    assert_eq!(hits[0].score, 0.0);

    let stars = log
        .append(NewEvent::new().session_id("s1").text("stars *** here"))
        .unwrap();
    let hits = log.search_events(&request("***")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, stars.id);
}

#[test]
fn like_fallback_runs_when_fts_has_no_hits() {
    let (_dir, log) = open();
    let event = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .text("compute_checksum value"),
        )
        .unwrap();

    // `te_ch` is inside one token, so the FTS phrase `te ch` cannot match, but
    // a literal substring scan does.
    let hits = log.search_events(&request("te_ch")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, event.id);
    assert_eq!(hits[0].score, 0.0);

    // The FTS path still works for a real token.
    let hits = log.search_events(&request("checksum")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, event.id);
}

#[test]
fn like_fallback_escapes_wildcards_and_backslash() {
    let (_dir, log) = open();
    let percent = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(100)
                .text("100% pure"),
        )
        .unwrap();
    let underscore = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(200)
                .text("under_score value"),
        )
        .unwrap();
    let backslash = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(300)
                .text("back\\slash value"),
        )
        .unwrap();
    log.append(
        NewEvent::new()
            .session_id("s1")
            .ts_ms(400)
            .text("plain text"),
    )
    .unwrap();

    let hits = log.search_events(&request("%")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, percent.id);

    let hits = log.search_events(&request("_")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, underscore.id);

    let hits = log.search_events(&request("\\")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, backslash.id);

    // `%` in a longer query is literal, not a wildcard.
    let literal = log
        .append(NewEvent::new().session_id("s1").ts_ms(500).text("abc%def"))
        .unwrap();
    log.append(
        NewEvent::new()
            .session_id("s1")
            .ts_ms(600)
            .text("abcXXXXdef"),
    )
    .unwrap();
    let hits = log.search_events(&request("c%d")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, literal.id);
}

#[test]
fn snippet_is_bounded_centered_and_uses_configured_length() {
    let (_dir, log) = open_with(Config {
        snippet_chars: 12,
        ..Config::default()
    });
    let mut text = "x".repeat(100);
    text.push_str("targetword");
    text.push_str(&"y".repeat(100));
    let event = log
        .append(NewEvent::new().session_id("s1").text(text))
        .unwrap();

    let mut req = request("targetword");
    req.snippet_chars = Some(20);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits.len(), 1);
    let snippet = &hits[0].snippet;
    assert!(
        snippet.chars().count() <= 20,
        "snippet too long: {snippet:?}"
    );
    assert!(snippet.contains("targetword"));
    assert!(snippet.starts_with('…'));
    assert!(snippet.ends_with('…'));

    // Without a per-request override the config snippet length applies.
    let hits = log.search_events(&request("targetword")).unwrap();
    let snippet = &hits[0].snippet;
    assert!(
        snippet.chars().count() <= 12,
        "snippet too long: {snippet:?}"
    );
    assert!(snippet.contains("targetword"));

    // Zero disables the snippet text.
    let mut req = request("targetword");
    req.snippet_chars = Some(0);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits[0].snippet, "");
    assert_eq!(hits[0].event_id, event.id);

    // A short event is returned without truncation markers.
    let short = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .text("short targetword text"),
        )
        .unwrap();
    let mut req = request("targetword");
    req.snippet_chars = Some(160);
    let hits = log.search_events(&req).unwrap();
    let hit = hits.iter().find(|hit| hit.event_id == short.id).unwrap();
    assert_eq!(hit.snippet, "short targetword text");
}

#[test]
fn snippet_centers_on_title_when_only_title_matches() {
    let (_dir, log) = open();
    let mut title = "t".repeat(50);
    title.push_str("needle");
    log.append(
        NewEvent::new()
            .session_id("s1")
            .title(title)
            .text("body without the term"),
    )
    .unwrap();
    let mut req = request("needle");
    req.snippet_chars = Some(16);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("needle"));
    assert!(hits[0].snippet.chars().count() <= 16);
}

#[test]
fn empty_or_whitespace_query_returns_no_hits() {
    let (_dir, log) = open();
    log.append(
        NewEvent::new()
            .session_id("s1")
            .text("something searchable"),
    )
    .unwrap();
    assert!(log.search_events(&request("")).unwrap().is_empty());
    assert!(log.search_events(&request("   \t\n ")).unwrap().is_empty());
}

#[test]
fn like_fallback_orders_newest_first_and_applies_filters_and_limit() {
    let (_dir, log) = open();
    let old = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(100)
                .text("dotted::old"),
        )
        .unwrap();
    let new = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(300)
                .text("dotted::new"),
        )
        .unwrap();
    log.append(
        NewEvent::new()
            .session_id("s2")
            .ts_ms(400)
            .text("dotted::other session"),
    )
    .unwrap();

    let hits = log.search_events(&request("::")).unwrap();
    let ids: Vec<i64> = hits.iter().map(|hit| hit.event_id.0).collect();
    assert_eq!(ids, vec![3, new.id.0, old.id.0]);

    let mut req = request("::");
    req.session_id = Some("s1".into());
    req.limit = Some(1);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, new.id);

    let mut req = request("::");
    req.until_ms = Some(200);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, old.id);
}

#[test]
fn nul_bytes_in_search_text_are_rejected() {
    let (_dir, log) = open();
    log.append(NewEvent::new().session_id("s1").text("alpha beta"))
        .unwrap();
    for text in ["\0", "alpha\0beta"] {
        let err = log.search_events(&request(text)).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    }
}

#[test]
fn fts_snippets_match_with_tokenizer_rules() {
    let (_dir, log) = open();
    let accent_text = format!("{}résumé", "prefix ".repeat(50));
    let accent = log
        .append(NewEvent::new().session_id("s1").text(accent_text))
        .unwrap();
    let mut req = request("resume");
    req.snippet_chars = Some(16);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, accent.id);
    assert!(
        hits[0].snippet.contains("résumé"),
        "snippet was {:?}",
        hits[0].snippet
    );

    let hyphenated = log
        .append(NewEvent::new().session_id("s1").text("foo bar baz"))
        .unwrap();
    let mut req = request("foo-bar");
    req.snippet_chars = Some(16);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, hyphenated.id);
    assert!(
        hits[0].snippet.contains("foo bar"),
        "snippet was {:?}",
        hits[0].snippet
    );
}

#[test]
fn fts_snippet_stops_at_first_zero_start_match() {
    let (_dir, log) = open();
    let text = format!("alpha beta {}", "gamma ".repeat(100));
    log.append(NewEvent::new().session_id("s1").text(text))
        .unwrap();
    let mut req = request("alpha alpha missing missing");
    req.snippet_chars = Some(16);
    let hits = log.search_events(&req).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(
        hits[0].snippet.starts_with("alpha"),
        "snippet was {:?}",
        hits[0].snippet
    );
    assert!(
        !hits[0].snippet.starts_with('…'),
        "zero-start match must not be preceded by an ellipsis: {:?}",
        hits[0].snippet
    );
}
