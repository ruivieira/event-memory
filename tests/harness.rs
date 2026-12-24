#![cfg(feature = "harness")]

use std::sync::atomic::{AtomicUsize, Ordering};

use event_memory::harness::{
    Answer, CHECK_APPEND_ONLY_LOG, CHECK_CITATIONS, CHECK_DETERMINISTIC_RENDER, CHECK_PROMPT_CACHE,
    Case, CharsPer4, Clock, FixedClock, Fixture, HarnessConfig, HarnessSession, Host, Metrics,
    PromptTranscript, SCENARIO_PRIMARY_SESSION, SCENARIO_PROJECT, SCENARIO_PROJECT_VIEW,
    SCENARIO_SECONDARY_SESSION, SCENARIO_SUMMARY_VIEW, SCENARIO_USER_VIEW, TokenCounter,
    TranscriptEntry, TranscriptEntryKind, check_append_only_log, check_citations_resolve,
    check_deterministic_render_hot, run, run_cases, run_cases_with_config, run_with_config,
    validate_prompt_cache_transition, verify_invariants,
};
use event_memory::{
    BudgetedRenderer, CallbackConsolidator, DEFAULT_PROJECT_CHARS, DEFAULT_USER_CHARS, Error,
    Event, EventKind, EventLog, HotBlock, HotRenderer, HotScope, NewView, ProjectId, QueryLimits,
    ReadRequest, ReadTarget, Result, Role, Scope, SearchRequest, SessionKey,
    SessionSummaryConsolidator, SqliteEventLog, View, ViewFilter, ViewId, ViewKind, ViewQuery,
    ViewStore, fact_store, layered, raw_log,
};

fn read_session_events(log: &SqliteEventLog, session: &SessionKey) -> Vec<Event> {
    log.read_window(&ReadRequest::new(ReadTarget::Range {
        session_id: session.clone(),
        from_seq: 1,
        to_seq: 100,
    }))
    .unwrap()
    .events
}

fn zero_elapsed(metrics: &Metrics) -> Metrics {
    let mut metrics = metrics.clone();
    metrics.elapsed_ms = 0;
    metrics
}

#[test]
fn fixture_default_scenario_is_deterministic_and_complete() {
    let a = Fixture::new().unwrap();
    let scenario_a = a.install_default_scenario().unwrap();
    let b = Fixture::new().unwrap();
    let scenario_b = b.install_default_scenario().unwrap();

    assert_eq!(scenario_a, scenario_b);
    assert_eq!(scenario_a.project_id, ProjectId::new(SCENARIO_PROJECT));
    assert_eq!(
        scenario_a.primary_session,
        SessionKey::new(SCENARIO_PRIMARY_SESSION)
    );
    assert_eq!(
        scenario_a.secondary_session,
        SessionKey::new(SCENARIO_SECONDARY_SESSION)
    );
    assert_eq!(scenario_a.user_view, ViewId::new(SCENARIO_USER_VIEW));
    assert_eq!(scenario_a.project_view, ViewId::new(SCENARIO_PROJECT_VIEW));
    assert_eq!(scenario_a.summary_view, ViewId::new(SCENARIO_SUMMARY_VIEW));
    assert_eq!(scenario_a.primary_events.len(), 6);
    assert_eq!(scenario_a.secondary_events.len(), 5);

    let log_a = a.log();
    let log_b = b.log();
    let primary_a = read_session_events(&log_a, &scenario_a.primary_session);
    let primary_b = read_session_events(&log_b, &scenario_b.primary_session);
    assert_eq!(primary_a, primary_b);
    let primary_ids: Vec<_> = primary_a.iter().map(|event| event.id).collect();
    assert_eq!(primary_ids, scenario_a.primary_events);
    let primary_kinds: Vec<_> = primary_a.iter().map(|event| event.kind.clone()).collect();
    for expected in [
        EventKind::MESSAGE,
        EventKind::TOOL_CALL,
        EventKind::TOOL_RESULT,
        EventKind::CONTEXT_UPDATE,
        EventKind::MEMORY_WRITE,
    ] {
        assert!(
            primary_kinds.contains(&expected),
            "missing event kind {expected}"
        );
    }

    let secondary_a = read_session_events(&log_a, &scenario_a.secondary_session);
    let secondary_b = read_session_events(&log_b, &scenario_b.secondary_session);
    assert_eq!(secondary_a, secondary_b);
    let secondary_kinds: Vec<_> = secondary_a.iter().map(|event| event.kind.clone()).collect();
    for expected in [
        EventKind::MESSAGE,
        EventKind::TOOL_CALL,
        EventKind::TOOL_RESULT,
        EventKind::CONTEXT_UPDATE,
    ] {
        assert!(
            secondary_kinds.contains(&expected),
            "missing event kind {expected}"
        );
    }
    assert!(
        secondary_a
            .iter()
            .all(|event| event.session_id == scenario_a.secondary_session)
    );

    let views_a = log_a.list_views(&ViewFilter::default()).unwrap();
    let views_b = log_b.list_views(&ViewFilter::default()).unwrap();
    assert_eq!(views_a, views_b);
    assert_eq!(views_a.len(), 3);
    assert!(views_a.iter().all(|view| !view.citations.is_empty()));
    assert!(
        views_a
            .iter()
            .any(|view| view.scope == Scope::User && view.kind == ViewKind::FACT)
    );
    assert!(
        views_a
            .iter()
            .any(|view| view.scope == Scope::Project && view.kind == ViewKind::FACT)
    );
    assert!(
        views_a
            .iter()
            .any(|view| view.scope == Scope::Session && view.kind == ViewKind::SUMMARY)
    );
    assert!(log_a.verify_citations().unwrap().is_empty());

    let scope = HotScope::user_and_project(SCENARIO_PROJECT);
    let system_a = fact_store(log_a);
    let system_b = fact_store(log_b);
    let block_a = system_a.render_hot(&scope).unwrap();
    let block_b = system_b.render_hot(&scope).unwrap();
    assert_eq!(block_a, block_b);
    assert!(!block_a.text.is_empty());
    assert!(block_a.included.contains(&scenario_a.user_view));
    assert!(block_a.included.contains(&scenario_a.project_view));

    let session_scope = HotScope {
        user: false,
        project_id: None,
        project: false,
        session_id: Some(scenario_a.primary_session.clone()),
        kinds: None,
    };
    let summary_block = system_a.render_hot(&session_scope).unwrap();
    assert!(summary_block.included.contains(&scenario_a.summary_view));
    assert!(summary_block.text.contains("Session s1 summary"));
    assert!(summary_block.text.contains("s1:1-6"));
}

#[test]
fn fixture_helpers_create_event_kinds_and_clean_up_then_temp_dir() {
    let fixture = Fixture::new().unwrap();
    let db_path = fixture.path().to_path_buf();
    let dir = fixture.dir().to_path_buf();
    assert!(db_path.exists());
    assert!(db_path.starts_with(&dir));

    let message = fixture
        .push_message("s-helper", Role::User, 1, "hello")
        .unwrap();
    let call = fixture
        .push_tool_call("s-helper", 2, "tool", "call")
        .unwrap();
    let result = fixture
        .push_tool_result("s-helper", 3, "tool", "result")
        .unwrap();
    let update = fixture
        .push_context_update("s-helper", 4, "update")
        .unwrap();
    let write = fixture
        .push_memory_write("s-helper", 5, "write", "remember")
        .unwrap();

    assert_eq!(message.kind, EventKind::MESSAGE);
    assert_eq!(message.role, Some(Role::User));
    assert_eq!(call.kind, EventKind::TOOL_CALL);
    assert_eq!(call.role, Some(Role::Assistant));
    assert_eq!(result.kind, EventKind::TOOL_RESULT);
    assert_eq!(result.role, Some(Role::Tool));
    assert_eq!(update.kind, EventKind::CONTEXT_UPDATE);
    assert_eq!(write.kind, EventKind::MEMORY_WRITE);
    assert_eq!(call.payload, serde_json::json!({"tool": "tool"}));

    let log = fixture.log();
    drop(log);
    drop(fixture);
    assert!(!dir.exists());
    assert!(!db_path.exists());
}

#[test]
fn fixed_clock_advances_deterministically() {
    let clock = FixedClock::new(1_000, 250);
    assert_eq!(clock.start_ms(), 1_000);
    assert_eq!(clock.step_ms(), 250);
    assert_eq!(clock.peek_ms(), 1_000);
    assert_eq!(clock.now_ms(), 1_000);
    assert_eq!(clock.now_ms(), 1_250);
    assert_eq!(clock.now_ms(), 1_500);
    assert_eq!(clock.calls(), 3);
    assert_eq!(clock.peek_ms(), 1_750);

    let dynamic: &dyn Clock = &clock;
    assert_eq!(dynamic.now_ms(), 1_750);
    assert_eq!(clock.calls(), 4);

    let fixed = FixedClock::new(42, 0);
    assert_eq!(fixed.now_ms(), 42);
    assert_eq!(fixed.now_ms(), 42);
    assert_eq!(fixed.peek_ms(), 42);
}

#[test]
fn clock_does_not_change_render_hot_and_expiry_is_deterministic() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log());
    fixture
        .put_view(
            NewView::new("project:ephemeral", ViewKind::FACT, "Ephemeral")
                .scope(Scope::Project)
                .project_id(SCENARIO_PROJECT)
                .body("short lived hint")
                .created_at_ms(5_000)
                .updated_at_ms(5_000)
                .expires_at(10_000),
        )
        .unwrap();

    let scope = HotScope::user_and_project(SCENARIO_PROJECT);
    let clock = FixedClock::new(0, 500);
    let baseline = system.render_hot(&scope).unwrap();
    assert!(
        baseline
            .included
            .contains(&ViewId::new("project:ephemeral"))
    );
    for _ in 0..4 {
        let _ = clock.now_ms();
        assert_eq!(system.render_hot(&scope).unwrap(), baseline);
        assert_eq!(system.render_hot_at(&scope, None).unwrap(), baseline);
    }

    assert_eq!(system.render_hot_at(&scope, Some(9_999)).unwrap(), baseline);
    let expired = system.render_hot_at(&scope, Some(10_000)).unwrap();
    assert!(!expired.included.contains(&ViewId::new("project:ephemeral")));
    assert_eq!(system.render_hot_at(&scope, Some(10_000)).unwrap(), expired);
    assert_eq!(system.render_hot_at(&scope, Some(20_000)).unwrap(), expired);
    // `render_hot` ignores expiry (no caller-supplied now_ms).
    assert_eq!(system.render_hot(&scope).unwrap(), baseline);
}

#[test]
fn cases_match_substring_exact_and_predicate() {
    let answer = Answer::new("the answer is alpha");
    assert!(Case::new("q", "alpha").is_correct(&answer));
    assert!(!Case::new("q", "beta").is_correct(&answer));
    assert!(Case::exact("q", "the answer is alpha").is_correct(&answer));
    assert!(!Case::exact("q", "alpha").is_correct(&answer));
    let predicate = Case::new("q", "beta").with_checker(|answer| answer.text.starts_with("the"));
    assert!(predicate.is_correct(&answer));
    assert_eq!(predicate.question, "q");
    assert_eq!(predicate.expected, "beta");
}

// Host that exercises every read-only session tool exactly once (two renders).
struct ToolHost;

impl Host for ToolHost {
    fn answer(&self, session: &mut HarnessSession<'_>, prompt: &str) -> Result<Answer> {
        let scope = HotScope::user_and_project(SCENARIO_PROJECT);
        let hot = session.render_hot(&scope)?;
        let hot_at = session.render_hot_at(&scope, Some(0))?;
        assert_eq!(hot, hot_at);

        let hits = session.search(&SearchRequest {
            text: "deterministic".to_owned(),
            ..SearchRequest::default()
        })?;
        assert!(!hits.is_empty());
        let window = session.read_window(&ReadRequest::new(ReadTarget::Event(hits[0].event_id)))?;
        assert_eq!(window.events.len(), 1);

        let query = session
            .query_read_only("SELECT COUNT(*) AS n FROM v_events", QueryLimits::default())?;
        let event_count = query
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|value| value.as_u64())
            .unwrap_or(0);

        let views = session.list_views(&ViewFilter::default())?;
        let view_hits = session.search_views(&ViewQuery {
            text: "cache".to_owned(),
            filter: ViewFilter::default(),
            limit: None,
        })?;
        assert!(!view_hits.is_empty());

        let counters = session.counters();
        assert_eq!(counters.tool_calls, 7);
        assert_eq!(counters.render_calls, 2);
        assert_eq!(counters.search_calls, 1);
        assert_eq!(counters.read_calls, 1);
        assert_eq!(counters.query_calls, 1);
        assert_eq!(counters.list_view_calls, 1);
        assert_eq!(counters.search_view_calls, 1);
        assert_eq!(counters.injected_chars, hot.text.chars().count() * 2);
        assert_eq!(counters.injected_bytes, hot.text.len() * 2);

        Ok(Answer::new(format!(
            "prompt={prompt} views={} events={event_count} hot={}",
            views.len(),
            hot.chars
        )))
    }
}

#[test]
fn host_tool_counters_and_metrics() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log());
    let scope = HotScope::user_and_project(SCENARIO_PROJECT);
    let block = system.render_hot(&scope).unwrap();

    let case = Case::new("what is in memory?", "views=3 events=11");
    let report = run(&case, &ToolHost, &system).unwrap();

    assert_eq!(report.metrics.answers, 1);
    assert_eq!(report.metrics.correct, 1);
    assert_eq!(report.metrics.accuracy, 1.0);
    assert!(report.correct);
    assert!(report.passed());
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].question, "what is in memory?");
    assert!(report.results[0].correct);
    assert_eq!(
        report.answer,
        Answer::new(format!(
            "prompt=what is in memory? views=3 events=11 hot={}",
            block.chars
        ))
    );

    assert_eq!(report.metrics.tool_calls, 7);
    assert_eq!(report.metrics.search_calls, 1);
    assert_eq!(report.metrics.read_calls, 1);
    assert_eq!(report.metrics.query_calls, 1);
    assert_eq!(
        report.metrics.injected_chars,
        block.text.chars().count() * 2
    );
    assert_eq!(
        report.metrics.estimated_tokens,
        CharsPer4.count(&block.text) * 2
    );
    assert_eq!(report.metrics.events, 11);
    assert_eq!(report.metrics.views, 3);
    assert!(report.metrics.storage_bytes > 0);

    let counters = report.counters;
    assert_eq!(counters.tool_calls, 7);
    assert_eq!(counters.render_calls, 2);
    assert_eq!(counters.search_calls, 1);
    assert_eq!(counters.read_calls, 1);
    assert_eq!(counters.query_calls, 1);
    assert_eq!(counters.list_view_calls, 1);
    assert_eq!(counters.search_view_calls, 1);
    assert_eq!(counters.injected_bytes, block.text.len() * 2);

    // Everything except informational `elapsed_ms` is reproducible.
    let again = run(&case, &ToolHost, &system).unwrap();
    assert_eq!(zero_elapsed(&report.metrics), zero_elapsed(&again.metrics));
    assert_eq!(report.answer, again.answer);
    assert_eq!(report.counters, again.counters);
}

struct WordCounter;

impl TokenCounter for WordCounter {
    fn count(&self, text: &str) -> usize {
        text.split_whitespace().count()
    }
}

#[test]
fn custom_token_counter_controls_estimated_tokens() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log());
    let scope = HotScope::user_and_project(SCENARIO_PROJECT);
    let block = system.render_hot(&scope).unwrap();
    let case = Case::new("what is in memory?", "views=3 events=11");

    let config = HarnessConfig::new().with_token_counter(WordCounter);
    let custom = run_with_config(&config, &case, &ToolHost, &system).unwrap();
    assert_eq!(
        custom.metrics.estimated_tokens,
        block.text.split_whitespace().count() * 2
    );
    assert_eq!(
        custom.metrics.injected_chars,
        block.text.chars().count() * 2
    );

    let default = run(&case, &ToolHost, &system).unwrap();
    assert_eq!(
        default.metrics.estimated_tokens,
        CharsPer4.count(&block.text) * 2
    );
    assert_eq!(
        default.metrics.injected_chars,
        block.text.chars().count() * 2
    );
}

struct MultiHost;

impl Host for MultiHost {
    fn answer(&self, session: &mut HarnessSession<'_>, prompt: &str) -> Result<Answer> {
        let _ = session.render_hot(&HotScope::user_and_project(SCENARIO_PROJECT))?;
        let text = match prompt {
            "first question" => "alpha result",
            "second question" => "beta",
            "third question" => "delta",
            _ => "unknown",
        };
        Ok(Answer::new(text))
    }
}

#[test]
fn multiple_cases_aggregate_metrics() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log());
    let scope = HotScope::user_and_project(SCENARIO_PROJECT);
    let block = system.render_hot(&scope).unwrap();

    let cases = vec![
        Case::new("first question", "alpha"),
        Case::exact("second question", "beta"),
        Case::new("third question", "gamma").with_checker(|answer| answer.text.ends_with('!')),
    ];

    let report = run_cases(&cases, &MultiHost, &system).unwrap();
    assert_eq!(report.metrics.answers, 3);
    assert_eq!(report.metrics.correct, 2);
    assert!((report.metrics.accuracy - 2.0 / 3.0).abs() < 1e-12);
    assert_eq!(report.results.len(), 3);
    assert!(report.results[0].correct);
    assert!(report.results[1].correct);
    assert!(!report.results[2].correct);
    assert_eq!(report.answer, Answer::new("delta"));
    assert!(!report.correct);
    assert!(!report.passed());
    assert_eq!(report.metrics.tool_calls, 3);
    assert_eq!(report.counters.render_calls, 3);
    assert_eq!(
        report.metrics.injected_chars,
        block.text.chars().count() * 3
    );
    assert_eq!(
        report.metrics.estimated_tokens,
        CharsPer4.count(&block.text) * 3
    );
    assert_eq!(report.metrics.events, 11);
    assert_eq!(report.metrics.views, 3);
    assert!(report.metrics.storage_bytes > 0);

    let config = HarnessConfig::new().with_token_counter(WordCounter);
    let custom = run_cases_with_config(&config, &cases, &MultiHost, &system).unwrap();
    assert_eq!(custom.metrics.answers, 3);
    assert_eq!(custom.metrics.correct, 2);
    assert_eq!(custom.metrics.tool_calls, 3);
    assert_eq!(
        custom.metrics.estimated_tokens,
        block.text.split_whitespace().count() * 3
    );
}

#[test]
fn invariants_pass_for_all_presets_on_shared_fixture() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let log = fixture.log();

    let raw = raw_log(log.clone());
    let facts = fact_store(log.clone());
    let summary = layered(
        log.clone(),
        SessionSummaryConsolidator::new(SCENARIO_PRIMARY_SESSION),
    );
    let callback = layered(
        log.clone(),
        CallbackConsolidator::new(|_scope: &Scope, _log: &dyn EventLog| -> Result<Vec<View>> {
            Ok(Vec::new())
        }),
    );

    let reports = vec![
        verify_invariants(&raw).unwrap(),
        verify_invariants(&facts).unwrap(),
        verify_invariants(&summary).unwrap(),
        verify_invariants(&callback).unwrap(),
    ];
    for report in &reports {
        assert_eq!(report.checks.len(), 4);
        let names: Vec<&str> = report
            .checks
            .iter()
            .map(|check| check.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                CHECK_CITATIONS,
                CHECK_DETERMINISTIC_RENDER,
                CHECK_APPEND_ONLY_LOG,
                CHECK_PROMPT_CACHE
            ]
        );
        assert!(
            report.passed(),
            "failed checks: {:?}",
            report.failed().collect::<Vec<_>>()
        );
        assert!(report.check(CHECK_CITATIONS).unwrap().passed);
        assert!(report.check(CHECK_DETERMINISTIC_RENDER).unwrap().passed);
        assert!(report.check(CHECK_APPEND_ONLY_LOG).unwrap().passed);
        assert!(report.check(CHECK_PROMPT_CACHE).unwrap().passed);
    }

    // The shared database gains exactly three dedupe-keyed probe events once.
    let probe_count = |log: &SqliteEventLog| -> u64 {
        let result = log
            .query_read_only("SELECT COUNT(*) AS n FROM v_events", QueryLimits::default())
            .unwrap();
        result.rows[0][0].as_u64().unwrap()
    };
    assert_eq!(probe_count(&log), 11 + 3);

    // Re-running invariants is idempotent for the probe events.
    let again = verify_invariants(&facts).unwrap();
    assert!(again.passed());
    assert_eq!(probe_count(&log), 11 + 3);
}

#[derive(Default)]
struct NondeterministicRenderer {
    calls: AtomicUsize,
}

impl HotRenderer for NondeterministicRenderer {
    fn render(&self, hot: &[View], budget: usize) -> Result<HotBlock> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut block =
            BudgetedRenderer::new(DEFAULT_PROJECT_CHARS, DEFAULT_USER_CHARS).render(hot, budget)?;
        block.text.push_str(&format!("<!-- call {call} -->\n"));
        block.chars = block.text.chars().count();
        Ok(block)
    }
}

#[test]
fn nondeterministic_renderer_fails_render_invariant() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log()).with_hot_renderer(NondeterministicRenderer::default());

    let check = check_deterministic_render_hot(&system).unwrap();
    assert_eq!(check.name, CHECK_DETERMINISTIC_RENDER);
    assert!(!check.passed);
    assert!(
        check.detail.contains("render_hot changed") || check.detail.contains("byte-identical"),
        "unexpected detail: {}",
        check.detail
    );

    let report = verify_invariants(&system).unwrap();
    assert!(!report.passed());
    assert!(!report.check(CHECK_DETERMINISTIC_RENDER).unwrap().passed);
}

#[test]
fn over_budget_renderer_fails_render_invariant() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    fixture
        .put_user_fact(
            "user:long",
            "Long user fact",
            &"x".repeat(2_000),
            &[],
            20_000,
        )
        .unwrap();
    let system =
        fact_store(fixture.log()).with_hot_renderer(BudgetedRenderer::new(100_000, 100_000));

    let check = check_deterministic_render_hot(&system).unwrap();
    assert_eq!(check.name, CHECK_DETERMINISTIC_RENDER);
    assert!(!check.passed);
    assert!(
        check.detail.contains("budget"),
        "unexpected detail: {}",
        check.detail
    );
}

#[test]
fn dangling_citation_fails_citation_invariant() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log());
    assert!(check_citations_resolve(&system).unwrap().passed);

    let conn = rusqlite::Connection::open(fixture.path()).unwrap();
    conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    conn.execute(
        "UPDATE citations SET event_id = 999999 WHERE view_id = ?1 AND idx = 0",
        [SCENARIO_USER_VIEW],
    )
    .unwrap();
    drop(conn);

    let check = check_citations_resolve(&system).unwrap();
    assert_eq!(check.name, CHECK_CITATIONS);
    assert!(!check.passed);
    assert!(
        check.detail.contains("missing"),
        "unexpected detail: {}",
        check.detail
    );

    let report = verify_invariants(&system).unwrap();
    assert!(!report.passed());
    assert!(!report.check(CHECK_CITATIONS).unwrap().passed);
    assert!(report.check(CHECK_DETERMINISTIC_RENDER).unwrap().passed);
    assert!(report.check(CHECK_APPEND_ONLY_LOG).unwrap().passed);
    assert!(report.check(CHECK_PROMPT_CACHE).unwrap().passed);
}

#[test]
fn append_only_check_detects_mutated_existing_rows() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log());
    assert!(check_append_only_log(&system).unwrap().passed);

    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();
    let system = fact_store(fixture.log());
    let conn = rusqlite::Connection::open(fixture.path()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER harness_mutate_existing AFTER INSERT ON events
         BEGIN
             UPDATE events SET text = text || '!' WHERE id = (SELECT MIN(id) FROM events);
         END;",
    )
    .unwrap();
    drop(conn);

    let check = check_append_only_log(&system).unwrap();
    assert_eq!(check.name, CHECK_APPEND_ONLY_LOG);
    assert!(!check.passed);
    assert!(
        check.detail.contains("existing event rows"),
        "unexpected detail: {}",
        check.detail
    );
}

#[test]
fn prompt_cache_transition_rejects_rewritten_system_prompt() {
    let system_prompt = "system prompt v1\n";
    let tool_surface = "tools: render_hot, search\n";

    let mut before = PromptTranscript::new(system_prompt, tool_surface);
    before.append_message("user: hello");
    before.append_context_update("hot block v1");
    assert_eq!(before.len(), 4);
    assert!(!before.is_empty());
    assert!(before.render().contains("system prompt v1"));

    let mut good = before.clone();
    good.append_context_update("hot block v2");
    let ok = validate_prompt_cache_transition(
        &before,
        &good,
        system_prompt,
        tool_surface,
        Some("hot block v2"),
    );
    assert_eq!(ok.name, CHECK_PROMPT_CACHE);
    assert!(ok.passed, "unexpected detail: {}", ok.detail);

    // Rewriting the system prompt in an otherwise matching transcript fails.
    let mut bad = PromptTranscript::from_entries(vec![
        TranscriptEntry {
            kind: TranscriptEntryKind::SystemPrompt,
            content: "system prompt v2\n".to_owned(),
        },
        TranscriptEntry {
            kind: TranscriptEntryKind::ToolSurface,
            content: tool_surface.to_owned(),
        },
        TranscriptEntry {
            kind: TranscriptEntryKind::Message,
            content: "user: hello".to_owned(),
        },
        TranscriptEntry {
            kind: TranscriptEntryKind::ContextUpdate,
            content: "hot block v1".to_owned(),
        },
    ]);
    bad.append_context_update("hot block v2");
    let rewritten = validate_prompt_cache_transition(
        &before,
        &bad,
        system_prompt,
        tool_surface,
        Some("hot block v2"),
    );
    assert_eq!(rewritten.name, CHECK_PROMPT_CACHE);
    assert!(!rewritten.passed);
    assert!(
        rewritten.detail.contains("rewritten") || rewritten.detail.contains("removed"),
        "unexpected detail: {}",
        rewritten.detail
    );

    // Appending a new tool surface entry is rejected.
    let mut entries = before.entries().to_vec();
    entries.push(TranscriptEntry {
        kind: TranscriptEntryKind::ToolSurface,
        content: tool_surface.to_owned(),
    });
    entries.push(TranscriptEntry {
        kind: TranscriptEntryKind::ContextUpdate,
        content: "hot block v2".to_owned(),
    });
    let extra_surface = PromptTranscript::from_entries(entries);
    let rejected = validate_prompt_cache_transition(
        &before,
        &extra_surface,
        system_prompt,
        tool_surface,
        Some("hot block v2"),
    );
    assert!(!rejected.passed);
    assert!(
        rejected.detail.contains("tool surface"),
        "unexpected detail: {}",
        rejected.detail
    );

    // A message carrying the new L0 instead of a context_update is rejected.
    let mut wrong_payload = before.clone();
    wrong_payload.append_message("hot block v2");
    let wrong = validate_prompt_cache_transition(
        &before,
        &wrong_payload,
        system_prompt,
        tool_surface,
        Some("hot block v2"),
    );
    assert!(!wrong.passed);
}

struct DemoHost;

impl Host for DemoHost {
    fn answer(&self, session: &mut HarnessSession<'_>, prompt: &str) -> Result<Answer> {
        let scope = HotScope::user_and_project(SCENARIO_PROJECT);
        let hot = session.render_hot(&scope)?;
        let lower = prompt.to_ascii_lowercase();
        if lower.contains("cache") {
            if hot.text.contains("Cache hot blocks") {
                Ok(Answer::new(format!(
                    "Cache hot blocks and append context updates ({} hot chars).",
                    hot.chars
                )))
            } else {
                let hits = session.search(&SearchRequest {
                    text: "cache".to_owned(),
                    ..SearchRequest::default()
                })?;
                let hit = hits
                    .first()
                    .ok_or_else(|| Error::NotFound("no cache hit".to_owned()))?;
                let window =
                    session.read_window(&ReadRequest::new(ReadTarget::Event(hit.event_id)))?;
                if window.events.is_empty() {
                    return Err(Error::NotFound("empty window".to_owned()));
                }
                Ok(Answer::new("Search events: cache the hot blocks."))
            }
        } else if lower.contains("user") {
            if hot
                .text
                .to_ascii_lowercase()
                .contains("deterministic builds")
            {
                Ok(Answer::new("The user prefers deterministic builds."))
            } else {
                let hits = session.search(&SearchRequest {
                    text: "deterministic".to_owned(),
                    ..SearchRequest::default()
                })?;
                let hit = hits
                    .first()
                    .ok_or_else(|| Error::NotFound("no deterministic hit".to_owned()))?;
                let _ = session.read_window(&ReadRequest::new(ReadTarget::Event(hit.event_id)))?;
                Ok(Answer::new("The user prefers deterministic builds."))
            }
        } else {
            Ok(Answer::new("unknown prompt"))
        }
    }
}

#[test]
fn demo_presets_metrics_differ_and_invariants_pass() {
    let fixture = Fixture::new().unwrap();
    fixture.install_default_scenario().unwrap();

    let raw_system = raw_log(fixture.log());
    let fact_system = fact_store(fixture.log());
    let layered_system = layered(
        fixture.log(),
        SessionSummaryConsolidator::new(SCENARIO_PRIMARY_SESSION),
    );

    let cache_case = Case::new("How should hot memory renders be cached?", "hot blocks");
    let user_case = Case::new("What does the user prefer?", "deterministic");

    let raw_cache = run(&cache_case, &DemoHost, &raw_system).unwrap();
    let raw_user = run(&user_case, &DemoHost, &raw_system).unwrap();
    let fact_cache = run(&cache_case, &DemoHost, &fact_system).unwrap();
    let fact_user = run(&user_case, &DemoHost, &fact_system).unwrap();
    let layered_cache = run(&cache_case, &DemoHost, &layered_system).unwrap();
    let layered_user = run(&user_case, &DemoHost, &layered_system).unwrap();

    for report in [
        &raw_cache,
        &raw_user,
        &fact_cache,
        &fact_user,
        &layered_cache,
        &layered_user,
    ] {
        assert!(report.correct, "answer: {}", report.answer.text);
        assert_eq!(report.metrics.answers, 1);
        assert_eq!(report.metrics.correct, 1);
        assert_eq!(report.metrics.accuracy, 1.0);
        assert!(report.metrics.events > 0);
        assert!(report.metrics.views > 0);
        assert!(report.metrics.storage_bytes > 0);
    }

    // raw_log has no hot renderer, so it searches events instead.
    assert_eq!(
        raw_cache.answer,
        Answer::new("Search events: cache the hot blocks.")
    );
    assert_eq!(raw_cache.metrics.injected_chars, 0);
    assert_eq!(raw_cache.metrics.estimated_tokens, 0);
    assert_eq!(raw_cache.metrics.tool_calls, 3);
    assert_eq!(raw_cache.metrics.search_calls, 1);
    assert_eq!(raw_cache.metrics.read_calls, 1);

    // fact_store and layered have a hot block and answer from it without search.
    assert!(fact_cache.answer.text.contains("Cache hot blocks"));
    assert!(fact_cache.metrics.injected_chars > 0);
    assert_eq!(fact_cache.metrics.tool_calls, 1);
    assert_eq!(fact_cache.metrics.search_calls, 0);
    assert!(layered_cache.answer.text.contains("Cache hot blocks"));
    assert!(layered_cache.metrics.injected_chars > 0);
    assert_eq!(layered_cache.metrics.tool_calls, 1);

    assert_eq!(
        raw_user.answer,
        Answer::new("The user prefers deterministic builds.")
    );
    assert_eq!(raw_user.metrics.injected_chars, 0);
    assert_eq!(raw_user.metrics.tool_calls, 3);
    assert!(fact_user.answer.text.contains("deterministic"));
    assert!(fact_user.metrics.injected_chars > 0);
    assert_eq!(fact_user.metrics.tool_calls, 1);
    assert!(layered_user.answer.text.contains("deterministic"));
    assert!(layered_user.metrics.injected_chars > 0);

    assert_ne!(
        zero_elapsed(&raw_cache.metrics),
        zero_elapsed(&fact_cache.metrics)
    );
    assert_ne!(
        zero_elapsed(&raw_cache.metrics),
        zero_elapsed(&layered_cache.metrics)
    );

    for report in [
        verify_invariants(&raw_system).unwrap(),
        verify_invariants(&fact_system).unwrap(),
        verify_invariants(&layered_system).unwrap(),
    ] {
        assert_eq!(report.checks.len(), 4);
        assert!(
            report.passed(),
            "failed checks: {:?}",
            report.failed().collect::<Vec<_>>()
        );
    }
}
