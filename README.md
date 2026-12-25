<p align="center">
  <img src="./event-memory.png" alt="event-memory logo" width="320">
</p>

# event-memory

A layered agent memory library in Rust, built on an invariant substrate:

- **L2 — event log:** an append-only log of session events (`events`), full-text searchable with SQLite FTS5, with an optional guarded read-only SQL endpoint.
- **L1 — derived views:** citable `View`s (`views` + `citations`) pointing back into L2. Views can be summaries, facts, decision notes, wiki pages or episode indexes, and carry a version, source, stale marker and optional expiry.
- **L0 — hot block:** deterministic, budgeted rendering of views into a small Markdown block for prompt injection.

Storage, retrieval, consolidation and rendering are replaceable policies composed into a `MemorySystem`. The core is synchronous, blocking, local-first and deterministic: no Nigiri, Lua, UI, provider, async-runtime, network, model or embedding dependencies. Callers that need async use their own worker threads / `spawn_blocking`.

## Features and dependencies

```toml
[dependencies]
event-memory = { path = "..." }              # default = ["sqlite"]
# event-memory = { path = "...", features = ["harness"] }
```

- `sqlite` *(default)* — the `SqliteEventLog` reference backend using `rusqlite 0.41` (`bundled`, `hooks`).
- `harness` — deterministic experiment fixtures, fixed clock, host callbacks, metrics and invariant checks. Implies `sqlite`.

The core (model, traits, `BudgetedRenderer`, `NoHotRenderer`, ingest types/helpers, `MemorySystem`) compiles with `--no-default-features`. Other dependencies: `serde 1`, `serde_json 1`, `thiserror 2`, `jiff 1`; `tempfile 3` is dev-only. Edition 2024, `rust-version = "1.99"`.

## Quick start

See `examples/basic.rs` (`cargo run --example basic`) for open → JSONL ingest → search/read → `put_view` → `render_hot` → guarded SQL.

```rust
use event_memory::{
    BudgetedRenderer, Config, EventLog, Fts5Retrieval, HotScope, MemorySystem,
    NewEvent, NewView, NoConsolidation, SqliteEventLog, ViewKind, ViewStore,
};

let log = SqliteEventLog::open("memory.db", Config::default())?;
let event = log.append(
    NewEvent::new()
        .session_id("s1")
        .ts_ms(1_000)
        .title("Fix build")
        .text("The build failed because the cache was stale."),
)?;

let view = log.put_view(
    NewView::new("fact:build-cache", ViewKind::FACT, "Build cache")
        .body("Clear the cache when CI fails.")
        .citation(event_memory::Citation::event(event.id))
        .created_at_ms(2_000)
        .updated_at_ms(2_000),
)?;

let system = MemorySystem::new(
    log.clone(),
    Fts5Retrieval::new(log),
    NoConsolidation,
    BudgetedRenderer::new(2_200, 1_375),
);
let block = system.render_hot(&HotScope { user: true, ..HotScope::default() })?;
assert!(block.included.contains(&view.id));
```

Convenience presets build the same composed system with replaceable policies:

| Preset | Retrieval | Consolidation | Hot renderer |
| --- | --- | --- | --- |
| `raw_log(log)` | `Fts5Retrieval` | `NoConsolidation` | `NoHotRenderer` |
| `fact_store(log)` | `Fts5Retrieval` | `NoConsolidation` | `BudgetedRenderer::new(2_200, 1_375)` |
| `layered(log, consolidator)` | `Fts5Retrieval` | host choice (`SessionSummaryConsolidator`, `CallbackConsolidator`, ...) | `BudgetedRenderer::new(2_200, 1_375)` |

## Core model and traits

- Ids/newtypes: `EventId`, `SessionKey`, `ProjectId`, `ViewId` (slug-like `[A-Za-z0-9._:-]{1,128}`).
- Open string newtypes with built-in associated constants and `From<&str>`/`Display`: `EventKind` (`MESSAGE`, `TOOL_CALL`, `TOOL_RESULT`, `CONTEXT_UPDATE`, `MEMORY_WRITE`, `LIFECYCLE`), `ViewKind` (`FACT`, `SUMMARY`, `WIKI_PAGE`, `EPISODE_INDEX`, `DECISION`), `ViewSource` (`AGENT`, `REVIEW`, `DREAMER`, `HUMAN`, `MIGRATED`). Hosts can add their own values.
- `Scope { User, Project, Session }`, `Role { User, Assistant, Tool, System, Other(String) }`.
- `Event` / `NewEvent` (owned, with builder helpers), `View` / `NewView`, `Citation` (`Citation::event(id)`, `Citation::range(session, from, to)`, `.with_span(start, end)`).
- Request/response types: `SearchRequest`/`Hit`, `ReadTarget`/`ReadRequest`/`ReadWindow`, `ViewFilter`/`ViewQuery`/`ViewHit`, `QueryLimits`/`QueryResult`, `HotScope`/`HotBlock`, `Config`, `ForgetMode`/`ForgetReport`.
- Traits: `EventLog`, `ViewStore`, `Retrieval`, `Consolidation`, `HotRenderer`, and optional `ReadOnlySql` (guarded SQL is a capability of the SQLite backend, not required by the core). `mark_stale` takes the timestamp from the caller; the crate never reads the wall clock.

## SQLite backend

`SqliteEventLog::open(path, config)` (also `open_in_memory`) creates parent directories if needed, opens in WAL mode with a busy timeout and foreign keys, and applies ordered, additive, idempotent migrations tracked in `schema_version`. Existing unrelated tables (for example Nigiri's `facts`) are untouched; the backend owns only:

- `events` (+ `UNIQUE(session_id, seq)`, partial unique index on `dedupe_key`, and indexes on project/time/kind/ts) and `events_fts` (`title, text`, `unicode61`, external content) with triggers.
- `views` (id, scope check, project/session, kind, title, body, JSON tags, source, version, timestamps, stale fields, expiry), `view_fts` over `title, body, tags`, and indexes on `(scope, project_id)` and `kind`.
- `citations` (`view_id, idx, event_id, session_id, from_seq, to_seq, span_start, span_end`) with cascading FKs and indexes.
- `ingest_cursors` (`source_key, path, offset, line_no, prefix_fnv64`).
- Documented views: `v_events`, `v_sessions` (one row per session with project, time range, event count and seq range), `v_views`, `v_citations`.

**Append semantics:** `seq: Some(n)` inserts at `n`; `None` assigns `max(seq) + 1` for the session (starting at 1). Sequence is unique and monotonic per session; appending an existing or out-of-order `seq` is `Error::Conflict`. A duplicate `dedupe_key` returns the existing `Event` idempotently (idempotent ingest). Payloads are stored as lossless JSON text and round-trip exactly. Appends never update or delete rows.

**Search semantics:** FTS5 `MATCH` with `bm25` (title weighted higher) over `events_fts`, filters `session_id`, `project_id`, `kind`, `role`, `since_ms`, `until_ms`, limit clamped by `Config::default_search_limit` / `max_search_limit`. User tokens are quoted and escaped (`"` → `""`) and joined with `OR`; no raw FTS syntax is accepted. If FTS returns no hits, or the query has no tokenizable content (punctuation-heavy strings or identifiers), a `LIKE ... ESCAPE '\'` fallback runs over `title`/`text` (escaping `%`, `_`, `\`) newest-first. Snippets are centered on the first match and bounded by `snippet_chars` (default 160). View search mirrors this over `view_fts` and `ViewQuery`/`ViewFilter`.

**Read windows:** `ReadTarget::Event(id)` reads one event; `Around { event_id, before, after }` reads neighbours in the same session; `Range { session_id, from_seq, to_seq }` reads an inclusive sequence range; `Recent { session_id, limit }` reads the most recent events in ascending sequence order. Missing events/sessions return `Error::NotFound`. `max_events` and `max_bytes` are clamped by `Config::read_max_events` (50) and `read_max_bytes` (64 KiB); byte size charges title + text + non-null payload JSON. If the next event would exceed a cap, reading stops and `has_more = true`. If no event fits at all, the first event is included with its text truncated to the byte budget and `has_more = true`; if its non-text fields alone exceed `max_bytes`, reading returns `Error::InvalidInput`.

**Views and citations:** `put_view` runs in one transaction. It validates the id, scope consistency (`Project` needs `project_id`, `Session` needs `session_id`, `User` must not set either), and every citation: a single-event citation must resolve to an existing event (optional span must be in bounds and ordered), and a sequence range needs `from_seq <= to_seq` with at least one matching event; malformed shapes are `Error::InvalidCitation`, unresolved targets are `Error::CitationMissing`. A new id starts at `version = 1`; an existing id increments `version`, preserves `created_at_ms`, updates `updated_at_ms`, replaces citations and clears stale fields. Timestamps are caller-supplied: `created_at_ms` / `updated_at_ms` default to the other or `0` (`put_view` never reads the clock). `list_views` applies filters and orders by `(updated_at_ms DESC, id ASC)`; stale views are hidden unless `include_stale`. `mark_stale(id, reason, at_ms)` and `delete_view(id)` return `NotFound` only for `mark_stale`; `delete_view` returns whether a row was deleted.

**Forgetting:** `forget_session(session_id, ForgetMode::MarkStale | DeleteViews)` is explicitly user-triggered and atomic. It deletes the session's events and citations (including range citations keyed by session) and returns `ForgetReport { events, citations, views_staled, views_deleted }`. `MarkStale` keeps referencing and session-scoped views but marks them stale at a deterministic timestamp (`MAX(ts_ms)` of the forgotten events, or 0) with reason `session {id} forgotten`; `DeleteViews` deletes referencing and session-scoped views instead. `verify_citations()` returns descriptions of dangling or malformed citations for invariant checks.

### Guarded read-only SQL

`SqliteEventLog::query_read_only(sql, limits)` (also via `ReadOnlySql` and `MemorySystem`) verifies its canonical database file path and file identity still match the opened handle (refusing a replaced or missing file), then opens a fresh `SQLITE_OPEN_READ_ONLY` connection per call, sets `PRAGMA query_only=ON`, and installs a rusqlite authorizer. It allows:

- `SELECT` and recursive CTEs, and reads whose accessor is an allowed documented view (`v_events`, `v_sessions`, `v_views`, `v_citations`, configurable in `Config::allowed_sql_views`), or whose target is itself an allowed view when accessed directly.
- A fixed allowlist of safe functions (aggregates, string/blob helpers, basic JSON helpers), case-insensitive.

It denies raw tables (`events`, `views`, `citations`, `ingest_cursors`, `facts`), FTS shadow tables, `sqlite_master`/`sqlite_schema`, writes, DDL, `PRAGMA`, `ATTACH`/`DETACH`, transactions/savepoints, `REINDEX`, `ANALYZE`, `load_extension`, `readfile`, `writefile`, `edit`, `fts3_tokenizer`, unknown functions, and multiple statements. Only a single read-only statement is accepted (`stmt.readonly()`). A progress handler enforces `timeout_ms` (mapping interruptions to `Error::QueryTimeout`). Rows are materialized as JSON (`NULL`, integers, reals, lossy UTF-8 text, blobs as lowercase hex) under effective limits `min(requested, Config::query)` (defaults: 100 rows, 64 KiB, 1 000 ms); `QueryResult.truncated` reports row or byte truncation. In-memory databases return `Error::Unsupported`. `read_only_sql_help()` returns the documented view columns, allowed shapes, limits and disallowed operations for prompts/UI.

## Generic JSONL ingest

`JsonlSource { path, source_key?, skip_invalid }`, `JsonlRecord { line_no, byte_offset, value }`, `JsonlMapper::map`, and `SqliteEventLog::ingest_jsonl(source, mapper) -> IngestReport` stream a JSONL file into the log. The crate never parses host formats (for example Nigiri's session JSONL); the host supplies the mapper.

- Cursor resume per `source_key` (defaults to the canonical path) via `ingest_cursors` (`offset`, `line_no`, FNV-1a 64-bit fingerprint of the consumed prefix, stored as 16 hex chars). If the file is shorter than the cursor offset or the prefix fingerprint mismatches, the cursor resets to 0; dedupe keys keep replays idempotent.
- Blank lines are skipped. Invalid JSON produces a line-numbered error unless `skip_invalid` is set. Mapper errors propagate.
- Dedupe keys: mapper-supplied `dedupe_key` wins; otherwise the ingester sets `jsonl:{source_key}:{line_no}:{fnv64(raw_line)}` (appending `:{index}` only when one record yields multiple keyless events).
- Events and the cursor upsert commit in one transaction: any error rolls back both, so the cursor never advances past uncommitted records. Re-running after a failure re-reads the range and dedupe returns existing events.
- `IngestReport { source_key, records_read, events_appended, events_skipped, bytes_before, bytes_after }`: `records_read` counts non-blank lines attempted (including invalid lines skipped via `skip_invalid`), `events_appended` counts inserted rows, and `events_skipped` counts already-present dedupe keys plus invalid lines skipped.

## Rendering, `MemorySystem` and policies

`BudgetedRenderer::new(project_chars, user_chars)` implements deterministic hot rendering with no clock or randomness:

- Views are sorted `(updated_at_ms DESC, id ASC)` by the renderer. `Scope::User` views render under `### User (who you are)`; `Project` and `Session` views under `### Project (this codebase)`; the block begins `## Memory`. Each line is `- {title}: {collapsed body}` plus ` [cites e12,e15]` (event ids and session ranges, deduplicated in order) when the view has citations. Bodies collapse whitespace/newlines onto one line. Views that do not fit are skipped; each section with omitted views appends `- +N more (use memory search)`.
- Accounting (documented in `src/render.rs`): per-scope budgets count rendered view line characters (title, body, marker, newline), not headings or boilerplate. The `budget` argument caps the total line characters across sections; with `usize::MAX` the configured per-scope budgets apply. `HotBlock` reports `text`, `chars`, `included` view ids in render order, and `omitted` count. No views renders an empty block. The Nigiri-compatible preset uses `2_200` project / `1_375` user chars.
- `NoHotRenderer` always returns an empty block.
- `HotScope { user, project_id?, project, session_id?, kinds? }` selects views for `MemorySystem::render_hot` / `render_hot_at(scope, now_ms)`. Stale views are excluded; `expires_at` is honored only when the caller supplies `now_ms` (`expires_at <= now_ms` are dropped), never by reading the clock.
- `MemorySystem<L, R, C, H> { log, retrieval, consolidation, renderer }` delegates append/get/read/search/view/stale/delete/search_views, `consolidate` (rebuild then persist views via `put_view`), `render_hot`, and `query_read_only` when `L: ReadOnlySql`. `with_retrieval`, `with_consolidation`, `with_hot_renderer` swap policies.
- `Fts5Retrieval` wraps a cloned `SqliteEventLog`. Consolidation options: `NoConsolidation`, `SessionSummaryConsolidator::new(session_id)` (deterministic `summary:{session}` view with title from the first message/title, event count, time and seq ranges, kind counts and a session range citation), and `CallbackConsolidator::new(closure)` for host-driven review/dreaming; the crate makes no model calls.

## Deterministic experiment harness (`harness` feature)

`event_memory::harness` contains no network or model calls; all nondeterminism comes from host callbacks, and `elapsed_ms` is informational only.

- `Clock { now_ms() }` and `FixedClock::new(start_ms, step_ms)` (advances deterministically per call; `step_ms = 0` keeps it fixed).
- `Fixture`: owns an internal temporary directory and SQLite database (`new`, `open(Config)`, `path`, `log`, `append`, `push_message`, `push_tool_call`, `push_tool_result`, `push_context_update`, `push_memory_write`, `put_view`, `put_user_fact`, `put_project_fact`, `put_session_summary`, `install_default_scenario`). The default scenario has two sessions, all event kinds and three cited views.
- `Host { answer(&self, session: &mut HarnessSession<'_>, prompt: &str) -> Result<Answer> }`. `HarnessSession` wraps `render_hot`/`render_hot_at`/`search`/`read_window`/`query_read_only`/`list_views`/`search_views` and meters tool calls, injected chars/bytes and estimated tokens. `TokenCounter` defaults to `CharsPer4` (ceil(chars/4)).
- `Case` (`new` substring, `exact`, `with_checker` predicate), `Metrics { answers, correct, accuracy, injected_chars, estimated_tokens, tool_calls, search_calls, read_calls, query_calls, events, views, storage_bytes, elapsed_ms }`, `RunReport`, and `run` / `run_with_config` / `run_cases` / `run_cases_with_config` with `HarnessConfig` (token counter injection).
- `verify_invariants(system) -> InvariantReport { checks: Vec<CheckResult> }` with `passed()` and four checks (`CHECK_CITATIONS`, `CHECK_DETERMINISTIC_RENDER`, `CHECK_APPEND_ONLY_LOG`, `CHECK_PROMPT_CACHE`): every view citation resolves; `render_hot` is byte-identical on repeated calls, independent of a changing `FixedClock`, and within per-scope budgets; L2 is append-only (prefix rows byte-identical after appends, sequence monotonic, duplicate dedupe keys idempotent); and a prompt-cache simulation keeps the tool surface and system prefix fixed while L0 changes are appended as `context_update` transcript entries. Individual check helpers (`check_*`) and `PromptTranscript` are public so tests can exercise deliberate failures. `verify_invariants` appends deterministic dedupe-keyed probe events (`harness-invariant-probe`), so repeated runs are idempotent.

## Nigiri adoption contract

This crate exposes only generic types, a generic JSONL seam and a standalone SQLite schema; Nigiri integration lives on Nigiri's side.

- Nigiri's adapter (in `nigiri-storage`) streams `sessions/*.jsonl` and archives through a `JsonlMapper` into `SqliteEventLog::ingest_jsonl`, mapping `header`/`msg`/`out`/`sub_msg`/context updates to crate events and skipping frames, with per-record dedupe keys.
- The backend can point at a new path or at Nigiri's existing `memory.db`; only `events*`, `views*`, `citations`, `ingest_cursors`, `schema_version` and the documented `v_*` views are created, leaving `facts` untouched. A later migration copies facts into `views` with `ViewKind::FACT` and optional citations, keeping `MemoryStore` as a compatibility shim.
- `BudgetedRenderer::new(2_200, 1_375)` reproduces the current recall block shape and headings. `render_hot` is deterministic for a fixed store/config, so Nigiri's `tell_changes`/context-update diffing and prompt-cache invariants keep working; L0 changes are delivered as appended context updates, never by rewriting the system prompt.
- Synchronous API and matching dependency versions (`rusqlite 0.41` bundled+hooks, `serde 1`, `serde_json 1`, `thiserror 2`, `jiff 1`, edition 2024, Rust 1.99) let Nigiri add this as a path dependency and unify its SQLite build. Lua bindings, CLI `memory index`/history tools and the `history` tool schema stay in Nigiri.

## Tests

```sh
cargo test --all-features
cargo test --no-default-features
cargo check --no-default-features
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --check
```

Coverage includes schema idempotency/WAL; append ordering/dedupe/conflict/payload round-trip; FTS ranking/filters/limits/injection/LIKE fallback; read targets/windows/caps/`has_more`; view CRUD/versioning/search/citations; both forget modes and dangling-citation detection; guarded SQL allow/deny/authorizer/timeout/truncation; ingest resume/truncation/rewrite/dedupe/invalid lines/rollback; renderer determinism, budgets, omission and citation markers; presets, consolidation and `MemorySystem` delegation; and harness metrics, invariants and deliberate failure cases.
