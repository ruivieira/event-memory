use event_memory::traits::HotRenderer;
use event_memory::{
    BudgetedRenderer, Citation, DEFAULT_PROJECT_CHARS, DEFAULT_USER_CHARS, HotBlock, NoHotRenderer,
    ProjectId, Scope, SessionKey, View, ViewId, ViewKind, ViewSource,
};

fn view(id: &str, scope: Scope, updated_at_ms: i64) -> View {
    View {
        id: ViewId::new(id),
        scope,
        project_id: None,
        session_id: None,
        kind: ViewKind::FACT,
        title: "title".to_owned(),
        body: "body".to_owned(),
        tags: Vec::new(),
        citations: Vec::new(),
        source: ViewSource::AGENT,
        version: 1,
        created_at_ms: updated_at_ms,
        updated_at_ms,
        stale_since: None,
        stale_reason: None,
        expires_at: None,
    }
}

fn render(renderer: &BudgetedRenderer, views: &[View], budget: usize) -> HotBlock {
    renderer.render(views, budget).unwrap()
}

#[test]
fn default_constants() {
    assert_eq!(DEFAULT_PROJECT_CHARS, 2_200);
    assert_eq!(DEFAULT_USER_CHARS, 1_375);
    let renderer = BudgetedRenderer::new(2200, 1375);
    assert_eq!(renderer.project_chars(), 2200);
    assert_eq!(renderer.user_chars(), 1375);
}

#[test]
fn empty_input_returns_default_block() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let block = render(&renderer, &[], usize::MAX);
    assert_eq!(block, HotBlock::default());
    assert!(block.text.is_empty());
    assert_eq!(block.chars, 0);
    assert!(block.included.is_empty());
    assert_eq!(block.omitted, 0);
}

#[test]
fn repeated_calls_are_deterministic_and_order_independent() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut a = view("a", Scope::User, 100);
    a.title = "Alpha".to_owned();
    a.body = "first".to_owned();
    let mut b = view("b", Scope::Project, 200);
    b.title = "Beta".to_owned();
    b.body = "second".to_owned();
    let mut c = view("c", Scope::Project, 200);
    c.title = "Gamma".to_owned();
    c.body = "third".to_owned();

    let first = render(&renderer, &[a.clone(), b.clone(), c.clone()], usize::MAX);
    let second = render(&renderer, &[a.clone(), b.clone(), c.clone()], usize::MAX);
    assert_eq!(first, second);

    let reversed = render(&renderer, &[c.clone(), b.clone(), a.clone()], usize::MAX);
    assert_eq!(first, reversed);

    // Order: updated_at_ms DESC, id ASC within each section; the user
    // section renders before the project section => a, then b (200), c (200).
    assert_eq!(
        first.included,
        vec![ViewId::new("a"), ViewId::new("b"), ViewId::new("c")]
    );
    let beta_pos = first.text.find("- Beta: second").unwrap();
    let gamma_pos = first.text.find("- Gamma: third").unwrap();
    assert!(beta_pos < gamma_pos);
    // User first, then project; no timestamp anywhere.
    let user_pos = first.text.find("### User (who you are)").unwrap();
    let project_pos = first.text.find("### Project (this codebase)").unwrap();
    assert!(user_pos < project_pos);
    assert!(first.text.contains("- Alpha: first\n"));
    assert!(first.text.contains("- Beta: second\n"));
    assert!(first.text.contains("- Gamma: third\n"));
    assert!(first.text.starts_with("## Memory\n\n"));
    assert!(!first.text.contains("100"));
    assert!(!first.text.contains("200"));
}

#[test]
fn session_views_render_under_project_heading() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut session = view("s", Scope::Session, 10);
    session.session_id = Some(SessionKey::new("sess1"));
    session.title = "Session note".to_owned();
    session.body = "remember this".to_owned();
    let block = render(&renderer, &[session], usize::MAX);
    assert_eq!(
        block.text,
        "## Memory\n\n### Project (this codebase)\n- Session note: remember this\n"
    );
    assert!(!block.text.contains("### User (who you are)"));
    assert_eq!(block.included, vec![ViewId::new("s")]);
}

#[test]
fn bodies_are_collapsed_onto_one_line() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut v = view("v", Scope::User, 1);
    v.title = "Multiline".to_owned();
    v.body = "  line one\nline\ttwo\r\n\nline   three \t ".to_owned();
    let block = render(&renderer, &[v], usize::MAX);
    assert!(
        block
            .text
            .contains("- Multiline: line one line two line three\n")
    );
}

#[test]
fn citation_markers_are_compact_and_deduped() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut v = view("v", Scope::Project, 1);
    v.title = "Cited".to_owned();
    v.body = "claim".to_owned();
    v.citations = vec![
        Citation::event(12),
        Citation::range("s1", 3, 5),
        Citation::event(12),
        Citation::event(15),
        Citation::range("s1", 3, 5),
    ];
    let block = render(&renderer, &[v], usize::MAX);
    assert_eq!(
        block.text,
        "## Memory\n\n### Project (this codebase)\n- Cited: claim [cites e12,s1:3-5,e15]\n"
    );
}

#[test]
fn non_fitting_view_is_skipped_and_omission_line_is_appended() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut big = view("big", Scope::User, 300);
    big.title = "B".repeat(50);
    big.body = "body".to_owned();
    let mut small = view("small", Scope::User, 200);
    small.title = "Small".to_owned();
    small.body = "fits".to_owned();
    let mut other = view("other", Scope::User, 100);
    other.title = "Other".to_owned();
    other.body = "also fits".to_owned();

    // Line costs: big = 50 + 2 + 4 + 1 = 57; small = 5 + 2 + 4 + 1 = 12;
    // other = 5 + 2 + 9 + 1 = 17. Budget 40: big skipped, small+other fit.
    let block = render(&renderer, &[big, small, other], 40);
    assert_eq!(
        block.text,
        "## Memory\n\n### User (who you are)\n- Small: fits\n- Other: also fits\n- +1 more (use memory search)\n"
    );
    assert_eq!(
        block.included,
        vec![ViewId::new("small"), ViewId::new("other")]
    );
    assert_eq!(block.omitted, 1);
}

#[test]
fn omission_line_per_section_and_empty_section_has_no_heading() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut user = view("u", Scope::User, 20);
    user.title = "User fact".to_owned();
    user.body = "abc".to_owned();
    let mut project = view("p", Scope::Project, 10);
    project.title = "Project fact".to_owned();
    project.body = "def".to_owned();
    project.project_id = Some(ProjectId::new("proj"));

    let block = render(&renderer, &[user, project], usize::MAX);
    assert_eq!(
        block.text,
        "## Memory\n\n### User (who you are)\n- User fact: abc\n### Project (this codebase)\n- Project fact: def\n"
    );
    assert!(!block.text.contains("more (use memory search)"));
}

#[test]
fn per_scope_budgets_are_obeyed() {
    // Each line costs 1 + 2 + 5 + 1 = 9 chars.
    let renderer = BudgetedRenderer::new(10, 10);
    let mut u1 = view("u1", Scope::User, 200);
    u1.title = "t".to_owned();
    u1.body = "12345".to_owned();
    let mut u2 = view("u2", Scope::User, 100);
    u2.title = "t".to_owned();
    u2.body = "67890".to_owned();
    let mut p1 = view("p1", Scope::Project, 100);
    p1.title = "t".to_owned();
    p1.body = "abcde".to_owned();

    let block = render(&renderer, &[u1, u2, p1], usize::MAX);
    assert_eq!(
        block.text,
        "## Memory\n\n### User (who you are)\n- t: 12345\n- +1 more (use memory search)\n### Project (this codebase)\n- t: abcde\n"
    );
    assert_eq!(block.included, vec![ViewId::new("u1"), ViewId::new("p1")]);
    assert_eq!(block.omitted, 1);
    // Counted line chars: user 9 <= 10, project 9 <= 10.
}

#[test]
fn overall_budget_caps_total_counted_chars() {
    // Each line costs 9 chars. Overall budget 12: user can use 9, project
    // has 12 - 9 = 3 left, so p1 does not fit.
    let renderer = BudgetedRenderer::new(10, 10);
    let mut u1 = view("u1", Scope::User, 200);
    u1.title = "t".to_owned();
    u1.body = "12345".to_owned();
    let mut p1 = view("p1", Scope::Project, 100);
    p1.title = "t".to_owned();
    p1.body = "abcde".to_owned();

    let block = render(&renderer, &[u1, p1], 12);
    assert_eq!(
        block.text,
        "## Memory\n\n### User (who you are)\n- t: 12345\n### Project (this codebase)\n- +1 more (use memory search)\n"
    );
    assert_eq!(block.included, vec![ViewId::new("u1")]);
    assert_eq!(block.omitted, 1);

    // Budget 8: neither section fits any line.
    let mut u1 = view("u1", Scope::User, 200);
    u1.title = "t".to_owned();
    u1.body = "12345".to_owned();
    let mut p1 = view("p1", Scope::Project, 100);
    p1.title = "t".to_owned();
    p1.body = "abcde".to_owned();
    let block = render(&renderer, &[u1, p1], 8);
    assert!(block.included.is_empty());
    assert_eq!(block.omitted, 2);
    assert!(block.text.contains("- +1 more (use memory search)"));
}

#[test]
fn chars_matches_text() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut v = view("v", Scope::User, 1);
    v.title = "Unicode".to_owned();
    v.body = "héllo wörld ✓".to_owned();
    let block = render(&renderer, &[v], usize::MAX);
    assert_eq!(block.chars, block.text.chars().count());
    assert_eq!(block.chars, block.text.chars().count());
    assert!(block.text.contains("héllo wörld ✓"));
}

#[test]
fn no_hot_renderer_is_always_empty() {
    let renderer = NoHotRenderer;
    let views = vec![view("a", Scope::User, 1), view("b", Scope::Project, 2)];
    let block = renderer.render(&views, usize::MAX).unwrap();
    assert_eq!(block, HotBlock::default());
    let block = renderer.render(&[], 0).unwrap();
    assert_eq!(block, HotBlock::default());
    // Default construction is equivalent.
    let defaulted: NoHotRenderer = Default::default();
    assert_eq!(defaulted.render(&views, 10).unwrap(), HotBlock::default());
}

#[test]
fn titles_and_citation_sessions_are_collapsed_onto_one_line() {
    let renderer = BudgetedRenderer::new(2200, 1375);
    let mut v = view("v", Scope::Project, 1);
    v.title = "First\nSecond\tTitle".to_owned();
    v.body = "body".to_owned();
    v.citations = vec![Citation::range("sess\n one", 1, 2)];
    let block = render(&renderer, &[v], usize::MAX);
    assert_eq!(
        block.text,
        "## Memory\n\n### Project (this codebase)\n- First Second Title: body [cites sess one:1-2]\n"
    );
    assert_eq!(
        block
            .text
            .lines()
            .filter(|line| line.starts_with("- "))
            .count(),
        1
    );
}
