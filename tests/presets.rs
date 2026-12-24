#![cfg(feature = "sqlite")]

use event_memory::traits::{Consolidation, EventLog, ViewStore};
use event_memory::{
    CallbackConsolidator, Citation, Config, Error, ForgetMode, HotBlock, HotScope, NewView,
    NoConsolidation, ProjectId, Result, Scope, SearchRequest, SessionKey,
    SessionSummaryConsolidator, SqliteEventLog, View, ViewFilter, ViewId, ViewKind, ViewQuery,
    ViewSource, fact_store, layered, raw_log,
};
use tempfile::TempDir;

fn open() -> (TempDir, SqliteEventLog) {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(dir.path().join("memory.db"), Config::default()).unwrap();
    (dir, log)
}

#[test]
fn raw_log_searches_events_and_never_renders_hot() {
    let (_dir, log) = open();
    let system = raw_log(log.clone());
    system
        .append(
            event_memory::NewEvent::new()
                .session_id("s1")
                .title("Hello")
                .text("hello world"),
        )
        .unwrap();
    system
        .append(
            event_memory::NewEvent::new()
                .session_id("s1")
                .text("deterministic memory system"),
        )
        .unwrap();

    let hits = system
        .search(&SearchRequest {
            text: "deterministic".to_owned(),
            ..SearchRequest::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, SessionKey::new("s1"));

    let block = system
        .render_hot(&HotScope::user_and_project("p1"))
        .unwrap();
    assert_eq!(block, HotBlock::default());
    // The preset store is the same underlying log.
    assert_eq!(system.store().path(), log.path());
}

#[test]
fn fact_store_renders_and_searches_fact_views() {
    let (_dir, log) = open();
    let system = fact_store(log.clone());

    system
        .put_view(
            event_memory::NewView::new("user:tea", ViewKind::FACT, "User fact")
                .scope(Scope::User)
                .body("likes tea")
                .updated_at_ms(10),
        )
        .unwrap();
    system
        .put_view(
            event_memory::NewView::new("proj:sqlite", ViewKind::FACT, "Project fact")
                .scope(Scope::Project)
                .project_id("p1")
                .body("uses sqlite")
                .updated_at_ms(20),
        )
        .unwrap();

    let hits = system
        .search_views(&ViewQuery {
            text: "tea".to_owned(),
            filter: ViewFilter::default(),
            limit: None,
        })
        .unwrap();
    assert!(hits.iter().any(|hit| hit.id == ViewId::new("user:tea")));

    let block = system
        .render_hot(&HotScope::user_and_project("p1"))
        .unwrap();
    assert_eq!(
        block.included,
        vec![ViewId::new("user:tea"), ViewId::new("proj:sqlite")]
    );
    assert!(block.text.contains("- User fact: likes tea\n"));
    assert!(block.text.contains("- Project fact: uses sqlite\n"));
    assert!(block.chars <= 2200 + 1375 + 200);
}

#[test]
fn fact_store_hot_rendering_obeys_default_budgets() {
    let (_dir, log) = open();
    let system = fact_store(log.clone());
    for i in 0..20 {
        system
            .put_view(
                event_memory::NewView::new(format!("user:f{i}"), ViewKind::FACT, format!("F{i}"))
                    .scope(Scope::User)
                    .body("x".repeat(200))
                    .updated_at_ms(i),
            )
            .unwrap();
    }
    let block = system
        .render_hot(&HotScope {
            user: true,
            ..HotScope::default()
        })
        .unwrap();
    // Each line costs 2 + 2 + 200 + 1 = 205 chars; user budget 1375 fits 6.
    assert_eq!(block.included.len(), 6);
    assert_eq!(block.omitted, 14);
    assert!(block.text.contains("- +14 more (use memory search)\n"));
    // 6 lines * 205 chars = 1230 <= 1375 user budget.
    assert!(block.included.len() * 205 <= 1375);
    assert_eq!(block.included.len() * 205, 1230);
}

#[test]
fn layered_with_callback_consolidator_persists_and_renders() {
    let (_dir, log) = open();
    let event = log
        .append(
            event_memory::NewEvent::new()
                .session_id("s1")
                .ts_ms(7)
                .text("layered source event"),
        )
        .unwrap();
    let event_id = event.id;

    let consolidator = CallbackConsolidator::new(
        move |scope: &Scope, _log: &dyn EventLog| -> Result<Vec<View>> {
            assert_eq!(*scope, Scope::Project);
            Ok(vec![View {
                id: ViewId::new("cb:layered"),
                scope: Scope::Project,
                project_id: Some(ProjectId::new("p1")),
                session_id: None,
                kind: ViewKind::FACT,
                title: "Layered fact".to_owned(),
                body: "callback body".to_owned(),
                tags: Vec::new(),
                citations: vec![Citation::event(event_id)],
                source: ViewSource::REVIEW,
                version: 1,
                created_at_ms: 7,
                updated_at_ms: 8,
                stale_since: None,
                stale_reason: None,
                expires_at: None,
            }])
        },
    );
    let system = layered(log.clone(), consolidator);

    let persisted = system.consolidate(&Scope::Project).unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].id, ViewId::new("cb:layered"));
    assert!(
        system
            .get_view(&ViewId::new("cb:layered"))
            .unwrap()
            .is_some()
    );

    let block = system
        .render_hot(&HotScope {
            user: false,
            project_id: Some(ProjectId::new("p1")),
            project: true,
            session_id: None,
            kinds: None,
        })
        .unwrap();
    assert_eq!(block.included, vec![ViewId::new("cb:layered")]);
    assert!(block.text.contains(&format!(
        "- Layered fact: callback body [cites e{}]\n",
        event_id.0
    )));
    assert!(
        block
            .text
            .starts_with("## Memory\n\n### Project (this codebase)\n")
    );
}

#[test]
fn session_summary_consolidator_builds_deterministic_summary() {
    let (_dir, log) = open();
    let first_event = log
        .append(
            event_memory::NewEvent::new()
                .session_id("s1")
                .ts_ms(100)
                .title("First message")
                .text("hello"),
        )
        .unwrap();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s1")
            .ts_ms(200)
            .kind(event_memory::EventKind::TOOL_CALL)
            .text("tool call"),
    )
    .unwrap();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s1")
            .ts_ms(300)
            .text("world"),
    )
    .unwrap();

    let system = layered(log.clone(), SessionSummaryConsolidator::new("s1"));
    let views = system.consolidate(&Scope::Session).unwrap();
    assert_eq!(views.len(), 1);
    let view = &views[0];
    assert_eq!(view.id, ViewId::new("summary:s1"));
    assert_eq!(view.scope, Scope::Session);
    assert_eq!(view.project_id, None);
    assert_eq!(view.session_id, Some(SessionKey::new("s1")));
    assert_eq!(view.kind, ViewKind::SUMMARY);
    assert_eq!(view.source, ViewSource::AGENT);
    assert_eq!(view.title, "First message");
    assert_eq!(
        view.body,
        "Session s1: 3 events, seq 1..3, ts 100..300; kinds: message=2, tool_call=1"
    );
    assert_eq!(
        view.citations,
        vec![Citation::event(first_event.id), Citation::range("s1", 1, 3)]
    );
    assert_eq!(view.created_at_ms, 100);
    assert_eq!(view.updated_at_ms, 300);
    assert_eq!(view.version, 1);

    // Deterministic body/title/citations on rebuild; version increments.
    let again = system.consolidate(&Scope::Session).unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].version, 2);
    assert_eq!(again[0].title, view.title);
    assert_eq!(again[0].body, view.body);
    assert_eq!(again[0].citations, view.citations);
    assert_eq!(again[0].created_at_ms, view.created_at_ms);
    assert_eq!(again[0].updated_at_ms, view.updated_at_ms);

    // The summary renders as a session view under the project heading.
    let block = system
        .render_hot(&HotScope {
            user: false,
            project_id: None,
            project: false,
            session_id: Some(SessionKey::new("s1")),
            kinds: None,
        })
        .unwrap();
    assert_eq!(block.included, vec![ViewId::new("summary:s1")]);
    assert!(block.text.contains(
        "- First message: Session s1: 3 events, seq 1..3, ts 100..300; kinds: message=2, tool_call=1 [cites e1,s1:1-3]\n"
    ));
}

#[test]
fn session_summary_consolidator_title_fallbacks_and_project_id() {
    let (_dir, log) = open();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s2")
            .ts_ms(10)
            .text("  hello\n  world  "),
    )
    .unwrap();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s3")
            .ts_ms(20)
            .title("   ")
            .text("  \t "),
    )
    .unwrap();

    let system2 = layered(
        log.clone(),
        SessionSummaryConsolidator::new("s2").with_project_id("p1"),
    );
    let views = system2.consolidate(&Scope::Session).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].title, "hello world");
    assert_eq!(views[0].project_id, Some(ProjectId::new("p1")));
    assert_eq!(
        views[0].body,
        "Session s2: 1 events, seq 1..1, ts 10..10; kinds: message=1"
    );

    let system3 = layered(log.clone(), SessionSummaryConsolidator::new("s3"));
    let views = system3.consolidate(&Scope::Session).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].title, "session s3");

    // Unknown session yields no views rather than an error.
    let system_missing = layered(log.clone(), SessionSummaryConsolidator::new("missing"));
    assert!(
        system_missing
            .consolidate(&Scope::Session)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn no_consolidation_returns_empty() {
    let (_dir, log) = open();
    let system = raw_log(log.clone());
    assert!(system.consolidate(&Scope::User).unwrap().is_empty());
    let consolidator = NoConsolidation;
    assert!(
        Consolidation::rebuild(&consolidator, &Scope::Project, &log as &dyn EventLog)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn session_summary_reads_gapped_sequences_beyond_the_first_window() {
    let (_dir, log) = open();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s1")
            .seq(1)
            .text("first"),
    )
    .unwrap();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s1")
            .seq(1000)
            .text("far"),
    )
    .unwrap();
    let system = layered(log.clone(), SessionSummaryConsolidator::new("s1"));
    let views = system.consolidate(&Scope::Session).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(
        views[0].body,
        "Session s1: 2 events, seq 1..1000, ts 0..0; kinds: message=2"
    );
    assert_eq!(
        views[0].citations,
        vec![
            Citation::event(event_memory::EventId(1)),
            Citation::range("s1", 1, 1000)
        ]
    );
}

#[test]
fn session_summary_pages_past_the_read_event_cap() {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(
        dir.path().join("memory.db"),
        Config {
            read_max_events: 501,
            ..Config::default()
        },
    )
    .unwrap();
    for i in 1..=550 {
        log.append(
            event_memory::NewEvent::new()
                .session_id("s1")
                .ts_ms(i)
                .text(format!("event {i}")),
        )
        .unwrap();
    }
    let system = layered(log.clone(), SessionSummaryConsolidator::new("s1"));
    let views = system.consolidate(&Scope::Session).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(
        views[0].body,
        "Session s1: 550 events, seq 1..550, ts 1..550; kinds: message=550"
    );
    assert_eq!(
        views[0].citations,
        vec![
            Citation::event(event_memory::EventId(1)),
            Citation::range("s1", 1, 550)
        ]
    );
}

#[test]
fn session_summary_pages_sparse_sequences_without_scanning_gaps() {
    let (_dir, log) = open();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s1")
            .seq(1)
            .text("first"),
    )
    .unwrap();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s1")
            .seq(1_000_000_000_000)
            .text("far"),
    )
    .unwrap();
    let system = layered(log.clone(), SessionSummaryConsolidator::new("s1"));
    let views = system.consolidate(&Scope::Session).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(
        views[0].body,
        "Session s1: 2 events, seq 1..1000000000000, ts 0..0; kinds: message=2"
    );
    assert_eq!(
        views[0].citations,
        vec![
            Citation::event(event_memory::EventId(1)),
            Citation::range("s1", 1, 1_000_000_000_000)
        ]
    );
}

#[test]
fn session_summary_ids_are_distinct_for_similar_and_long_sessions() {
    let (_dir, log) = open();
    let long_a = format!("{}a", "x".repeat(200));
    let long_b = format!("{}b", "x".repeat(200));
    let sessions = ["s/a", "s_a", long_a.as_str(), long_b.as_str()];
    let mut ids = Vec::new();
    for session in sessions {
        log.append(
            event_memory::NewEvent::new()
                .session_id(session)
                .text("event"),
        )
        .unwrap();
        let system = layered(log.clone(), SessionSummaryConsolidator::new(session));
        let views = system.consolidate(&Scope::Session).unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].session_id, Some(SessionKey::new(session)));
        ids.push(views[0].id.clone());
        assert!(
            system
                .get_view(&views[0].id)
                .unwrap()
                .is_some_and(|stored| stored.session_id == Some(SessionKey::new(session))),
            "summary for {session} should remain stored under its own id"
        );
    }
    ids.sort();
    ids.dedup();
    assert_eq!(
        ids.len(),
        sessions.len(),
        "distinct sessions collided: {ids:?}"
    );
}

#[test]
fn session_summary_publication_is_bound_to_the_rebuilt_events() {
    let (_dir, log) = open();
    let first = log
        .append(event_memory::NewEvent::new().session_id("s1").text("old"))
        .unwrap();
    let stale_view = SessionSummaryConsolidator::new("s1")
        .rebuild(&Scope::Session, &log as &dyn EventLog)
        .unwrap()
        .remove(0);

    log.forget_session(&SessionKey::new("s1"), ForgetMode::DeleteViews)
        .unwrap();
    let replayed = log
        .append(event_memory::NewEvent::new().session_id("s1").text("new"))
        .unwrap();
    assert_ne!(first.id, replayed.id);

    let err = log
        .put_view(event_memory::NewView::from(stale_view))
        .unwrap_err();
    assert!(matches!(err, Error::CitationMissing(_)), "{err:?}");

    let system = layered(log.clone(), SessionSummaryConsolidator::new("s1"));
    let views = system.consolidate(&Scope::Session).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(
        views[0].citations,
        vec![Citation::event(replayed.id), Citation::range("s1", 1, 1)]
    );
}

#[test]
fn summary_consolidation_conflicts_when_the_id_belongs_to_another_session() {
    let (_dir, log) = open();
    log.append(
        event_memory::NewEvent::new()
            .session_id("s1")
            .ts_ms(1)
            .text("first message"),
    )
    .unwrap();

    // Occupy the id session `s1`'s summary would use with a view bound to a
    // different session, the state a truncated-key hash collision produces.
    log.put_view(NewView::from(View {
        id: ViewId::new("summary:s1"),
        scope: Scope::Session,
        project_id: None,
        session_id: Some(SessionKey::new("other")),
        kind: ViewKind::SUMMARY,
        title: "Other summary".to_owned(),
        body: "other session".to_owned(),
        tags: Vec::new(),
        citations: Vec::new(),
        source: ViewSource::AGENT,
        version: 1,
        created_at_ms: 0,
        updated_at_ms: 0,
        stale_since: None,
        stale_reason: None,
        expires_at: None,
    }))
    .unwrap();

    let system = layered(log.clone(), SessionSummaryConsolidator::new("s1"));
    let err = system.consolidate(&Scope::Session).unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err:?}");

    // The other session's stored view is untouched.
    let stored = log
        .get_view(&ViewId::new("summary:s1"))
        .unwrap()
        .expect("the stored view must survive the conflict");
    assert_eq!(stored.session_id, Some(SessionKey::new("other")));
    assert_eq!(stored.title, "Other summary");
}
