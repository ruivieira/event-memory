//! Core data model: ids, events, views, citations, requests and configuration.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

// ---------------------------------------------------------------------------
// Ids and string newtypes
// ---------------------------------------------------------------------------

/// Row id of an event in the append-only log.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct EventId(pub i64);

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<i64> for EventId {
    fn from(value: i64) -> Self {
        Self(value)
    }
}

macro_rules! string_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(
            Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Create the id from any string-like value.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            /// Borrow the underlying string.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Consume the id and return the inner string.
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

string_id!(SessionKey, "Identifier of a session the events belong to.");
string_id!(
    ProjectId,
    "Identifier of a project the events or views belong to."
);
string_id!(
    ViewId,
    "Slug-like identifier of a derived view (`[A-Za-z0-9._:-]{1,128}`)."
);

/// Returns true when `id` is a valid view id: 1–128 characters from
/// `[A-Za-z0-9._:-]`.
pub fn is_valid_view_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

// ---------------------------------------------------------------------------
// Open string kinds
// ---------------------------------------------------------------------------

macro_rules! open_string {
    ($name:ident, $doc:literal, $default:ident, { $($const_name:ident => $const_value:literal),+ $(,)? }) => {
        #[doc = $doc]
        ///
        /// This is an open string type: hosts can store their own values with
        /// `From<&str>` / `From<String>` without changing the crate.
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(Cow<'static, str>);

        impl $name {
            $(
                #[doc = concat!("Built-in kind `", $const_value, "`.")]
                pub const $const_name: Self = Self(Cow::Borrowed($const_value));
            )+

            /// Borrow the string value.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Construct from a borrowed static string without allocating.
            pub fn from_static(value: &'static str) -> Self {
                Self(Cow::Borrowed(value))
            }

            /// Construct from an owned string.
            pub fn new(value: impl Into<String>) -> Self {
                Self(Cow::Owned(value.into()))
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::$default
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(Cow::Owned(value.to_owned()))
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(Cow::Owned(value))
            }
        }

        impl From<&String> for $name {
            fn from(value: &String) -> Self {
                Self(Cow::Owned(value.clone()))
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.0.as_ref() == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.0.as_ref() == *other
            }
        }

        impl PartialEq<$name> for str {
            fn eq(&self, other: &$name) -> bool {
                self == other.0.as_ref()
            }
        }

        impl PartialEq<$name> for &str {
            fn eq(&self, other: &$name) -> bool {
                *self == other.0.as_ref()
            }
        }
    };
}

open_string!(
    EventKind,
    "Kind of an event in the append-only L2 log.",
    MESSAGE,
    {
        MESSAGE => "message",
        TOOL_CALL => "tool_call",
        TOOL_RESULT => "tool_result",
        CONTEXT_UPDATE => "context_update",
        MEMORY_WRITE => "memory_write",
        LIFECYCLE => "lifecycle",
    }
);

open_string!(
    ViewKind,
    "Kind of a derived L1 view.",
    FACT,
    {
        FACT => "fact",
        SUMMARY => "summary",
        WIKI_PAGE => "wiki_page",
        EPISODE_INDEX => "episode_index",
        DECISION => "decision",
    }
);

open_string!(
    ViewSource,
    "Origin of a derived L1 view.",
    AGENT,
    {
        AGENT => "agent",
        REVIEW => "review",
        DREAMER => "dreamer",
        HUMAN => "human",
        MIGRATED => "migrated",
    }
);

// ---------------------------------------------------------------------------
// Scope and role
// ---------------------------------------------------------------------------

/// Visibility scope of a view.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// User-global memory.
    #[default]
    User,
    /// Project-scoped memory.
    Project,
    /// Session-scoped memory.
    Session,
}

impl Scope {
    /// Lowercase database representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Session => "session",
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "user" => Ok(Self::User),
            "project" => Ok(Self::Project),
            "session" => Ok(Self::Session),
            other => Err(Error::InvalidInput(format!("unknown scope `{other}`"))),
        }
    }
}

/// Role of a conversational event.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// End user / human turn.
    User,
    /// Assistant / model turn.
    Assistant,
    /// Tool call or tool result.
    Tool,
    /// System or developer message.
    System,
    /// Any host-defined role.
    Other(String),
}

impl Role {
    /// String representation stored in SQLite.
    pub fn as_str(&self) -> &str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::System => "system",
            Self::Other(value) => value,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        Ok(match value {
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "tool" => Self::Tool,
            "system" => Self::System,
            other => Self::Other(other.to_owned()),
        })
    }
}

impl From<&str> for Role {
    fn from(value: &str) -> Self {
        match value {
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "tool" => Self::Tool,
            "system" => Self::System,
            other => Self::Other(other.to_owned()),
        }
    }
}

impl Serialize for Role {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(Self::from(value.as_str()))
    }
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

/// An immutable event stored in the L2 log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Assigned row id.
    pub id: EventId,
    /// Session the event belongs to.
    pub session_id: SessionKey,
    /// Optional project id.
    pub project_id: Option<ProjectId>,
    /// Monotonic per-session sequence number.
    pub seq: u64,
    /// Event timestamp in milliseconds since the Unix epoch.
    pub ts_ms: i64,
    /// Event kind.
    pub kind: EventKind,
    /// Optional role.
    pub role: Option<Role>,
    /// Optional title, indexed by FTS.
    pub title: Option<String>,
    /// Primary text projection, indexed by FTS.
    pub text: String,
    /// Lossless detail; not FTS-indexed.
    pub payload: serde_json::Value,
}

/// Owned input for appending an event to the log.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NewEvent {
    /// Session the event belongs to.
    pub session_id: SessionKey,
    /// Optional project id.
    pub project_id: Option<ProjectId>,
    /// Explicit sequence number; `None` assigns `max(seq) + 1` for the session.
    pub seq: Option<u64>,
    /// Event timestamp in milliseconds since the Unix epoch.
    pub ts_ms: i64,
    /// Event kind.
    pub kind: EventKind,
    /// Optional role.
    pub role: Option<Role>,
    /// Optional title.
    pub title: Option<String>,
    /// Primary text.
    pub text: String,
    /// Lossless detail.
    pub payload: serde_json::Value,
    /// Optional idempotency key.
    pub dedupe_key: Option<String>,
}

impl NewEvent {
    /// Create a new event with defaults (empty session, kind `message`,
    /// timestamp `0`, null payload).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the session id.
    pub fn session_id(mut self, value: impl Into<SessionKey>) -> Self {
        self.session_id = value.into();
        self
    }

    /// Set the project id.
    pub fn project_id(mut self, value: impl Into<ProjectId>) -> Self {
        self.project_id = Some(value.into());
        self
    }

    /// Set an explicit sequence number.
    pub fn seq(mut self, value: u64) -> Self {
        self.seq = Some(value);
        self
    }

    /// Set an explicit sequence number, or `None` to auto-assign.
    pub fn seq_opt(mut self, value: Option<u64>) -> Self {
        self.seq = value;
        self
    }

    /// Set the timestamp in milliseconds.
    pub fn ts_ms(mut self, value: i64) -> Self {
        self.ts_ms = value;
        self
    }

    /// Set the event kind.
    pub fn kind(mut self, value: impl Into<EventKind>) -> Self {
        self.kind = value.into();
        self
    }

    /// Set the role.
    pub fn role(mut self, value: impl Into<Role>) -> Self {
        self.role = Some(value.into());
        self
    }

    /// Set the title.
    pub fn title(mut self, value: impl Into<String>) -> Self {
        self.title = Some(value.into());
        self
    }

    /// Set the text.
    pub fn text(mut self, value: impl Into<String>) -> Self {
        self.text = value.into();
        self
    }

    /// Set the JSON payload.
    pub fn payload(mut self, value: serde_json::Value) -> Self {
        self.payload = value;
        self
    }

    /// Set the dedupe key.
    pub fn dedupe_key(mut self, value: impl Into<String>) -> Self {
        self.dedupe_key = Some(value.into());
        self
    }
}

// ---------------------------------------------------------------------------
// Citations and views
// ---------------------------------------------------------------------------

/// A pointer from an L1 view back into the L2 event log.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    /// Single event id.
    pub event_id: Option<EventId>,
    /// Session for a sequence range.
    pub session_id: Option<SessionKey>,
    /// Inclusive start sequence for a range.
    pub from_seq: Option<u64>,
    /// Inclusive end sequence for a range.
    pub to_seq: Option<u64>,
    /// Optional character span start for a single-event citation.
    pub span_start: Option<u32>,
    /// Optional character span end for a single-event citation.
    pub span_end: Option<u32>,
}

impl Citation {
    /// Cite a single event by id.
    pub fn event(id: impl Into<EventId>) -> Self {
        Self {
            event_id: Some(id.into()),
            ..Self::default()
        }
    }

    /// Cite an inclusive sequence range in a session.
    pub fn range(session: impl Into<SessionKey>, from_seq: u64, to_seq: u64) -> Self {
        Self {
            session_id: Some(session.into()),
            from_seq: Some(from_seq),
            to_seq: Some(to_seq),
            ..Self::default()
        }
    }

    /// Attach a character span to a single-event citation.
    pub fn with_span(mut self, start: u32, end: u32) -> Self {
        self.span_start = Some(start);
        self.span_end = Some(end);
        self
    }
}

/// A derived, citable L1 view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct View {
    /// View id.
    pub id: ViewId,
    /// Visibility scope.
    pub scope: Scope,
    /// Project id (required for project scope).
    pub project_id: Option<ProjectId>,
    /// Session id (required for session scope).
    pub session_id: Option<SessionKey>,
    /// View kind.
    pub kind: ViewKind,
    /// Short title.
    pub title: String,
    /// Body text.
    pub body: String,
    /// Free-form tags.
    pub tags: Vec<String>,
    /// Citations into the event log.
    pub citations: Vec<Citation>,
    /// Origin of the view.
    pub source: ViewSource,
    /// Monotonic version, starting at 1.
    pub version: u64,
    /// Creation timestamp in milliseconds.
    pub created_at_ms: i64,
    /// Last update timestamp in milliseconds.
    pub updated_at_ms: i64,
    /// Timestamp when the view was marked stale.
    pub stale_since: Option<i64>,
    /// Reason the view was marked stale.
    pub stale_reason: Option<String>,
    /// Optional expiry timestamp in milliseconds.
    pub expires_at: Option<i64>,
}

/// Owned input for creating or updating a view.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewView {
    /// View id.
    pub id: ViewId,
    /// Visibility scope.
    pub scope: Scope,
    /// Project id.
    pub project_id: Option<ProjectId>,
    /// Session id.
    pub session_id: Option<SessionKey>,
    /// View kind.
    pub kind: ViewKind,
    /// Short title.
    pub title: String,
    /// Body text.
    pub body: String,
    /// Free-form tags.
    pub tags: Vec<String>,
    /// Citations into the event log.
    pub citations: Vec<Citation>,
    /// Origin of the view.
    pub source: ViewSource,
    /// Creation timestamp; defaults to `updated_at_ms` or `0`.
    pub created_at_ms: Option<i64>,
    /// Update timestamp; defaults to `created_at_ms` or `0`.
    pub updated_at_ms: Option<i64>,
    /// Optional expiry timestamp.
    pub expires_at: Option<i64>,
}

impl NewView {
    /// Create a view with default scope (`user`), source (`agent`) and an
    /// empty body.
    pub fn new(id: impl Into<ViewId>, kind: impl Into<ViewKind>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            scope: Scope::User,
            project_id: None,
            session_id: None,
            kind: kind.into(),
            title: title.into(),
            body: String::new(),
            tags: Vec::new(),
            citations: Vec::new(),
            source: ViewSource::AGENT,
            created_at_ms: None,
            updated_at_ms: None,
            expires_at: None,
        }
    }

    /// Set the view id.
    pub fn id(mut self, value: impl Into<ViewId>) -> Self {
        self.id = value.into();
        self
    }

    /// Set the scope.
    pub fn scope(mut self, value: Scope) -> Self {
        self.scope = value;
        self
    }

    /// Set the project id, use for project-scoped views.
    pub fn project_id(mut self, value: impl Into<ProjectId>) -> Self {
        self.project_id = Some(value.into());
        self
    }

    /// Set the session id, use for session-scoped views.
    pub fn session_id(mut self, value: impl Into<SessionKey>) -> Self {
        self.session_id = Some(value.into());
        self
    }

    /// Set the view kind.
    pub fn kind(mut self, value: impl Into<ViewKind>) -> Self {
        self.kind = value.into();
        self
    }

    /// Set the title.
    pub fn title(mut self, value: impl Into<String>) -> Self {
        self.title = value.into();
        self
    }

    /// Set the body.
    pub fn body(mut self, value: impl Into<String>) -> Self {
        self.body = value.into();
        self
    }

    /// Set the tags.
    pub fn tags(mut self, values: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = values.into_iter().map(Into::into).collect();
        self
    }

    /// Add one tag.
    pub fn tag(mut self, value: impl Into<String>) -> Self {
        self.tags.push(value.into());
        self
    }

    /// Set the citations.
    pub fn citations(mut self, values: impl IntoIterator<Item = Citation>) -> Self {
        self.citations = values.into_iter().collect();
        self
    }

    /// Add one citation.
    pub fn citation(mut self, value: Citation) -> Self {
        self.citations.push(value);
        self
    }

    /// Set the source.
    pub fn source(mut self, value: impl Into<ViewSource>) -> Self {
        self.source = value.into();
        self
    }

    /// Set the creation timestamp.
    pub fn created_at_ms(mut self, value: i64) -> Self {
        self.created_at_ms = Some(value);
        self
    }

    /// Set the update timestamp.
    pub fn updated_at_ms(mut self, value: i64) -> Self {
        self.updated_at_ms = Some(value);
        self
    }

    /// Set the expiry timestamp.
    pub fn expires_at(mut self, value: i64) -> Self {
        self.expires_at = Some(value);
        self
    }
}

impl From<View> for NewView {
    fn from(view: View) -> Self {
        Self {
            id: view.id,
            scope: view.scope,
            project_id: view.project_id,
            session_id: view.session_id,
            kind: view.kind,
            title: view.title,
            body: view.body,
            tags: view.tags,
            citations: view.citations,
            source: view.source,
            created_at_ms: Some(view.created_at_ms),
            updated_at_ms: Some(view.updated_at_ms),
            expires_at: view.expires_at,
        }
    }
}

impl From<&View> for NewView {
    fn from(view: &View) -> Self {
        view.clone().into()
    }
}

// ---------------------------------------------------------------------------
// Request and response types
// ---------------------------------------------------------------------------

/// Full-text search request over the event log.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchRequest {
    /// User query text.
    pub text: String,
    /// Restrict to one session.
    pub session_id: Option<SessionKey>,
    /// Restrict to one project.
    pub project_id: Option<ProjectId>,
    /// Restrict to one event kind.
    pub kind: Option<EventKind>,
    /// Restrict to one role.
    pub role: Option<Role>,
    /// Inclusive lower timestamp bound.
    pub since_ms: Option<i64>,
    /// Inclusive upper timestamp bound.
    pub until_ms: Option<i64>,
    /// Maximum hits; defaults to `Config::default_search_limit`, clamped to
    /// `Config::max_search_limit`.
    pub limit: Option<usize>,
    /// Maximum snippet characters; defaults to `Config::snippet_chars`.
    pub snippet_chars: Option<usize>,
}

/// A search hit over the event log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    /// Event id.
    pub event_id: EventId,
    /// Session id.
    pub session_id: SessionKey,
    /// Project id.
    pub project_id: Option<ProjectId>,
    /// Sequence number.
    pub seq: u64,
    /// Timestamp in milliseconds.
    pub ts_ms: i64,
    /// Event kind.
    pub kind: EventKind,
    /// Event role.
    pub role: Option<Role>,
    /// Event title.
    pub title: Option<String>,
    /// Bounded excerpt around the match.
    pub snippet: String,
    /// Relevance score (higher is better).
    pub score: f64,
}

/// Target of a read-window request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ReadTarget {
    /// Read a single event by id.
    Event(EventId),
    /// Read a bounded window around an event in the same session.
    Around {
        /// Anchor event id.
        event_id: EventId,
        /// Number of events before the anchor.
        before: usize,
        /// Number of events after the anchor.
        after: usize,
    },
    /// Read an inclusive sequence range in a session.
    Range {
        /// Session id.
        session_id: SessionKey,
        /// Inclusive start sequence.
        from_seq: u64,
        /// Inclusive end sequence.
        to_seq: u64,
    },
    /// Read the most recent events of a session.
    Recent {
        /// Session id.
        session_id: SessionKey,
        /// Number of most recent events to read.
        limit: usize,
    },
}

/// Request for a bounded window of events.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadRequest {
    /// What to read.
    pub target: ReadTarget,
    /// Maximum events; clamped to `Config::read_max_events`.
    pub max_events: Option<usize>,
    /// Maximum bytes; clamped to `Config::read_max_bytes`.
    pub max_bytes: Option<usize>,
}

impl ReadRequest {
    /// Create a request for the given target using configured caps.
    pub fn new(target: ReadTarget) -> Self {
        Self {
            target,
            max_events: None,
            max_bytes: None,
        }
    }

    /// Set the maximum event count.
    pub fn max_events(mut self, value: usize) -> Self {
        self.max_events = Some(value);
        self
    }

    /// Set the maximum byte size.
    pub fn max_bytes(mut self, value: usize) -> Self {
        self.max_bytes = Some(value);
        self
    }
}

/// Result of a read window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadWindow {
    /// Events in log order.
    pub events: Vec<Event>,
    /// True when more events or bytes exist beyond the caps.
    pub has_more: bool,
}

/// Filter for listing and searching views.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ViewFilter {
    /// Restrict to one scope.
    pub scope: Option<Scope>,
    /// Restrict to one project.
    pub project_id: Option<ProjectId>,
    /// Restrict to one session.
    pub session_id: Option<SessionKey>,
    /// Restrict to one kind.
    pub kind: Option<ViewKind>,
    /// Restrict to one source.
    pub source: Option<ViewSource>,
    /// Include stale views (default false).
    pub include_stale: bool,
}

/// Full-text search request over views.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ViewQuery {
    /// User query text.
    pub text: String,
    /// Filter applied in addition to the text match.
    pub filter: ViewFilter,
    /// Maximum hits; defaults to `Config::default_search_limit`, clamped to
    /// `Config::max_search_limit`.
    pub limit: Option<usize>,
}

/// A view search hit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ViewHit {
    /// View id.
    pub id: ViewId,
    /// View scope.
    pub scope: Scope,
    /// Project id.
    pub project_id: Option<ProjectId>,
    /// View kind.
    pub kind: ViewKind,
    /// View title.
    pub title: String,
    /// Bounded excerpt around the match.
    pub snippet: String,
    /// Relevance score (higher is better).
    pub score: f64,
    /// View version.
    pub version: u64,
    /// True when the view has been marked stale.
    pub stale: bool,
}

/// Limits for guarded read-only SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryLimits {
    /// Maximum rows returned.
    pub max_rows: usize,
    /// Maximum serialized bytes returned.
    pub max_bytes: usize,
    /// Maximum wall-clock execution time in milliseconds.
    pub timeout_ms: u64,
}

impl Default for QueryLimits {
    fn default() -> Self {
        Self {
            max_rows: 100,
            max_bytes: 64 * 1024,
            timeout_ms: 1_000,
        }
    }
}

impl QueryLimits {
    /// Return limits capped by `config` (each field is the minimum).
    pub fn capped(self, config: &QueryLimits) -> Self {
        Self {
            max_rows: self.max_rows.min(config.max_rows),
            max_bytes: self.max_bytes.min(config.max_bytes),
            timeout_ms: self.timeout_ms.min(config.timeout_ms),
        }
    }
}

/// Result of a guarded read-only SQL query.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    /// Column names in result order.
    pub columns: Vec<String>,
    /// JSON rows (INTEGER/REAL/TEXT/NULL; BLOB as lowercase hex).
    pub rows: Vec<Vec<serde_json::Value>>,
    /// True when rows or bytes were truncated by limits.
    pub truncated: bool,
    /// Approximate serialized byte size of the returned rows.
    pub bytes: usize,
}

/// Scope selection for hot rendering.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HotScope {
    /// Include user-scoped views.
    pub user: bool,
    /// Project id for project-scoped views.
    pub project_id: Option<ProjectId>,
    /// Include project-scoped views for `project_id`.
    pub project: bool,
    /// Session id for session-scoped views.
    pub session_id: Option<SessionKey>,
    /// Restrict to these view kinds when set.
    pub kinds: Option<Vec<ViewKind>>,
}

impl HotScope {
    /// Select user and project views for a project.
    pub fn user_and_project(project_id: impl Into<ProjectId>) -> Self {
        Self {
            user: true,
            project_id: Some(project_id.into()),
            project: true,
            ..Self::default()
        }
    }
}

/// Result of hot rendering.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HotBlock {
    /// Rendered Markdown text (empty when there are no views).
    pub text: String,
    /// Character count of `text`.
    pub chars: usize,
    /// View ids rendered into the block, in render order.
    pub included: Vec<ViewId>,
    /// Number of views omitted because they did not fit the budget.
    pub omitted: usize,
}

/// How `forget_session` handles views that cite the forgotten events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForgetMode {
    /// Keep referencing views and mark them stale.
    MarkStale,
    /// Delete referencing views and session-scoped views.
    DeleteViews,
}

/// Report returned by `forget_session`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetReport {
    /// Events deleted.
    pub events: usize,
    /// Citation rows deleted.
    pub citations: usize,
    /// Views marked stale.
    pub views_staled: usize,
    /// Views deleted.
    pub views_deleted: usize,
}

/// Backend and policy configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// SQLite busy timeout in milliseconds.
    pub busy_timeout_ms: u64,
    /// Default event/view search limit.
    pub default_search_limit: usize,
    /// Maximum search limit accepted from callers.
    pub max_search_limit: usize,
    /// Default snippet length in characters.
    pub snippet_chars: usize,
    /// Default read window event cap.
    pub read_max_events: usize,
    /// Default read window byte cap.
    pub read_max_bytes: usize,
    /// Limits and defaults for guarded read-only SQL.
    pub query: QueryLimits,
    /// View names that guarded SQL may select from.
    pub allowed_sql_views: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            busy_timeout_ms: 5_000,
            default_search_limit: 10,
            max_search_limit: 100,
            snippet_chars: 160,
            read_max_events: 50,
            read_max_bytes: 64 * 1024,
            query: QueryLimits::default(),
            allowed_sql_views: vec![
                "v_events".to_owned(),
                "v_sessions".to_owned(),
                "v_views".to_owned(),
                "v_citations".to_owned(),
            ],
        }
    }
}
