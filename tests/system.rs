#![cfg(feature = "sqlite")]

use event_memory::traits::{EventLog, Retrieval};
use event_memory::{
    BudgetedRenderer, CallbackConsolidator, Citation, Config, Error, Fts5Retrieval, HotBlock,
    HotScope, MemorySystem, NewEvent, NewView, NoConsolidation, NoHotRenderer, ProjectId,
    QueryLimits, ReadRequest, ReadTarget, Result, Scope, SearchRequest, SessionKey, SqliteEventLog,
    View, ViewFilter, ViewId, ViewKind, ViewQuery, ViewSource,
};
use tempfile::TempDir;

fn open() -> (TempDir, SqliteEventLog) {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(dir.path().join("memory.db"), Config::default()).unwrap();
    (dir, log)
}

fn budgeted_system(
    log: &SqliteEventLog,
) -> MemorySystem<SqliteEventLog, Fts5Retrieval, NoConsolidation, BudgetedRenderer> {
    MemorySystem::new(
        log.clone(),
        Fts5Retrieval::new(log.clone()),
        NoConsolidation,
        BudgetedRenderer::new(2200, 1375),
    )
}

#[test]
fn event_and_view_delegation() {
    let (_dir, log) = open();
    let system = budgeted_system(&log);

    let event = system
        .append(
            NewEvent::new()
                .session_id("s1")
                .project_id("p1")
                .ts_ms(42)
                .title("Rust memory")
                .text("deterministic renderer over views"),
        )
        .unwrap();
    assert_eq!(
        system.store().get_event(event.id).unwrap(),
        Some(event.clone())
    );
    assert_eq!(system.get_event(event.id).unwrap(), Some(event.clone()));

    let window = system
        .read_window(&ReadRequest::new(ReadTarget::Range {
            session_id: SessionKey::new("s1"),
            from_seq: 1,
            to_seq: 1,
        }))
        .unwrap();
    assert_eq!(window.events, vec![event.clone()]);

    let hits = system
        .search(&SearchRequest {
            text: "deterministic".to_owned(),
            ..SearchRequest::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, event.id);

    let view = system
        .put_view(
            NewView::new("user:fact1", ViewKind::FACT, "User likes Rust")
                .scope(Scope::User)
                .body("Rustacean")
                .updated_at_ms(10),
        )
        .unwrap();
    assert_eq!(view.id, ViewId::new("user:fact1"));
    assert_eq!(system.get_view(&view.id).unwrap(), Some(view.clone()));

    let listed = system
        .list_views(&ViewFilter {
            scope: Some(Scope::User),
            ..ViewFilter::default()
        })
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, view.id);

    let view_hits = system
        .search_views(&ViewQuery {
            text: "Rustacean".to_owned(),
            filter: ViewFilter::default(),
            limit: None,
        })
        .unwrap();
    assert!(view_hits.iter().any(|hit| hit.id == view.id));

    system.mark_stale(&view.id, "outdated", 99).unwrap();
    let stale = system.get_view(&view.id).unwrap().unwrap();
    assert_eq!(stale.stale_since, Some(99));
    assert_eq!(stale.stale_reason.as_deref(), Some("outdated"));

    assert!(system.delete_view(&view.id).unwrap());
    assert_eq!(system.get_view(&view.id).unwrap(), None);
    assert!(!system.delete_view(&view.id).unwrap());
}

#[test]
fn render_hot_selects_scopes_kinds_and_session_views() {
    let (_dir, log) = open();
    let system = budgeted_system(&log);

    system
        .put_view(
            NewView::new("user:fact", ViewKind::FACT, "User fact")
                .scope(Scope::User)
                .body("likes rust")
                .updated_at_ms(100),
        )
        .unwrap();
    system
        .put_view(
            NewView::new("proj:fact", ViewKind::FACT, "Project fact")
                .scope(Scope::Project)
                .project_id("p1")
                .body("uses sqlite")
                .updated_at_ms(200),
        )
        .unwrap();
    system
        .put_view(
            NewView::new("proj:other", ViewKind::FACT, "Other project")
                .scope(Scope::Project)
                .project_id("p2")
                .body("hidden")
                .updated_at_ms(200),
        )
        .unwrap();
    system
        .put_view(
            NewView::new("sess:sum", ViewKind::SUMMARY, "Session summary")
                .scope(Scope::Session)
                .session_id("s1")
                .body("three events")
                .updated_at_ms(150),
        )
        .unwrap();

    let scope = HotScope {
        user: true,
        project_id: Some(ProjectId::new("p1")),
        project: true,
        session_id: Some(SessionKey::new("s1")),
        kinds: None,
    };
    let block = system.render_hot(&scope).unwrap();
    assert!(block.included.contains(&ViewId::new("user:fact")));
    assert!(block.included.contains(&ViewId::new("proj:fact")));
    assert!(block.included.contains(&ViewId::new("sess:sum")));
    assert!(!block.included.contains(&ViewId::new("proj:other")));
    assert!(block.text.contains("- User fact: likes rust\n"));
    assert!(block.text.contains("- Project fact: uses sqlite\n"));
    assert!(block.text.contains("- Session summary: three events\n"));
    // Session views render under the project heading.
    let project_pos = block.text.find("### Project (this codebase)").unwrap();
    let session_pos = block.text.find("- Session summary:").unwrap();
    assert!(session_pos > project_pos);

    // Kinds filter.
    let facts_only = HotScope {
        kinds: Some(vec![ViewKind::FACT]),
        ..scope.clone()
    };
    let block = system.render_hot(&facts_only).unwrap();
    assert!(block.included.contains(&ViewId::new("user:fact")));
    assert!(!block.included.contains(&ViewId::new("sess:sum")));

    // Project scope without a project id is rejected.
    let missing_project = HotScope {
        project: true,
        project_id: None,
        ..HotScope::default()
    };
    let err = system.render_hot(&missing_project).unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)));

    // Session-only scope.
    let session_only = HotScope {
        session_id: Some(SessionKey::new("s1")),
        ..HotScope::default()
    };
    let block = system.render_hot(&session_only).unwrap();
    assert_eq!(block.included, vec![ViewId::new("sess:sum")]);
}

#[test]
fn render_hot_at_respects_expiry_only_with_now() {
    let (_dir, log) = open();
    let system = budgeted_system(&log);

    system
        .put_view(
            NewView::new("user:temp", ViewKind::FACT, "Temporary")
                .scope(Scope::User)
                .body("expires at 1000")
                .updated_at_ms(50)
                .expires_at(1000),
        )
        .unwrap();
    system
        .put_view(
            NewView::new("user:perm", ViewKind::FACT, "Permanent")
                .scope(Scope::User)
                .body("never expires")
                .updated_at_ms(40),
        )
        .unwrap();

    let scope = HotScope {
        user: true,
        ..HotScope::default()
    };

    let at_expiry = system.render_hot_at(&scope, Some(1000)).unwrap();
    assert_eq!(at_expiry.included, vec![ViewId::new("user:perm")]);
    let after_expiry = system.render_hot_at(&scope, Some(1001)).unwrap();
    assert_eq!(after_expiry.included, vec![ViewId::new("user:perm")]);
    let before_expiry = system.render_hot_at(&scope, Some(999)).unwrap();
    assert!(before_expiry.included.contains(&ViewId::new("user:temp")));
    assert!(before_expiry.included.contains(&ViewId::new("user:perm")));

    // `None` ignores expires_at; `render_hot` delegates to `render_hot_at(.., None)`.
    let ignored = system.render_hot(&scope).unwrap();
    assert!(ignored.included.contains(&ViewId::new("user:temp")));
    assert_eq!(ignored, system.render_hot_at(&scope, None).unwrap());

    // Stale views are excluded from rendering.
    system
        .mark_stale(&ViewId::new("user:perm"), "gone", 5)
        .unwrap();
    let block = system.render_hot(&scope).unwrap();
    assert_eq!(block.included, vec![ViewId::new("user:temp")]);
}

#[test]
fn consolidate_runs_policy_and_persists_views_in_order() {
    let (_dir, log) = open();
    let event = log
        .append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(1)
                .text("source event"),
        )
        .unwrap();
    let event_id = event.id;

    let consolidator = CallbackConsolidator::new(
        move |scope: &Scope, _log: &dyn EventLog| -> Result<Vec<View>> {
            assert_eq!(*scope, Scope::User);
            Ok(vec![
                View {
                    id: ViewId::new("cb:one"),
                    scope: Scope::User,
                    project_id: None,
                    session_id: None,
                    kind: ViewKind::FACT,
                    title: "Callback one".to_owned(),
                    body: "first".to_owned(),
                    tags: Vec::new(),
                    citations: vec![Citation::event(event_id)],
                    source: ViewSource::REVIEW,
                    version: 1,
                    created_at_ms: 10,
                    updated_at_ms: 20,
                    stale_since: None,
                    stale_reason: None,
                    expires_at: None,
                },
                View {
                    id: ViewId::new("cb:two"),
                    scope: Scope::User,
                    project_id: None,
                    session_id: None,
                    kind: ViewKind::FACT,
                    title: "Callback two".to_owned(),
                    body: "second".to_owned(),
                    tags: Vec::new(),
                    citations: Vec::new(),
                    source: ViewSource::REVIEW,
                    version: 1,
                    created_at_ms: 11,
                    updated_at_ms: 21,
                    stale_since: None,
                    stale_reason: None,
                    expires_at: None,
                },
            ])
        },
    );
    let system = budgeted_system(&log).with_consolidation(consolidator);

    let persisted = system.consolidate(&Scope::User).unwrap();
    let ids: Vec<ViewId> = persisted.iter().map(|view| view.id.clone()).collect();
    assert_eq!(ids, vec![ViewId::new("cb:one"), ViewId::new("cb:two")]);
    assert_eq!(persisted[0].citations, vec![Citation::event(event.id)]);
    assert_eq!(persisted[0].updated_at_ms, 20);
    for view in &persisted {
        assert_eq!(system.get_view(&view.id).unwrap().as_ref(), Some(view));
    }

    let block = system
        .render_hot(&HotScope::user_and_project("p1"))
        .unwrap();
    assert!(block.included.contains(&ViewId::new("cb:one")));
    assert!(block.text.contains("- Callback one: first [cites e"));
}

struct NullRetrieval;

impl Retrieval for NullRetrieval {
    fn search(&self, _request: &SearchRequest) -> Result<Vec<event_memory::Hit>> {
        Ok(Vec::new())
    }
}

#[test]
fn policy_builder_methods_swap_policies() {
    let (_dir, log) = open();
    let system = MemorySystem::new(
        log.clone(),
        Fts5Retrieval::new(log.clone()),
        NoConsolidation,
        NoHotRenderer,
    );
    system
        .append(NewEvent::new().session_id("s1").text("searchable text"))
        .unwrap();
    system
        .put_view(
            NewView::new("user:visible", ViewKind::FACT, "Visible")
                .scope(Scope::User)
                .body("rendered later")
                .updated_at_ms(1),
        )
        .unwrap();

    let scope = HotScope {
        user: true,
        ..HotScope::default()
    };
    assert_eq!(system.render_hot(&scope).unwrap(), HotBlock::default());

    let system = system.with_hot_renderer(BudgetedRenderer::new(2200, 1375));
    let block = system.render_hot(&scope).unwrap();
    assert_eq!(block.included, vec![ViewId::new("user:visible")]);

    let system = system.with_retrieval(NullRetrieval);
    let hits = system
        .search(&SearchRequest {
            text: "searchable".to_owned(),
            ..SearchRequest::default()
        })
        .unwrap();
    assert!(hits.is_empty());

    let system = system.with_consolidation(CallbackConsolidator::new(
        |_scope: &Scope, _log: &dyn EventLog| -> Result<Vec<View>> { Ok(Vec::new()) },
    ));
    assert!(system.consolidate(&Scope::User).unwrap().is_empty());
}

#[test]
fn query_read_only_is_forwarded() {
    let (_dir, log) = open();
    let system = budgeted_system(&log);
    let event = system
        .append(
            NewEvent::new()
                .session_id("s1")
                .project_id("p1")
                .text("guarded query target"),
        )
        .unwrap();

    let result = system
        .query_read_only(
            "SELECT id, session_id FROM v_events ORDER BY id",
            QueryLimits::default(),
        )
        .unwrap();
    assert_eq!(
        result.columns,
        vec!["id".to_owned(), "session_id".to_owned()]
    );
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0][0], serde_json::json!(event.id.0));
    assert_eq!(result.rows[0][1], serde_json::json!("s1"));

    let rejected = system.query_read_only("DELETE FROM events", QueryLimits::default());
    assert!(matches!(rejected, Err(Error::QueryRejected(_))));
}
