//! SQLite reference backend: one database file with FTS5, views and citations.

mod search;
mod sql;
mod views;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, Transaction, params};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::model::{
    Config, Event, EventId, EventKind, NewEvent, ProjectId, ReadRequest, ReadTarget, ReadWindow,
    Role, SessionKey,
};
use crate::traits::{EventLog, HasConfig};

pub use sql::read_only_sql_help;

pub(crate) const EVENT_COLUMNS: &str =
    "id, session_id, project_id, seq, ts_ms, kind, role, title, text, payload";

/// Convert a sequence number to SQLite's signed integer domain, clamping
/// values above `i64::MAX` to the storage maximum.
pub(crate) fn stored_seq(seq: u64) -> i64 {
    seq.min(i64::MAX as u64) as i64
}

/// Convert an inclusive sequence range to SQLite's signed domain.
///
/// Returns `None` when the lower bound is above every representable stored
/// sequence (so the range necessarily matches nothing).
pub(crate) fn seq_range_bounds(from_seq: u64, to_seq: u64) -> Option<(i64, i64)> {
    if from_seq > i64::MAX as u64 {
        return None;
    }
    Some((from_seq as i64, stored_seq(to_seq)))
}

/// Identity of the database file a handle is bound to.
///
/// On Unix the device and inode numbers identify the file instance and stay
/// stable while the file is written to. On other platforms a stable
/// platform-specific identifier (the Windows volume serial number and file
/// index) is used instead. When no stable identifier can be read the check
/// fails instead of falling back to file length and modification time,
/// which WAL checkpoints change during normal database operation and would
/// therefore report a replacement for an unchanged database.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileIdentity {
    #[cfg(unix)]
    Unix { dev: u64, ino: u64 },
    #[cfg(not(unix))]
    Windows { volume: u32, index: u64 },
}

fn file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path)?;
        Ok(FileIdentity::Unix {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        windows_file_identity(path)
    }
}

/// Read the stable file identity of `path` from a freshly opened handle, so
/// concurrent writes and checkpoints on the file cannot change it.
#[cfg(not(unix))]
fn windows_file_identity(path: &Path) -> std::io::Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;

    let file = std::fs::File::open(path)?;
    file_identity_from_handle(file.as_raw_handle() as _)
}

/// Read the stable file identity of an already open file handle.
#[cfg(not(unix))]
fn file_identity_from_handle(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> std::io::Result<FileIdentity> {
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(FileIdentity::Windows {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}

/// Identity of the file a SQLite connection actually has open, read from the
/// handle SQLite opened for its main database file.
///
/// The pathname can change between the pre-open check and this read, so only
/// the opened handle establishes which file instance the connection reads.
#[cfg(not(unix))]
fn connection_file_identity(conn: &Connection) -> std::io::Result<FileIdentity> {
    let mut handle: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
    let rc = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_WIN32_GET_HANDLE,
            &mut handle as *mut _ as *mut std::ffi::c_void,
        )
    };
    if rc != rusqlite::ffi::SQLITE_OK || handle.is_null() {
        return Err(std::io::Error::other(format!(
            "SQLITE_FCNTL_WIN32_GET_HANDLE failed with code {rc}"
        )));
    }
    file_identity_from_handle(handle)
}

/// Identity of the file a SQLite connection actually has open, read from the
/// file descriptor SQLite opened for its main database file.
///
/// The pathname can change between the pre-open check and this read, so only
/// the opened descriptor establishes which file instance the connection
/// reads.
#[cfg(unix)]
fn connection_file_identity(conn: &Connection) -> std::io::Result<FileIdentity> {
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::MetadataExt;

    // SQLITE_FCNTL_FILE_POINTER yields the sqlite3_file for the main
    // database file. Connections are opened through `open_with_pinned_vfs`,
    // which selects the bundled `unix` VFS explicitly, so that object uses
    // the `unixFile` layout: the io-methods pointer, the creating VFS
    // pointer and the inode pointer come first, and the file descriptor
    // (`int h`) sits at three pointer widths; none of the fields before it
    // are compile-time conditional.
    let mut file: *mut rusqlite::ffi::sqlite3_file = std::ptr::null_mut();
    let rc = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_FILE_POINTER,
            &mut file as *mut _ as *mut std::ffi::c_void,
        )
    };
    if rc != rusqlite::ffi::SQLITE_OK || file.is_null() {
        return Err(std::io::Error::other(format!(
            "SQLITE_FCNTL_FILE_POINTER failed with code {rc}"
        )));
    }
    let fd = unsafe {
        std::ptr::read_unaligned(
            (file as *const u8).add(3 * std::mem::size_of::<*const ()>()) as *const std::ffi::c_int,
        )
    };
    // Take ownership only to read metadata; never close SQLite's descriptor.
    let handle = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
    let meta = handle.metadata()?;
    Ok(FileIdentity::Unix {
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

pub(crate) struct Inner {
    conn: Mutex<Connection>,
    config: Config,
    path: PathBuf,
    read_path: Option<PathBuf>,
    file_identity: Option<FileIdentity>,
}

/// Cloneable handle to a SQLite event log, view store and (optional) guarded
/// read-only SQL endpoint.
///
/// All clones share one connection protected by a mutex.
#[derive(Clone)]
pub struct SqliteEventLog {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SqliteEventLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteEventLog")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

impl SqliteEventLog {
    /// Open (creating if needed) the database at `path` and apply migrations.
    ///
    /// Parent directories are created automatically unless `path` is
    /// `":memory:"`. The connection uses WAL journalling, foreign keys and
    /// the configured busy timeout.
    pub fn open(path: impl AsRef<Path>, config: Config) -> Result<Self> {
        let path = path.as_ref();
        let is_memory = path == Path::new(":memory:") || path.as_os_str().is_empty();
        if !is_memory
            && let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = open_connection(path, &config)?;
        let (read_path, file_identity) = if is_memory {
            (None, None)
        } else {
            let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            // Identity of the file the writer connection opened, not of the
            // pathname: a replacement renamed into place between
            // `open_connection` and this read must not become the expected
            // identity the later pathname and opened-file checks trust.
            let identity = connection_file_identity(&conn)?;
            (Some(resolved), Some(identity))
        };
        Ok(Self {
            inner: Arc::new(Inner {
                conn: Mutex::new(conn),
                config,
                path: path.to_path_buf(),
                read_path,
                file_identity,
            }),
        })
    }

    /// Open an in-memory database. Guarded read-only SQL is unavailable.
    pub fn open_in_memory(config: Config) -> Result<Self> {
        Self::open(":memory:", config)
    }

    /// Backend configuration.
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// Database path.
    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// True when this handle points at an in-memory database.
    pub(crate) fn is_memory(&self) -> bool {
        self.inner.path == Path::new(":memory:") || self.inner.path.as_os_str().is_empty()
    }

    /// Absolute path and identity-verified file for a guarded read-only query.
    ///
    /// Refuses to return a path when the file at the bound location has been
    /// replaced since this handle was opened.
    pub(crate) fn verified_read_only_path(&self) -> Result<PathBuf> {
        let Some(path) = self.inner.read_path.as_ref() else {
            return Err(Error::Unsupported(
                "guarded read-only SQL is not available for in-memory databases".to_owned(),
            ));
        };
        if let Some(expected) = &self.inner.file_identity {
            let identity = file_identity(path).map_err(|err| {
                Error::QueryRejected(format!(
                    "cannot verify guarded SQL database file {}: {err}",
                    path.display()
                ))
            })?;
            if &identity != expected {
                return Err(Error::QueryRejected(format!(
                    "database file {} is no longer the store bound to this handle",
                    path.display()
                )));
            }
        }
        Ok(path.clone())
    }

    /// Verify that an already-opened guarded read connection reads the same
    /// underlying file instance as this handle.
    ///
    /// [`verified_read_only_path`](Self::verified_read_only_path) checks the
    /// pathname before the connection exists; this second check binds
    /// validation to the file the connection actually opened. It forces the
    /// main database file open, re-checks the pathname identity and then
    /// compares the identity of the file the connection has open (its
    /// descriptor or handle) with the identity captured when this store was
    /// opened. Together the checks reject a replacement that happened before
    /// the open, one that happens afterwards, and one that is swapped back
    /// into place around the pathname check: renaming the path cannot change
    /// the identity of the file already open under the connection.
    pub(crate) fn verify_opened_read_connection(&self, conn: &Connection) -> Result<()> {
        let Some(path) = self.inner.read_path.as_ref() else {
            return Err(Error::Unsupported(
                "guarded read-only SQL is not available for in-memory databases".to_owned(),
            ));
        };
        // Reading the schema forces the main database file open so the
        // identity checks below inspect the file this connection reads. A
        // replacement that is not a SQLite database fails here.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_row| Ok(()))
            .map_err(|err| {
                Error::QueryRejected(format!(
                    "guarded SQL did not open the store bound to this handle {}: {err}",
                    path.display()
                ))
            })?;
        let Some(expected) = &self.inner.file_identity else {
            return Ok(());
        };
        let identity = file_identity(path).map_err(|err| {
            Error::QueryRejected(format!(
                "cannot verify guarded SQL database file {}: {err}",
                path.display()
            ))
        })?;
        if &identity != expected {
            return Err(Error::QueryRejected(format!(
                "database file {} is no longer the store bound to this handle",
                path.display()
            )));
        }
        #[cfg(unix)]
        {
            let opened = connection_file_identity(conn).map_err(|err| {
                Error::QueryRejected(format!(
                    "cannot verify the file opened by the guarded connection {}: {err}",
                    path.display()
                ))
            })?;
            if &opened != expected {
                return Err(Error::QueryRejected(format!(
                    "database file {} changed after the guarded connection was opened",
                    path.display()
                )));
            }
        }
        // The bundled Windows VFS does not implement SQLITE_FCNTL_HAS_MOVED
        // (it returns SQLITE_NOTFOUND, which would reject every query), so
        // compare the identity of the handle SQLite opened instead.
        #[cfg(not(unix))]
        {
            let opened = connection_file_identity(conn).map_err(|err| {
                Error::QueryRejected(format!(
                    "cannot verify the file opened by the guarded connection {}: {err}",
                    path.display()
                ))
            })?;
            if &opened != expected {
                return Err(Error::QueryRejected(format!(
                    "database file {} changed after the guarded connection was opened",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    /// Lock the single shared connection.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.inner
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Run `f` inside a transaction, committing on success and rolling back
    /// on error.
    pub(crate) fn with_transaction<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// Highest applied schema migration version.
    pub fn schema_version(&self) -> Result<i64> {
        let conn = self.lock();
        let version = conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |row| row.get(0),
        )?;
        Ok(version)
    }
}

impl HasConfig for SqliteEventLog {
    fn config(&self) -> &Config {
        &self.inner.config
    }
}

/// Open a connection to `path` with `flags`.
///
/// On Unix file databases select the bundled `unix` VFS explicitly:
/// [`connection_file_identity`] reads the file descriptor from the
/// `sqlite3_file` object at the bundled `unixFile` layout, and pinning the
/// VFS keeps that layout valid even when a host process replaces the
/// process-default VFS. In-memory databases never read a descriptor and
/// keep the default VFS.
fn open_with_pinned_vfs(path: &Path, flags: OpenFlags) -> Result<Connection> {
    #[cfg(unix)]
    {
        if path == Path::new(":memory:") || path.as_os_str().is_empty() {
            Ok(Connection::open_with_flags(path, flags)?)
        } else {
            Ok(Connection::open_with_flags_and_vfs(path, flags, "unix")?)
        }
    }
    #[cfg(not(unix))]
    {
        Ok(Connection::open_with_flags(path, flags)?)
    }
}

// The `open` implementation above is written with a helper so that the
// connection is moved into `Inner` after migrations.
fn open_connection(path: &Path, config: &Config) -> Result<Connection> {
    let mut conn = open_with_pinned_vfs(path, OpenFlags::default())?;
    conn.busy_timeout(Duration::from_millis(config.busy_timeout_ms))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
    migrate(&mut conn)?;
    Ok(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
            version INTEGER PRIMARY KEY
        );",
    )?;
    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get(0),
    )?;
    for &(version, sql) in MIGRATIONS {
        if version <= current {
            continue;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            [version],
        )?;
        tx.commit()?;
    }
    Ok(())
}

const MIGRATIONS: &[(i64, &str)] = &[(1, SCHEMA_V1)];

const SCHEMA_V1: &str = r#"
CREATE TABLE events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    project_id TEXT,
    seq INTEGER NOT NULL,
    ts_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    role TEXT,
    title TEXT,
    text TEXT NOT NULL,
    payload TEXT NOT NULL,
    dedupe_key TEXT,
    UNIQUE(session_id, seq)
);
CREATE UNIQUE INDEX events_dedupe_key ON events(dedupe_key) WHERE dedupe_key IS NOT NULL;
CREATE INDEX idx_events_project_ts ON events(project_id, ts_ms);
CREATE INDEX idx_events_kind ON events(kind);
CREATE INDEX idx_events_ts ON events(ts_ms);

CREATE VIRTUAL TABLE events_fts USING fts5(
    title,
    text,
    content='events',
    content_rowid='id',
    tokenize='unicode61'
);
CREATE TRIGGER events_ai AFTER INSERT ON events BEGIN
    INSERT INTO events_fts(rowid, title, text) VALUES (new.id, new.title, new.text);
END;
CREATE TRIGGER events_ad AFTER DELETE ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, title, text) VALUES ('delete', old.id, old.title, old.text);
END;
CREATE TRIGGER events_au AFTER UPDATE ON events BEGIN
    INSERT INTO events_fts(events_fts, rowid, title, text) VALUES ('delete', old.id, old.title, old.text);
    INSERT INTO events_fts(rowid, title, text) VALUES (new.id, new.title, new.text);
END;

CREATE TABLE views (
    id TEXT PRIMARY KEY,
    scope TEXT NOT NULL CHECK(scope IN ('user', 'project', 'session')),
    project_id TEXT,
    session_id TEXT,
    kind TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    tags TEXT NOT NULL DEFAULT '[]',
    source TEXT NOT NULL,
    version INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    stale_since INTEGER,
    stale_reason TEXT,
    expires_at INTEGER
);
CREATE INDEX idx_views_scope_project ON views(scope, project_id);
CREATE INDEX idx_views_kind ON views(kind);

CREATE VIRTUAL TABLE view_fts USING fts5(
    title,
    body,
    tags,
    content='views',
    content_rowid='rowid',
    tokenize='unicode61'
);
CREATE TRIGGER views_ai AFTER INSERT ON views BEGIN
    INSERT INTO view_fts(rowid, title, body, tags) VALUES (new.rowid, new.title, new.body, new.tags);
END;
CREATE TRIGGER views_ad AFTER DELETE ON views BEGIN
    INSERT INTO view_fts(view_fts, rowid, title, body, tags) VALUES ('delete', old.rowid, old.title, old.body, old.tags);
END;
CREATE TRIGGER views_au AFTER UPDATE ON views BEGIN
    INSERT INTO view_fts(view_fts, rowid, title, body, tags) VALUES ('delete', old.rowid, old.title, old.body, old.tags);
    INSERT INTO view_fts(rowid, title, body, tags) VALUES (new.rowid, new.title, new.body, new.tags);
END;

CREATE TABLE citations (
    view_id TEXT NOT NULL REFERENCES views(id) ON DELETE CASCADE,
    idx INTEGER NOT NULL,
    event_id INTEGER REFERENCES events(id) ON DELETE CASCADE,
    session_id TEXT,
    from_seq INTEGER,
    to_seq INTEGER,
    span_start INTEGER,
    span_end INTEGER,
    PRIMARY KEY(view_id, idx)
);
CREATE INDEX idx_citations_event ON citations(event_id);
CREATE INDEX idx_citations_session ON citations(session_id, from_seq);

CREATE TABLE ingest_cursors (
    source_key TEXT PRIMARY KEY,
    path TEXT NOT NULL,
    offset INTEGER NOT NULL,
    line_no INTEGER NOT NULL,
    prefix_fnv64 TEXT NOT NULL
);

CREATE VIEW v_events AS
SELECT id, session_id, project_id, seq, ts_ms, kind, role, title, text, payload, dedupe_key
FROM events;

CREATE VIEW v_sessions AS
SELECT
    session_id,
    MIN(project_id) AS project_id,
    MIN(ts_ms) AS first_ts_ms,
    MAX(ts_ms) AS last_ts_ms,
    COUNT(*) AS event_count,
    MIN(seq) AS min_seq,
    MAX(seq) AS max_seq
FROM events
GROUP BY session_id;

CREATE VIEW v_views AS
SELECT id, scope, project_id, session_id, kind, title, body, tags, source, version,
       created_at_ms, updated_at_ms, stale_since, stale_reason, expires_at
FROM views;

CREATE VIEW v_citations AS
SELECT view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end
FROM citations;
"#;

/// Map a row selected with [`EVENT_COLUMNS`] to an [`Event`].
pub(crate) fn event_from_row(row: &Row<'_>) -> rusqlite::Result<Event> {
    let role: Option<String> = row.get(6)?;
    let role = match role {
        Some(value) => Some(value.parse::<Role>().map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e))
        })?),
        None => None,
    };
    let payload_text: String = row.get(9)?;
    let payload: Value = serde_json::from_str(&payload_text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(Event {
        id: EventId(row.get(0)?),
        session_id: SessionKey(row.get(1)?),
        project_id: row.get::<_, Option<String>>(2)?.map(ProjectId),
        seq: row.get::<_, i64>(3)? as u64,
        ts_ms: row.get(4)?,
        kind: EventKind::from(row.get::<_, String>(5)?),
        role,
        title: row.get(7)?,
        text: row.get(8)?,
        payload,
    })
}

impl EventLog for SqliteEventLog {
    fn append(&self, event: NewEvent) -> Result<Event> {
        self.with_transaction(|tx| append_event(tx, event))
    }

    fn read_window(&self, request: &ReadRequest) -> Result<ReadWindow> {
        read_window_impl(self, request)
    }

    fn get_event(&self, id: EventId) -> Result<Option<Event>> {
        let conn = self.lock();
        let sql = format!("SELECT {EVENT_COLUMNS} FROM events WHERE id = ?1");
        let event = conn
            .query_row(&sql, params![id.0], event_from_row)
            .optional()?;
        Ok(event)
    }
}

/// Append an event using an existing connection or transaction.
pub(crate) fn append_event(conn: &Connection, event: NewEvent) -> Result<Event> {
    if event.session_id.0.is_empty() {
        return Err(Error::InvalidInput(
            "session_id must not be empty".to_owned(),
        ));
    }

    if let Some(key) = event.dedupe_key.as_deref() {
        let sql = format!("SELECT {EVENT_COLUMNS} FROM events WHERE dedupe_key = ?1");
        let existing = conn
            .query_row(&sql, params![key], event_from_row)
            .optional()?;
        if let Some(existing) = existing {
            return Ok(existing);
        }
    }

    let max_seq: Option<i64> = conn.query_row(
        "SELECT MAX(seq) FROM events WHERE session_id = ?1",
        params![event.session_id.0],
        |row| row.get(0),
    )?;
    let max_seq = max_seq.map(|value| value as u64);

    let seq = match event.seq {
        Some(seq) => {
            if seq > i64::MAX as u64 {
                return Err(Error::InvalidInput(format!(
                    "seq {seq} exceeds SQLite's signed 64-bit integer range"
                )));
            }
            if let Some(max) = max_seq
                && seq <= max
            {
                return Err(Error::Conflict(format!(
                    "session {} already has seq through {max}; cannot append seq {seq}",
                    event.session_id
                )));
            }
            seq
        }
        None => match max_seq {
            Some(max) if max >= i64::MAX as u64 => {
                return Err(Error::Conflict(format!(
                    "session {} has reached the maximum sequence {max}",
                    event.session_id
                )));
            }
            Some(max) => max + 1,
            None => 1,
        },
    };

    let payload = serde_json::to_string(&event.payload)?;
    let role = event.role.as_ref().map(Role::as_str);
    conn.execute(
        "INSERT INTO events
            (session_id, project_id, seq, ts_ms, kind, role, title, text, payload, dedupe_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            event.session_id.0,
            event.project_id.as_ref().map(|p| p.0.as_str()),
            seq as i64,
            event.ts_ms,
            event.kind.as_str(),
            role,
            event.title,
            event.text,
            payload,
            event.dedupe_key,
        ],
    )?;
    let id = conn.last_insert_rowid();
    Ok(Event {
        id: EventId(id),
        session_id: event.session_id,
        project_id: event.project_id,
        seq,
        ts_ms: event.ts_ms,
        kind: event.kind,
        role: event.role,
        title: event.title,
        text: event.text,
        payload: event.payload,
    })
}

fn read_window_impl(log: &SqliteEventLog, request: &ReadRequest) -> Result<ReadWindow> {
    let config = &log.inner.config;
    let max_events = request
        .max_events
        .unwrap_or(config.read_max_events)
        .min(config.read_max_events);
    let max_bytes = request
        .max_bytes
        .unwrap_or(config.read_max_bytes)
        .min(config.read_max_bytes);
    if max_events == 0 {
        return Err(Error::InvalidInput(
            "max_events must be greater than zero".to_owned(),
        ));
    }
    if max_bytes == 0 {
        return Err(Error::InvalidInput(
            "max_bytes must be greater than zero".to_owned(),
        ));
    }

    let conn = log.lock();
    let (events, extra) = match &request.target {
        ReadTarget::Event(id) => {
            let sql = format!("SELECT {EVENT_COLUMNS} FROM events WHERE id = ?1");
            let event = conn
                .query_row(&sql, params![id.0], event_from_row)
                .optional()?
                .ok_or_else(|| Error::NotFound(format!("event {id}")))?;
            (vec![event], false)
        }
        ReadTarget::Around {
            event_id,
            before,
            after,
        } => {
            let anchor_sql = format!("SELECT {EVENT_COLUMNS} FROM events WHERE id = ?1");
            let anchor = conn
                .query_row(&anchor_sql, params![event_id.0], event_from_row)
                .optional()?
                .ok_or_else(|| Error::NotFound(format!("event {event_id}")))?;

            let before_limit = (*before).min(max_events);
            let mut extra = false;
            let before_sql = format!(
                "SELECT {EVENT_COLUMNS} FROM events
                 WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3"
            );
            let mut before_events: Vec<Event> = conn
                .prepare(&before_sql)?
                .query_map(
                    params![
                        anchor.session_id.0,
                        anchor.seq as i64,
                        fetch_limit(before_limit)
                    ],
                    event_from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if before_events.len() > before_limit {
                extra = true;
                before_events.truncate(before_limit);
            }
            before_events.reverse();

            let after_limit = (*after).min(max_events);
            let after_sql = format!(
                "SELECT {EVENT_COLUMNS} FROM events
                 WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3"
            );
            let mut after_events: Vec<Event> = conn
                .prepare(&after_sql)?
                .query_map(
                    params![
                        anchor.session_id.0,
                        anchor.seq as i64,
                        fetch_limit(after_limit)
                    ],
                    event_from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if after_events.len() > after_limit {
                extra = true;
                after_events.truncate(after_limit);
            }

            let mut all = before_events;
            all.push(anchor);
            all.extend(after_events);
            (all, extra)
        }
        ReadTarget::Range {
            session_id,
            from_seq,
            to_seq,
        } => {
            if from_seq > to_seq {
                return Err(Error::InvalidInput(format!(
                    "range start {from_seq} is after end {to_seq}"
                )));
            }
            ensure_session(&conn, session_id)?;
            let mut events: Vec<Event> = match seq_range_bounds(*from_seq, *to_seq) {
                Some((from_seq, to_seq)) => {
                    let sql = format!(
                        "SELECT {EVENT_COLUMNS} FROM events
                         WHERE session_id = ?1 AND seq >= ?2 AND seq <= ?3
                         ORDER BY seq ASC LIMIT ?4"
                    );
                    conn.prepare(&sql)?
                        .query_map(
                            params![session_id.0, from_seq, to_seq, fetch_limit(max_events)],
                            event_from_row,
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                }
                None => Vec::new(),
            };
            let mut extra = false;
            if events.len() > max_events {
                extra = true;
                events.truncate(max_events);
            }
            (events, extra)
        }
        ReadTarget::Recent { session_id, limit } => {
            ensure_session(&conn, session_id)?;
            let limit = (*limit).min(max_events);
            let sql = format!(
                "SELECT {EVENT_COLUMNS} FROM events
                 WHERE session_id = ?1 ORDER BY seq DESC LIMIT ?2"
            );
            let mut events: Vec<Event> = conn
                .prepare(&sql)?
                .query_map(params![session_id.0, fetch_limit(limit)], event_from_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut extra = false;
            if events.len() > limit {
                extra = true;
                events.truncate(limit);
            }
            events.reverse();
            (events, extra)
        }
    };

    apply_read_caps(events, extra, max_events, max_bytes)
}

/// SQL LIMIT sentinel for fetching `limit` rows plus one look-ahead row,
/// clamped to SQLite's signed integer range.
fn fetch_limit(limit: usize) -> i64 {
    i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX)
}

fn ensure_session(conn: &Connection, session_id: &SessionKey) -> Result<()> {
    let exists: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE session_id = ?1)",
        params![session_id.0],
        |row| row.get(0),
    )?;
    if exists == 0 {
        Err(Error::NotFound(format!("session {session_id}")))
    } else {
        Ok(())
    }
}

fn apply_read_caps(
    events: Vec<Event>,
    mut has_more: bool,
    max_events: usize,
    max_bytes: usize,
) -> Result<ReadWindow> {
    let total = events.len();
    let mut out = Vec::new();
    let mut used = 0usize;
    for mut event in events {
        if out.len() >= max_events {
            has_more = true;
            break;
        }
        let size = event_bytes(&event);
        if used + size <= max_bytes {
            used += size;
            out.push(event);
        } else if out.is_empty() {
            let metadata = event_bytes_without_text(&event);
            if metadata > max_bytes {
                return Err(Error::InvalidInput(format!(
                    "event {} non-text fields ({metadata} bytes) exceed max_bytes ({max_bytes})",
                    event.id
                )));
            }
            let text_budget = max_bytes - metadata;
            event.text = truncate_utf8(&event.text, text_budget);
            out.push(event);
            has_more = true;
            break;
        } else {
            has_more = true;
            break;
        }
    }
    if out.len() < total {
        has_more = true;
    }
    Ok(ReadWindow {
        events: out,
        has_more,
    })
}

/// Byte size charged against read-window budgets: title + text + payload JSON.
pub(crate) fn event_bytes(event: &Event) -> usize {
    let title = event.title.as_deref().map_or(0, str::len);
    title + event.text.len() + payload_bytes(&event.payload)
}

fn event_bytes_without_text(event: &Event) -> usize {
    let title = event.title.as_deref().map_or(0, str::len);
    title + payload_bytes(&event.payload)
}

fn payload_bytes(payload: &Value) -> usize {
    if payload.is_null() {
        0
    } else {
        serde_json::to_string(payload).map_or(0, |value| value.len())
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

// Sibling modules add inherent methods and trait impls for `SqliteEventLog`.

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn log() -> (TempDir, SqliteEventLog) {
        let dir = TempDir::new().unwrap();
        let log = SqliteEventLog::open(dir.path().join("memory.db"), Config::default()).unwrap();
        (dir, log)
    }

    #[test]
    fn schema_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested/dir/memory.db");
        let log = SqliteEventLog::open(&path, Config::default()).unwrap();
        assert_eq!(log.schema_version().unwrap(), 1);
        drop(log);
        let log = SqliteEventLog::open(&path, Config::default()).unwrap();
        assert_eq!(log.schema_version().unwrap(), 1);
        let mode: String = log
            .lock()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
    }

    #[test]
    fn append_assigns_sequence_and_preserves_payload() {
        let (_dir, log) = log();
        let payload = serde_json::json!({
            "nested": {"a": [1, 2, 3], "flag": true},
            "unicode": "héllo",
        });
        let first = log
            .append(
                NewEvent::new()
                    .session_id("s1")
                    .project_id("p1")
                    .ts_ms(100)
                    .title("Hello")
                    .text("world")
                    .payload(payload.clone()),
            )
            .unwrap();
        assert_eq!(first.seq, 1);
        let second = log
            .append(NewEvent::new().session_id("s1").ts_ms(200).text("next"))
            .unwrap();
        assert_eq!(second.seq, 2);
        assert_eq!(first.payload, payload);
        let fetched = log.get_event(first.id).unwrap().unwrap();
        assert_eq!(fetched, first);
    }

    #[test]
    fn dedupe_key_is_idempotent_and_conflicts_are_rejected() {
        let (_dir, log) = log();
        let first = log
            .append(NewEvent::new().session_id("s1").text("a").dedupe_key("k1"))
            .unwrap();
        let again = log
            .append(
                NewEvent::new()
                    .session_id("s1")
                    .text("different")
                    .dedupe_key("k1"),
            )
            .unwrap();
        assert_eq!(again, first);

        let err = log
            .append(NewEvent::new().session_id("s1").seq(1).text("b"))
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)));

        let err = log
            .append(NewEvent::new().session_id("s1").seq(0).text("b"))
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)));
    }

    #[test]
    fn read_targets_and_caps() {
        let (_dir, log) = log();
        for i in 1..=5 {
            log.append(
                NewEvent::new()
                    .session_id("s1")
                    .ts_ms(i * 100)
                    .text(format!("event {i}")),
            )
            .unwrap();
        }

        let single = log
            .read_window(&ReadRequest::new(ReadTarget::Event(EventId(3))))
            .unwrap();
        assert_eq!(single.events.len(), 1);
        assert_eq!(single.events[0].seq, 3);
        assert!(!single.has_more);

        let around = log
            .read_window(&ReadRequest::new(ReadTarget::Around {
                event_id: EventId(3),
                before: 1,
                after: 2,
            }))
            .unwrap();
        let seqs: Vec<u64> = around.events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![2, 3, 4, 5]);

        let range = log
            .read_window(&ReadRequest::new(ReadTarget::Range {
                session_id: "s1".into(),
                from_seq: 2,
                to_seq: 4,
            }))
            .unwrap();
        let seqs: Vec<u64> = range.events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![2, 3, 4]);

        let recent = log
            .read_window(&ReadRequest::new(ReadTarget::Recent {
                session_id: "s1".into(),
                limit: 2,
            }))
            .unwrap();
        let seqs: Vec<u64> = recent.events.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![4, 5]);

        let capped = log
            .read_window(
                &ReadRequest::new(ReadTarget::Range {
                    session_id: "s1".into(),
                    from_seq: 1,
                    to_seq: 5,
                })
                .max_events(2),
            )
            .unwrap();
        assert_eq!(capped.events.len(), 2);
        assert!(capped.has_more);

        let missing = log
            .read_window(&ReadRequest::new(ReadTarget::Recent {
                session_id: "nope".into(),
                limit: 1,
            }))
            .unwrap_err();
        assert!(matches!(missing, Error::NotFound(_)));

        let missing_event = log
            .read_window(&ReadRequest::new(ReadTarget::Event(EventId(999))))
            .unwrap_err();
        assert!(matches!(missing_event, Error::NotFound(_)));
    }

    #[test]
    fn out_of_range_sequences_are_rejected() {
        let (_dir, log) = log();
        let err = log
            .append(
                NewEvent::new()
                    .session_id("s1")
                    .seq(i64::MAX as u64 + 1)
                    .text("too large"),
            )
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert!(log.get_event(EventId(1)).unwrap().is_none());

        log.append(
            NewEvent::new()
                .session_id("s1")
                .seq(i64::MAX as u64)
                .text("max"),
        )
        .unwrap();
        let err = log
            .append(NewEvent::new().session_id("s1").text("overflow"))
            .unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err:?}");
    }

    #[test]
    fn range_bounds_beyond_signed_maximum_are_clamped_or_empty() {
        let (_dir, log) = log();
        log.append(
            NewEvent::new()
                .session_id("s1")
                .ts_ms(100)
                .text("event one"),
        )
        .unwrap();

        let window = log
            .read_window(&ReadRequest::new(ReadTarget::Range {
                session_id: "s1".into(),
                from_seq: 0,
                to_seq: u64::MAX,
            }))
            .unwrap();
        assert_eq!(window.events.len(), 1);
        assert_eq!(window.events[0].seq, 1);

        let empty = log
            .read_window(&ReadRequest::new(ReadTarget::Range {
                session_id: "s1".into(),
                from_seq: u64::MAX,
                to_seq: u64::MAX,
            }))
            .unwrap();
        assert!(empty.events.is_empty());
        assert!(!empty.has_more);
    }

    #[test]
    fn maximal_read_event_limit_does_not_overflow() {
        let dir = TempDir::new().unwrap();
        let log = SqliteEventLog::open(
            dir.path().join("memory.db"),
            Config {
                read_max_events: usize::MAX,
                ..Config::default()
            },
        )
        .unwrap();
        let event = log
            .append(NewEvent::new().session_id("s1").text("only event"))
            .unwrap();

        let range = log
            .read_window(&ReadRequest::new(ReadTarget::Range {
                session_id: "s1".into(),
                from_seq: 1,
                to_seq: 1,
            }))
            .unwrap();
        assert_eq!(range.events.len(), 1);
        assert!(!range.has_more);

        let around = log
            .read_window(&ReadRequest::new(ReadTarget::Around {
                event_id: event.id,
                before: usize::MAX,
                after: usize::MAX,
            }))
            .unwrap();
        assert_eq!(around.events.len(), 1);
        assert!(!around.has_more);

        let recent = log
            .read_window(&ReadRequest::new(ReadTarget::Recent {
                session_id: "s1".into(),
                limit: usize::MAX,
            }))
            .unwrap();
        assert_eq!(recent.events.len(), 1);
        assert!(!recent.has_more);
    }

    #[test]
    fn byte_cap_rejects_metadata_that_does_not_fit() {
        let (_dir, log) = log();
        log.append(
            NewEvent::new()
                .session_id("s1")
                .title("t".repeat(100))
                .text("body"),
        )
        .unwrap();
        let err = log
            .read_window(
                &ReadRequest::new(ReadTarget::Recent {
                    session_id: "s1".into(),
                    limit: 5,
                })
                .max_bytes(10),
            )
            .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    }

    #[test]
    fn byte_cap_truncates_first_event() {
        let (_dir, log) = log();
        log.append(
            NewEvent::new()
                .session_id("s1")
                .text("abcdefghijklmnopqrstuvwxyz"),
        )
        .unwrap();
        let window = log
            .read_window(
                &ReadRequest::new(ReadTarget::Recent {
                    session_id: "s1".into(),
                    limit: 5,
                })
                .max_bytes(10),
            )
            .unwrap();
        assert_eq!(window.events.len(), 1);
        assert_eq!(window.events[0].text, "abcdefghij");
        assert!(window.has_more);
    }

    // The bundled Windows VFS opens database files without
    // FILE_SHARE_DELETE, so Windows rejects renaming a database while a
    // connection holds it open; the replacement tests below are Unix-only,
    // matching the gated test in tests/sql.rs.
    #[cfg(unix)]
    fn open_read_connection(path: &Path) -> Connection {
        let conn = open_with_pinned_vfs(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        conn.execute_batch("PRAGMA query_only=ON;").unwrap();
        conn
    }

    #[cfg(unix)]
    fn create_replacement_database(path: &Path) {
        let replacement = Connection::open(path).unwrap();
        replacement
            .execute_batch("CREATE TABLE secret(x); INSERT INTO secret VALUES (42);")
            .unwrap();
        drop(replacement);
    }

    #[cfg(unix)]
    #[test]
    fn opened_read_connection_rejects_a_replaced_database_file() {
        let (dir, log) = log();
        let path = log.verified_read_only_path().unwrap();
        let conn = open_read_connection(&path);
        log.verify_opened_read_connection(&conn).unwrap();

        // Swap a different database into the bound path while the read
        // connection still holds the original file.
        let original = dir.path().join("original.db");
        let replacement = dir.path().join("replacement.db");
        create_replacement_database(&replacement);
        std::fs::rename(&path, &original).unwrap();
        std::fs::rename(&replacement, &path).unwrap();

        let err = log.verify_opened_read_connection(&conn).unwrap_err();
        assert!(matches!(err, Error::QueryRejected(_)), "{err:?}");
        assert!(
            err.to_string().contains("no longer the store bound"),
            "expected the pathname identity check to reject: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn opened_read_connection_rejects_a_restored_path_after_open() {
        let (dir, log) = log();
        let path = log.verified_read_only_path().unwrap();
        let original = dir.path().join("original.db");
        let replacement = dir.path().join("replacement.db");
        create_replacement_database(&replacement);

        // Replace the bound path, open the read connection on the
        // replacement, then swap the original file back before
        // verification: the pathname identity check passes again, so any
        // check that trusts the pathname - or that asks a later instant
        // whether the opened file still matches the pathname - can be
        // satisfied by moving files between the two reads. Only the
        // identity of the file the connection already has open rejects
        // this regardless of when the path is inspected.
        std::fs::rename(&path, &original).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let conn = open_read_connection(&path);
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_row| Ok(()))
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&original, &path).unwrap();

        let err = log.verify_opened_read_connection(&conn).unwrap_err();
        assert!(matches!(err, Error::QueryRejected(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("changed after the guarded connection was opened"),
            "expected the opened-file check to reject: {err}"
        );
    }
}
