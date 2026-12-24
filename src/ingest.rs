//! Generic JSONL ingestion into the SQLite event log.
//!
//! This module streams newline-delimited JSON records from a file, maps each
//! record to zero or more [`NewEvent`]s through a host-supplied
//! [`JsonlMapper`], and appends them to a [`SqliteEventLog`](crate::SqliteEventLog)
//! in a single transaction together with a resumable cursor.
//!
//! The crate knows nothing about any host-specific JSON schema: the mapper is
//! the only place that interprets record contents. The core types and the
//! FNV-1a helpers compile without the `sqlite` feature; only
//! [`SqliteEventLog::ingest_jsonl`] requires it.
//!
//! # Cursors and resume
//!
//! For each `source_key` (default: the canonicalized source path) the
//! `ingest_cursors` table stores the consumed byte offset, the 1-based line
//! number and an FNV-1a 64-bit fingerprint of the consumed prefix, formatted as
//! 16 lowercase hex characters. On the next ingest the cursor is reused only
//! when the file is at least as long as `offset` and hashing the first `offset`
//! bytes reproduces the stored fingerprint (compared case-insensitively);
//! otherwise ingestion resets to byte 0 and relies on dedupe keys to keep
//! previously committed events idempotent.
//!
//! # Dedupe keys
//!
//! A mapper-supplied `dedupe_key` always wins. Otherwise the ingester assigns
//! `jsonl:{source_key}:{line_no}:{fnv64(raw_line)}`, where `raw_line` is the
//! raw line with trailing `\n`/`\r` removed and `fnv64` is the 16-character
//! lowercase hex digest. When one record maps to more than one event and an
//! event has no key, `:{index}` is appended to keep the keys unique.
//!
//! # Transactions and errors
//!
//! Records are read, validated and mapped before the database transaction so
//! host mappers may safely call back into the log (for example `get_event`).
//! Mapped events are staged in a temporary on-disk file rather than retained
//! in memory, so ingest memory stays bounded by the largest single record no
//! matter how large the backlog is; the staging file is removed when
//! ingestion finishes, successfully or not. Appending events, checking
//! existing dedupe keys and updating the cursor happen in one transaction. Any error (invalid JSON when `skip_invalid` is
//! false, a mapper error, a sequence conflict) commits nothing: the cursor
//! never advances past uncommitted records. Re-running after fixing the cause
//! re-reads those lines; dedupe keys keep previously committed events
//! idempotent.
//!
//! # Count semantics
//!
//! - [`IngestReport::records_read`]: non-blank lines attempted, including lines
//!   with invalid JSON that were skipped because `skip_invalid` is set. Blank
//!   (whitespace-only) lines are never counted. Records whose mapper returns
//!   zero events are counted.
//! - [`IngestReport::events_appended`]: mapped events actually inserted.
//! - [`IngestReport::events_skipped`]: mapped events whose dedupe key already
//!   exists in the log, plus invalid JSON lines skipped via `skip_invalid`.
//! - [`IngestReport::bytes_before`] / [`IngestReport::bytes_after`]: source file
//!   length before ingestion and after reading the source, measured from the
//!   opened file handle before the transaction commits.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::Result;
use crate::model::NewEvent;

/// FNV-1a 64-bit offset basis.
pub const FNV64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a 64-bit prime.
pub const FNV64_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Continue an FNV-1a 64-bit hash from `state` over `bytes`.
///
/// FNV-1a is streaming, so a stored prefix hash can be resumed without
/// re-reading earlier bytes.
pub fn fnv64_update(mut state: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        state ^= u64::from(byte);
        state = state.wrapping_mul(FNV64_PRIME);
    }
    state
}

/// Compute the FNV-1a 64-bit hash of `bytes`.
pub fn fnv64(bytes: &[u8]) -> u64 {
    fnv64_update(FNV64_OFFSET_BASIS, bytes)
}

/// Format a 64-bit FNV state as 16 lowercase hex characters.
pub fn fnv64_hex(value: u64) -> String {
    format!("{value:016x}")
}

/// Parse a stored FNV-1a 64-bit hex fingerprint (case-insensitive).
#[cfg(feature = "sqlite")]
fn parse_fnv64_hex(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 16 {
        return None;
    }
    u64::from_str_radix(trimmed, 16).ok()
}

/// Description of a JSONL source file to ingest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonlSource {
    /// Path of the JSONL file.
    pub path: PathBuf,
    /// Stable identity of the source used for cursors and default dedupe keys.
    ///
    /// Defaults to the canonicalized path string, falling back to the path as
    /// displayed when canonicalization fails.
    pub source_key: Option<String>,
    /// Skip lines that are not valid JSON instead of returning an error.
    pub skip_invalid: bool,
}

impl JsonlSource {
    /// Create a source for `path` with default settings (`skip_invalid` false).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            source_key: None,
            skip_invalid: false,
        }
    }

    /// Set an explicit source key, overriding the canonicalized path.
    pub fn source_key(mut self, value: impl Into<String>) -> Self {
        self.source_key = Some(value.into());
        self
    }

    /// Skip lines containing invalid JSON instead of failing the ingest.
    pub fn skip_invalid(mut self, value: bool) -> Self {
        self.skip_invalid = value;
        self
    }

    /// Resolve the effective source key.
    ///
    /// Uses the explicit key when supplied, otherwise the canonicalized path
    /// string, falling back to the path as displayed.
    pub fn resolved_source_key(&self) -> String {
        if let Some(key) = &self.source_key {
            return key.clone();
        }
        match std::fs::canonicalize(&self.path) {
            Ok(path) => path.to_string_lossy().into_owned(),
            Err(_) => self.path.display().to_string(),
        }
    }
}

/// One parsed JSONL record handed to a [`JsonlMapper`].
#[derive(Clone, Debug, PartialEq)]
pub struct JsonlRecord {
    /// 1-based line number in the source file (blank lines count).
    pub line_no: u64,
    /// Byte offset of the start of the line in the source file.
    pub byte_offset: u64,
    /// Parsed JSON value of the line.
    pub value: Value,
}

/// Host-supplied translation from JSONL records to log events.
pub trait JsonlMapper: Send + Sync {
    /// Map one record to zero or more events.
    ///
    /// Returning an error aborts the ingest and rolls back the transaction.
    fn map(&self, record: &JsonlRecord) -> Result<Vec<NewEvent>>;
}

/// Outcome of [`SqliteEventLog::ingest_jsonl`](crate::SqliteEventLog::ingest_jsonl).
///
/// Count semantics are documented in the [module docs](crate::ingest).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestReport {
    /// Effective source key used for the cursor and default dedupe keys.
    pub source_key: String,
    /// Non-blank records attempted (including skipped invalid lines).
    pub records_read: usize,
    /// Events appended to the log.
    pub events_appended: usize,
    /// Events skipped because their dedupe key already exists, plus skipped
    /// invalid lines.
    pub events_skipped: usize,
    /// Source file length in bytes before ingestion.
    pub bytes_before: u64,
    /// Source file length in bytes after ingestion.
    pub bytes_after: u64,
}

#[cfg(feature = "sqlite")]
use std::fs::{File, OpenOptions};
#[cfg(feature = "sqlite")]
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
#[cfg(feature = "sqlite")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "sqlite")]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "sqlite")]
use rusqlite::{OptionalExtension, params};

#[cfg(feature = "sqlite")]
use crate::error::Error;

#[cfg(feature = "sqlite")]
use crate::sqlite::{SqliteEventLog, append_event};

/// Strip a trailing `\n` and optional preceding `\r` from a raw line.
#[cfg(feature = "sqlite")]
fn trim_line_ending(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    if end > 0 && line[end - 1] == b'\n' {
        end -= 1;
    }
    if end > 0 && line[end - 1] == b'\r' {
        end -= 1;
    }
    &line[..end]
}

/// Hash the first `len` bytes of `file` with FNV-1a 64-bit.
#[cfg(feature = "sqlite")]
fn hash_prefix(file: &mut File, len: u64) -> Result<u64> {
    file.seek(SeekFrom::Start(0))?;
    let mut remaining = len;
    let mut state = FNV64_OFFSET_BASIS;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let read = file.read(&mut buf[..want])?;
        if read == 0 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "source file shrank while hashing its prefix",
            )));
        }
        state = fnv64_update(state, &buf[..read]);
        remaining -= read as u64;
    }
    Ok(state)
}

/// Build the default dedupe key for one mapped event.
#[cfg(feature = "sqlite")]
fn default_dedupe_key(
    source_key: &str,
    line_no: u64,
    line_hash: &str,
    index: Option<usize>,
) -> String {
    match index {
        Some(index) => format!("jsonl:{source_key}:{line_no}:{line_hash}:{index}"),
        None => format!("jsonl:{source_key}:{line_no}:{line_hash}"),
    }
}

/// On-disk staging file for mapped events.
///
/// Mapped events are streamed here as they are produced and read back one at
/// a time inside the ingest transaction, so memory usage stays bounded by the
/// largest single record instead of growing with the whole backlog. The file
/// is created with owner-only permissions so event text and payloads are not
/// readable by other local users of a shared temporary directory. The file is
/// deleted when the staging value is dropped, on success or on error.
#[cfg(feature = "sqlite")]
struct StagedEvents {
    path: PathBuf,
    file: File,
}

/// One staged event: the [`NewEvent`] fields with the payload held aside as
/// a JSON string.
///
/// Serializing the payload inside the event object would add an object level
/// to every nested payload, so records at the depth limit accepted by the
/// source parser would fail to decode after staging and ingestion would roll
/// back. Keeping the payload as a string means the staged line and the event
/// object decode shallowly, and parsing the payload string alone reproduces
/// exactly the depth the source parser already accepted.
#[cfg(feature = "sqlite")]
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct StagedEvent {
    e: Value,
    p: String,
}

#[cfg(feature = "sqlite")]
impl StagedEvents {
    fn create() -> Result<Self> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        loop {
            let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = dir.join(format!(
                "event-memory-ingest-{}-{nanos}-{seq}.jsonl",
                std::process::id()
            ));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            // Owner-only access: `create_new` prevents name reuse but does
            // not restrict reads, and the default mode would be world
            // readable under a permissive umask.
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => return Ok(Self { path, file }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn push(&mut self, event: &NewEvent) -> Result<()> {
        let mut value = serde_json::to_value(event)?;
        let slot = value
            .get_mut("payload")
            .ok_or_else(|| Error::InvalidInput("staged event has no payload field".to_owned()))?;
        let payload = std::mem::replace(slot, Value::Null);
        let staged = StagedEvent {
            e: value,
            p: serde_json::to_string(&payload)?,
        };
        serde_json::to_writer(&mut self.file, &staged)?;
        self.file.write_all(b"\n")?;
        Ok(())
    }

    fn reader(&self) -> Result<BufReader<File>> {
        Ok(BufReader::new(File::open(&self.path)?))
    }
}

#[cfg(feature = "sqlite")]
impl Drop for StagedEvents {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Decode one staged line back into a [`NewEvent`].
///
/// The staged line and the event object are shallow; the payload string is
/// parsed on its own so its nesting depth matches what the source parser
/// already accepted for the original record.
#[cfg(feature = "sqlite")]
fn decode_staged_event(line: &str) -> Result<NewEvent> {
    let staged: StagedEvent = serde_json::from_str(line)?;
    let mut event: NewEvent = serde_json::from_value(staged.e)?;
    event.payload = serde_json::from_str(&staged.p)?;
    Ok(event)
}

#[cfg(feature = "sqlite")]
impl SqliteEventLog {
    /// Ingest a JSONL file into the event log.
    ///
    /// Records are read, validated and mapped before the database transaction
    /// so host mappers may call back into the log. Mapped events and the
    /// cursor update commit in one transaction; an error leaves the cursor
    /// unadvanced. See the [module documentation](crate::ingest) for cursor,
    /// dedupe and count semantics.
    pub fn ingest_jsonl(
        &self,
        source: &JsonlSource,
        mapper: &dyn JsonlMapper,
    ) -> Result<IngestReport> {
        let source_key = source.resolved_source_key();
        let bytes_before = std::fs::metadata(&source.path)?.len();
        let cursor_path = source.path.to_string_lossy().into_owned();

        // Snapshot the cursor before mapping so the mapper runs without the
        // shared connection lock held.
        let existing: Option<(i64, i64, String)> = {
            let conn = self.lock();
            conn.query_row(
                "SELECT offset, line_no, prefix_fnv64 FROM ingest_cursors WHERE source_key = ?1",
                params![source_key.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
        };

        let mut file = File::open(&source.path)?;
        let file_len = file.metadata()?.len();

        let mut offset = 0u64;
        let mut line_no = 0u64;
        let mut hash_state = FNV64_OFFSET_BASIS;
        if let Some((stored_offset, stored_line_no, stored_hash)) = existing.as_ref()
            && *stored_offset >= 0
            && *stored_line_no >= 0
        {
            let stored_offset = *stored_offset as u64;
            let stored_line_no = *stored_line_no as u64;
            if stored_offset <= file_len
                && let Some(stored_value) = parse_fnv64_hex(stored_hash)
                && hash_prefix(&mut file, stored_offset)? == stored_value
            {
                offset = stored_offset;
                line_no = stored_line_no;
                hash_state = stored_value;
            }
        }

        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::new(file);
        let mut buf: Vec<u8> = Vec::new();
        let mut records_read = 0usize;
        let mut events_skipped = 0usize;
        let mut stage: Option<StagedEvents> = None;

        loop {
            buf.clear();
            let read = reader.read_until(b'\n', &mut buf)?;
            if read == 0 {
                break;
            }
            // An unterminated final line may be a partially written record.
            // Leave it unconsumed so the next ingest re-reads it once it is
            // complete.
            if buf.last() != Some(&b'\n') {
                break;
            }
            let line_start = offset;
            offset += read as u64;
            line_no += 1;
            hash_state = fnv64_update(hash_state, &buf);

            let raw_line = trim_line_ending(&buf);
            let trimmed = raw_line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            records_read += 1;

            let value: Value = match serde_json::from_slice(trimmed) {
                Ok(value) => value,
                Err(err) => {
                    if source.skip_invalid {
                        events_skipped += 1;
                        continue;
                    }
                    return Err(Error::InvalidInput(format!(
                        "{}: line {line_no}: invalid JSON: {err}",
                        source.path.display()
                    )));
                }
            };

            let record = JsonlRecord {
                line_no,
                byte_offset: line_start,
                value,
            };
            let events = mapper.map(&record)?;
            let multiple = events.len() > 1;
            let line_hash = fnv64_hex(fnv64(raw_line));

            for (index, mut event) in events.into_iter().enumerate() {
                let key = match event.dedupe_key.take() {
                    Some(key) => key,
                    None => default_dedupe_key(
                        &source_key,
                        line_no,
                        &line_hash,
                        multiple.then_some(index),
                    ),
                };
                event.dedupe_key = Some(key);
                let staged = match stage.as_mut() {
                    Some(staged) => staged,
                    None => stage.insert(StagedEvents::create()?),
                };
                staged.push(&event)?;
            }
        }

        let (events_appended, events_skipped, bytes_after) = self.with_transaction(|tx| {
            let current: Option<(i64, i64, String)> = tx
                .query_row(
                    "SELECT offset, line_no, prefix_fnv64 FROM ingest_cursors WHERE source_key = ?1",
                    params![source_key.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            if current != existing {
                return Err(Error::Conflict(
                    "ingest cursor changed while records were being mapped".to_owned(),
                ));
            }

            let bytes_after = reader.get_ref().metadata()?.len();

            let mut events_appended = 0usize;
            let mut events_skipped = events_skipped;
            if let Some(staged) = &stage {
                for line in staged.reader()?.lines() {
                    let line = line?;
                    let event = decode_staged_event(&line).map_err(|err| {
                        Error::InvalidInput(format!("staged ingest event could not be decoded: {err}"))
                    })?;
                    let key = event.dedupe_key.clone().unwrap_or_default();
                    let exists: i64 = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM events WHERE dedupe_key = ?1)",
                        params![key.as_str()],
                        |row| row.get(0),
                    )?;
                    if exists != 0 {
                        events_skipped += 1;
                    } else {
                        append_event(tx, event)?;
                        events_appended += 1;
                    }
                }
            }

            tx.execute(
                "INSERT INTO ingest_cursors (source_key, path, offset, line_no, prefix_fnv64)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(source_key) DO UPDATE SET
                     path = excluded.path,
                     offset = excluded.offset,
                     line_no = excluded.line_no,
                     prefix_fnv64 = excluded.prefix_fnv64",
                params![
                    source_key.as_str(),
                    cursor_path.as_str(),
                    offset as i64,
                    line_no as i64,
                    fnv64_hex(hash_state),
                ],
            )?;

            Ok((events_appended, events_skipped, bytes_after))
        })?;

        Ok(IngestReport {
            source_key,
            records_read,
            events_appended,
            events_skipped,
            bytes_before,
            bytes_after,
        })
    }
}

#[cfg(all(test, feature = "sqlite", unix))]
mod tests {
    use super::StagedEvents;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn staging_file_is_owner_only() {
        let staged = StagedEvents::create().unwrap();
        let mode = std::fs::metadata(&staged.path).unwrap().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "staging file must not be readable by other local users"
        );
    }
}
