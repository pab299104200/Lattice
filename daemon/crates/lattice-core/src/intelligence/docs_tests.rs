use crate::graph::builder::GraphBuilder;
use crate::intelligence::{
    find_stale_docs, get_backlinks, get_docs_capsule, get_outgoing_links, DocsTargetKind,
};
use crate::parser::parse_file;

fn build_docs_graph() -> crate::graph::CodeGraph {
    let auth_doc = r#"
# Auth Guide

## Login Flow

Use `loginUser` to authenticate a user.
See [[runbook#Checklist]] for operational steps.
"#;
    let runbook = r#"
# Runbook

## Checklist

Run `prepare_change` before touching auth.
"#;
    let code = r#"
export function loginUser(username: string, password: string): string {
    return `${username}:${password}`;
}

export function prepare_change(): string {
    return "ready";
}
"#;

    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("docs/auth-guide.md", auth_doc).unwrap());
    builder.add_file(parse_file("docs/runbook.md", runbook).unwrap());
    builder.add_file(parse_file("src/auth.ts", code).unwrap());
    builder.build()
}

#[test]
fn test_get_docs_capsule_returns_matching_sections_and_symbols() {
    let graph = build_docs_graph();

    let report = get_docs_capsule(
        &graph,
        "login guide",
        &["src/auth.ts".to_string()],
        &["loginUser".to_string()],
        5,
    );

    assert!(
        report.docs.iter().any(|doc| doc.symbol == "Login Flow"),
        "expected Login Flow section in docs capsule, got: {:?}",
        report
            .docs
            .iter()
            .map(|doc| format!("{}:{}", doc.file, doc.symbol))
            .collect::<Vec<_>>()
    );
    assert!(
        report
            .related_symbols
            .iter()
            .any(|symbol| symbol.symbol == "loginUser"),
        "expected related loginUser symbol in docs capsule"
    );
}

#[test]
fn test_get_backlinks_finds_markdown_mentions_for_symbol() {
    let graph = build_docs_graph();

    let report = get_backlinks(&graph, "loginUser", DocsTargetKind::Symbol, 10)
        .expect("expected backlinks report");

    assert_eq!(report.resolved_kind, "symbol");
    assert!(
        report
            .backlinks
            .iter()
            .any(|item| item.symbol == "Login Flow" && item.relationship == "mentions"),
        "expected Login Flow markdown section to backlink loginUser"
    );
}

#[test]
fn test_get_backlinks_resolves_file_qualified_symbol_targets() {
    let graph = build_docs_graph();

    let report = get_backlinks(
        &graph,
        "/home/pete/cadres/rmm/src/auth.ts:loginUser",
        DocsTargetKind::Symbol,
        10,
    )
    .expect("expected backlinks report");

    assert_eq!(report.resolved_kind, "symbol");
    assert_eq!(report.resolved_target, "loginUser");
    assert!(
        report
            .backlinks
            .iter()
            .any(|item| item.symbol == "Login Flow" && item.relationship == "mentions"),
        "expected Login Flow markdown section to backlink loginUser"
    );
}

#[test]
fn test_get_outgoing_links_returns_doc_links_and_code_mentions() {
    let graph = build_docs_graph();

    let report = get_outgoing_links(
        &graph,
        "docs/auth-guide.md#Login Flow",
        DocsTargetKind::Auto,
        10,
    )
    .expect("expected outgoing links report");

    assert_eq!(report.resolved_kind, "section");
    assert!(
        report
            .links
            .iter()
            .any(|item| item.symbol == "Checklist" && item.relationship == "links_to"),
        "expected outgoing doc link to Checklist section"
    );
    assert!(
        report
            .links
            .iter()
            .any(|item| item.symbol == "loginUser" && item.relationship == "mentions"),
        "expected outgoing mention to loginUser symbol"
    );
}

#[test]
fn test_get_outgoing_links_resolves_absolute_doc_paths() {
    let graph = build_docs_graph();

    let report = get_outgoing_links(
        &graph,
        "/home/pete/cadres/rmm/docs/auth-guide.md#Login Flow",
        DocsTargetKind::Auto,
        10,
    )
    .expect("expected outgoing links report");

    assert_eq!(report.resolved_kind, "section");
    assert!(
        report
            .links
            .iter()
            .any(|item| item.symbol == "Checklist" && item.relationship == "links_to"),
        "expected outgoing doc link to Checklist section"
    );
    assert!(
        report
            .links
            .iter()
            .any(|item| item.symbol == "loginUser" && item.relationship == "mentions"),
        "expected outgoing mention to loginUser symbol"
    );
}

#[test]
fn test_find_stale_docs_returns_sections_that_mention_changed_code() {
    let graph = build_docs_graph();

    let report = find_stale_docs(
        &graph,
        &["src/auth.ts".to_string()],
        &["loginUser".to_string()],
        10,
    );

    assert_eq!(report.resolved_files, vec!["src/auth.ts".to_string()]);
    assert_eq!(report.resolved_symbols, vec!["loginUser".to_string()]);
    assert!(
        report.docs.iter().any(|doc| {
            doc.symbol == "Login Flow"
                && doc.matched_files.contains(&"src/auth.ts".to_string())
                && doc.matched_symbols.contains(&"loginUser".to_string())
        }),
        "expected Login Flow section to be flagged as stale against auth changes"
    );
}

#[test]
fn test_find_stale_docs_resolves_absolute_files_and_qualified_symbols() {
    let graph = build_docs_graph();

    let report = find_stale_docs(
        &graph,
        &["/home/pete/cadres/rmm/src/auth.ts".to_string()],
        &["/home/pete/cadres/rmm/src/auth.ts:loginUser".to_string()],
        10,
    );

    assert_eq!(report.resolved_files, vec!["src/auth.ts".to_string()]);
    assert_eq!(report.resolved_symbols, vec!["loginUser".to_string()]);
    assert!(
        report.docs.iter().any(|doc| {
            doc.symbol == "Login Flow"
                && doc.matched_files.contains(&"src/auth.ts".to_string())
                && doc.matched_symbols.contains(&"loginUser".to_string())
        }),
        "expected Login Flow section to be flagged as stale against auth changes"
    );
}

#[test]
fn test_find_stale_docs_returns_docs_that_link_to_changed_markdown() {
    let graph = build_docs_graph();

    let report = find_stale_docs(&graph, &["docs/runbook.md".to_string()], &[], 10);

    assert!(
        report.docs.iter().any(|doc| doc.symbol == "Login Flow"
            && doc
                .reasons
                .iter()
                .any(|reason| reason.contains("changed doc"))),
        "expected Login Flow section to be flagged because it links to the changed runbook"
    );
}

#[test]
fn test_get_docs_capsule_resolves_absolute_anchor_inputs() {
    let graph = build_docs_graph();

    let report = get_docs_capsule(
        &graph,
        "",
        &["/home/pete/cadres/rmm/src/auth.ts".to_string()],
        &["/home/pete/cadres/rmm/src/auth.ts:loginUser".to_string()],
        5,
    );

    assert!(
        report.docs.iter().any(|doc| doc.symbol == "Login Flow"),
        "expected Login Flow section in docs capsule when anchors are absolute paths, got: {:?}",
        report
            .docs
            .iter()
            .map(|doc| format!("{}:{}", doc.file, doc.symbol))
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_get_docs_capsule_handles_unicode_markdown_previews() {
    let mut builder = GraphBuilder::new();
    builder.add_file(
        parse_file(
            "docs/unicode.md",
            "# Unicode\n\n## Diagram\n\n┌────────────────────┐\nUse `loginUser` here.\n",
        )
        .unwrap(),
    );
    builder.add_file(parse_file("src/auth.ts", "export function loginUser(): void {}").unwrap());
    let graph = builder.build();

    let report = get_docs_capsule(&graph, "diagram", &[], &["loginUser".to_string()], 5);

    assert!(
        report.docs.iter().any(|doc| doc.symbol == "Diagram"),
        "expected unicode markdown section to be returned without panicking"
    );
}

/// A small repo shaped like the Eagle evaluation: one functional spec whose
/// section states the governing rule, a long implementation plan with a
/// progress log full of generic task words, and a coding-standard template.
fn build_ranking_graph() -> crate::graph::CodeGraph {
    let spec = r#"
# Functional Design: Policy Engine

## 3. Evaluation

`evaluate_policy()` is a pure function of the resolved policy and the logon context.

### 3.1 Explicit non-responsibility

The evaluator does not enforce `max_concurrent_sessions`. The cap is shared state and is
enforced atomically by the session counter, fail-open when the store is unavailable.
"#;
    let plan = r#"
# Implementation Plan

## Progress log

- Task 1 complete: server tests, design docs, files, change plan, review, working set.
- Task 2 complete: policy model, session tests, evaluator tests, docs updated, plan files.
- Task 3 complete: orchestrator change, server files, design review, tests, lessons, rules.
- Task 4 complete: UI files, API change, tests, docs, plan, server, review, working set.
- Task 5 complete: change audit, tests, files, design docs, server, plan, rules, lessons.
"#;
    let template = r#"
# Coding Standard

## Testing

Write tests for every change. Keep files small, review the design, update the docs and
the plan, follow the rules, and record lessons for the working set.
"#;
    let code = r#"
def evaluate_policy(policy, ctx):
    return None
"#;
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("docs/functional/policy-engine.md", spec).unwrap());
    builder.add_file(parse_file("docs/plans/implementation-plan.md", plan).unwrap());
    builder.add_file(parse_file("Templates/coding.md", template).unwrap());
    builder.add_file(parse_file("server/policy/evaluator.py", code).unwrap());
    builder.build()
}

const LONG_AGENT_TASK: &str = "I am preparing a change to the logon policy evaluator in the \
auth server. Background: when a user is at their concurrent session cap the server does all \
the MFA work first and only then denies the logon, which wastes the approval tap. My plan is \
to add a check for max_concurrent_sessions inside evaluate_policy, returning a deny with a \
clear reason. I will need to touch the context model, the orchestrator, and the tests, and \
review how this interacts with the session counter. Please show me the files involved, any \
design rules or documented decisions about where the cap is enforced, and past lessons and \
tests that cover the cap behavior before I change the evaluator.";

/// Eagle evaluation D3: for long agent prompts the plan's progress log or a
/// template ranked first in 8/8 cases and the governing spec section was never
/// returned, because every generic word scored the same as a rare one, long
/// sections were not length-normalised, and matching was by substring.
#[test]
fn long_agent_prompts_rank_the_governing_spec_section_first() {
    let graph = build_ranking_graph();
    let report = get_docs_capsule(&graph, LONG_AGENT_TASK, &[], &[], 6);
    let ranked: Vec<String> = report
        .docs
        .iter()
        .map(|doc| format!("{}#{}", doc.file, doc.symbol))
        .collect();
    let position = |entry: &str| ranked.iter().position(|r| r == entry);
    let governing = position("docs/functional/policy-engine.md#3.1 Explicit non-responsibility")
        .unwrap_or_else(|| panic!("governing section must be returned, got {ranked:?}"));
    // The Eagle pass bar is a governing section in the top 3. The parent
    // "3. Evaluation" section may outrank it because it names evaluate_policy.
    assert!(
        governing < 3,
        "governing section must be in the top 3, got {ranked:?}"
    );
    for noise in [
        "docs/plans/implementation-plan.md#Progress log",
        "Templates/coding.md#Testing",
    ] {
        if let Some(noise_position) = position(noise) {
            assert!(
                noise_position > governing,
                "{noise} must rank below the governing section, got {ranked:?}"
            );
        }
    }
    let mut unique = ranked.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        ranked.len(),
        "no location twice, got {ranked:?}"
    );
}

/// Eagle evaluation D4: a byte-identical copy (an iCloud "name 2.md" conflict
/// file) took a second result slot and outranked the original.
#[test]
fn identical_doc_copies_are_returned_once_preferring_the_original_path() {
    let body = "# Coverage Gaps\n\n## Break-glass recovery\n\nA break-glass code is single use.\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("docs/architecture/coverage 2.md", body).unwrap());
    builder.add_file(parse_file("docs/architecture/coverage.md", body).unwrap());
    let graph = builder.build();

    let report = get_docs_capsule(&graph, "break-glass code single use", &[], &[], 6);
    let sections: Vec<&str> = report
        .docs
        .iter()
        .filter(|doc| doc.symbol == "Break-glass recovery")
        .map(|doc| doc.file.as_str())
        .collect();
    assert_eq!(
        sections,
        vec!["docs/architecture/coverage.md"],
        "one copy, the original, got {sections:?}"
    );
}

/// Eagle evaluation D5: bare prose words in backticks (`push`, `status`) were
/// linked to unrelated UI constants of the same name.
#[test]
fn bare_prose_words_do_not_link_to_unrelated_constants() {
    let doc = r#"
# Notifications

## Push flow

The agent sends a `push` and reads the `status`, then calls `require_client_certificate`.
"#;
    let ui = "export const push = 'push';\nexport const status = 'ok';\n";
    let server = "def require_client_certificate(request):\n    return request\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("docs/functional/push.md", doc).unwrap());
    builder.add_file(parse_file("ui/src/Toast.ts", ui).unwrap());
    builder.add_file(parse_file("server/security/deps.py", server).unwrap());
    let graph = builder.build();

    let report = get_docs_capsule(&graph, "push flow", &[], &[], 6);
    let related: Vec<&str> = report
        .related_symbols
        .iter()
        .map(|symbol| symbol.symbol.as_str())
        .collect();
    assert!(
        related.contains(&"require_client_certificate"),
        "code-shaped reference must still link, got {related:?}"
    );
    assert!(
        !related.contains(&"push") && !related.contains(&"status"),
        "bare prose words must not link to constants, got {related:?}"
    );
}

/// agents-py and sox dev sets: the doc slots went to translated copies
/// (`docs/ja/`, `docs/ko/`, `docs/zh/` keep English code words and anchors),
/// to generated API pages (`docs/ref/` holding `::: module` directives), to
/// Markdown that lives with code (prompt templates under `src/`, example
/// READMEs), and the governing doc came after them. The project's own
/// documentation must lead; the others still appear when nothing else matches.
#[test]
fn project_docs_outrank_translations_generated_pages_and_markdown_beside_code() {
    let guide = "# Models\n\n## Retry settings\n\nThe runner owns retries for model calls. A policy decides which provider errors are retried, the backoff between tries grows each time, and max attempts bounds the total. Settings on an agent merge with the run settings field by field, so an agent that only changes the count keeps the run policy and backoff.\n";
    let translated = "# モデル\n\n## リトライ policy backoff {#retry-policy-backoff}\n\nretry policy backoff max attempts\n";
    let generated = "# `Retry policy`\n\n::: agents.retry\n    backoff max attempts\n";
    let prompt = "# Retry policy backoff\n\nWait before max attempts.\n";
    let example = "# Retry policy example\n\nShows backoff and max attempts.\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("docs/models.md", guide).unwrap());
    builder.add_file(parse_file("docs/ja/models.md", translated).unwrap());
    builder.add_file(parse_file("docs/ref/retry.md", generated).unwrap());
    builder.add_file(parse_file("src/agents/prompts/retry.md", prompt).unwrap());
    builder.add_file(parse_file("examples/retry/README.md", example).unwrap());
    let graph = builder.build();

    let report = get_docs_capsule(
        &graph,
        "change the retry policy backoff and max attempts",
        &[],
        &[],
        5,
    );
    let order: Vec<String> = report
        .docs
        .iter()
        .map(|doc| format!("{}#{}", doc.file, doc.symbol))
        .collect();
    assert_eq!(
        report.docs.first().map(|doc| doc.file.as_str()),
        Some("docs/models.md"),
        "{order:?}"
    );
    let translated_at = report
        .docs
        .iter()
        .position(|doc| doc.file == "docs/ja/models.md")
        .unwrap_or(usize::MAX);
    assert!(translated_at > 1, "the copy trails the original: {order:?}");

    // A translation with no original is the only copy, and is not demoted.
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("docs/ja/models.md", translated).unwrap());
    builder.add_file(parse_file("src/agents/prompts/retry.md", prompt).unwrap());
    let graph = builder.build();
    let report = get_docs_capsule(&graph, "retry policy backoff max attempts", &[], &[], 5);
    assert_eq!(
        report.docs.first().map(|doc| doc.file.as_str()),
        Some("docs/ja/models.md")
    );
}

/// agents-py and sox dev sets: a root `PLANS.md` (how to write plans) took
/// doc slots on long prompts; sox's `docs/manual/` how-to pages outranked the
/// functional spec and `docs/rules-catalogue.md`, which state the rules a
/// change must respect. A plan file is a plan wherever it sits, a manual is
/// user instructions, and a file named for rules or requirements is a spec.
#[test]
fn rule_documents_outrank_manuals_and_plan_files() {
    let section = |title: &str| {
        format!("# {title}\n\n## Risk acceptance\n\nA risk acceptance lasts at most 90 days and needs a reviewer other than the owner. Accepted risks are re-graded when they expire.\n")
    };
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("PLANS.md", &section("Plans")).unwrap());
    builder
        .add_file(parse_file("docs/manual/exceptions.md", &section("Exceptions manual")).unwrap());
    builder.add_file(parse_file("docs/rules-catalogue.md", &section("Rules catalogue")).unwrap());
    builder.add_file(parse_file("docs/overview.md", &section("Overview")).unwrap());
    let graph = builder.build();
    let report = get_docs_capsule(
        &graph,
        "let owners accept a risk for a year instead of 90 days",
        &[],
        &[],
        8,
    );
    let order: Vec<&str> = report.docs.iter().map(|doc| doc.file.as_str()).collect();
    let rank = |file: &str| order.iter().position(|f| *f == file).unwrap_or(usize::MAX);
    assert_eq!(order.first(), Some(&"docs/rules-catalogue.md"), "{order:?}");
    assert!(
        rank("docs/overview.md") < rank("docs/manual/exceptions.md"),
        "{order:?}"
    );
    assert!(
        rank("docs/manual/exceptions.md") < rank("PLANS.md"),
        "{order:?}"
    );
}
