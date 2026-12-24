//! End-to-end tour: open a SQLite log, stream JSONL into it, search and read
//! events, add a citable view and render the deterministic hot block.
//!
//! Run with: `cargo run --example basic`

use std::fs;

use event_memory::{
    BudgetedRenderer, Citation, Config, Error, EventLog, HotScope, IngestReport, JsonlMapper,
    JsonlRecord, JsonlSource, MemorySystem, NewView, NoConsolidation, ReadRequest, ReadTarget,
    Result, SearchRequest, SessionKey, SqliteEventLog, ViewKind, ViewStore,
};

/// Map one JSONL record to a single message event.
struct MessageMapper;

impl JsonlMapper for MessageMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<event_memory::NewEvent>> {
        let session = record
            .value
            .get("session")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                Error::InvalidInput(format!("line {}: missing session", record.line_no))
            })?;
        let text = record
            .value
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::InvalidInput(format!("line {}: missing text", record.line_no)))?;
        let ts_ms = record
            .value
            .get("ts_ms")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let mut event = event_memory::NewEvent::new()
            .session_id(session)
            .ts_ms(ts_ms)
            .text(text)
            .payload(record.value.clone());
        if let Some(role) = record.value.get("role").and_then(|v| v.as_str()) {
            event = event.role(role);
        }
        Ok(vec![event])
    }
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("memory.db");
    let log = SqliteEventLog::open(&db_path, Config::default())?;
    println!("database: {}", log.path().display());

    // 1. Ingest a generic JSONL stream (resumable and idempotent).
    let jsonl = dir.path().join("events.jsonl");
    fs::write(
        &jsonl,
        concat!(
            r#"{"session":"s1","role":"user","ts_ms":1000,"text":"build fails in CI"}"#,
            "\n",
            r#"{"session":"s1","role":"assistant","ts_ms":2000,"text":"clear the cargo cache"}"#,
            "\n",
        ),
    )?;
    let source = JsonlSource::new(&jsonl);
    let report: IngestReport = log.ingest_jsonl(&source, &MessageMapper)?;
    println!(
        "ingested {} records: {} appended, {} skipped",
        report.records_read, report.events_appended, report.events_skipped
    );
    // A second run resumes at the cursor and appends nothing.
    let replay = log.ingest_jsonl(&source, &MessageMapper)?;
    assert_eq!(replay.events_appended, 0);

    // 2. Search the L2 log and read a bounded window.
    let hits = log.search_events(&SearchRequest {
        text: "cache".to_owned(),
        ..SearchRequest::default()
    })?;
    assert_eq!(hits.len(), 1);
    let matched = hits[0].event_id;
    println!("search hit: e{} — {}", matched.0, hits[0].snippet);

    let window = log.read_window(&ReadRequest::new(ReadTarget::Range {
        session_id: SessionKey::new("s1"),
        from_seq: 1,
        to_seq: 10,
    }))?;
    println!(
        "read {} events, has_more={}",
        window.events.len(),
        window.has_more
    );

    // 3. Derive a citable L1 view pointing back at the event log.
    let view = log.put_view(
        NewView::new("fact:build-cache", ViewKind::FACT, "Build cache")
            .body("Clear the build cache when CI fails.")
            .citation(Citation::event(matched))
            .created_at_ms(3_000)
            .updated_at_ms(3_000),
    )?;
    println!("stored view {} (version {})", view.id, view.version);

    // 4. Compose policies and render the deterministic L0 hot block.
    let system = MemorySystem::new(
        log.clone(),
        event_memory::Fts5Retrieval::new(log),
        NoConsolidation,
        BudgetedRenderer::new(2_200, 1_375),
    );
    let block = system.render_hot(&HotScope {
        user: true,
        ..HotScope::default()
    })?;
    println!("chars: {}\n{}", block.chars, block.text);

    // Guarded read-only SQL is optional and only works on file-backed stores.
    let result = system.query_read_only(
        "SELECT session_id, event_count, min_seq, max_seq FROM v_sessions ORDER BY session_id",
        Default::default(),
    )?;
    println!(
        "SQL result: {} rows, {} bytes",
        result.rows.len(),
        result.bytes
    );
    Ok(())
}
