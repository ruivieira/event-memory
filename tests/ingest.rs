#![cfg(feature = "sqlite")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use event_memory::ingest::{
    FNV64_OFFSET_BASIS, IngestReport, JsonlMapper, JsonlRecord, JsonlSource, fnv64, fnv64_hex,
    fnv64_update,
};
use event_memory::{Config, Error, EventLog, NewEvent, SqliteEventLog};
use rusqlite::OptionalExtension;
use serde_json::Value;
use tempfile::TempDir;

fn line_fingerprint(line: &str) -> String {
    fnv64_hex(fnv64(line.as_bytes()))
}

/// Mapper used by most tests: `{session, text, ts}` -> one message event.
#[derive(Default)]
struct SessionMapper {
    seen: Mutex<Vec<(u64, u64, String)>>,
}

impl SessionMapper {
    fn seen(&self) -> Vec<(u64, u64, String)> {
        self.seen.lock().unwrap().clone()
    }

    fn line_numbers(&self) -> Vec<u64> {
        self.seen().into_iter().map(|(line, _, _)| line).collect()
    }

    fn offsets(&self) -> Vec<u64> {
        self.seen()
            .into_iter()
            .map(|(_, offset, _)| offset)
            .collect()
    }
}

impl JsonlMapper for SessionMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>, Error> {
        let value = &record.value;
        let session = value
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let text = value.get("text").and_then(Value::as_str).unwrap_or("");
        let ts_ms = value.get("ts").and_then(Value::as_i64).unwrap_or(0);
        self.seen
            .lock()
            .unwrap()
            .push((record.line_no, record.byte_offset, text.to_owned()));
        Ok(vec![
            NewEvent::new()
                .session_id(session)
                .ts_ms(ts_ms)
                .text(text)
                .payload(value.clone()),
        ])
    }
}

struct Env {
    dir: TempDir,
    db_path: PathBuf,
    jsonl_path: PathBuf,
    log: SqliteEventLog,
}

impl Env {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("memory.db");
        let jsonl_path = dir.path().join("sessions.jsonl");
        let log = SqliteEventLog::open(&db_path, Config::default()).unwrap();
        Self {
            dir,
            db_path,
            jsonl_path,
            log,
        }
    }

    fn dir(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, content: &str) {
        fs::write(&self.jsonl_path, content).unwrap();
    }

    fn append(&self, content: &str) {
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&self.jsonl_path)
            .unwrap();
        file.write_all(content.as_bytes()).unwrap();
    }

    fn source(&self) -> JsonlSource {
        JsonlSource::new(&self.jsonl_path)
    }

    fn source_key(&self) -> String {
        fs::canonicalize(&self.jsonl_path)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn ingest(
        &self,
        source: &JsonlSource,
        mapper: &dyn JsonlMapper,
    ) -> Result<IngestReport, Error> {
        self.log.ingest_jsonl(source, mapper)
    }

    fn conn(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.db_path).unwrap()
    }

    fn event_count(&self) -> i64 {
        self.conn()
            .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .unwrap()
    }

    fn cursor_row(&self, source_key: &str) -> Option<(String, i64, i64, String)> {
        self.conn()
            .query_row(
                "SELECT path, offset, line_no, prefix_fnv64 FROM ingest_cursors WHERE source_key = ?1",
                [source_key],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .unwrap()
    }

    fn dedupe_keys(&self) -> Vec<(i64, String)> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT id, dedupe_key FROM events ORDER BY id")
            .unwrap();
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn texts(&self) -> Vec<String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT text FROM events ORDER BY id").unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }
}

#[test]
fn fnv64_matches_known_vectors_and_streams() {
    assert_eq!(fnv64_hex(FNV64_OFFSET_BASIS), "cbf29ce484222325");
    assert_eq!(fnv64_hex(fnv64(b"")), "cbf29ce484222325");
    assert_eq!(fnv64_hex(fnv64(b"a")), "af63dc4c8601ec8c");
    assert_eq!(fnv64_hex(fnv64(b"foobar")), "85944171f73967e8");
    let streamed = fnv64_update(fnv64_update(FNV64_OFFSET_BASIS, b"foo"), b"bar");
    assert_eq!(streamed, fnv64(b"foobar"));
    assert_eq!(fnv64_hex(fnv64(b"foobar")), "85944171f73967e8");
}

#[test]
fn fresh_ingest_reports_counts_and_stores_dedupe_keys() {
    let env = Env::new();
    let lines = [
        r#"{"session":"s1","text":"one","ts":100}"#,
        r#"{"session":"s1","text":"two","ts":200}"#,
        r#"{"session":"s2","text":"three","ts":300}"#,
    ];
    let content = format!("{}\n{}\n{}\n", lines[0], lines[1], lines[2]);
    env.write(&content);
    let source_key = env.source_key();
    let mapper = SessionMapper::default();

    let report = env.ingest(&env.source(), &mapper).unwrap();
    let len = content.len() as u64;
    assert_eq!(
        report,
        IngestReport {
            source_key: source_key.clone(),
            records_read: 3,
            events_appended: 3,
            events_skipped: 0,
            bytes_before: len,
            bytes_after: len,
        }
    );
    assert_eq!(mapper.line_numbers(), vec![1, 2, 3]);
    assert_eq!(
        mapper
            .seen()
            .iter()
            .map(|(_, off, _)| *off)
            .collect::<Vec<_>>(),
        vec![
            0,
            (lines[0].len() + 1) as u64,
            (lines[0].len() + lines[1].len() + 2) as u64
        ]
    );

    let expected_keys: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(i, line)| format!("jsonl:{source_key}:{}:{}", i + 1, line_fingerprint(line)))
        .collect();
    let keys: Vec<String> = env.dedupe_keys().into_iter().map(|(_, key)| key).collect();
    assert_eq!(keys, expected_keys);

    let conn = env.conn();
    let (seq, text, payload): (i64, String, String) = conn
        .query_row(
            "SELECT seq, text, payload FROM events WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(seq, 1);
    assert_eq!(text, "one");
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["session"], "s1");

    let (path, offset, line_no, hash) = env.cursor_row(&source_key).unwrap();
    assert_eq!(Path::new(&path), env.jsonl_path.as_path());
    assert_eq!(offset, len as i64);
    assert_eq!(line_no, 3);
    assert_eq!(hash, fnv64_hex(fnv64(content.as_bytes())));
}

#[test]
fn cursor_resumes_and_reads_only_new_lines() {
    let env = Env::new();
    let line = |i: i64| format!(r#"{{"session":"s1","text":"msg{i}","ts":{}}}"#, i * 10);
    let first = format!("{}\n{}\n", line(1), line(2));
    env.write(&first);
    let mapper = SessionMapper::default();
    let first_report = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(first_report.records_read, 2);
    assert_eq!(first_report.events_appended, 2);
    assert_eq!(first_report.events_skipped, 0);

    let l3 = line(3);
    let l4 = line(4);
    let second_chunk = format!("{l3}\n{l4}\n");
    env.append(&second_chunk);
    mapper.seen.lock().unwrap().clear();
    let second_report = env.ingest(&env.source(), &mapper).unwrap();

    assert_eq!(mapper.line_numbers(), vec![3, 4]);
    assert_eq!(
        mapper.offsets(),
        vec![first.len() as u64, (first.len() + l3.len() + 1) as u64]
    );
    let full_len = (first.len() + second_chunk.len()) as u64;
    assert_eq!(second_report.records_read, 2);
    assert_eq!(second_report.events_appended, 2);
    assert_eq!(second_report.events_skipped, 0);
    // `bytes_before` is the file length seen when this ingest starts (the new
    // lines are already on disk); resume itself happens via the cursor.
    assert_eq!(second_report.bytes_before, full_len);
    assert_eq!(second_report.bytes_after, full_len);
    assert_eq!(env.event_count(), 4);
    assert_eq!(env.texts(), vec!["msg1", "msg2", "msg3", "msg4"]);

    // No changes: nothing is read and the cursor stays put.
    mapper.seen.lock().unwrap().clear();
    let noop = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(noop.records_read, 0);
    assert_eq!(noop.events_appended, 0);
    assert_eq!(noop.events_skipped, 0);
    assert_eq!(noop.bytes_before, full_len);
    assert_eq!(noop.bytes_after, full_len);
    assert!(mapper.seen().is_empty());
    let full = format!("{first}{second_chunk}");
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, full.len() as i64);
    assert_eq!(line_no, 4);
    assert_eq!(hash, fnv64_hex(fnv64(full.as_bytes())));
}

#[test]
fn shorter_file_resets_cursor_and_is_idempotent() {
    let env = Env::new();
    let l1 = r#"{"session":"s1","text":"one"}"#;
    let l2 = r#"{"session":"s1","text":"two"}"#;
    let l3 = r#"{"session":"s1","text":"three"}"#;
    env.write(&format!("{l1}\n{l2}\n{l3}\n"));
    let mapper = SessionMapper::default();
    let first = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(first.events_appended, 3);

    let shorter = format!("{l1}\n{l2}\n");
    env.write(&shorter);
    mapper.seen.lock().unwrap().clear();
    let second = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![1, 2]);
    assert_eq!(second.records_read, 2);
    assert_eq!(second.events_appended, 0);
    assert_eq!(second.events_skipped, 2);
    assert_eq!(second.bytes_before, shorter.len() as u64);
    assert_eq!(second.bytes_after, shorter.len() as u64);
    // Existing events are never deleted by a reset.
    assert_eq!(env.event_count(), 3);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, shorter.len() as i64);
    assert_eq!(line_no, 2);
    assert_eq!(hash, fnv64_hex(fnv64(shorter.as_bytes())));
}

#[test]
fn same_length_rewrite_with_changed_prefix_resets_cursor() {
    let env = Env::new();
    let old_l1 = r#"{"session":"s1","text":"aaa"}"#;
    let new_l1 = r#"{"session":"s1","text":"aaX"}"#;
    assert_eq!(old_l1.len(), new_l1.len());
    let l2 = r#"{"session":"s1","text":"bbb"}"#;
    let original = format!("{old_l1}\n{l2}\n");
    env.write(&original);
    let mapper = SessionMapper::default();
    let first = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(first.events_appended, 2);

    let rewritten = format!("{new_l1}\n{l2}\n");
    assert_eq!(rewritten.len(), original.len());
    env.write(&rewritten);
    mapper.seen.lock().unwrap().clear();
    let second = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![1, 2]);
    assert_eq!(second.records_read, 2);
    assert_eq!(second.events_appended, 1);
    assert_eq!(second.events_skipped, 1);
    assert_eq!(env.texts(), vec!["aaa", "bbb", "aaX"]);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, rewritten.len() as i64);
    assert_eq!(line_no, 2);
    assert_eq!(hash, fnv64_hex(fnv64(rewritten.as_bytes())));
}

#[test]
fn altered_prefix_triggers_reset_and_resumes_from_zero() {
    let env = Env::new();
    let l1 = r#"{"session":"s1","text":"one"}"#;
    let l1_changed = r#"{"session":"s1","text":"ONE"}"#;
    let l2 = r#"{"session":"s1","text":"two"}"#;
    let l3 = r#"{"session":"s1","text":"three"}"#;
    let original = format!("{l1}\n{l2}\n");
    env.write(&original);
    let mapper = SessionMapper::default();
    let first = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(first.records_read, 2);
    assert_eq!(first.events_appended, 2);

    // Longer than the cursor offset, so only the fingerprint can detect the
    // changed prefix byte.
    let modified = format!("{l1_changed}\n{l2}\n{l3}\n");
    assert!(modified.len() > original.len());
    env.write(&modified);
    mapper.seen.lock().unwrap().clear();
    let second = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![1, 2, 3]);
    assert_eq!(second.records_read, 3);
    assert_eq!(second.events_appended, 2);
    assert_eq!(second.events_skipped, 1);
    assert_eq!(env.event_count(), 4);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, modified.len() as i64);
    assert_eq!(line_no, 3);
    assert_eq!(hash, fnv64_hex(fnv64(modified.as_bytes())));
}

#[test]
fn blank_lines_are_skipped_and_invalid_json_is_line_numbered_with_rollback() {
    let env = Env::new();
    let valid1 = r#"{"session":"s1","text":"one"}"#;
    let valid2 = r#"{"session":"s1","text":"two"}"#;
    let valid3 = r#"{"session":"s1","text":"three"}"#;
    let broken = format!("\n{valid1}\n   \nnot json\n{valid2}\n");
    env.write(&broken);
    let mapper = SessionMapper::default();

    let err = env.ingest(&env.source(), &mapper).unwrap_err();
    match &err {
        Error::InvalidInput(message) => {
            assert!(message.contains("line 4"), "message was {message:?}");
            assert!(message.contains("invalid JSON"), "message was {message:?}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    // Rollback: nothing committed, cursor absent, only the line before the
    // error reached the mapper.
    assert_eq!(env.event_count(), 0);
    assert!(env.cursor_row(&env.source_key()).is_none());
    assert_eq!(mapper.line_numbers(), vec![2]);

    // Fixing line 4 and re-running ingests everything from the start.
    let fixed = format!("\n{valid1}\n   \n{valid3}\n{valid2}\n");
    env.write(&fixed);
    mapper.seen.lock().unwrap().clear();
    let report = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![2, 4, 5]);
    assert_eq!(
        mapper.offsets(),
        vec![
            1,
            (1 + valid1.len() + 1 + 4) as u64,
            (1 + valid1.len() + 1 + 4 + valid3.len() + 1) as u64
        ]
    );
    assert_eq!(report.records_read, 3);
    assert_eq!(report.events_appended, 3);
    assert_eq!(report.events_skipped, 0);
    assert_eq!(env.event_count(), 3);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, fixed.len() as i64);
    assert_eq!(line_no, 5);
    assert_eq!(hash, fnv64_hex(fnv64(fixed.as_bytes())));
}

#[test]
fn skip_invalid_continues_and_counts_skipped_lines() {
    let env = Env::new();
    let v1 = r#"{"session":"s1","text":"one"}"#;
    let v2 = r#"{"session":"s1","text":"two"}"#;
    let content = format!("{v1}\nbroken\n{v2}\n");
    env.write(&content);
    let mapper = SessionMapper::default();
    let source = env.source().skip_invalid(true);

    let report = env.ingest(&source, &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![1, 3]);
    assert_eq!(report.records_read, 3); // 2 valid + 1 invalid line attempted
    assert_eq!(report.events_appended, 2);
    assert_eq!(report.events_skipped, 1); // skipped invalid line
    assert_eq!(env.event_count(), 2);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, content.len() as i64);
    assert_eq!(line_no, 3);
    assert_eq!(hash, fnv64_hex(fnv64(content.as_bytes())));
}

struct ShapeMapper;

impl JsonlMapper for ShapeMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>, Error> {
        let shape = record
            .value
            .get("shape")
            .and_then(Value::as_str)
            .unwrap_or("single");
        let session = record
            .value
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or("s1");
        Ok(match shape {
            "zero" => Vec::new(),
            "multi" => vec![
                NewEvent::new()
                    .session_id(session)
                    .text("multi-a")
                    .payload(record.value.clone()),
                NewEvent::new()
                    .session_id(session)
                    .text("multi-b")
                    .payload(record.value.clone()),
            ],
            "custom" => vec![
                NewEvent::new()
                    .session_id(session)
                    .text("custom")
                    .payload(record.value.clone())
                    .dedupe_key("custom-key"),
            ],
            _ => vec![
                NewEvent::new()
                    .session_id(session)
                    .text("single")
                    .payload(record.value.clone()),
            ],
        })
    }
}

#[test]
fn mapper_keys_zero_events_and_multiple_events() {
    let env = Env::new();
    let lines = [
        r#"{"session":"s1","shape":"single"}"#,
        r#"{"session":"s1","shape":"multi"}"#,
        r#"{"session":"s1","shape":"zero"}"#,
        r#"{"session":"s1","shape":"custom"}"#,
    ];
    let content = format!("{}\n{}\n{}\n{}\n", lines[0], lines[1], lines[2], lines[3]);
    env.write(&content);
    let source_key = "shapes";

    let report = env
        .ingest(&env.source().source_key(source_key), &ShapeMapper)
        .unwrap();
    assert_eq!(report.source_key, source_key);
    assert_eq!(report.records_read, 4);
    assert_eq!(report.events_appended, 4); // 1 + 2 + 0 + 1
    assert_eq!(report.events_skipped, 0);
    assert_eq!(env.texts(), vec!["single", "multi-a", "multi-b", "custom"]);

    let expected_keys = vec![
        format!("jsonl:{source_key}:1:{}", line_fingerprint(lines[0])),
        format!("jsonl:{source_key}:2:{}:0", line_fingerprint(lines[1])),
        format!("jsonl:{source_key}:2:{}:1", line_fingerprint(lines[1])),
        "custom-key".to_owned(),
    ];
    let keys: Vec<String> = env.dedupe_keys().into_iter().map(|(_, key)| key).collect();
    assert_eq!(keys, expected_keys);

    let (_, offset, line_no, hash) = env.cursor_row(source_key).unwrap();
    assert_eq!(offset, content.len() as i64);
    assert_eq!(line_no, 4);
    assert_eq!(hash, fnv64_hex(fnv64(content.as_bytes())));
    assert!(env.cursor_row(&env.source_key()).is_none());
}

struct FailingMapper {
    fail_on: &'static str,
}

impl JsonlMapper for FailingMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>, Error> {
        let text = record
            .value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");
        if text == self.fail_on {
            return Err(Error::InvalidInput(format!(
                "mapper rejected line {}",
                record.line_no
            )));
        }
        Ok(vec![
            NewEvent::new()
                .session_id("s1")
                .text(text)
                .payload(record.value.clone()),
        ])
    }
}

#[test]
fn mapper_error_rolls_back_events_and_cursor_then_retry_succeeds() {
    let env = Env::new();
    let content = format!(
        "{}\n{}\n{}\n",
        r#"{"text":"one"}"#, r#"{"text":"boom"}"#, r#"{"text":"three"}"#
    );
    env.write(&content);
    let failing = FailingMapper { fail_on: "boom" };
    let err = env.ingest(&env.source(), &failing).unwrap_err();
    assert!(matches!(err, Error::InvalidInput(message) if message.contains("line 2")));
    assert_eq!(env.event_count(), 0);
    assert!(env.cursor_row(&env.source_key()).is_none());

    let mapper = SessionMapper::default();
    let report = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(report.records_read, 3);
    assert_eq!(report.events_appended, 3);
    assert_eq!(report.events_skipped, 0);
    assert_eq!(env.texts(), vec!["one", "boom", "three"]);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, content.len() as i64);
    assert_eq!(line_no, 3);
    assert_eq!(hash, fnv64_hex(fnv64(content.as_bytes())));
}

struct SeqMapper;

impl JsonlMapper for SeqMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>, Error> {
        let text = record
            .value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut event = NewEvent::new().session_id("s1").text(text);
        if let Some(seq) = record.value.get("seq").and_then(Value::as_u64) {
            event = event.seq(seq);
        }
        Ok(vec![event])
    }
}

#[test]
fn conflicting_seq_rolls_back_events_and_cursor() {
    let env = Env::new();
    let content = format!(
        "{}\n{}\n",
        r#"{"text":"first","seq":1}"#, r#"{"text":"second","seq":1}"#
    );
    env.write(&content);
    let err = env.ingest(&env.source(), &SeqMapper).unwrap_err();
    assert!(
        matches!(err, Error::Conflict(_)),
        "unexpected error: {err:?}"
    );
    assert_eq!(env.event_count(), 0);
    assert!(env.cursor_row(&env.source_key()).is_none());

    // Drop the conflicting explicit seq and retry.
    let fixed = format!("{}\n{}\n", r#"{"text":"first"}"#, r#"{"text":"second"}"#);
    env.write(&fixed);
    let report = env.ingest(&env.source(), &SeqMapper).unwrap();
    assert_eq!(report.events_appended, 2);
    assert_eq!(env.texts(), vec!["first", "second"]);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, fixed.len() as i64);
    assert_eq!(line_no, 2);
    assert_eq!(hash, fnv64_hex(fnv64(fixed.as_bytes())));
}

struct KeySeqMapper;

impl JsonlMapper for KeySeqMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>, Error> {
        let text = record
            .value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut event = NewEvent::new()
            .session_id("s1")
            .text(text)
            .dedupe_key("same-key");
        if let Some(seq) = record.value.get("seq").and_then(Value::as_u64) {
            event = event.seq(seq);
        }
        Ok(vec![event])
    }
}

#[test]
fn existing_dedupe_key_wins_over_conflicting_seq() {
    let env = Env::new();
    env.write("{\"text\":\"first\",\"seq\":1}\n");
    let first = env.ingest(&env.source(), &KeySeqMapper).unwrap();
    assert_eq!(first.events_appended, 1);

    env.append("{\"text\":\"second\",\"seq\":1}\n");
    let second = env.ingest(&env.source(), &KeySeqMapper).unwrap();
    assert_eq!(second.records_read, 1);
    assert_eq!(second.events_appended, 0);
    assert_eq!(second.events_skipped, 1);
    assert_eq!(env.event_count(), 1);
    assert_eq!(env.texts(), vec!["first"]);
}

#[test]
fn uppercase_stored_fingerprint_is_accepted_and_mismatch_resets() {
    let env = Env::new();
    let l1 = r#"{"session":"s1","text":"one"}"#;
    let l2 = r#"{"session":"s1","text":"two"}"#;
    env.write(&format!("{l1}\n"));
    let mapper = SessionMapper::default();
    env.ingest(&env.source(), &mapper).unwrap();

    let source_key = env.source_key();
    let conn = env.conn();
    conn.execute(
        "UPDATE ingest_cursors SET prefix_fnv64 = upper(prefix_fnv64) WHERE source_key = ?1",
        [&source_key],
    )
    .unwrap();
    drop(conn);

    env.append(&format!("{l2}\n"));
    mapper.seen.lock().unwrap().clear();
    let resumed = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![2]);
    assert_eq!(resumed.records_read, 1);
    assert_eq!(resumed.events_appended, 1);
    assert_eq!(resumed.events_skipped, 0);

    // Corrupt the fingerprint and append a third record: the cursor resets and
    // the existing records are skipped by dedupe.
    let l3 = r#"{"session":"s1","text":"three"}"#;
    let conn = env.conn();
    conn.execute(
        "UPDATE ingest_cursors SET prefix_fnv64 = 'not-a-hash' WHERE source_key = ?1",
        [&source_key],
    )
    .unwrap();
    drop(conn);

    env.append(&format!("{l3}\n"));
    mapper.seen.lock().unwrap().clear();
    let reset = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![1, 2, 3]);
    assert_eq!(reset.records_read, 3);
    assert_eq!(reset.events_appended, 1);
    assert_eq!(reset.events_skipped, 2);
    assert_eq!(env.event_count(), 3);
    let full = format!("{l1}\n{l2}\n{l3}\n");
    let (_, offset, line_no, hash) = env.cursor_row(&source_key).unwrap();
    assert_eq!(offset, full.len() as i64);
    assert_eq!(line_no, 3);
    assert_eq!(hash, fnv64_hex(fnv64(full.as_bytes())));
}

#[test]
fn missing_source_file_returns_io_error() {
    let env = Env::new();
    let source = JsonlSource::new(env.dir().join("does-not-exist.jsonl"));
    let mapper = SessionMapper::default();
    let err = env.ingest(&source, &mapper).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "unexpected error: {err:?}");
}

#[test]
fn unterminated_tail_is_preserved_until_newline_arrives() {
    let env = Env::new();
    let complete = "{\"session\":\"s1\",\"text\":\"complete\"}\n";
    env.write(&format!("{complete}{{\"session\":\"s1\",\"text\":\"par"));
    let mapper = SessionMapper::default();
    let source = env.source().skip_invalid(true);

    let first = env.ingest(&source, &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![1]);
    assert_eq!(first.records_read, 1);
    assert_eq!(first.events_appended, 1);
    assert_eq!(first.events_skipped, 0);
    assert_eq!(env.texts(), vec!["complete"]);
    let (_, offset, line_no, hash) = env.cursor_row(&env.source_key()).unwrap();
    assert_eq!(offset, complete.len() as i64);
    assert_eq!(line_no, 1);
    assert_eq!(hash, fnv64_hex(fnv64(complete.as_bytes())));

    env.append("tial\"}\n");
    mapper.seen.lock().unwrap().clear();
    let second = env.ingest(&source, &mapper).unwrap();
    assert_eq!(mapper.line_numbers(), vec![2]);
    assert_eq!(second.records_read, 1);
    assert_eq!(second.events_appended, 1);
    assert_eq!(env.texts(), vec!["complete", "partial"]);
}

struct ReentrantMapper {
    log: SqliteEventLog,
}

impl JsonlMapper for ReentrantMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>, Error> {
        // Calling back into the shared log while mapping must not deadlock on
        // the connection mutex held by the ingest transaction.
        let _ = self.log.get_event(event_memory::EventId(1))?;
        let text = record
            .value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");
        Ok(vec![
            NewEvent::new()
                .session_id("s1")
                .text(text)
                .payload(record.value.clone()),
        ])
    }
}

#[test]
fn mapper_may_call_back_into_the_log() {
    let env = Env::new();
    env.write("{\"session\":\"s1\",\"text\":\"one\"}\n");
    let mapper = ReentrantMapper {
        log: env.log.clone(),
    };
    let report = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(report.events_appended, 1);
    assert_eq!(env.texts(), vec!["one"]);
}

#[cfg(unix)]
struct RenamingMapper {
    from: PathBuf,
    to: PathBuf,
}

#[cfg(unix)]
impl JsonlMapper for RenamingMapper {
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>, Error> {
        if self.from.exists() {
            fs::rename(&self.from, &self.to)?;
        }
        let text = record
            .value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("");
        Ok(vec![
            NewEvent::new()
                .session_id("s1")
                .text(text)
                .payload(record.value.clone()),
        ])
    }
}

#[cfg(unix)]
#[test]
fn source_rotation_after_open_does_not_fail_the_committed_ingest() {
    let env = Env::new();
    let content = "{\"session\":\"s1\",\"text\":\"one\"}\n{\"session\":\"s1\",\"text\":\"two\"}\n";
    env.write(content);
    let rotated = env.dir().join("rotated.jsonl");
    let mapper = RenamingMapper {
        from: env.jsonl_path.clone(),
        to: rotated.clone(),
    };
    let report = env.ingest(&env.source(), &mapper).unwrap();
    assert_eq!(report.events_appended, 2);
    assert_eq!(report.bytes_after, content.len() as u64);
    assert!(!env.jsonl_path.exists());
    assert!(rotated.exists());
    assert_eq!(env.event_count(), 2);
}

#[test]
fn payload_at_the_source_depth_limit_survives_staging() {
    let env = Env::new();
    // One object level short of serde_json's recursion limit: the source
    // parser accepts this record, and staging must not consume the slack by
    // wrapping the payload in another object level.
    let mut data = Value::Array(Vec::new());
    for _ in 0..125 {
        data = Value::Array(vec![data]);
    }
    let record = serde_json::json!({ "session": "s1", "text": "deep", "ts": 7, "data": data });
    env.write(&format!("{record}\n"));

    let report = env
        .ingest(&env.source(), &SessionMapper::default())
        .unwrap();
    assert_eq!(report.events_appended, 1);

    let event = env
        .log
        .get_event(event_memory::EventId(1))
        .unwrap()
        .expect("the ingested event must be readable");
    assert_eq!(event.payload, record);
}
