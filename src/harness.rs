//! Deterministic experiment harness (feature `harness`).
//!
//! The harness measures memory policies without network or model calls and
//! without wall-clock reads. All nondeterminism comes from the host callbacks
//! a caller supplies, and [`Metrics::elapsed_ms`] is the one informational
//! (non-deterministic) field of a [`RunReport`]; everything else is
//! reproducible from a [`Fixture`] and a [`FixedClock`].
//!
//! # Public API overview
//!
//! - [`Clock`] / [`FixedClock`]: deterministic time. `FixedClock::now_ms`
//!   returns the current value and advances by `step_ms` (so `step_ms == 0`
//!   stays fixed).
//! - [`Fixture`]: owns a unique temporary directory and a SQLite-backed
//!   [`SqliteEventLog`]. It builds deterministic sessions, events, tool
//!   calls/results, context updates and cited views, and installs a rich
//!   default scenario with [`Fixture::install_default_scenario`]. The
//!   database path is [`Fixture::path`], the cloned log handle is
//!   [`Fixture::log`]. Keep the fixture alive for as long as its handle is
//!   used: the temporary directory is removed when the fixture drops.
//! - [`Host`] / [`Answer`] / [`HarnessSession`]: a host answers a prompt by
//!   calling read-only system tools on the session. Every tool call is
//!   counted, and hot-block text rendered through `render_hot` /
//!   `render_hot_at` is metered in characters, bytes and estimated tokens
//!   (through a [`TokenCounter`], default [`CharsPer4`]).
//! - [`Case`] / [`run`] / [`run_with_config`] / [`run_cases`] /
//!   [`run_cases_with_config`] / [`RunReport`] / [`Metrics`]: ask a host a
//!   question, grade the answer with substring, exact or predicate matching,
//!   and report aggregate metrics for a single case or a batch of cases.
//! - [`verify_invariants`] / [`InvariantReport`] / [`CheckResult`]: run the
//!   four invariant checks:
//!   1. [`check_citations_resolve`]: every view citation resolves in L2
//!      (`verify_citations` returns no dangling/malformed rows).
//!   2. [`check_deterministic_render_hot`]: `render_hot` is byte-identical on
//!      repeated calls, independent of a changing [`FixedClock`] (and of
//!      `now_ms` when no view has an expiry), and within the per-scope
//!      budgets used by the presets ([`DEFAULT_USER_CHARS`] and
//!      [`DEFAULT_PROJECT_CHARS`], with a small allowance for boilerplate
//!      headings/omission lines). A renderer configured with larger budgets
//!      is deliberately reported as over budget.
//!   3. [`check_append_only_log`]: existing event rows are byte-identical
//!      after appending deterministic probe events, per-session sequence
//!      numbers increase, and appending an already-seen dedupe key is
//!      idempotent. (The absence of a mutation API in the core traits is an
//!      API-level property and cannot be observed at runtime.)
//!   4. [`check_prompt_cache`]: a simulated [`PromptTranscript`] keeps the
//!      system prompt and tool surface fixed, remains append-only, and
//!      represents L0 changes as appended `context_update` entries.
//!      [`validate_prompt_cache_transition`] exposes the pure validation so
//!      tests can feed deliberately rewritten transcripts and observe a
//!      failed [`CheckResult`].
//!
//! `verify_invariants` appends three deterministic, dedupe-keyed probe events
//! to the system it checks (two from the append-only check, one from the
//! prompt-cache check), in a dedicated `harness-invariant-probe` session.
//! Re-running the invariants on the same database is idempotent: the dedupe
//! keys return the existing probe rows, so no further events are added.
//! Tests that assert exact event or view counts should therefore account for
//! the probe events (or run invariants after measuring).
//!
//! # Determinism notes
//!
//! - [`Fixture`] uses `std::env::temp_dir()` with the process id and an
//!   atomic counter (no `tempfile` dependency in library code) and removes
//!   its directory on drop, ignoring cleanup errors.
//! - [`run`] measures `elapsed_ms` with a monotonic timer so it is
//!   informational only; compare reports by zeroing it first.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::model::{
    Citation, Config, Event, EventId, EventKind, Hit, HotBlock, HotScope, NewEvent, NewView,
    ProjectId, QueryLimits, QueryResult, ReadRequest, ReadWindow, Role, Scope, SearchRequest,
    SessionKey, View, ViewFilter, ViewHit, ViewId, ViewKind, ViewQuery,
};
use crate::render::{DEFAULT_PROJECT_CHARS, DEFAULT_USER_CHARS};
use crate::sqlite::SqliteEventLog;
use crate::system::MemorySystem;
use crate::traits::{Consolidation, EventLog, HotRenderer, ReadOnlySql, Retrieval, ViewStore};

// ---------------------------------------------------------------------------
// Clock
// ---------------------------------------------------------------------------

/// Deterministic clock abstraction used to drive harness scenarios.
pub trait Clock {
    /// Current time in milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
}

/// Deterministic clock that advances by `step_ms` on every read.
///
/// `now_ms` returns the current value and then advances by `step_ms`; with
/// `step_ms == 0` the value stays fixed. The state is held in atomics so the
/// clock can be shared across calls without external synchronization.
#[derive(Debug)]
pub struct FixedClock {
    start_ms: i64,
    step_ms: i64,
    current_ms: AtomicI64,
    calls: AtomicU64,
}

impl FixedClock {
    /// Create a clock starting at `start_ms` and advancing by `step_ms` per
    /// call to [`Clock::now_ms`].
    pub fn new(start_ms: i64, step_ms: i64) -> Self {
        Self {
            start_ms,
            step_ms,
            current_ms: AtomicI64::new(start_ms),
            calls: AtomicU64::new(0),
        }
    }

    /// Configured starting value.
    pub fn start_ms(&self) -> i64 {
        self.start_ms
    }

    /// Configured per-call step.
    pub fn step_ms(&self) -> i64 {
        self.step_ms
    }

    /// Number of times [`Clock::now_ms`] has been called.
    pub fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }

    /// Value the next call to [`Clock::now_ms`] will return.
    pub fn peek_ms(&self) -> i64 {
        self.current_ms.load(Ordering::SeqCst)
    }
}

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.current_ms.fetch_add(self.step_ms, Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Temporary directory guard and fixture
// ---------------------------------------------------------------------------

/// Small internal temp-directory guard (no `tempfile` dependency in library
/// code). The directory is unique per process id and atomic counter, and is
/// removed on drop (cleanup errors are ignored).
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..1_000 {
            let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
            let path = base.join(format!("event-memory-{prefix}-{pid}-{id}"));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(Error::Io(err)),
            }
        }
        Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique harness temp directory",
        )))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Project id used by [`Fixture::install_default_scenario`].
pub const SCENARIO_PROJECT: &str = "proj-alpha";
/// Primary session id used by [`Fixture::install_default_scenario`].
pub const SCENARIO_PRIMARY_SESSION: &str = "s1";
/// Secondary session id used by [`Fixture::install_default_scenario`].
pub const SCENARIO_SECONDARY_SESSION: &str = "s2";
/// User fact view id used by [`Fixture::install_default_scenario`].
pub const SCENARIO_USER_VIEW: &str = "user:style";
/// Project fact view id used by [`Fixture::install_default_scenario`].
pub const SCENARIO_PROJECT_VIEW: &str = "project:build";
/// Session summary view id used by [`Fixture::install_default_scenario`].
pub const SCENARIO_SUMMARY_VIEW: &str = "summary:s1";

/// Identifiers created by [`Fixture::install_default_scenario`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scenario {
    /// Project shared by the primary and secondary sessions.
    pub project_id: ProjectId,
    /// Session containing a message/tool/context/answer/memory-write flow.
    pub primary_session: SessionKey,
    /// Second session with a tool call and context update.
    pub secondary_session: SessionKey,
    /// User-scoped fact view.
    pub user_view: ViewId,
    /// Project-scoped fact view.
    pub project_view: ViewId,
    /// Session-scoped summary view.
    pub summary_view: ViewId,
    /// Event ids appended to the primary session, in sequence order.
    pub primary_events: Vec<EventId>,
    /// Event ids appended to the secondary session, in sequence order.
    pub secondary_events: Vec<EventId>,
}

/// Deterministic fixture on a fresh temporary SQLite database.
///
/// The fixture owns the temp directory (created under `std::env::temp_dir()`)
/// and a [`SqliteEventLog`] handle to `memory.db` inside it. It is dropped
/// together with the directory; keep it alive while using any cloned log
/// handle from [`Fixture::log`].
pub struct Fixture {
    // Declared before `dir` so the SQLite handle closes before the directory
    // is removed (fields drop in declaration order).
    log: SqliteEventLog,
    dir: TempDirGuard,
}

impl Fixture {
    /// Create a fixture with a fresh temporary database and
    /// [`Config::default`].
    pub fn new() -> Result<Self> {
        Self::open(Config::default())
    }

    /// Create a fixture with a fresh temporary database and the given
    /// backend configuration.
    pub fn open(config: Config) -> Result<Self> {
        let dir = TempDirGuard::new("fixture")?;
        let path = dir.path().join("memory.db");
        let log = SqliteEventLog::open(&path, config)?;
        Ok(Self { log, dir })
    }

    /// Path of the SQLite database file inside the fixture directory.
    pub fn path(&self) -> &Path {
        self.log.path()
    }

    /// Path of the fixture's temporary directory.
    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    /// Cloned handle to the fixture's event log / view store.
    pub fn log(&self) -> SqliteEventLog {
        self.log.clone()
    }

    /// Append an event exactly as supplied.
    pub fn append(&self, event: NewEvent) -> Result<Event> {
        self.log.append(event)
    }

    /// Append a `message` event for `session`.
    pub fn push_message(&self, session: &str, role: Role, ts_ms: i64, text: &str) -> Result<Event> {
        self.log.append(
            NewEvent::new()
                .session_id(session)
                .ts_ms(ts_ms)
                .kind(EventKind::MESSAGE)
                .role(role)
                .text(text),
        )
    }

    /// Append a `tool_call` event for `session` (role `assistant`).
    pub fn push_tool_call(
        &self,
        session: &str,
        ts_ms: i64,
        title: &str,
        text: &str,
    ) -> Result<Event> {
        self.log.append(
            NewEvent::new()
                .session_id(session)
                .ts_ms(ts_ms)
                .kind(EventKind::TOOL_CALL)
                .role(Role::Assistant)
                .title(title)
                .text(text)
                .payload(serde_json::json!({"tool": title})),
        )
    }

    /// Append a `tool_result` event for `session` (role `tool`).
    pub fn push_tool_result(
        &self,
        session: &str,
        ts_ms: i64,
        title: &str,
        text: &str,
    ) -> Result<Event> {
        self.log.append(
            NewEvent::new()
                .session_id(session)
                .ts_ms(ts_ms)
                .kind(EventKind::TOOL_RESULT)
                .role(Role::Tool)
                .title(title)
                .text(text)
                .payload(serde_json::json!({"ok": true})),
        )
    }

    /// Append a `context_update` event for `session` (role `system`).
    pub fn push_context_update(&self, session: &str, ts_ms: i64, text: &str) -> Result<Event> {
        self.log.append(
            NewEvent::new()
                .session_id(session)
                .ts_ms(ts_ms)
                .kind(EventKind::CONTEXT_UPDATE)
                .role(Role::System)
                .text(text)
                .payload(serde_json::json!({"source": "fixture"})),
        )
    }

    /// Append a `memory_write` event for `session` (role `system`).
    pub fn push_memory_write(
        &self,
        session: &str,
        ts_ms: i64,
        title: &str,
        text: &str,
    ) -> Result<Event> {
        self.log.append(
            NewEvent::new()
                .session_id(session)
                .ts_ms(ts_ms)
                .kind(EventKind::MEMORY_WRITE)
                .role(Role::System)
                .title(title)
                .text(text),
        )
    }

    /// Create or update a view exactly as supplied.
    pub fn put_view(&self, view: NewView) -> Result<View> {
        self.log.put_view(view)
    }

    /// Put a user-scoped `fact` view at `ts_ms` (used for both created and
    /// updated timestamps).
    pub fn put_user_fact(
        &self,
        id: &str,
        title: &str,
        body: &str,
        citations: &[Citation],
        ts_ms: i64,
    ) -> Result<View> {
        self.log.put_view(
            NewView::new(id, ViewKind::FACT, title)
                .scope(Scope::User)
                .body(body)
                .citations(citations.iter().cloned())
                .created_at_ms(ts_ms)
                .updated_at_ms(ts_ms),
        )
    }

    /// Put a project-scoped `fact` view for `project_id` at `ts_ms`.
    pub fn put_project_fact(
        &self,
        id: &str,
        project_id: &str,
        title: &str,
        body: &str,
        citations: &[Citation],
        ts_ms: i64,
    ) -> Result<View> {
        self.log.put_view(
            NewView::new(id, ViewKind::FACT, title)
                .scope(Scope::Project)
                .project_id(project_id)
                .body(body)
                .citations(citations.iter().cloned())
                .created_at_ms(ts_ms)
                .updated_at_ms(ts_ms),
        )
    }

    /// Put a session-scoped `summary` view for `session_id` at `ts_ms`.
    pub fn put_session_summary(
        &self,
        id: &str,
        session_id: &str,
        title: &str,
        body: &str,
        citations: &[Citation],
        ts_ms: i64,
    ) -> Result<View> {
        self.log.put_view(
            NewView::new(id, ViewKind::SUMMARY, title)
                .scope(Scope::Session)
                .session_id(session_id)
                .body(body)
                .citations(citations.iter().cloned())
                .created_at_ms(ts_ms)
                .updated_at_ms(ts_ms),
        )
    }

    /// Install the deterministic default scenario and return its identifiers.
    ///
    /// The scenario contains:
    /// - two sessions in [`SCENARIO_PROJECT`]: `s1` (message, tool call, tool
    ///   result, context update, assistant answer, memory write) and `s2`
    ///   (message, tool call, tool result, assistant answer, context update);
    /// - three views with citations into those events:
    ///   [`SCENARIO_USER_VIEW`] (user fact citing an event),
    ///   [`SCENARIO_PROJECT_VIEW`] (project fact citing two events) and
    ///   [`SCENARIO_SUMMARY_VIEW`] (session summary citing a sequence range).
    ///
    /// Call once per fresh fixture. Timestamps are fixed constants
    /// (`1_000..=14_000`) so every run is byte-identical.
    pub fn install_default_scenario(&self) -> Result<Scenario> {
        let project = SCENARIO_PROJECT;
        let primary = SCENARIO_PRIMARY_SESSION;
        let secondary = SCENARIO_SECONDARY_SESSION;

        let s1_message = self.append(
            NewEvent::new()
                .session_id(primary)
                .project_id(project)
                .ts_ms(1_000)
                .kind(EventKind::MESSAGE)
                .role(Role::User)
                .title("Cache hot renders")
                .text("How do we cache hot memory renders deterministically?")
                .payload(serde_json::json!({"turn": 1})),
        )?;
        let s1_tool_call = self.append(
            NewEvent::new()
                .session_id(primary)
                .project_id(project)
                .ts_ms(2_000)
                .kind(EventKind::TOOL_CALL)
                .role(Role::Assistant)
                .title("memory search")
                .text("search deterministic renderer")
                .payload(serde_json::json!({"tool": "memory_search", "query": "deterministic"})),
        )?;
        let s1_tool_result = self.append(
            NewEvent::new()
                .session_id(primary)
                .project_id(project)
                .ts_ms(3_000)
                .kind(EventKind::TOOL_RESULT)
                .role(Role::Tool)
                .title("memory search result")
                .text("Deterministic renderer ignores the wall clock.")
                .payload(serde_json::json!({"tool": "memory_search", "hits": 1})),
        )?;
        let s1_context = self.append(
            NewEvent::new()
                .session_id(primary)
                .project_id(project)
                .ts_ms(4_000)
                .kind(EventKind::CONTEXT_UPDATE)
                .role(Role::System)
                .title("Hot block refreshed")
                .text("Hot block refreshed with two views.")
                .payload(serde_json::json!({"views": 2})),
        )?;
        let s1_answer = self.append(
            NewEvent::new()
                .session_id(primary)
                .project_id(project)
                .ts_ms(5_000)
                .kind(EventKind::MESSAGE)
                .role(Role::Assistant)
                .title("Answer")
                .text("The renderer is pure: it never reads the wall clock.")
                .payload(serde_json::json!({"turn": 2})),
        )?;
        let s1_write = self.append(
            NewEvent::new()
                .session_id(primary)
                .project_id(project)
                .ts_ms(6_000)
                .kind(EventKind::MEMORY_WRITE)
                .role(Role::System)
                .title("Saved preference")
                .text("User prefers deterministic builds.")
                .payload(serde_json::json!({"view": SCENARIO_USER_VIEW})),
        )?;

        let s2_message = self.append(
            NewEvent::new()
                .session_id(secondary)
                .project_id(project)
                .ts_ms(7_000)
                .kind(EventKind::MESSAGE)
                .role(Role::User)
                .title("SQLite guardrails")
                .text("Can read-only SQL read sqlite_master?")
                .payload(serde_json::json!({"turn": 1})),
        )?;
        let s2_tool_call = self.append(
            NewEvent::new()
                .session_id(secondary)
                .project_id(project)
                .ts_ms(8_000)
                .kind(EventKind::TOOL_CALL)
                .role(Role::Assistant)
                .title("sql query")
                .text("SELECT name FROM v_events LIMIT 5")
                .payload(serde_json::json!({"tool": "query_read_only"})),
        )?;
        let s2_tool_result = self.append(
            NewEvent::new()
                .session_id(secondary)
                .project_id(project)
                .ts_ms(9_000)
                .kind(EventKind::TOOL_RESULT)
                .role(Role::Tool)
                .title("sql result")
                .text("v_events returned 5 rows.")
                .payload(serde_json::json!({"rows": 5})),
        )?;
        let s2_answer = self.append(
            NewEvent::new()
                .session_id(secondary)
                .project_id(project)
                .ts_ms(10_000)
                .kind(EventKind::MESSAGE)
                .role(Role::Assistant)
                .title("Answer")
                .text("sqlite_master is denied by the authorizer.")
                .payload(serde_json::json!({"turn": 2})),
        )?;
        let s2_context = self.append(
            NewEvent::new()
                .session_id(secondary)
                .project_id(project)
                .ts_ms(11_000)
                .kind(EventKind::CONTEXT_UPDATE)
                .role(Role::System)
                .title("Session summarized")
                .text("Session s2 summarized for later recall.")
                .payload(serde_json::json!({"views": 1})),
        )?;

        let user_view = self.put_user_fact(
            SCENARIO_USER_VIEW,
            "Prefers deterministic builds",
            "The user likes byte-identical renders, cited memory and no wall-clock reads.",
            &[Citation::event(s1_answer.id)],
            12_000,
        )?;
        let project_view = self.put_project_fact(
            SCENARIO_PROJECT_VIEW,
            project,
            "Cache hot blocks",
            "Cache the L0 hot block and append context updates instead of rewriting the system prompt.",
            &[
                Citation::event(s1_tool_call.id),
                Citation::event(s1_tool_result.id),
            ],
            13_000,
        )?;
        let summary_view = self.put_session_summary(
            SCENARIO_SUMMARY_VIEW,
            primary,
            "Session s1 summary",
            "Explored deterministic caching; the renderer is pure.",
            &[Citation::range(primary, 1, 6)],
            14_000,
        )?;

        Ok(Scenario {
            project_id: ProjectId::new(project),
            primary_session: SessionKey::new(primary),
            secondary_session: SessionKey::new(secondary),
            user_view: user_view.id,
            project_view: project_view.id,
            summary_view: summary_view.id,
            primary_events: vec![
                s1_message.id,
                s1_tool_call.id,
                s1_tool_result.id,
                s1_context.id,
                s1_answer.id,
                s1_write.id,
            ],
            secondary_events: vec![
                s2_message.id,
                s2_tool_call.id,
                s2_tool_result.id,
                s2_answer.id,
                s2_context.id,
            ],
        })
    }
}

// ---------------------------------------------------------------------------
// Token counting
// ---------------------------------------------------------------------------

/// Host-supplied token estimator used for [`Metrics::estimated_tokens`].
pub trait TokenCounter: Send + Sync {
    /// Estimate the number of tokens in `text`.
    fn count(&self, text: &str) -> usize;
}

/// Default token estimator: characters divided by four, rounded up for
/// non-empty text (`0` for empty text).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CharsPer4;

impl TokenCounter for CharsPer4 {
    fn count(&self, text: &str) -> usize {
        if text.is_empty() {
            0
        } else {
            text.chars().count().div_ceil(4)
        }
    }
}

/// Default token counter type used when a run is not configured with a custom
/// [`TokenCounter`].
pub type DefaultTokenCounter = CharsPer4;

/// Configuration for harness runs, currently the token counter used to meter
/// hot-block text.
#[derive(Clone)]
pub struct HarnessConfig {
    token_counter: Arc<dyn TokenCounter>,
}

impl HarnessConfig {
    /// Create a configuration with the default [`CharsPer4`] counter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the token counter used by runs.
    pub fn with_token_counter(mut self, counter: impl TokenCounter + 'static) -> Self {
        self.token_counter = Arc::new(counter);
        self
    }

    /// The configured token counter.
    pub fn token_counter(&self) -> &dyn TokenCounter {
        self.token_counter.as_ref()
    }
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            token_counter: Arc::new(CharsPer4),
        }
    }
}

impl fmt::Debug for HarnessConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HarnessConfig").finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Host session
// ---------------------------------------------------------------------------

/// Per-tool-call counters accumulated by a [`HarnessSession`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCounters {
    /// Total host tool calls (every session operation except `counters`).
    pub tool_calls: usize,
    /// Calls to [`HarnessSession::search`].
    pub search_calls: usize,
    /// Calls to [`HarnessSession::read_window`].
    pub read_calls: usize,
    /// Calls to [`HarnessSession::query_read_only`].
    pub query_calls: usize,
    /// Calls to [`HarnessSession::list_views`].
    pub list_view_calls: usize,
    /// Calls to [`HarnessSession::search_views`].
    pub search_view_calls: usize,
    /// Calls to [`HarnessSession::render_hot`] or
    /// [`HarnessSession::render_hot_at`].
    pub render_calls: usize,
    /// Characters of hot-block text returned by render calls.
    pub injected_chars: usize,
    /// UTF-8 bytes of hot-block text returned by render calls.
    pub injected_bytes: usize,
    /// Estimated tokens of hot-block text returned by render calls, using the
    /// configured [`TokenCounter`].
    pub estimated_tokens: usize,
}

impl SessionCounters {
    fn accumulate(&mut self, other: SessionCounters) {
        self.tool_calls += other.tool_calls;
        self.search_calls += other.search_calls;
        self.read_calls += other.read_calls;
        self.query_calls += other.query_calls;
        self.list_view_calls += other.list_view_calls;
        self.search_view_calls += other.search_view_calls;
        self.render_calls += other.render_calls;
        self.injected_chars += other.injected_chars;
        self.injected_bytes += other.injected_bytes;
        self.estimated_tokens += other.estimated_tokens;
    }
}

/// Object-safe view of the read-only operations exposed to a [`Host`].
trait Backend {
    fn render_hot_at(&self, scope: &HotScope, now_ms: Option<i64>) -> Result<HotBlock>;
    fn search(&self, request: &SearchRequest) -> Result<Vec<Hit>>;
    fn read_window(&self, request: &ReadRequest) -> Result<ReadWindow>;
    fn query_read_only(&self, sql: &str, limits: QueryLimits) -> Result<QueryResult>;
    fn list_views(&self, filter: &ViewFilter) -> Result<Vec<View>>;
    fn search_views(&self, query: &ViewQuery) -> Result<Vec<ViewHit>>;
}

impl<L, R, C, H> Backend for MemorySystem<L, R, C, H>
where
    L: EventLog + ViewStore + ReadOnlySql + 'static,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    fn render_hot_at(&self, scope: &HotScope, now_ms: Option<i64>) -> Result<HotBlock> {
        MemorySystem::render_hot_at(self, scope, now_ms)
    }

    fn search(&self, request: &SearchRequest) -> Result<Vec<Hit>> {
        MemorySystem::search(self, request)
    }

    fn read_window(&self, request: &ReadRequest) -> Result<ReadWindow> {
        MemorySystem::read_window(self, request)
    }

    fn query_read_only(&self, sql: &str, limits: QueryLimits) -> Result<QueryResult> {
        MemorySystem::query_read_only(self, sql, limits)
    }

    fn list_views(&self, filter: &ViewFilter) -> Result<Vec<View>> {
        MemorySystem::list_views(self, filter)
    }

    fn search_views(&self, query: &ViewQuery) -> Result<Vec<ViewHit>> {
        MemorySystem::search_views(self, query)
    }
}

/// Read-only view of a memory system handed to a [`Host`] while answering.
///
/// Every operation counts as one tool call (even if the backend returns an
/// error). Render calls additionally accumulate injected characters, bytes and
/// estimated tokens from the returned `HotBlock.text`.
pub struct HarnessSession<'a> {
    backend: &'a dyn Backend,
    token_counter: &'a dyn TokenCounter,
    counters: SessionCounters,
}

impl<'a> HarnessSession<'a> {
    fn new(backend: &'a dyn Backend, token_counter: &'a dyn TokenCounter) -> Self {
        Self {
            backend,
            token_counter,
            counters: SessionCounters::default(),
        }
    }

    /// Counters accumulated so far.
    pub fn counters(&self) -> SessionCounters {
        self.counters
    }

    /// Render the hot block for `scope` (no expiry filtering).
    pub fn render_hot(&mut self, scope: &HotScope) -> Result<HotBlock> {
        self.render_hot_inner(scope, None)
    }

    /// Render the hot block for `scope`, filtering expired views against
    /// `now_ms` when supplied.
    pub fn render_hot_at(&mut self, scope: &HotScope, now_ms: Option<i64>) -> Result<HotBlock> {
        self.render_hot_inner(scope, now_ms)
    }

    fn render_hot_inner(&mut self, scope: &HotScope, now_ms: Option<i64>) -> Result<HotBlock> {
        self.counters.tool_calls += 1;
        self.counters.render_calls += 1;
        let block = self.backend.render_hot_at(scope, now_ms)?;
        self.counters.injected_chars += block.text.chars().count();
        self.counters.injected_bytes += block.text.len();
        self.counters.estimated_tokens += self.token_counter.count(&block.text);
        Ok(block)
    }

    /// Search the event log.
    pub fn search(&mut self, request: &SearchRequest) -> Result<Vec<Hit>> {
        self.counters.tool_calls += 1;
        self.counters.search_calls += 1;
        self.backend.search(request)
    }

    /// Read a bounded event window.
    pub fn read_window(&mut self, request: &ReadRequest) -> Result<ReadWindow> {
        self.counters.tool_calls += 1;
        self.counters.read_calls += 1;
        self.backend.read_window(request)
    }

    /// Run a guarded read-only SQL query over the documented views.
    pub fn query_read_only(&mut self, sql: &str, limits: QueryLimits) -> Result<QueryResult> {
        self.counters.tool_calls += 1;
        self.counters.query_calls += 1;
        self.backend.query_read_only(sql, limits)
    }

    /// List views matching `filter`.
    pub fn list_views(&mut self, filter: &ViewFilter) -> Result<Vec<View>> {
        self.counters.tool_calls += 1;
        self.counters.list_view_calls += 1;
        self.backend.list_views(filter)
    }

    /// Full-text search over views.
    pub fn search_views(&mut self, query: &ViewQuery) -> Result<Vec<ViewHit>> {
        self.counters.tool_calls += 1;
        self.counters.search_view_calls += 1;
        self.backend.search_views(query)
    }
}

/// Host callback: answers a prompt using the read-only [`HarnessSession`].
pub trait Host {
    /// Answer `prompt`, optionally calling session tools to inspect memory.
    fn answer(&self, session: &mut HarnessSession<'_>, prompt: &str) -> Result<Answer>;
}

/// Answer text produced by a [`Host`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// Answer text.
    pub text: String,
}

impl Answer {
    /// Create an answer from any string-like value.
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    /// Borrow the answer text.
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl From<&str> for Answer {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for Answer {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

// ---------------------------------------------------------------------------
// Cases, metrics and runs
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchMode {
    Contains,
    Exact,
}

/// Boxed answer predicate used by [`Case::with_checker`].
pub type AnswerPredicate = Box<dyn Fn(&Answer) -> bool + Send + Sync>;

/// Evaluation case: a prompt plus expected answer and optional predicate.
///
/// Substring matching is the default (`Case::new`); exact matching is
/// available with [`Case::exact`]. A checker predicate installed with
/// [`Case::with_checker`] takes precedence over the `expected` match. The
/// `question` and `expected` fields stay public and readable in every case.
pub struct Case {
    /// Prompt passed to the host.
    pub question: String,
    /// Expected answer (substring or exact text, depending on the constructor).
    pub expected: String,
    mode: MatchMode,
    predicate: Option<AnswerPredicate>,
}

impl Case {
    /// Create a case whose `expected` text must appear as a substring of the
    /// answer.
    pub fn new(question: impl Into<String>, expected: impl Into<String>) -> Self {
        Self {
            question: question.into(),
            expected: expected.into(),
            mode: MatchMode::Contains,
            predicate: None,
        }
    }

    /// Create a case whose answer must equal `expected` exactly.
    pub fn exact(question: impl Into<String>, expected: impl Into<String>) -> Self {
        Self {
            question: question.into(),
            expected: expected.into(),
            mode: MatchMode::Exact,
            predicate: None,
        }
    }

    /// Attach a custom checker predicate; it replaces the `expected` match.
    pub fn with_checker(
        mut self,
        predicate: impl Fn(&Answer) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.predicate = Some(Box::new(predicate));
        self
    }

    /// Grade an answer against this case.
    pub fn is_correct(&self, answer: &Answer) -> bool {
        if let Some(predicate) = &self.predicate {
            return predicate(answer);
        }
        match self.mode {
            MatchMode::Contains => answer.text.contains(&self.expected),
            MatchMode::Exact => answer.text == self.expected,
        }
    }
}

impl fmt::Debug for Case {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Case")
            .field("question", &self.question)
            .field("expected", &self.expected)
            .field("mode", &self.mode)
            .field("has_checker", &self.predicate.is_some())
            .finish()
    }
}

/// Aggregate metrics for one or more answered cases.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    /// Number of answered cases.
    pub answers: usize,
    /// Number of cases answered correctly.
    pub correct: usize,
    /// `correct / answers` (or `0.0` when there are no answers).
    pub accuracy: f64,
    /// Characters of hot-block text injected by render calls.
    pub injected_chars: usize,
    /// Estimated tokens of hot-block text, using the run's [`TokenCounter`].
    pub estimated_tokens: usize,
    /// Total host tool calls.
    pub tool_calls: usize,
    /// Event search calls.
    pub search_calls: usize,
    /// Event read-window calls.
    pub read_calls: usize,
    /// Guarded read-only SQL calls.
    pub query_calls: usize,
    /// Event rows currently stored in the database.
    pub events: usize,
    /// View rows currently stored in the database.
    pub views: usize,
    /// Size in bytes of the SQLite database file (0 for in-memory stores).
    pub storage_bytes: u64,
    /// Informational wall/monotonic duration only; not deterministic.
    pub elapsed_ms: u64,
}

/// Graded result for one case within a [`RunReport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseResult {
    /// Prompt that was asked.
    pub question: String,
    /// Answer returned by the host.
    pub answer: Answer,
    /// Whether the answer passed the case check.
    pub correct: bool,
}

/// Result of running one or more cases against a system.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    /// Aggregate metrics (see [`Metrics::elapsed_ms`] for the only
    /// non-deterministic field).
    pub metrics: Metrics,
    /// Answer of the last case (or the only case for [`run`]).
    pub answer: Answer,
    /// Whether every case was answered correctly (false when there are no
    /// cases).
    pub correct: bool,
    /// Per-case graded results in input order.
    pub results: Vec<CaseResult>,
    /// Raw session counters aggregated over all cases.
    pub counters: SessionCounters,
}

impl RunReport {
    /// True when every answered case was correct.
    pub fn passed(&self) -> bool {
        self.correct
    }
}

struct CaseOutcome {
    answer: Answer,
    correct: bool,
    counters: SessionCounters,
    elapsed_ms: u64,
}

fn elapsed_ms_since(started: Instant) -> u64 {
    let millis = started.elapsed().as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn storage_stats<R, C, H>(
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<(usize, usize, u64)> {
    let log = system.store();
    let (events, views) = {
        let conn = log.lock();
        let events: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
        let views: i64 = conn.query_row("SELECT COUNT(*) FROM views", [], |row| row.get(0))?;
        (events.max(0) as usize, views.max(0) as usize)
    };
    let storage_bytes = if log.is_memory() {
        0
    } else {
        std::fs::metadata(log.path()).map_or(0, |meta| meta.len())
    };
    Ok((events, views, storage_bytes))
}

fn build_metrics(
    answers: usize,
    correct: usize,
    counters: SessionCounters,
    events: usize,
    views: usize,
    storage_bytes: u64,
    elapsed_ms: u64,
) -> Metrics {
    let accuracy = if answers == 0 {
        0.0
    } else {
        correct as f64 / answers as f64
    };
    Metrics {
        answers,
        correct,
        accuracy,
        injected_chars: counters.injected_chars,
        estimated_tokens: counters.estimated_tokens,
        tool_calls: counters.tool_calls,
        search_calls: counters.search_calls,
        read_calls: counters.read_calls,
        query_calls: counters.query_calls,
        events,
        views,
        storage_bytes,
        elapsed_ms,
    }
}

fn execute_case<HostT, R, C, H>(
    case: &Case,
    host: &HostT,
    system: &MemorySystem<SqliteEventLog, R, C, H>,
    token_counter: &dyn TokenCounter,
) -> Result<CaseOutcome>
where
    HostT: Host,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let started = Instant::now();
    let mut session = HarnessSession::new(system, token_counter);
    let answer = host.answer(&mut session, &case.question)?;
    let correct = case.is_correct(&answer);
    let counters = session.counters();
    Ok(CaseOutcome {
        answer,
        correct,
        counters,
        elapsed_ms: elapsed_ms_since(started),
    })
}

/// Run one case against `system` with the default [`CharsPer4`] token counter.
///
/// The system is borrowed so it can be reused across runs. The returned
/// report's `metrics.answers` is 1 and `metrics.elapsed_ms` is informational
/// only.
pub fn run<HostT, R, C, H>(
    case: &Case,
    host: &HostT,
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<RunReport>
where
    HostT: Host,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    run_with_config(&HarnessConfig::default(), case, host, system)
}

/// Run one case against `system` with an explicit [`HarnessConfig`] (for
/// example a custom [`TokenCounter`]).
pub fn run_with_config<HostT, R, C, H>(
    config: &HarnessConfig,
    case: &Case,
    host: &HostT,
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<RunReport>
where
    HostT: Host,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let outcome = execute_case(case, host, system, config.token_counter())?;
    let (events, views, storage_bytes) = storage_stats(system)?;
    let correct_count = usize::from(outcome.correct);
    let metrics = build_metrics(
        1,
        correct_count,
        outcome.counters,
        events,
        views,
        storage_bytes,
        outcome.elapsed_ms,
    );
    Ok(RunReport {
        metrics,
        answer: outcome.answer.clone(),
        correct: outcome.correct,
        results: vec![CaseResult {
            question: case.question.clone(),
            answer: outcome.answer,
            correct: outcome.correct,
        }],
        counters: outcome.counters,
    })
}

/// Run several cases against `system` in order, aggregating metrics.
///
/// `metrics.answers` is the number of cases, `metrics.accuracy` is
/// `correct / answers`, `correct` on the report is true only when there is at
/// least one case and all cases are correct, and `answer` is the last case's
/// answer.
pub fn run_cases<HostT, R, C, H>(
    cases: &[Case],
    host: &HostT,
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<RunReport>
where
    HostT: Host,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    run_cases_with_config(&HarnessConfig::default(), cases, host, system)
}

/// Run several cases against `system` with an explicit [`HarnessConfig`].
pub fn run_cases_with_config<HostT, R, C, H>(
    config: &HarnessConfig,
    cases: &[Case],
    host: &HostT,
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<RunReport>
where
    HostT: Host,
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let started = Instant::now();
    let mut results = Vec::with_capacity(cases.len());
    let mut counters = SessionCounters::default();
    let mut correct_count = 0usize;
    let mut last_answer = Answer::default();

    for case in cases {
        let outcome = execute_case(case, host, system, config.token_counter())?;
        correct_count += usize::from(outcome.correct);
        counters.accumulate(outcome.counters);
        last_answer = outcome.answer.clone();
        results.push(CaseResult {
            question: case.question.clone(),
            answer: outcome.answer,
            correct: outcome.correct,
        });
    }

    let (events, views, storage_bytes) = storage_stats(system)?;
    let answers = cases.len();
    let metrics = build_metrics(
        answers,
        correct_count,
        counters,
        events,
        views,
        storage_bytes,
        elapsed_ms_since(started),
    );
    Ok(RunReport {
        metrics,
        answer: last_answer,
        correct: answers > 0 && correct_count == answers,
        results,
        counters,
    })
}

// ---------------------------------------------------------------------------
// Invariant checks
// ---------------------------------------------------------------------------

/// Check name for [`check_citations_resolve`].
pub const CHECK_CITATIONS: &str = "citations_resolve";
/// Check name for [`check_deterministic_render_hot`].
pub const CHECK_DETERMINISTIC_RENDER: &str = "deterministic_render_hot";
/// Check name for [`check_append_only_log`].
pub const CHECK_APPEND_ONLY_LOG: &str = "append_only_log";
/// Check name for [`check_prompt_cache`] / [`validate_prompt_cache_transition`].
pub const CHECK_PROMPT_CACHE: &str = "prompt_cache";

/// Result of one invariant check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    /// Stable check name (one of the `CHECK_*` constants).
    pub name: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Human-readable failure details or a short pass summary.
    pub detail: String,
}

/// Report containing the four invariant checks from [`verify_invariants`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantReport {
    /// Checks in a stable order: citations, deterministic render, append-only
    /// log, prompt-cache simulation.
    pub checks: Vec<CheckResult>,
}

impl InvariantReport {
    /// True when every check passed.
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|check| check.passed)
    }

    /// Look up a check by its name.
    pub fn check(&self, name: &str) -> Option<&CheckResult> {
        self.checks.iter().find(|check| check.name == name)
    }

    /// Iterate over failed checks.
    pub fn failed(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks.iter().filter(|check| !check.passed)
    }
}

const PROBE_SESSION: &str = "harness-invariant-probe";
const PROBE_KEY_APPEND_1: &str = "harness-invariant:append-probe:1";
const PROBE_KEY_APPEND_2: &str = "harness-invariant:append-probe:2";
const PROBE_KEY_CONTEXT_UPDATE: &str = "harness-invariant:context-update";

/// Boilerplate allowance for headings, the `## Memory` header and `- +N more`
/// omission lines when checking total rendered size.
const RENDER_BOILERPLATE_ALLOWANCE: usize = 512;

const PROMPT_CACHE_SYSTEM_PROMPT: &str = "You are an agent with deterministic memory. \
     Never rewrite the system prompt to change L0 memory; append context updates instead.\n";
const PROMPT_CACHE_TOOL_SURFACE: &str = "tools: render_hot, search, read_window, \
     query_read_only, list_views, search_views\n";
const PROMPT_CACHE_MESSAGE: &str = "user: run the invariant probe";

/// Verify every view citation resolves in L2.
///
/// Delegates to [`SqliteEventLog::verify_citations`] and fails with the
/// reported problems (dangling event ids, empty ranges, malformed shapes) when
/// any row is unhealthy.
pub fn check_citations_resolve<R, C, H>(
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<CheckResult>
where
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let problems = system.store().verify_citations()?;
    if problems.is_empty() {
        Ok(CheckResult {
            name: CHECK_CITATIONS.to_owned(),
            passed: true,
            detail: "all citation rows resolve in the event log".to_owned(),
        })
    } else {
        Ok(CheckResult {
            name: CHECK_CITATIONS.to_owned(),
            passed: false,
            detail: problems.join("; "),
        })
    }
}

fn collect_views<R, C, H>(system: &MemorySystem<SqliteEventLog, R, C, H>) -> Result<Vec<View>>
where
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    system.list_views(&ViewFilter {
        include_stale: true,
        ..ViewFilter::default()
    })
}

fn probe_scopes(views: &[View]) -> Vec<HotScope> {
    let mut projects = BTreeSet::new();
    let mut sessions = BTreeSet::new();
    for view in views {
        if let Some(project_id) = &view.project_id {
            projects.insert(project_id.0.clone());
        }
        if view.scope == Scope::Session
            && let Some(session_id) = &view.session_id
        {
            sessions.insert(session_id.0.clone());
        }
    }

    let mut scopes = Vec::new();
    if projects.is_empty() {
        scopes.push(HotScope {
            user: true,
            project: false,
            project_id: None,
            session_id: None,
            kinds: None,
        });
    } else {
        for project in projects {
            scopes.push(HotScope {
                user: true,
                project: true,
                project_id: Some(ProjectId::new(project)),
                session_id: None,
                kinds: None,
            });
        }
    }
    for session in sessions {
        scopes.push(HotScope {
            user: false,
            project: false,
            project_id: None,
            session_id: Some(SessionKey::new(session)),
            kinds: None,
        });
    }
    scopes
}

fn scope_label(scope: &HotScope) -> String {
    let mut parts = Vec::new();
    if scope.user {
        parts.push("user".to_owned());
    }
    if scope.project {
        let project = scope
            .project_id
            .as_ref()
            .map_or("?", |project| project.0.as_str());
        parts.push(format!("project({project})"));
    }
    if let Some(session) = &scope.session_id {
        parts.push(format!("session({})", session.0));
    }
    if parts.is_empty() {
        "empty".to_owned()
    } else {
        parts.join("+")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SectionCosts {
    user: usize,
    project: usize,
}

fn section_line_costs(text: &str) -> SectionCosts {
    let mut costs = SectionCosts::default();
    let mut section: Option<Scope> = None;
    for segment in text.split_inclusive('\n') {
        let chars = segment.chars().count();
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let line = line.strip_suffix('\r').unwrap_or(line);
        match line {
            "## Memory" => {
                section = None;
                continue;
            }
            "### User (who you are)" => {
                section = Some(Scope::User);
                continue;
            }
            "### Project (this codebase)" => {
                section = Some(Scope::Project);
                continue;
            }
            _ => {}
        }
        if line.is_empty() || is_omission_line(line) {
            continue;
        }
        if line.starts_with("- ") {
            let cost = chars.saturating_sub(2);
            match section {
                Some(Scope::User) => costs.user += cost,
                Some(Scope::Project) => costs.project += cost,
                _ => {}
            }
        }
    }
    costs
}

fn is_omission_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("- +") else {
        return false;
    };
    let digits_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    digits_len > 0 && rest.get(digits_len..) == Some(" more (use memory search)")
}

fn check_block_budget(
    label: &str,
    block: &HotBlock,
    total_budget: usize,
    failures: &mut Vec<String>,
) {
    let text_chars = block.text.chars().count();
    if block.chars != text_chars {
        failures.push(format!(
            "{label}: HotBlock.chars {} does not match rendered text chars {text_chars}",
            block.chars
        ));
    }
    let costs = section_line_costs(&block.text);
    if costs.user > DEFAULT_USER_CHARS {
        failures.push(format!(
            "{label}: user section lines use {} chars, budget is {DEFAULT_USER_CHARS}",
            costs.user
        ));
    }
    if costs.project > DEFAULT_PROJECT_CHARS {
        failures.push(format!(
            "{label}: project section lines use {} chars, budget is {DEFAULT_PROJECT_CHARS}",
            costs.project
        ));
    }
    if text_chars > total_budget {
        failures.push(format!(
            "{label}: rendered block uses {text_chars} chars, total allowance is {total_budget}"
        ));
    }
}

/// Verify deterministic hot rendering and per-scope budgets.
///
/// For every deterministic probe scope derived from the stored views (user +
/// each project, plus each session scope) this check:
/// - renders `render_hot` repeatedly, advancing a [`FixedClock`] between
///   calls, and requires byte-identical `HotBlock`s (text, chars, included
///   ids and omitted count);
/// - requires `render_hot_at(scope, None)` to match `render_hot(scope)`;
/// - when no view has an `expires_at`, requires `render_hot_at` with several
///   `now_ms` values to match as well;
/// - verifies `block.chars == block.text.chars().count()` and that user /
///   project rendered line costs respect [`DEFAULT_USER_CHARS`] and
///   [`DEFAULT_PROJECT_CHARS`], with a small [`RENDER_BOILERPLATE_ALLOWANCE`]
///   for headings/headers/omission lines on the total size.
///
/// Systems using [`crate::NoHotRenderer`] trivially pass. A renderer
/// configured with larger budgets than the presets is reported as over
/// budget by design.
pub fn check_deterministic_render_hot<R, C, H>(
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<CheckResult>
where
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let views = collect_views(system)?;
    let no_expiry = views.iter().all(|view| view.expires_at.is_none());
    let scopes = probe_scopes(&views);
    let clock = FixedClock::new(0, 1_000);
    let total_budget = DEFAULT_USER_CHARS + DEFAULT_PROJECT_CHARS + RENDER_BOILERPLATE_ALLOWANCE;
    let mut failures: Vec<String> = Vec::new();

    for scope in &scopes {
        let label = scope_label(scope);
        let baseline = system.render_hot(scope)?;
        check_block_budget(&label, &baseline, total_budget, &mut failures);

        for _ in 0..2 {
            let tick = clock.now_ms();
            let block = system.render_hot(scope)?;
            if block != baseline {
                failures.push(format!(
                    "{label}: render_hot changed after clock tick {tick}; repeated calls must be byte-identical"
                ));
                break;
            }
        }

        let at_none = system.render_hot_at(scope, None)?;
        if at_none != baseline {
            failures.push(format!(
                "{label}: render_hot_at(None) differs from render_hot"
            ));
        }

        if no_expiry {
            for now in [0i64, 1_000, 250_000, -1_000] {
                let block = system.render_hot_at(scope, Some(now))?;
                if block != baseline {
                    failures.push(format!(
                        "{label}: render_hot_at(Some({now})) differs even though no view has expires_at"
                    ));
                    break;
                }
            }
        }
    }

    let name = CHECK_DETERMINISTIC_RENDER.to_owned();
    if failures.is_empty() {
        Ok(CheckResult {
            name,
            passed: true,
            detail: format!(
                "{} probe scope(s) rendered identically across repeated calls and clock ticks and stayed within budgets",
                scopes.len()
            ),
        })
    } else {
        Ok(CheckResult {
            name,
            passed: false,
            detail: failures.join("; "),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EventRow {
    id: i64,
    session_id: String,
    project_id: Option<String>,
    seq: i64,
    ts_ms: i64,
    kind: String,
    role: Option<String>,
    title: Option<String>,
    text: String,
    payload: String,
    dedupe_key: Option<String>,
}

fn snapshot_events(log: &SqliteEventLog) -> Result<Vec<EventRow>> {
    let conn = log.lock();
    let mut stmt = conn.prepare(
        "SELECT id, session_id, project_id, seq, ts_ms, kind, role, title, text, payload, dedupe_key
         FROM events ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(EventRow {
            id: row.get(0)?,
            session_id: row.get(1)?,
            project_id: row.get(2)?,
            seq: row.get(3)?,
            ts_ms: row.get(4)?,
            kind: row.get(5)?,
            role: row.get(6)?,
            title: row.get(7)?,
            text: row.get(8)?,
            payload: row.get(9)?,
            dedupe_key: row.get(10)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Verify the L2 log behaves as append-only storage.
///
/// This check appends two deterministic probe events (with fixed dedupe keys
/// in the `harness-invariant-probe` session), snapshots every stored event row
/// before and after, and verifies:
/// - existing rows are unchanged and byte-identical (all columns, including
///   row ids and serialized payloads);
/// - the two probes get monotonically increasing per-session sequence numbers;
/// - appending the first probe again with the same dedupe key returns the
///   existing event and leaves the stored rows unchanged.
///
/// Probe events use fixed dedupe keys, so calling this check repeatedly (or
/// sharing a database across systems) adds at most two events once and is
/// idempotent afterwards.
pub fn check_append_only_log<R, C, H>(
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<CheckResult>
where
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let log = system.store();
    let before = snapshot_events(log)?;
    let probe_1 = NewEvent::new()
        .session_id(PROBE_SESSION)
        .ts_ms(0)
        .kind(EventKind::CONTEXT_UPDATE)
        .title("append-only probe 1")
        .text("harness append-only probe 1")
        .dedupe_key(PROBE_KEY_APPEND_1);
    let probe_2 = NewEvent::new()
        .session_id(PROBE_SESSION)
        .ts_ms(0)
        .kind(EventKind::CONTEXT_UPDATE)
        .title("append-only probe 2")
        .text("harness append-only probe 2")
        .dedupe_key(PROBE_KEY_APPEND_2);

    let first = system.append(probe_1.clone())?;
    let second = system.append(probe_2)?;
    let after_append = snapshot_events(log)?;
    let duplicate = system.append(probe_1)?;
    let after_duplicate = snapshot_events(log)?;

    let mut failure: Option<String> = None;
    if after_append.get(..before.len()) != Some(before.as_slice()) {
        failure = Some("existing event rows changed or disappeared after append".to_owned());
    }
    if failure.is_none() {
        let new_rows = &after_append[before.len()..];
        if new_rows.len() > 2 {
            failure = Some(format!(
                "append added {} rows for two probe events",
                new_rows.len()
            ));
        } else {
            for row in new_rows {
                let known_key = matches!(
                    row.dedupe_key.as_deref(),
                    Some(PROBE_KEY_APPEND_1) | Some(PROBE_KEY_APPEND_2)
                );
                if row.session_id != PROBE_SESSION || !known_key {
                    failure = Some(format!(
                        "append inserted an unexpected event row id {}",
                        row.id
                    ));
                    break;
                }
            }
        }
    }
    if failure.is_none() && second.seq <= first.seq {
        failure = Some(format!(
            "probe sequence numbers are not monotonic ({} then {})",
            first.seq, second.seq
        ));
    }
    if failure.is_none() {
        let has_first = after_append
            .iter()
            .any(|row| row.id == first.id.0 && row.seq == first.seq as i64);
        let has_second = after_append
            .iter()
            .any(|row| row.id == second.id.0 && row.seq == second.seq as i64);
        if !has_first || !has_second {
            failure =
                Some("appended probe events were not found in the stored snapshot".to_owned());
        }
    }
    if failure.is_none() && duplicate != first {
        failure = Some("duplicate dedupe key did not return the existing event".to_owned());
    }
    if failure.is_none() && after_duplicate != after_append {
        failure = Some("duplicate dedupe key changed stored event rows".to_owned());
    }

    let name = CHECK_APPEND_ONLY_LOG.to_owned();
    match failure {
        Some(detail) => Ok(CheckResult {
            name,
            passed: false,
            detail,
        }),
        None => Ok(CheckResult {
            name,
            passed: true,
            detail: format!(
                "stored rows unchanged ({} -> {}), probe seqs {} and {} monotonic, duplicate dedupe key idempotent",
                before.len(),
                after_append.len(),
                first.seq,
                second.seq
            ),
        }),
    }
}

/// Kind of an entry in a simulated [`PromptTranscript`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranscriptEntryKind {
    /// Immutable system prompt prefix.
    SystemPrompt,
    /// Immutable tool surface definition.
    ToolSurface,
    /// Append-only simulated conversation message.
    Message,
    /// Appended update carrying a new L0 hot block (or its diff).
    ContextUpdate,
}

/// One entry in a simulated prompt transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    /// Entry kind.
    pub kind: TranscriptEntryKind,
    /// Entry payload (byte-compared by the prompt-cache check).
    pub content: String,
}

/// Deterministic simulator of a prompt transcript used to check prompt-cache
/// invariants: fixed system prompt and tool surface followed by append-only
/// messages and appended context updates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptTranscript {
    entries: Vec<TranscriptEntry>,
}

impl PromptTranscript {
    /// Start a transcript with a fixed system prompt and tool surface.
    pub fn new(system_prompt: impl Into<String>, tool_surface: impl Into<String>) -> Self {
        Self {
            entries: vec![
                TranscriptEntry {
                    kind: TranscriptEntryKind::SystemPrompt,
                    content: system_prompt.into(),
                },
                TranscriptEntry {
                    kind: TranscriptEntryKind::ToolSurface,
                    content: tool_surface.into(),
                },
            ],
        }
    }

    /// Build a transcript from raw entries.
    ///
    /// Useful for representing a deliberately violating transcript (for
    /// example one with a rewritten system prompt) when testing
    /// [`validate_prompt_cache_transition`].
    pub fn from_entries(entries: Vec<TranscriptEntry>) -> Self {
        Self { entries }
    }

    /// Entries in transcript order.
    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when the transcript has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Append a simulated conversation message.
    pub fn append_message(&mut self, content: impl Into<String>) {
        self.entries.push(TranscriptEntry {
            kind: TranscriptEntryKind::Message,
            content: content.into(),
        });
    }

    /// Append an L0 context update entry.
    pub fn append_context_update(&mut self, content: impl Into<String>) {
        self.entries.push(TranscriptEntry {
            kind: TranscriptEntryKind::ContextUpdate,
            content: content.into(),
        });
    }

    /// Render the transcript to a single string for simulation/debugging.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            out.push_str(&entry.content);
            if !entry.content.ends_with('\n') {
                out.push('\n');
            }
        }
        out
    }
}

/// Validate a transcript transition against prompt-cache invariants.
///
/// Passes when:
/// - `after` starts with `before` byte-for-byte (append-only transcript);
/// - the system prompt entry at index 0 still equals `system_prompt` and the
///   tool surface entry at index 1 still equals `tool_surface`;
/// - no further system-prompt or tool-surface entries were appended;
/// - all appended entries are messages or context updates;
/// - when `expected_context_update` is `Some`, the last appended entry is a
///   `context_update` carrying exactly that payload (the new L0 block/diff).
pub fn validate_prompt_cache_transition(
    before: &PromptTranscript,
    after: &PromptTranscript,
    system_prompt: &str,
    tool_surface: &str,
    expected_context_update: Option<&str>,
) -> CheckResult {
    let name = CHECK_PROMPT_CACHE.to_owned();
    let fail = |detail: String| CheckResult {
        name: name.clone(),
        passed: false,
        detail,
    };
    let before_entries = before.entries();
    let after_entries = after.entries();

    if after_entries.get(..before_entries.len()) != Some(before_entries) {
        return fail(format!(
            "earlier transcript entries were rewritten or removed (before {} entries, after {})",
            before_entries.len(),
            after_entries.len()
        ));
    }
    match after_entries.first() {
        Some(entry)
            if entry.kind == TranscriptEntryKind::SystemPrompt
                && entry.content == system_prompt => {}
        _ => return fail("system prompt entry is missing or was rewritten".to_owned()),
    }
    match after_entries.get(1) {
        Some(entry)
            if entry.kind == TranscriptEntryKind::ToolSurface && entry.content == tool_surface => {}
        _ => return fail("tool surface entry is missing or was rewritten".to_owned()),
    }
    if after_entries[2..].iter().any(|entry| {
        matches!(
            entry.kind,
            TranscriptEntryKind::SystemPrompt | TranscriptEntryKind::ToolSurface
        )
    }) {
        return fail("system prompt or tool surface changed after the fixed prefix".to_owned());
    }

    let new_entries = &after_entries[before_entries.len()..];
    if !new_entries.iter().all(|entry| {
        matches!(
            entry.kind,
            TranscriptEntryKind::Message | TranscriptEntryKind::ContextUpdate
        )
    }) {
        return fail("appended entries must be messages or context updates".to_owned());
    }
    if let Some(expected) = expected_context_update {
        let Some(last) = new_entries.last() else {
            return fail("no context-update entry was appended for the new L0 block".to_owned());
        };
        if last.kind != TranscriptEntryKind::ContextUpdate || last.content != expected {
            return fail(
                "appended L0 change is not a context-update entry carrying the new block"
                    .to_owned(),
            );
        }
    }

    CheckResult {
        name,
        passed: true,
        detail: format!(
            "transcript append-only ({} -> {} entries); system prompt and tool surface unchanged; L0 change appended as context update",
            before_entries.len(),
            after_entries.len()
        ),
    }
}

/// Simulate a prompt-cache interaction against the system.
///
/// The check builds a [`PromptTranscript`] with a fixed system prompt and tool
/// surface, records the initial L0 block, appends a deterministic probe event
/// to L2 (dedupe-keyed, so repeated runs are idempotent), renders L0 again,
/// and appends the new block as a `context_update` entry. The transition is
/// then validated with [`validate_prompt_cache_transition`].
pub fn check_prompt_cache<R, C, H>(
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<CheckResult>
where
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let views = collect_views(system)?;
    let scope = probe_scopes(&views).into_iter().next().unwrap_or_default();
    let first_block = system.render_hot(&scope)?;

    let mut transcript =
        PromptTranscript::new(PROMPT_CACHE_SYSTEM_PROMPT, PROMPT_CACHE_TOOL_SURFACE);
    transcript.append_message(PROMPT_CACHE_MESSAGE);
    transcript.append_context_update(first_block.text.clone());
    let before = transcript.clone();

    system.append(
        NewEvent::new()
            .session_id(PROBE_SESSION)
            .ts_ms(0)
            .kind(EventKind::CONTEXT_UPDATE)
            .title("invariant context update")
            .text("L0 context update probe")
            .payload(serde_json::json!({"invariant": "prompt_cache"}))
            .dedupe_key(PROBE_KEY_CONTEXT_UPDATE),
    )?;

    let second_block = system.render_hot(&scope)?;
    transcript.append_context_update(second_block.text.clone());

    Ok(validate_prompt_cache_transition(
        &before,
        &transcript,
        PROMPT_CACHE_SYSTEM_PROMPT,
        PROMPT_CACHE_TOOL_SURFACE,
        Some(second_block.text.as_str()),
    ))
}

/// Run all four invariant checks against `system`.
///
/// Checks are returned in a stable order: [`CHECK_CITATIONS`],
/// [`CHECK_DETERMINISTIC_RENDER`], [`CHECK_APPEND_ONLY_LOG`],
/// [`CHECK_PROMPT_CACHE`]. Note that the append-only and prompt-cache checks
/// append deterministic probe events to the log.
pub fn verify_invariants<R, C, H>(
    system: &MemorySystem<SqliteEventLog, R, C, H>,
) -> Result<InvariantReport>
where
    R: Retrieval,
    C: Consolidation,
    H: HotRenderer,
{
    let checks = vec![
        check_citations_resolve(system)?,
        check_deterministic_render_hot(system)?,
        check_append_only_log(system)?,
        check_prompt_cache(system)?,
    ];
    Ok(InvariantReport { checks })
}
