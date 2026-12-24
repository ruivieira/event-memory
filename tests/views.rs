#![cfg(feature = "sqlite")]

use event_memory::traits::{EventLog, ViewStore};
use event_memory::{
    Citation, Config, Error, Event, ForgetMode, NewEvent, NewView, ProjectId, Scope, SessionKey,
    SqliteEventLog, ViewFilter, ViewId, ViewKind, ViewQuery, ViewSource,
};
use tempfile::TempDir;

fn open() -> (TempDir, SqliteEventLog) {
    open_with(Config::default())
}

fn open_with(config: Config) -> (TempDir, SqliteEventLog) {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(dir.path().join("memory.db"), config).unwrap();
    (dir, log)
}

fn append(log: &SqliteEventLog, session: &str, ts_ms: i64, text: &str) -> Event {
    log.append(NewEvent::new().session_id(session).ts_ms(ts_ms).text(text))
        .unwrap()
}

fn is_invalid_input(err: &Error) -> bool {
    matches!(err, Error::InvalidInput(_))
}

fn is_invalid_citation(err: &Error) -> bool {
    matches!(err, Error::InvalidCitation(_))
}

fn is_citation_missing(err: &Error) -> bool {
    matches!(err, Error::CitationMissing(_))
}

#[test]
fn put_and_get_view_round_trip_with_citations() {
    let (_dir, log) = open();
    let first = append(&log, "s1", 100, "hello world");
    let second = append(&log, "s1", 200, "second event");

    let created = log
        .put_view(
            NewView::new("fact:one", ViewKind::FACT, "Fact one")
                .body("some body")
                .tags(["alpha", "beta"])
                .citations([
                    Citation::event(first.id).with_span(0, 5),
                    Citation::range("s1", 1, 2),
                ])
                .source(ViewSource::HUMAN)
                .created_at_ms(1000)
                .updated_at_ms(2000)
                .expires_at(9000),
        )
        .unwrap();

    assert_eq!(created.id, ViewId::new("fact:one"));
    assert_eq!(created.scope, Scope::User);
    assert_eq!(created.kind, ViewKind::FACT);
    assert_eq!(created.title, "Fact one");
    assert_eq!(created.body, "some body");
    assert_eq!(created.tags, vec!["alpha".to_owned(), "beta".to_owned()]);
    assert_eq!(created.source, ViewSource::HUMAN);
    assert_eq!(created.version, 1);
    assert_eq!(created.created_at_ms, 1000);
    assert_eq!(created.updated_at_ms, 2000);
    assert_eq!(created.stale_since, None);
    assert_eq!(created.stale_reason, None);
    assert_eq!(created.expires_at, Some(9000));
    assert_eq!(
        created.citations,
        vec![
            Citation::event(first.id).with_span(0, 5),
            Citation::range("s1", 1, 2),
        ]
    );

    let loaded = log.get_view(&created.id).unwrap().unwrap();
    assert_eq!(loaded, created);
    assert_eq!(loaded.citations[0].event_id, Some(first.id));
    assert_eq!(loaded.citations[1].session_id, Some(SessionKey::new("s1")));
    assert!(log.get_view(&ViewId::new("nope")).unwrap().is_none());
    let _ = second;
}

#[test]
fn put_view_updates_version_preserves_created_replaces_citations_and_clears_stale() {
    let (_dir, log) = open();
    let first = append(&log, "s1", 100, "first");
    let second = append(&log, "s1", 200, "second");
    let id = ViewId::new("v1");

    log.put_view(
        NewView::new(id.as_str(), ViewKind::FACT, "Title")
            .body("body")
            .citation(Citation::event(first.id))
            .created_at_ms(1000)
            .updated_at_ms(2000),
    )
    .unwrap();

    log.mark_stale(&id, "outdated", 1500).unwrap();
    let stale = log.get_view(&id).unwrap().unwrap();
    assert_eq!(stale.stale_since, Some(1500));
    assert_eq!(stale.stale_reason.as_deref(), Some("outdated"));

    // Caller-supplied created_at_ms is ignored on update: creation time is
    // preserved from the existing row.
    let updated = log
        .put_view(
            NewView::new(id.as_str(), ViewKind::SUMMARY, "New title")
                .body("new body")
                .tags(["new"])
                .citation(Citation::event(second.id))
                .source(ViewSource::REVIEW)
                .created_at_ms(9999)
                .updated_at_ms(3000),
        )
        .unwrap();
    assert_eq!(updated.version, 2);
    assert_eq!(updated.created_at_ms, 1000);
    assert_eq!(updated.updated_at_ms, 3000);
    assert_eq!(updated.stale_since, None);
    assert_eq!(updated.stale_reason, None);
    assert_eq!(updated.kind, ViewKind::SUMMARY);
    assert_eq!(updated.title, "New title");
    assert_eq!(updated.source, ViewSource::REVIEW);
    assert_eq!(updated.citations, vec![Citation::event(second.id)]);

    let loaded = log.get_view(&id).unwrap().unwrap();
    assert_eq!(loaded, updated);

    // No timestamps on update: updated defaults to the existing updated time.
    let again = log
        .put_view(NewView::new(id.as_str(), ViewKind::SUMMARY, "Third").body("third"))
        .unwrap();
    assert_eq!(again.version, 3);
    assert_eq!(again.created_at_ms, 1000);
    assert_eq!(again.updated_at_ms, 3000);

    // only created_at_ms supplied on update feeds updated_at_ms, not created.
    let fourth = log
        .put_view(
            NewView::new(id.as_str(), ViewKind::SUMMARY, "Fourth")
                .body("fourth")
                .created_at_ms(5000),
        )
        .unwrap();
    assert_eq!(fourth.version, 4);
    assert_eq!(fourth.created_at_ms, 1000);
    assert_eq!(fourth.updated_at_ms, 5000);
}

#[test]
fn new_view_timestamp_defaults() {
    let (_dir, log) = open();
    let plain = log
        .put_view(NewView::new("plain", ViewKind::FACT, "Plain"))
        .unwrap();
    assert_eq!(plain.created_at_ms, 0);
    assert_eq!(plain.updated_at_ms, 0);

    let only_created = log
        .put_view(NewView::new("only-created", ViewKind::FACT, "Only created").created_at_ms(10))
        .unwrap();
    assert_eq!(only_created.created_at_ms, 10);
    assert_eq!(only_created.updated_at_ms, 10);

    let only_updated = log
        .put_view(NewView::new("only-updated", ViewKind::FACT, "Only updated").updated_at_ms(20))
        .unwrap();
    assert_eq!(only_updated.created_at_ms, 20);
    assert_eq!(only_updated.updated_at_ms, 20);
}

#[test]
fn put_view_rejects_invalid_ids_scopes_and_citations() {
    let (_dir, log) = open();
    let event = append(&log, "s1", 100, "hello world");

    let base = || NewView::new("valid:id", ViewKind::FACT, "title").body("body");

    // Invalid ids.
    let err = log
        .put_view(NewView::new("bad id!", ViewKind::FACT, "title"))
        .unwrap_err();
    assert!(is_invalid_input(&err), "{err}");
    let err = log
        .put_view(NewView::new("", ViewKind::FACT, "title"))
        .unwrap_err();
    assert!(is_invalid_input(&err), "{err}");
    let long_id = "a".repeat(129);
    let err = log
        .put_view(NewView::new(long_id, ViewKind::FACT, "title"))
        .unwrap_err();
    assert!(is_invalid_input(&err), "{err}");

    // Scope / project / session consistency.
    let err = log.put_view(base().scope(Scope::Project)).unwrap_err();
    assert!(is_invalid_input(&err), "{err}");
    let err = log.put_view(base().scope(Scope::Session)).unwrap_err();
    assert!(is_invalid_input(&err), "{err}");
    let err = log.put_view(base().project_id("p1")).unwrap_err();
    assert!(is_invalid_input(&err), "{err}");
    let err = log.put_view(base().session_id("s1")).unwrap_err();
    assert!(is_invalid_input(&err), "{err}");

    // Missing event citation.
    let err = log
        .put_view(base().citation(Citation::event(9999)))
        .unwrap_err();
    assert!(is_citation_missing(&err), "{err}");

    // Span bounds.
    let err = log
        .put_view(base().citation(Citation::event(event.id).with_span(5, 2)))
        .unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");
    let err = log
        .put_view(base().citation(Citation::event(event.id).with_span(0, 12)))
        .unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");
    let partial_span = Citation {
        event_id: Some(event.id),
        span_start: Some(0),
        ..Citation::default()
    };
    let err = log.put_view(base().citation(partial_span)).unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");

    // Mixed event and range fields.
    let mixed = Citation {
        event_id: Some(event.id),
        session_id: Some(SessionKey::new("s1")),
        ..Citation::default()
    };
    let err = log.put_view(base().citation(mixed)).unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");

    // Ranges.
    let err = log
        .put_view(base().citation(Citation::range("s1", 3, 2)))
        .unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");
    let err = log
        .put_view(base().citation(Citation::range("s1", 5, 9)))
        .unwrap_err();
    assert!(is_citation_missing(&err), "{err}");
    let partial_range = Citation {
        session_id: Some(SessionKey::new("s1")),
        from_seq: Some(1),
        ..Citation::default()
    };
    let err = log.put_view(base().citation(partial_range)).unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");
    let err = log
        .put_view(base().citation(Citation::range("s1", 1, 1).with_span(0, 1)))
        .unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");
    let err = log
        .put_view(base().citation(Citation::default()))
        .unwrap_err();
    assert!(is_invalid_citation(&err), "{err}");

    // Nothing was persisted by the failed attempts.
    assert!(log.list_views(&ViewFilter::default()).unwrap().is_empty());

    // Boundary span is accepted: end == char count.
    let boundary = log
        .put_view(base().citation(Citation::event(event.id).with_span(0, 11)))
        .unwrap();
    assert_eq!(boundary.citations.len(), 1);
}

#[test]
fn list_views_filters_orders_and_hides_stale_by_default() {
    let (_dir, log) = open();
    let put = |id: &str,
               scope: Scope,
               project: Option<&str>,
               session: Option<&str>,
               kind: ViewKind,
               source: ViewSource,
               updated: i64| {
        let mut view = NewView::new(id, kind, format!("Title {id}"))
            .scope(scope)
            .source(source)
            .created_at_ms(updated)
            .updated_at_ms(updated);
        if let Some(project) = project {
            view = view.project_id(project);
        }
        if let Some(session) = session {
            view = view.session_id(session);
        }
        log.put_view(view).unwrap();
    };

    put(
        "view-a",
        Scope::User,
        None,
        None,
        ViewKind::FACT,
        ViewSource::AGENT,
        100,
    );
    put(
        "view-b",
        Scope::User,
        None,
        None,
        ViewKind::FACT,
        ViewSource::AGENT,
        100,
    );
    put(
        "view-c",
        Scope::Project,
        Some("p1"),
        None,
        ViewKind::FACT,
        ViewSource::AGENT,
        300,
    );
    put(
        "view-d",
        Scope::Project,
        Some("p1"),
        None,
        ViewKind::SUMMARY,
        ViewSource::REVIEW,
        300,
    );
    put(
        "view-e",
        Scope::Session,
        None,
        Some("s1"),
        ViewKind::FACT,
        ViewSource::HUMAN,
        200,
    );

    let ids = |filter: ViewFilter| -> Vec<String> {
        log.list_views(&filter)
            .unwrap()
            .into_iter()
            .map(|view| view.id.0)
            .collect()
    };

    assert_eq!(
        ids(ViewFilter::default()),
        vec!["view-c", "view-d", "view-e", "view-a", "view-b"]
    );

    assert_eq!(
        ids(ViewFilter {
            scope: Some(Scope::Project),
            ..ViewFilter::default()
        }),
        vec!["view-c", "view-d"]
    );
    assert_eq!(
        ids(ViewFilter {
            project_id: Some(ProjectId::new("p1")),
            ..ViewFilter::default()
        }),
        vec!["view-c", "view-d"]
    );
    assert_eq!(
        ids(ViewFilter {
            session_id: Some(SessionKey::new("s1")),
            ..ViewFilter::default()
        }),
        vec!["view-e"]
    );
    assert_eq!(
        ids(ViewFilter {
            kind: Some(ViewKind::SUMMARY),
            ..ViewFilter::default()
        }),
        vec!["view-d"]
    );
    assert_eq!(
        ids(ViewFilter {
            source: Some(ViewSource::REVIEW),
            ..ViewFilter::default()
        }),
        vec!["view-d"]
    );
    assert_eq!(
        ids(ViewFilter {
            scope: Some(Scope::Project),
            kind: Some(ViewKind::FACT),
            ..ViewFilter::default()
        }),
        vec!["view-c"]
    );

    log.mark_stale(&ViewId::new("view-c"), "stale now", 999)
        .unwrap();
    assert_eq!(
        ids(ViewFilter::default()),
        vec!["view-d", "view-e", "view-a", "view-b"]
    );
    assert_eq!(
        ids(ViewFilter {
            include_stale: true,
            ..ViewFilter::default()
        }),
        vec!["view-c", "view-d", "view-e", "view-a", "view-b"]
    );

    // Citations are loaded for listed views.
    let all = log
        .list_views(&ViewFilter {
            include_stale: true,
            ..ViewFilter::default()
        })
        .unwrap();
    assert!(all.iter().all(|view| view.citations.is_empty()));
}

#[test]
fn search_views_fts_ranking_filters_stale_and_limit() {
    let (_dir, log) = open();

    log.put_view(
        NewView::new("orbit-title", ViewKind::FACT, "Orbit report")
            .body("unrelated words")
            .updated_at_ms(100),
    )
    .unwrap();
    log.put_view(
        NewView::new("orbit-body", ViewKind::FACT, "Plain title")
            .body("the orbit is here")
            .updated_at_ms(200),
    )
    .unwrap();
    log.put_view(
        NewView::new("orbit-project", ViewKind::FACT, "Project orbit")
            .scope(Scope::Project)
            .project_id("p1")
            .body("project body")
            .updated_at_ms(300),
    )
    .unwrap();
    log.put_view(
        NewView::new("orbit-session", ViewKind::FACT, "Session text")
            .scope(Scope::Session)
            .session_id("s1")
            .body("session orbit")
            .updated_at_ms(400),
    )
    .unwrap();
    log.put_view(
        NewView::new("orbit-wiki", ViewKind::WIKI_PAGE, "wiki orbit")
            .source(ViewSource::REVIEW)
            .body("wiki body")
            .updated_at_ms(350),
    )
    .unwrap();
    log.put_view(
        NewView::new("orbit-stale", ViewKind::FACT, "stale orbit")
            .body("old body")
            .updated_at_ms(500),
    )
    .unwrap();
    log.mark_stale(&ViewId::new("orbit-stale"), "old", 600)
        .unwrap();

    let query = |text: &str, filter: ViewFilter, limit: Option<usize>| ViewQuery {
        text: text.to_owned(),
        filter,
        limit,
    };

    let hits = log
        .search_views(&query("orbit", ViewFilter::default(), None))
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids.len(), 5);
    assert!(!ids.contains(&"orbit-stale"));
    let title_hit = hits
        .iter()
        .find(|hit| hit.id.as_str() == "orbit-title")
        .unwrap();
    let body_hit = hits
        .iter()
        .find(|hit| hit.id.as_str() == "orbit-body")
        .unwrap();
    assert!(title_hit.score > body_hit.score);
    assert!(!title_hit.stale);
    assert_eq!(title_hit.version, 1);
    assert_eq!(title_hit.scope, Scope::User);
    assert_eq!(title_hit.kind, ViewKind::FACT);

    let hits = log
        .search_views(&query(
            "orbit",
            ViewFilter {
                scope: Some(Scope::User),
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    let mut ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec!["orbit-body", "orbit-title", "orbit-wiki"]);

    let hits = log
        .search_views(&query(
            "orbit",
            ViewFilter {
                project_id: Some(ProjectId::new("p1")),
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "orbit-project");

    let hits = log
        .search_views(&query(
            "orbit",
            ViewFilter {
                session_id: Some(SessionKey::new("s1")),
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "orbit-session");

    let hits = log
        .search_views(&query(
            "orbit",
            ViewFilter {
                kind: Some(ViewKind::WIKI_PAGE),
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "orbit-wiki");

    let hits = log
        .search_views(&query(
            "orbit",
            ViewFilter {
                source: Some(ViewSource::REVIEW),
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "orbit-wiki");

    let hits = log
        .search_views(&query(
            "orbit",
            ViewFilter {
                include_stale: true,
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    assert_eq!(hits.len(), 6);
    let stale_hit = hits
        .iter()
        .find(|hit| hit.id.as_str() == "orbit-stale")
        .unwrap();
    assert!(stale_hit.stale);

    // Empty query returns no hits.
    assert!(
        log.search_views(&query("   ", ViewFilter::default(), None))
            .unwrap()
            .is_empty()
    );

    // Limit clamping uses the configured default and max.
    let (_dir2, log2) = open_with(Config {
        default_search_limit: 1,
        max_search_limit: 2,
        snippet_chars: 30,
        ..Config::default()
    });
    for i in 1..=4 {
        log2.put_view(
            NewView::new(format!("s{i}"), ViewKind::FACT, "limitword title")
                .body("limitword body")
                .updated_at_ms(i),
        )
        .unwrap();
    }
    let default_hits = log2
        .search_views(&query("limitword", ViewFilter::default(), None))
        .unwrap();
    assert_eq!(default_hits.len(), 1);
    let max_hits = log2
        .search_views(&query("limitword", ViewFilter::default(), Some(100)))
        .unwrap();
    assert_eq!(max_hits.len(), 2);

    // Snippet is bounded to config.snippet_chars.
    let mut body = "b".repeat(80);
    body.push_str("targetword");
    body.push_str(&"c".repeat(80));
    log2.put_view(
        NewView::new("snippet", ViewKind::FACT, "Snippet title")
            .body(body)
            .updated_at_ms(99),
    )
    .unwrap();
    let hits = log2
        .search_views(&query("targetword", ViewFilter::default(), None))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.chars().count() <= 30);
    assert!(hits[0].snippet.contains("targetword"));
}

#[test]
fn search_views_like_fallback_filters_and_limit() {
    let (_dir, log) = open();
    log.put_view(
        NewView::new("like-old", ViewKind::FACT, "Identifier old")
            .body("compute_checksum old")
            .updated_at_ms(100),
    )
    .unwrap();
    log.put_view(
        NewView::new("like-new", ViewKind::FACT, "Identifier new")
            .body("compute_checksum new")
            .updated_at_ms(200),
    )
    .unwrap();
    log.put_view(
        NewView::new("like-tag", ViewKind::FACT, "Tagged")
            .tags(["ops%prod"])
            .body("nothing matching")
            .updated_at_ms(300),
    )
    .unwrap();
    log.put_view(
        NewView::new("like-punct", ViewKind::FACT, "Colons")
            .body("path src/foo::bar")
            .updated_at_ms(400),
    )
    .unwrap();

    let query = |text: &str, filter: ViewFilter, limit: Option<usize>| ViewQuery {
        text: text.to_owned(),
        filter,
        limit,
    };

    // `te_ch` splits inside one token: FTS cannot match, LIKE does.
    let hits = log
        .search_views(&query("te_ch", ViewFilter::default(), None))
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|hit| hit.id.as_str()).collect();
    assert_eq!(ids, vec!["like-new", "like-old"]);
    assert!(hits.iter().all(|hit| hit.score == 0.0));
    assert!(hits[0].snippet.contains("te_ch"));

    let hits = log
        .search_views(&query("te_ch", ViewFilter::default(), Some(1)))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "like-new");

    // Filters apply to the fallback path too.
    let hits = log
        .search_views(&query(
            "te_ch",
            ViewFilter {
                scope: Some(Scope::Project),
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    assert!(hits.is_empty());

    // Literal `%` matches the tag text rather than acting as a wildcard.
    let hits = log
        .search_views(&query("%", ViewFilter::default(), None))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "like-tag");

    let hits = log
        .search_views(&query("::", ViewFilter::default(), None))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "like-punct");

    // Stale views remain excluded by default on the fallback path.
    log.mark_stale(&ViewId::new("like-new"), "old", 500)
        .unwrap();
    let hits = log
        .search_views(&query("te_ch", ViewFilter::default(), None))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id.as_str(), "like-old");
    let hits = log
        .search_views(&query(
            "te_ch",
            ViewFilter {
                include_stale: true,
                ..ViewFilter::default()
            },
            None,
        ))
        .unwrap();
    assert_eq!(hits.len(), 2);
    let stale_hit = hits
        .iter()
        .find(|hit| hit.id.as_str() == "like-new")
        .unwrap();
    assert!(stale_hit.stale);
}

#[test]
fn mark_stale_and_delete_view() {
    let (dir, log) = open();
    let event = append(&log, "s1", 100, "cited event");
    let id = ViewId::new("v1");

    let err = log.mark_stale(&ViewId::new("missing"), "x", 1).unwrap_err();
    assert!(matches!(err, Error::NotFound(_)));

    let created = log
        .put_view(
            NewView::new(id.as_str(), ViewKind::FACT, "Title")
                .body("body")
                .citation(Citation::event(event.id))
                .created_at_ms(100)
                .updated_at_ms(200),
        )
        .unwrap();
    assert_eq!(created.version, 1);

    log.mark_stale(&id, "because", 1234).unwrap();
    let stale = log.get_view(&id).unwrap().unwrap();
    assert_eq!(stale.stale_since, Some(1234));
    assert_eq!(stale.stale_reason.as_deref(), Some("because"));
    assert_eq!(stale.updated_at_ms, 200);
    assert_eq!(stale.citations.len(), 1);

    assert!(log.list_views(&ViewFilter::default()).unwrap().is_empty());
    assert_eq!(
        log.list_views(&ViewFilter {
            include_stale: true,
            ..ViewFilter::default()
        })
        .unwrap()
        .len(),
        1
    );

    assert!(log.delete_view(&id).unwrap());
    assert!(log.get_view(&id).unwrap().is_none());
    assert!(!log.delete_view(&id).unwrap());

    // Citations cascade with the view.
    let raw = rusqlite::Connection::open(dir.path().join("memory.db")).unwrap();
    let remaining: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM citations WHERE view_id = 'v1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
}

fn forget_fixture(log: &SqliteEventLog) -> (Vec<Event>, Event) {
    let s1_first = append(log, "s1", 100, "s1 first");
    let s1_second = append(log, "s1", 200, "s1 second");
    let s1_third = append(log, "s1", 300, "s1 third");
    let s2 = append(log, "s2", 400, "s2 only");

    log.put_view(
        NewView::new("v-event", ViewKind::FACT, "V event").citation(Citation::event(s1_first.id)),
    )
    .unwrap();
    log.put_view(
        NewView::new("v-range", ViewKind::FACT, "V range").citation(Citation::range("s1", 1, 2)),
    )
    .unwrap();
    log.put_view(
        NewView::new("v-session", ViewKind::SUMMARY, "V session")
            .scope(Scope::Session)
            .session_id("s1")
            .body("session view"),
    )
    .unwrap();
    log.put_view(
        NewView::new("v-other", ViewKind::FACT, "V other").citation(Citation::event(s2.id)),
    )
    .unwrap();
    log.put_view(
        NewView::new("v-multi", ViewKind::FACT, "V multi")
            .citations([Citation::event(s1_second.id), Citation::event(s2.id)]),
    )
    .unwrap();

    (vec![s1_first, s1_second, s1_third], s2)
}

#[test]
fn forget_session_mark_stale_marks_views_and_deletes_events_and_citations() {
    let (_dir, log) = open();
    let (s1_events, s2_event) = forget_fixture(&log);

    let report = log
        .forget_session(&SessionKey::new("s1"), ForgetMode::MarkStale)
        .unwrap();
    assert_eq!(
        report,
        event_memory::ForgetReport {
            events: 3,
            citations: 3,
            views_staled: 4,
            views_deleted: 0,
        }
    );

    for event in &s1_events {
        assert!(log.get_event(event.id).unwrap().is_none());
    }
    assert!(log.get_event(s2_event.id).unwrap().is_some());

    let session = SessionKey::new("s1");
    let event_view = log.get_view(&ViewId::new("v-event")).unwrap().unwrap();
    assert_eq!(event_view.stale_since, Some(300));
    assert_eq!(
        event_view.stale_reason.as_deref(),
        Some("session s1 forgotten")
    );
    assert!(event_view.citations.is_empty());

    let range_view = log.get_view(&ViewId::new("v-range")).unwrap().unwrap();
    assert_eq!(range_view.stale_since, Some(300));
    assert!(range_view.citations.is_empty());

    let session_view = log.get_view(&ViewId::new("v-session")).unwrap().unwrap();
    assert_eq!(session_view.stale_since, Some(300));
    assert_eq!(session_view.session_id.as_ref(), Some(&session));

    let multi = log.get_view(&ViewId::new("v-multi")).unwrap().unwrap();
    assert_eq!(multi.stale_since, Some(300));
    assert_eq!(multi.citations, vec![Citation::event(s2_event.id)]);

    let other = log.get_view(&ViewId::new("v-other")).unwrap().unwrap();
    assert_eq!(other.stale_since, None);
    assert_eq!(other.citations, vec![Citation::event(s2_event.id)]);

    assert!(log.verify_citations().unwrap().is_empty());
}

#[test]
fn forget_session_delete_views_deletes_referencing_views_and_cascades_citations() {
    let (_dir, log) = open();
    let (s1_events, s2_event) = forget_fixture(&log);

    let report = log
        .forget_session(&SessionKey::new("s1"), ForgetMode::DeleteViews)
        .unwrap();
    assert_eq!(
        report,
        event_memory::ForgetReport {
            events: 3,
            citations: 4,
            views_staled: 0,
            views_deleted: 4,
        }
    );

    for event in &s1_events {
        assert!(log.get_event(event.id).unwrap().is_none());
    }
    assert!(log.get_event(s2_event.id).unwrap().is_some());

    for id in ["v-event", "v-range", "v-session", "v-multi"] {
        assert!(log.get_view(&ViewId::new(id)).unwrap().is_none(), "{id}");
    }
    let other = log.get_view(&ViewId::new("v-other")).unwrap().unwrap();
    assert_eq!(other.citations, vec![Citation::event(s2_event.id)]);
    assert!(log.verify_citations().unwrap().is_empty());
}

#[test]
fn forget_session_missing_is_not_found() {
    let (_dir, log) = open();
    let event = append(&log, "s1", 100, "keep me");
    let err = log
        .forget_session(&SessionKey::new("nope"), ForgetMode::MarkStale)
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)));
    let err = log
        .forget_session(&SessionKey::new("nope"), ForgetMode::DeleteViews)
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)));
    // Existing session untouched by failed calls.
    assert!(log.get_event(event.id).unwrap().is_some());
}

#[test]
fn verify_citations_reports_dangling_and_malformed_rows() {
    let (dir, log) = open();
    let first = append(&log, "s1", 100, "alpha beta");
    let second = append(&log, "s1", 200, "gamma delta");

    log.put_view(
        NewView::new("v-event", ViewKind::FACT, "V event").citation(Citation::event(first.id)),
    )
    .unwrap();
    log.put_view(
        NewView::new("v-range", ViewKind::FACT, "V range").citation(Citation::range("s1", 1, 1)),
    )
    .unwrap();
    log.put_view(
        NewView::new("v-healthy", ViewKind::FACT, "V healthy")
            .citation(Citation::event(second.id).with_span(0, 5)),
    )
    .unwrap();

    assert!(log.verify_citations().unwrap().is_empty());

    // Simulate external corruption through a raw connection: foreign keys are
    // off on this connection so deleting the event leaves its citations behind.
    let raw = rusqlite::Connection::open(dir.path().join("memory.db")).unwrap();
    raw.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    raw.execute("DELETE FROM events WHERE id = ?1", [first.id.0])
        .unwrap();

    // Malformed rows: no target at all, and an incomplete range.
    raw.execute(
        "INSERT INTO citations
            (view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end)
         VALUES ('v-healthy', 5, NULL, NULL, NULL, NULL, 0, NULL)",
        [],
    )
    .unwrap();
    raw.execute(
        "INSERT INTO citations
            (view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end)
         VALUES ('v-healthy', 6, NULL, 's1', 1, NULL, NULL, NULL)",
        [],
    )
    .unwrap();
    // Mixed event + range shape.
    raw.execute(
        "INSERT INTO citations
            (view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end)
         VALUES ('v-healthy', 7, ?1, 's1', NULL, NULL, NULL, NULL)",
        [second.id.0],
    )
    .unwrap();

    let problems = log.verify_citations().unwrap();
    assert_eq!(problems.len(), 5, "problems: {problems:?}");
    assert!(
        problems
            .iter()
            .any(|p| p.contains("v-event") && p.contains("missing"))
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("v-range") && p.contains("has no events"))
    );
    assert!(
        problems
            .iter()
            .all(|p| !p.contains("v-healthy citation #0"))
    );
    assert!(problems.iter().filter(|p| p.contains("v-healthy")).count() == 3);
}

#[test]
fn citation_range_accepts_oversized_unsigned_bounds() {
    let (_dir, log) = open();
    append(&log, "s1", 100, "event one");
    let view = log
        .put_view(
            NewView::new("v-wide", ViewKind::FACT, "Wide range").citation(Citation::range(
                "s1",
                0,
                u64::MAX,
            )),
        )
        .unwrap();
    assert_eq!(
        view.citations,
        vec![Citation::range("s1", 0, i64::MAX as u64)],
        "put_view must return the citations it stores"
    );
    let stored = log.get_view(&ViewId::new("v-wide")).unwrap().unwrap();
    assert_eq!(
        stored.citations, view.citations,
        "stored and returned citations must be identical"
    );

    let err = log
        .put_view(
            NewView::new("v-too-high", ViewKind::FACT, "Too high").citation(Citation::range(
                "s1",
                u64::MAX,
                u64::MAX,
            )),
        )
        .unwrap_err();
    assert!(is_citation_missing(&err), "{err}");
}

#[test]
fn view_search_rejects_nul_bytes() {
    let (_dir, log) = open();
    log.put_view(NewView::new("v1", ViewKind::FACT, "V1").body("alpha beta"))
        .unwrap();
    for text in ["\0", "alpha\0beta"] {
        let err = log
            .search_views(&ViewQuery {
                text: text.to_owned(),
                filter: ViewFilter::default(),
                limit: None,
            })
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    }
}

#[test]
fn view_fts_snippets_match_with_tokenizer_rules() {
    let (_dir, log) = open();
    let body = format!("{}résumé", "prefix ".repeat(50));
    log.put_view(NewView::new("v-accent", ViewKind::FACT, "Accent").body(body))
        .unwrap();
    let hits = log
        .search_views(&ViewQuery {
            text: "resume".to_owned(),
            filter: ViewFilter::default(),
            limit: None,
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, ViewId::new("v-accent"));
    assert!(
        hits[0].snippet.contains("résumé"),
        "snippet was {:?}",
        hits[0].snippet
    );
}

#[test]
fn verify_citations_rejects_negative_offsets_and_range_bounds() {
    let (dir, log) = open();
    let first = append(&log, "s1", 100, "alpha beta");
    log.put_view(
        NewView::new("v-negative", ViewKind::FACT, "Negative").citation(Citation::event(first.id)),
    )
    .unwrap();

    let raw = rusqlite::Connection::open(dir.path().join("memory.db")).unwrap();
    raw.execute(
        "INSERT INTO citations (view_id, idx, event_id, span_start, span_end)
         VALUES ('v-negative', 1, ?1, -1, 0)",
        [first.id.0],
    )
    .unwrap();
    raw.execute(
        "INSERT INTO citations (view_id, idx, session_id, from_seq, to_seq)
         VALUES ('v-negative', 2, 's1', -1, 1)",
        [],
    )
    .unwrap();
    raw.execute(
        "INSERT INTO citations (view_id, idx, session_id, from_seq, to_seq)
         VALUES ('v-negative', 3, 's1', 0, -1)",
        [],
    )
    .unwrap();

    let problems = log.verify_citations().unwrap();
    assert_eq!(problems.len(), 3, "problems: {problems:?}");
    for idx in 1..=3 {
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains(&format!("citation #{idx}"))
                    && problem.contains("nonnegative")),
            "missing nonnegative finding for citation #{idx}: {problems:?}"
        );
    }
    assert!(
        problems
            .iter()
            .all(|problem| !problem.contains("citation #0"))
    );
}
