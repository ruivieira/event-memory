//! Error type shared by the whole crate.

/// Convenience result alias.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors returned by `event-memory`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Filesystem error (for example, reading an ingest source).
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// Caller supplied an invalid value.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// A requested event, session, view or source does not exist.
    #[error("not found: {0}")]
    NotFound(String),

    /// The write conflicts with existing immutable state (for example a
    /// duplicate `(session_id, seq)` with a different dedupe key).
    #[error("conflict: {0}")]
    Conflict(String),

    /// A view citation does not resolve against the event log.
    #[error("citation missing: {0}")]
    CitationMissing(String),

    /// A citation is structurally invalid.
    #[error("invalid citation: {0}")]
    InvalidCitation(String),

    /// Read-only SQL was rejected by the authorizer or validation.
    #[error("query rejected: {0}")]
    QueryRejected(String),

    /// Read-only SQL exceeded its timeout.
    #[error("query timed out after {0} ms")]
    QueryTimeout(u64),

    /// The requested capability is not supported by this backend.
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// SQLite backend error.
    #[cfg(feature = "sqlite")]
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}
