//! Deterministic hot rendering (L0).
//!
//! Rendering is pure: no wall-clock reads, no randomness. Views are ordered
//! by `(updated_at_ms DESC, id ASC)` by the renderer itself, so the output
//! depends only on the supplied views and the budget.
//!
//! # Text shape
//!
//! The block always starts with `## Memory\n\n`. Views scoped to
//! [`Scope::User`] go into the user section; [`Scope::Project`] and
//! [`Scope::Session`] views go into the project section (session views are
//! rendered under the project heading). Sections are emitted only when they
//! contain at least one input view:
//!
//! ```text
//! ## Memory
//!
//! ### User (who you are)
//! - <title>: <collapsed body> [cites ...]
//!
//! ### Project (this codebase)
//! - <title>: <collapsed body> [cites ...]
//! - +N more (use memory search)
//! ```
//!
//! Each view is rendered as one line: `- {title}: {collapsed body}`, followed
//! by a citation marker ` [cites ...]` when the view has citations, and a
//! trailing newline. Titles, bodies and range-citation session labels are
//! collapsed by replacing newlines, tabs and carriage returns with spaces,
//! collapsing whitespace runs to one space and trimming. Event citations
//! render as `e{id}` and range citations as `{session}:{from}-{to}`; markers
//! are deduplicated in citation order. After a section's lines, when one or
//! more views in that section did not fit, the line
//! `- +{omitted} more (use memory search)` is appended.
//!
//! No timestamps are included in the rendered text.
//!
//! # Budget accounting
//!
//! Budgets count the character length of each rendered view line:
//! `title + ": " + collapsed body + citation marker + trailing newline`.
//! Headings, the `## Memory` header and the `- +N more` omission line are
//! boilerplate and are not counted.
//!
//! The configured `user_chars`/`project_chars` are per-scope maximums. The
//! `budget` argument to [`HotRenderer::render`] is an overall cap on counted
//! line characters across sections:
//!
//! - the user section may use `min(user_chars, budget)`;
//! - the project section may use `min(project_chars, budget - user_used)`.
//!
//! With `budget == usize::MAX` the configured per-scope limits apply. A view
//! whose line would exceed the remaining budget is skipped (rendering
//! continues with the remaining views) and counted as omitted.

use crate::error::Result;
use crate::model::{Citation, HotBlock, Scope, View, ViewId};
use crate::traits::HotRenderer;

/// Default project-scope character budget (Nigiri-compatible).
pub const DEFAULT_PROJECT_CHARS: usize = 2_200;
/// Default user-scope character budget (Nigiri-compatible).
pub const DEFAULT_USER_CHARS: usize = 1_375;

const HEADER: &str = "## Memory\n\n";
const USER_HEADING: &str = "### User (who you are)\n";
const PROJECT_HEADING: &str = "### Project (this codebase)\n";

/// Deterministic renderer with per-scope character budgets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetedRenderer {
    project_chars: usize,
    user_chars: usize,
}

impl BudgetedRenderer {
    /// Create a renderer with per-scope character budgets.
    pub fn new(project_chars: usize, user_chars: usize) -> Self {
        Self {
            project_chars,
            user_chars,
        }
    }

    /// Configured project-scope budget in characters.
    pub fn project_chars(&self) -> usize {
        self.project_chars
    }

    /// Configured user-scope budget in characters.
    pub fn user_chars(&self) -> usize {
        self.user_chars
    }
}

impl HotRenderer for BudgetedRenderer {
    fn render(&self, hot: &[View], budget: usize) -> Result<HotBlock> {
        if hot.is_empty() {
            return Ok(HotBlock::default());
        }

        // Deterministic order: newest first, then id ascending.
        let mut ordered: Vec<&View> = hot.iter().collect();
        ordered.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        let user_views: Vec<&View> = ordered
            .iter()
            .copied()
            .filter(|view| view.scope == Scope::User)
            .collect();
        let project_views: Vec<&View> = ordered
            .iter()
            .copied()
            .filter(|view| view.scope != Scope::User)
            .collect();

        let mut text = String::from(HEADER);
        let mut included: Vec<ViewId> = Vec::new();
        let mut omitted_total = 0usize;

        let user_cap = self.user_chars.min(budget);
        let mut user_used = 0usize;
        if !user_views.is_empty() {
            text.push_str(USER_HEADING);
            let (used, omitted) = render_section(&user_views, user_cap, &mut text, &mut included);
            user_used = used;
            omitted_total += omitted;
        }

        let project_cap = self.project_chars.min(budget.saturating_sub(user_used));
        if !project_views.is_empty() {
            text.push_str(PROJECT_HEADING);
            let (_used, omitted) =
                render_section(&project_views, project_cap, &mut text, &mut included);
            omitted_total += omitted;
        }

        Ok(HotBlock {
            chars: text.chars().count(),
            text,
            included,
            omitted: omitted_total,
        })
    }
}

/// Render one section into `out`, returning `(used_chars, omitted)`.
fn render_section(
    views: &[&View],
    allowed: usize,
    out: &mut String,
    included: &mut Vec<ViewId>,
) -> (usize, usize) {
    let mut used = 0usize;
    let mut omitted = 0usize;
    for view in views {
        let title = collapse(&view.title);
        let body = collapse(&view.body);
        let marker = citation_marker(&view.citations);
        let cost = title.chars().count() + 2 + body.chars().count() + marker.chars().count() + 1;
        if cost > allowed - used {
            omitted += 1;
            continue;
        }
        used += cost;
        out.push_str("- ");
        out.push_str(&title);
        out.push_str(": ");
        out.push_str(&body);
        out.push_str(&marker);
        out.push('\n');
        included.push(view.id.clone());
    }
    if omitted > 0 {
        out.push_str(&format!("- +{omitted} more (use memory search)\n"));
    }
    (used, omitted)
}

/// Collapse whitespace runs in a view body into single spaces and trim.
fn collapse(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Build the compact citation marker for a view, or an empty string.
fn citation_marker(citations: &[Citation]) -> String {
    let mut items: Vec<String> = Vec::new();
    for citation in citations {
        let item = if let Some(id) = citation.event_id {
            format!("e{}", id.0)
        } else if let (Some(session), Some(from), Some(to)) =
            (&citation.session_id, citation.from_seq, citation.to_seq)
        {
            format!("{}:{}-{}", collapse(&session.0), from, to)
        } else {
            continue;
        };
        if !items.contains(&item) {
            items.push(item);
        }
    }
    if items.is_empty() {
        String::new()
    } else {
        format!(" [cites {}]", items.join(","))
    }
}

/// Renderer that never includes any views.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoHotRenderer;

impl HotRenderer for NoHotRenderer {
    fn render(&self, _hot: &[View], _budget: usize) -> Result<HotBlock> {
        Ok(HotBlock::default())
    }
}
