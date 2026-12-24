#![cfg(feature = "sqlite")]

use event_memory::sqlite::read_only_sql_help;
use event_memory::traits::{EventLog, ReadOnlySql, ViewStore};
use event_memory::{
    Citation, Config, Error, Event, EventKind, NewEvent, NewView, QueryLimits, Role, Scope,
    SessionKey, SqliteEventLog, ViewId, ViewKind,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn populate() -> (TempDir, SqliteEventLog, Vec<Event>) {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(dir.path().join("memory.db"), Config::default()).unwrap();
    let mut events = Vec::new();
    for i in 1..=3u64 {
        events.push(
            log.append(
                NewEvent::new()
                    .session_id("s1")
                    .project_id("p1")
                    .ts_ms((i * 100) as i64)
                    .kind(EventKind::MESSAGE)
                    .role(Role::User)
                    .title(format!("title {i}"))
                    .text(format!("event {i}"))
                    .payload(json!({ "i": i })),
            )
            .unwrap(),
        );
    }
    for i in 1..=2u64 {
        events.push(
            log.append(
                NewEvent::new()
                    .session_id("s2")
                    .ts_ms(1000 + (i * 10) as i64)
                    .text(format!("other {i}")),
            )
            .unwrap(),
        );
    }

    let first = log
        .put_view(
            NewView::new("fact:one", ViewKind::FACT, "Fact one")
                .body("fact body")
                .tags(["t1", "t2"])
                .citations([Citation::event(events[0].id), Citation::range("s1", 1, 2)])
                .created_at_ms(1_000)
                .updated_at_ms(2_000),
        )
        .unwrap();
    assert_eq!(first.version, 1);
    let second = log
        .put_view(
            NewView::new("summary:s1", ViewKind::SUMMARY, "Summary s1")
                .scope(Scope::Session)
                .session_id("s1")
                .body("summary body")
                .citation(Citation::event(events[1].id))
                .created_at_ms(3_000)
                .updated_at_ms(4_000),
        )
        .unwrap();
    assert_eq!(second.version, 1);

    (dir, log, events)
}

fn defaults() -> QueryLimits {
    QueryLimits::default()
}

#[test]
fn allows_queries_against_documented_views() {
    let (_dir, log, _events) = populate();

    let events = log
        .query_read_only(
            "SELECT id, session_id, seq, kind FROM v_events ORDER BY id LIMIT 2",
            defaults(),
        )
        .unwrap();
    assert_eq!(events.columns, vec!["id", "session_id", "seq", "kind"]);
    assert_eq!(
        events.rows,
        vec![
            vec![json!(1), json!("s1"), json!(1), json!("message")],
            vec![json!(2), json!("s1"), json!(2), json!("message")],
        ]
    );
    assert!(!events.truncated);
    assert!(events.bytes > 0);

    let sessions = log
        .query_read_only(
            "SELECT session_id, project_id, first_ts_ms, last_ts_ms, event_count, min_seq, max_seq
             FROM v_sessions ORDER BY session_id",
            defaults(),
        )
        .unwrap();
    assert_eq!(
        sessions.rows,
        vec![
            vec![
                json!("s1"),
                json!("p1"),
                json!(100),
                json!(300),
                json!(3),
                json!(1),
                json!(3),
            ],
            vec![
                json!("s2"),
                Value::Null,
                json!(1010),
                json!(1020),
                json!(2),
                json!(1),
                json!(2),
            ],
        ]
    );

    let views = log
        .query_read_only(
            "SELECT id, scope, kind, title, version FROM v_views ORDER BY id",
            defaults(),
        )
        .unwrap();
    assert_eq!(
        views.rows,
        vec![
            vec![
                json!("fact:one"),
                json!("user"),
                json!("fact"),
                json!("Fact one"),
                json!(1),
            ],
            vec![
                json!("summary:s1"),
                json!("session"),
                json!("summary"),
                json!("Summary s1"),
                json!(1),
            ],
        ]
    );

    let citations = log
        .query_read_only(
            "SELECT view_id, idx, event_id FROM v_citations ORDER BY view_id, idx",
            defaults(),
        )
        .unwrap();
    assert_eq!(
        citations.rows,
        vec![
            vec![json!("fact:one"), json!(0), json!(1)],
            vec![json!("fact:one"), json!(1), Value::Null],
            vec![json!("summary:s1"), json!(0), json!(2)],
        ]
    );

    let joined = log
        .query_read_only(
            "SELECT v.id, v.kind, c.event_id
             FROM v_views v JOIN v_citations c ON c.view_id = v.id
             ORDER BY v.id, c.idx",
            defaults(),
        )
        .unwrap();
    assert_eq!(
        joined.rows,
        vec![
            vec![json!("fact:one"), json!("fact"), json!(1)],
            vec![json!("fact:one"), json!("fact"), Value::Null],
            vec![json!("summary:s1"), json!("summary"), json!(2)],
        ]
    );

    let filtered = log
        .query_read_only(
            "SELECT id, seq FROM v_events
             WHERE session_id = 's1' AND seq >= 2 ORDER BY seq DESC LIMIT 1",
            defaults(),
        )
        .unwrap();
    assert_eq!(filtered.rows, vec![vec![json!(3), json!(3)]]);

    let grouped = log
        .query_read_only(
            "SELECT session_id, COUNT(*) AS n, SUM(seq) AS total
             FROM v_events GROUP BY session_id ORDER BY session_id",
            defaults(),
        )
        .unwrap();
    assert_eq!(grouped.columns, vec!["session_id", "n", "total"]);
    assert_eq!(
        grouped.rows,
        vec![
            vec![json!("s1"), json!(3), json!(6)],
            vec![json!("s2"), json!(2), json!(3)],
        ]
    );

    let aliased = log
        .query_read_only(
            "SELECT COALESCE(NULL, title) AS t, UPPER(session_id) AS s
             FROM v_events WHERE id = 1",
            defaults(),
        )
        .unwrap();
    assert_eq!(aliased.rows, vec![vec![json!("title 1"), json!("S1")]]);

    // Rowid-alias-only projections, aggregates over simple views, subqueries
    // and CTEs stay allowed.
    let ids = log
        .query_read_only("SELECT id FROM v_events ORDER BY id", defaults())
        .unwrap();
    assert_eq!(
        ids.rows,
        vec![
            vec![json!(1)],
            vec![json!(2)],
            vec![json!(3)],
            vec![json!(4)],
            vec![json!(5)],
        ]
    );

    let counts = log
        .query_read_only(
            "SELECT
                 (SELECT COUNT(*) FROM v_events) AS events,
                 (SELECT COUNT(*) FROM v_views) AS views,
                 (SELECT COUNT(*) FROM v_citations) AS citations,
                 (SELECT COUNT(*) FROM v_sessions) AS sessions",
            defaults(),
        )
        .unwrap();
    assert_eq!(
        counts.rows,
        vec![vec![json!(5), json!(2), json!(3), json!(2)]]
    );

    let cte = log
        .query_read_only(
            "WITH recent AS (SELECT id FROM v_events ORDER BY id DESC LIMIT 2)
             SELECT id FROM recent ORDER BY id",
            defaults(),
        )
        .unwrap();
    assert_eq!(cte.rows, vec![vec![json!(4)], vec![json!(5)]]);

    let subquery = log
        .query_read_only(
            "SELECT id FROM (SELECT id FROM v_events ORDER BY id LIMIT 1)",
            defaults(),
        )
        .unwrap();
    assert_eq!(subquery.rows, vec![vec![json!(1)]]);

    // Raw table names inside string literals or comments are not references.
    let literal = log
        .query_read_only(
            "SELECT 'events' AS word /* views */ FROM v_events ORDER BY id LIMIT 1",
            defaults(),
        )
        .unwrap();
    assert_eq!(literal.rows, vec![vec![json!("events")]]);
}

#[test]
fn allows_case_variants_of_views_and_functions() {
    let (_dir, log, _events) = populate();
    let result = log
        .query_read_only(
            "SeLeCt Id, UPPER(session_id) FrOm V_EVENTS ORDER BY id LIMIT 1",
            defaults(),
        )
        .unwrap();
    assert_eq!(result.rows, vec![vec![json!(1), json!("S1")]]);
}

#[test]
fn rejects_writes_ddl_pragmas_and_transactions() {
    let (_dir, log, _events) = populate();
    let rejected = [
        "INSERT INTO events (session_id, seq, ts_ms, kind, text, payload) VALUES ('x', 99, 0, 'message', 'x', '{}')",
        "INSERT INTO v_events (session_id) VALUES ('x')",
        "UPDATE events SET text = 'x' WHERE id = 1",
        "UPDATE v_events SET text = 'x' WHERE id = 1",
        "DELETE FROM events",
        "DELETE FROM v_events",
        "DROP TABLE events",
        "DROP VIEW v_events",
        "CREATE TABLE evil (x INTEGER)",
        "CREATE VIEW evil AS SELECT 1",
        "ALTER TABLE events ADD COLUMN extra TEXT",
        "PRAGMA table_info(events)",
        "PRAGMA query_only = OFF",
        "ATTACH DATABASE ':memory:' AS other",
        "DETACH DATABASE main",
        "BEGIN",
        "BEGIN IMMEDIATE",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT sp1",
        "REINDEX",
        "ANALYZE",
        "VACUUM",
    ];
    for sql in rejected {
        let err = log.query_read_only(sql, defaults()).unwrap_err();
        assert!(
            matches!(err, Error::QueryRejected(_)),
            "expected QueryRejected for `{sql}`, got {err:?}"
        );
    }
}

#[test]
fn rejects_raw_tables_fts_shadow_tables_and_system_tables() {
    let (_dir, log, _events) = populate();
    let rejected = [
        "SELECT * FROM events",
        "SELECT * FROM views",
        "SELECT * FROM citations",
        "SELECT * FROM ingest_cursors",
        "SELECT * FROM schema_version",
        "SELECT * FROM sqlite_master",
        "SELECT * FROM sqlite_schema",
        "SELECT name FROM sqlite_master",
        "SELECT * FROM events_fts",
        "SELECT * FROM events_fts_data",
        "SELECT * FROM events_fts_idx",
        "SELECT * FROM events_fts_docsize",
        "SELECT * FROM events_fts_config",
        "SELECT * FROM view_fts",
        "SELECT * FROM view_fts_data",
        "SELECT * FROM v_events, events",
        "SELECT * FROM v_events JOIN events ON events.id = v_events.id",
        "SELECT COUNT(*) FROM events",
        "SELECT COUNT(*) FROM views",
        "SELECT 1 FROM citations",
        "SELECT COUNT(*) FROM \"events\"",
        "SELECT COUNT(*) FROM [views]",
        "SELECT COUNT(*) FROM main.citations",
        "SELECT COUNT(*) FROM `events`",
    ];
    for sql in rejected {
        let err = log.query_read_only(sql, defaults()).unwrap_err();
        assert!(
            matches!(err, Error::QueryRejected(_)),
            "expected QueryRejected for `{sql}`, got {err:?}"
        );
    }
}

#[test]
fn rejects_dangerous_and_unknown_functions() {
    let (_dir, log, _events) = populate();
    let rejected = [
        "SELECT load_extension('x')",
        "SELECT load_EXTENSION('x')",
        "SELECT readfile('/etc/passwd')",
        "SELECT writefile('/tmp/event-memory-test', 'x')",
        "SELECT edit('x', 'y')",
        "SELECT fts3_tokenizer('simple')",
        "SELECT randomblob(16)",
        "SELECT sqlite_version()",
        "SELECT zeroblob(16)",
        "SELECT changes()",
    ];
    for sql in rejected {
        let err = log.query_read_only(sql, defaults()).unwrap_err();
        assert!(
            matches!(err, Error::QueryRejected(_)),
            "expected QueryRejected for `{sql}`, got {err:?}"
        );
    }
}

#[test]
fn rejects_multiple_statements_and_empty_sql() {
    let (_dir, log, _events) = populate();
    let rejected = [
        "SELECT 1; SELECT 2",
        "SELECT 1; DROP TABLE events",
        "SELECT * FROM v_events; SELECT * FROM events",
        "",
        "   ",
        "SELECT 1; SELECT 2;",
    ];
    for sql in rejected {
        let err = log.query_read_only(sql, defaults()).unwrap_err();
        assert!(
            matches!(err, Error::QueryRejected(_)),
            "expected QueryRejected for `{sql:?}`, got {err:?}"
        );
    }
    // A single statement with a trailing semicolon is still one statement.
    let ok = log.query_read_only("SELECT 1 AS one;", defaults()).unwrap();
    assert_eq!(ok.rows, vec![vec![json!(1)]]);
}

#[test]
fn returns_typed_values_and_hex_blobs() {
    let (_dir, log, _events) = populate();
    let result = log
        .query_read_only("SELECT 1, 1.5, 'x', NULL, x'0a1B'", defaults())
        .unwrap();
    assert_eq!(result.columns.len(), 5);
    assert_eq!(
        result.rows,
        vec![vec![
            json!(1),
            json!(1.5),
            json!("x"),
            Value::Null,
            json!("0a1b"),
        ]]
    );

    let blob = log
        .query_read_only("SELECT x'deadBEEF' AS b", defaults())
        .unwrap();
    assert_eq!(blob.columns, vec!["b"]);
    assert_eq!(blob.rows, vec![vec![json!("deadbeef")]]);
}

#[test]
fn truncates_by_max_rows() {
    let (_dir, log, _events) = populate();

    let truncated = log
        .query_read_only(
            "SELECT id FROM v_events ORDER BY id",
            QueryLimits {
                max_rows: 2,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert_eq!(truncated.rows.len(), 2);
    assert_eq!(truncated.rows, vec![vec![json!(1)], vec![json!(2)]]);
    assert!(truncated.truncated);

    // Exactly as many rows as the cap leaves `truncated` false.
    let exact = log
        .query_read_only(
            "SELECT id FROM v_events ORDER BY id",
            QueryLimits {
                max_rows: 5,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert_eq!(exact.rows.len(), 5);
    assert!(!exact.truncated);

    let unlimited = log
        .query_read_only(
            "SELECT id FROM v_events ORDER BY id",
            QueryLimits {
                max_rows: 50,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert_eq!(unlimited.rows.len(), 5);
    assert!(!unlimited.truncated);
}

#[test]
fn truncates_by_max_bytes() {
    let (_dir, log, _events) = populate();

    // Each serialized row (`["event 1"]`) is 11 bytes; two rows are 22 bytes
    // and the third would exceed 25.
    let result = log
        .query_read_only(
            "SELECT text FROM v_events ORDER BY id",
            QueryLimits {
                max_bytes: 25,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert_eq!(result.rows.len(), 2);
    assert!(result.truncated);
    assert_eq!(result.bytes, 22);
    assert!(result.bytes <= 25);

    // A byte budget smaller than the first row yields no rows but marks the
    // result as truncated.
    let tiny = log
        .query_read_only(
            "SELECT text FROM v_events ORDER BY id",
            QueryLimits {
                max_bytes: 4,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert!(tiny.rows.is_empty());
    assert!(tiny.truncated);
    assert_eq!(tiny.bytes, 0);
}

#[test]
fn enforces_timeout_for_recursive_queries() {
    let (_dir, log, _events) = populate();
    let err = log
        .query_read_only(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c",
            QueryLimits {
                timeout_ms: 30,
                ..QueryLimits::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::QueryTimeout(_)), "got {err:?}");
}

#[test]
fn in_memory_databases_are_unsupported() {
    let log = SqliteEventLog::open_in_memory(Config::default()).unwrap();
    let err = log
        .query_read_only("SELECT 1", QueryLimits::default())
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported(_)), "got {err:?}");
}

#[test]
fn request_limits_are_capped_by_config() {
    let dir = TempDir::new().unwrap();
    let mut config = Config::default();
    config.query.max_rows = 3;
    let log = SqliteEventLog::open(dir.path().join("memory.db"), config).unwrap();
    for i in 1..=5 {
        log.append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(i as i64)
                .text(format!("event {i}")),
        )
        .unwrap();
    }

    let result = log
        .query_read_only(
            "SELECT id FROM v_events ORDER BY id",
            QueryLimits {
                max_rows: 100,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert_eq!(result.rows.len(), 3);
    assert!(result.truncated);

    // A request stricter than the config cap is honoured.
    let stricter = log
        .query_read_only(
            "SELECT id FROM v_events ORDER BY id",
            QueryLimits {
                max_rows: 2,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert_eq!(stricter.rows.len(), 2);
    assert!(stricter.truncated);
}

#[test]
fn read_only_sql_trait_delegates_to_inherent_method() {
    fn run<T: ReadOnlySql>(target: &T) -> Value {
        let result = target
            .query_read_only("SELECT COUNT(*) AS n FROM v_views", QueryLimits::default())
            .unwrap();
        result.rows[0][0].clone()
    }

    let (_dir, log, _events) = populate();
    assert_eq!(run(&log), json!(2));
}

#[test]
fn help_text_documents_views_and_limits() {
    let help = read_only_sql_help();
    assert!(!help.is_empty());
    for needle in [
        "v_events",
        "v_sessions",
        "v_views",
        "v_citations",
        "max_rows",
        "max_bytes",
        "timeout_ms",
        "SELECT",
    ] {
        assert!(help.contains(needle), "help text missing `{needle}`");
    }
}

#[test]
fn rejects_cte_shadowing_and_parenthesized_raw_table_reads() {
    let (dir, log, _events) = populate();
    let raw = rusqlite::Connection::open(dir.path().join("memory.db")).unwrap();
    raw.execute_batch(
        "CREATE TABLE facts (secret TEXT);
         INSERT INTO facts (secret) VALUES ('private');",
    )
    .unwrap();
    drop(raw);

    let rejected = [
        "WITH v_events AS (SELECT secret FROM facts) SELECT * FROM v_events",
        "WITH v_events AS (SELECT * FROM (events)) SELECT * FROM v_events",
        "WITH v_views AS (SELECT name FROM sqlite_master) SELECT * FROM v_views",
        "WITH events AS (SELECT secret FROM facts) SELECT * FROM events",
        "WITH c AS (SELECT secret FROM facts) SELECT * FROM c",
        "WITH c AS (SELECT * FROM (events)) SELECT * FROM c",
        "WITH c AS (SELECT name FROM sqlite_master) SELECT * FROM c",
    ];
    for sql in rejected {
        let err = log.query_read_only(sql, defaults()).unwrap_err();
        assert!(
            matches!(err, Error::QueryRejected(_)),
            "expected QueryRejected for `{sql}`, got {err:?}"
        );
    }

    let ok = log
        .query_read_only(
            "WITH c AS (SELECT id FROM v_events) SELECT COUNT(*) FROM c",
            defaults(),
        )
        .unwrap();
    assert_eq!(ok.rows, vec![vec![json!(5)]]);
}

#[test]
fn bounds_generated_value_allocation_before_result_budgeting() {
    let (_dir, log, _events) = populate();
    let err = log
        .query_read_only(
            "SELECT replace(printf('%200000000s','x'),' ','ab')",
            defaults(),
        )
        .unwrap_err();
    assert!(matches!(err, Error::QueryRejected(_)), "got {err:?}");
    assert!(
        err.to_string().contains("size limit") || err.to_string().contains("too big"),
        "unexpected error: {err}"
    );

    // Stored values above the response byte budget are still read and
    // truncated normally, rather than failing at the engine limit.
    log.append(NewEvent::new().session_id("s1").text("y".repeat(200_000)))
        .unwrap();
    let oversized = log
        .query_read_only(
            "SELECT text FROM v_events WHERE id = 6",
            QueryLimits {
                max_bytes: 1024,
                ..QueryLimits::default()
            },
        )
        .unwrap();
    assert!(oversized.rows.is_empty());
    assert!(oversized.truncated);
}

#[cfg(unix)]
#[test]
fn refuses_read_only_sql_when_the_database_path_is_replaced() {
    let (dir, log, _events) = populate();
    assert!(log.query_read_only("SELECT 1", defaults()).is_ok());

    let replacement = dir.path().join("replacement.db");
    let conn = rusqlite::Connection::open(&replacement).unwrap();
    conn.execute_batch("CREATE TABLE marker (x INTEGER);")
        .unwrap();
    drop(conn);
    std::fs::rename(&replacement, dir.path().join("memory.db")).unwrap();

    let err = log.query_read_only("SELECT 1", defaults()).unwrap_err();
    assert!(matches!(err, Error::QueryRejected(_)), "got {err:?}");
    assert!(
        err.to_string().contains("no longer the store bound"),
        "unexpected error: {err}"
    );
}

#[test]
fn publish_view_conflicts_when_the_id_is_owned_by_another_session() {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(dir.path().join("memory.db"), Config::default()).unwrap();

    let published = log
        .publish_view(
            NewView::new("summary:s1", ViewKind::SUMMARY, "First summary")
                .scope(Scope::Session)
                .session_id("s1"),
        )
        .unwrap();
    assert_eq!(published.version, 1);

    // The owning session may republish the id.
    let updated = log
        .publish_view(
            NewView::new("summary:s1", ViewKind::SUMMARY, "Revised summary")
                .scope(Scope::Session)
                .session_id("s1"),
        )
        .unwrap();
    assert_eq!(updated.version, 2);

    // A different session may not take the id over.
    let err = log
        .publish_view(
            NewView::new("summary:s1", ViewKind::SUMMARY, "Hijacked summary")
                .scope(Scope::Session)
                .session_id("s2"),
        )
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err:?}");

    let stored = log
        .get_view(&ViewId::new("summary:s1"))
        .unwrap()
        .expect("the stored view must survive the conflict");
    assert_eq!(stored.session_id, Some(SessionKey::new("s1")));
    assert_eq!(stored.title, "Revised summary");
    assert_eq!(stored.version, 2);
}

#[test]
fn concurrent_publications_of_one_id_yield_a_single_winner() {
    let dir = TempDir::new().unwrap();
    let log = SqliteEventLog::open(dir.path().join("memory.db"), Config::default()).unwrap();

    // Two threads race to publish one id for different sessions, the
    // interleaving that defeats a separate get_view ownership check followed
    // by put_view: both checks can pass before either write runs.
    let first = log.clone();
    let second = log.clone();
    let a = std::thread::spawn(move || {
        first.publish_view(
            NewView::new("summary:shared", ViewKind::SUMMARY, "Summary A")
                .scope(Scope::Session)
                .session_id("s1"),
        )
    });
    let b = std::thread::spawn(move || {
        second.publish_view(
            NewView::new("summary:shared", ViewKind::SUMMARY, "Summary B")
                .scope(Scope::Session)
                .session_id("s2"),
        )
    });

    let mut winners = Vec::new();
    let mut conflicts = 0;
    for result in [a.join().unwrap(), b.join().unwrap()] {
        match result {
            Ok(view) => winners.push(view),
            Err(Error::Conflict(_)) => conflicts += 1,
            Err(err) => panic!("unexpected publication error: {err:?}"),
        }
    }
    assert_eq!(winners.len(), 1, "exactly one publication may win");
    assert_eq!(conflicts, 1, "the losing publication must conflict");

    let stored = log
        .get_view(&ViewId::new("summary:shared"))
        .unwrap()
        .expect("the winning view must be stored");
    assert_eq!(
        stored.session_id, winners[0].session_id,
        "the stored view must belong to the winner"
    );
}
