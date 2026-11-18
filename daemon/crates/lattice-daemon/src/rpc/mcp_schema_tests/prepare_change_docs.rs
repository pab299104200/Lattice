//! `prepare_change` returns the governing doc sections next to the code.
//!
//! Eagle evaluation: docs mode ranked the governing spec section in the top 3
//! for 7/8 long prompts, but `prepare_change` never called the docs ranker.
//! Its only doc results were Markdown nodes that leaked into the code pivots,
//! such as a plan's "Progress log", and the default Markdown render showed no
//! doc at all.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lattice_core::graph::builder::GraphBuilder;
use lattice_core::indexer::Indexer;
use lattice_core::memory::MemoryStore;
use lattice_core::parser::parse_file;
use lattice_core::query::QueryEngine;
use lattice_core::storage::GraphStore;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::super::mcp::McpHandler;
use super::{call_args, parse_tool_payload};
use crate::rpc::server::RequestHandler;

const SPEC: &str = r#"
# Functional Design: Policy Engine

## 3. Evaluation

`evaluate_policy()` is a pure function of the resolved policy and the logon context.

### 3.1 Explicit non-responsibility

The evaluator does not enforce `max_concurrent_sessions`. The cap is shared state and is
enforced atomically by the session counter, fail-open when the store is unavailable.
"#;

const PLAN: &str = r#"
# Implementation Plan

## Progress log

- Task 1 complete: policy evaluator tests, session counter, design docs, change plan.
- Task 2 complete: evaluate policy model, session tests, evaluator tests, docs updated.
- Task 3 complete: orchestrator change, concurrent session cap review, tests, lessons.
"#;

const EVALUATOR: &str = r#"
def evaluate_policy(policy, ctx):
    if ctx.blocked:
        return _deny("blocked")
    return None

def _deny(reason):
    return reason
"#;

const COUNTER: &str = r#"
class SessionCounter:
    def acquire(self, username, session_id, cap):
        return True
"#;

const TASK: &str = "Add a max_concurrent_sessions check inside evaluate_policy so a user at \
their concurrent session cap is denied by the policy evaluator";

struct DocsFixture {
    handler: McpHandler,
    workspace_root: std::path::PathBuf,
}

impl DocsFixture {
    fn new(suffix: &str) -> Self {
        Self::with_files(
            suffix,
            &[
                ("docs/functional/policy-engine.md", SPEC),
                ("docs/plans/implementation-plan.md", PLAN),
                ("server/policy/evaluator.py", EVALUATOR),
                ("server/session/counter.py", COUNTER),
            ],
        )
    }

    fn with_files(suffix: &str, files: &[(&str, &str)]) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let workspace_root = std::env::temp_dir().join(format!("lattice-pc-docs-{suffix}-{nanos}"));
        std::fs::create_dir_all(workspace_root.join(".git")).expect("git directory");
        std::fs::write(workspace_root.join(".git/HEAD"), "ref: refs/heads/main\n")
            .expect("git head");
        let mut builder = GraphBuilder::new();
        for (path, source) in files {
            builder.add_file(parse_file(path, source).expect("fixture parses"));
        }
        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(builder.build(), None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.clone()))),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(std::sync::OnceLock::new()),
            None,
            workspace_root.clone(),
            workspace_root.join("context_handles.json"),
            format!("session-{suffix}"),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(false)),
            None,
            Vec::new(),
            Vec::new(),
        );
        Self {
            handler,
            workspace_root,
        }
    }

    async fn call(&self, arguments: Value) -> Value {
        self.call_tool("prepare_change", arguments).await
    }

    async fn call_tool(&self, tool: &str, arguments: Value) -> Value {
        self.handler
            .handle("tools/call", call_args(tool, arguments))
            .await
            .unwrap_or_else(|error| panic!("{tool} failed: {error:?}"))
    }
}

impl Drop for DocsFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.workspace_root);
    }
}

fn is_markdown(file: &str) -> bool {
    file.ends_with(".md")
}

#[tokio::test]
async fn prepare_change_returns_governing_doc_sections_beside_the_code() {
    let fixture = DocsFixture::new("json");
    let payload = parse_tool_payload(
        &fixture
            .call(json!({"task": TASK, "render": "json", "budget": "full"}))
            .await,
    );

    let docs: Vec<String> = payload["docs"]
        .as_array()
        .unwrap_or_else(|| panic!("prepare_change must return a docs list: {payload}"))
        .iter()
        .map(|doc| {
            format!(
                "{}#{}",
                doc["file"].as_str().unwrap_or(""),
                doc["symbol"].as_str().unwrap_or("")
            )
        })
        .collect();
    let governing = "docs/functional/policy-engine.md#3.1 Explicit non-responsibility";
    assert!(
        docs.iter().take(3).any(|doc| doc == governing),
        "governing section in the top 3 docs, got {docs:?}"
    );

    for list in ["ranked_pivots", "relevant_context"] {
        for item in payload[list].as_array().into_iter().flatten() {
            let file = item["file"].as_str().unwrap_or("");
            assert!(
                !is_markdown(file),
                "{list} is the code answer; docs belong in `docs`, got {file}: {payload}"
            );
        }
    }
    assert!(
        payload["ranked_pivots"]
            .as_array()
            .is_some_and(|pivots| pivots.iter().any(|p| p["symbol"] == "evaluate_policy")),
        "code answer still names evaluate_policy: {payload}"
    );
}

/// Eagle re-run, held-out h10: removing doc nodes from the code query also
/// removed the doc-to-code links that ranked the implementing file, because
/// the governing section is how the request reaches code it never names.
/// Docs leave the delivered code lists, not the scoring.
#[tokio::test]
async fn code_named_by_the_governing_doc_is_still_ranked() {
    let fixture = DocsFixture::new("doc-links");
    let payload = parse_tool_payload(
        &fixture
            .call(json!({
                "task": "keep the logon decision a pure function of the resolved settings \
                         and the logon context",
                "render": "json",
                "budget": "full"
            }))
            .await,
    );
    let code_files: Vec<&str> = payload["relevant_context"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(payload["ranked_pivots"].as_array().into_iter().flatten())
        .filter_map(|item| item["file"].as_str())
        .collect();
    assert!(
        code_files.contains(&"server/policy/evaluator.py"),
        "the spec section names evaluate_policy(); its file must be ranked, got {code_files:?}: {payload}"
    );
    assert!(
        code_files.iter().all(|file| !is_markdown(file)),
        "docs stay out of the code lists, got {code_files:?}"
    );
}

/// Eagle evaluation, round 2: code was ranked by symbol names, and grep over
/// the prompt's own words found the right file more often. A file whose text
/// uses the request's rare words must reach the code answer even when another
/// file's names match the request's common words.
#[tokio::test]
async fn code_whose_text_matches_the_request_is_ranked_beside_name_matches() {
    let fixture = DocsFixture::with_files(
        "text-rank",
        &[
            (
                "server/app.py",
                r#"
def readyz(store):
    """Readiness: report the database store as ok or degraded, always HTTP 200,
    so an outage does not pull a node out of the load balancer."""
    return {"store": "ok" if store.ping() else "degraded"}
"#,
            ),
            (
                "server/api/checks.py",
                r#"
def check_error_response(error):
    return {"error": str(error)}

def return_check_result(result):
    return result
"#,
            ),
        ],
    );
    let payload = parse_tool_payload(
        &fixture
            .call(json!({
                "task": "make the readiness check return an error when the database can't be \
                         reached so the load balancer pulls that node out",
                "render": "json",
                "budget": "full"
            }))
            .await,
    );
    let pivot_files: Vec<&str> = payload["ranked_pivots"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["file"].as_str())
        .collect();
    assert!(
        pivot_files.first() == Some(&"server/app.py"),
        "the readiness endpoint's file leads the code answer, got {pivot_files:?}: {payload}"
    );
}

/// Usability: with default arguments (Markdown) an agent saw only a
/// truncated overview and the doc pointers; the ranked code locations,
/// tests and the expansion handle were only in `render: json`.
#[tokio::test]
async fn default_markdown_render_lists_the_working_set_within_its_size_contract() {
    let fixture = DocsFixture::new("markdown-working-set");
    let response = fixture.call(json!({"task": TASK})).await;
    let text = response["content"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("### Working set"), "got:\n{text}");
    assert!(
        text.contains("`server/policy/evaluator.py:2` `evaluate_policy`"),
        "ranked code locations with line and symbol, got:\n{text}"
    );
    assert!(text.contains("ctx-"), "the expansion handle, got:\n{text}");
    assert!(text.len() <= 2_000, "{} bytes:\n{text}", text.len());
}

struct IndexingFixture {
    handler: McpHandler,
    engine: Arc<Mutex<QueryEngine>>,
    workspace_root: std::path::PathBuf,
}

impl IndexingFixture {
    /// A runtime that is published but still building its first graph.
    fn new(suffix: &str, wait: Option<std::time::Duration>) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let workspace_root =
            std::env::temp_dir().join(format!("lattice-first-graph-{suffix}-{nanos}"));
        std::fs::create_dir_all(workspace_root.join(".git")).expect("git directory");
        std::fs::write(workspace_root.join(".git/HEAD"), "ref: refs/heads/main\n")
            .expect("git head");
        let engine = Arc::new(Mutex::new(QueryEngine::new(
            lattice_core::graph::CodeGraph::new(),
            None,
        )));
        let mut handler = McpHandler::new(
            Arc::clone(&engine),
            Arc::new(Mutex::new(Indexer::new(workspace_root.clone()))),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(std::sync::OnceLock::new()),
            None,
            workspace_root.clone(),
            workspace_root.join("context_handles.json"),
            format!("session-{suffix}"),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(true)),
            None,
            Vec::new(),
            Vec::new(),
        );
        if let Some(wait) = wait {
            handler = handler.with_first_graph_wait(wait);
        }
        Self {
            handler,
            engine,
            workspace_root,
        }
    }
}

impl Drop for IndexingFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.workspace_root);
    }
}

fn evaluator_graph() -> lattice_core::graph::CodeGraph {
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("server/policy/evaluator.py", EVALUATOR).expect("parses"));
    builder.build()
}

/// Usability: on a workspace's first index (about 22 s on Eagle) every tool
/// call returned "Indexing is in progress and no eligible published graph is
/// available yet" at once. A graph-reading call now waits, bounded, for the
/// first graph to be published.
#[tokio::test]
async fn a_tool_call_during_the_first_index_waits_for_the_first_graph() {
    let fixture = IndexingFixture::new("waits", None);
    let engine = Arc::clone(&fixture.engine);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        *engine.lock().await = QueryEngine::new(evaluator_graph(), None);
    });
    let response = fixture
        .handler
        .handle(
            "tools/call",
            call_args(
                "prepare_change",
                json!({"task": "change evaluate_policy", "render": "json"}),
            ),
        )
        .await
        .expect("prepare_change");
    let payload = parse_tool_payload(&response);
    assert_ne!(payload["partial_reason"], "index_unavailable", "{payload}");
    assert!(
        payload["ranked_pivots"]
            .as_array()
            .is_some_and(|pivots| pivots.iter().any(|p| p["symbol"] == "evaluate_policy")),
        "{payload}"
    );
}

#[tokio::test]
async fn the_first_graph_wait_is_bounded() {
    let fixture = IndexingFixture::new("bounded", Some(std::time::Duration::from_millis(200)));
    let started = std::time::Instant::now();
    let response = fixture
        .handler
        .handle(
            "tools/call",
            call_args(
                "prepare_change",
                json!({"task": "change evaluate_policy", "render": "json"}),
            ),
        )
        .await
        .expect("prepare_change");
    let payload = parse_tool_payload(&response);
    assert_eq!(payload["partial_reason"], "index_unavailable", "{payload}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(200));
    assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

/// Eagle "small lookups": an exact symbol name or verbatim text in the
/// request is answered first, at the line grep would report, with evidence
/// saying it matched exactly.
#[tokio::test]
async fn exact_names_and_text_are_answered_first_at_the_right_line() {
    let fixture = DocsFixture::with_files(
        "exact",
        &[
            (
                "server/mfa/fido2.py",
                "class Fido2Verifier:\n    def begin_registration(self, upn):\n        return {}\n\n    def verify(self, assertion):\n        raise ValueError(\"failed to send push (fail closed)\")\n",
            ),
            (
                "web/app.js",
                "function beginRegistrationFlow() {\n  return fetch('/register/begin');\n}\nfunction registerKey() { return beginRegistrationFlow(); }\n",
            ),
            (
                "server/mfa/push.py",
                "def send_push(user):\n    \"\"\"Send the push; fail closed when it cannot be sent.\"\"\"\n    return None\n",
            ),
        ],
    );
    for (task, file, line, evidence) in [
        (
            "where is begin_registration defined",
            "server/mfa/fido2.py",
            2,
            "exact name",
        ),
        (
            "failed to send push (fail closed)",
            "server/mfa/fido2.py",
            6,
            "exact text",
        ),
    ] {
        let payload =
            parse_tool_payload(&fixture.call(json!({"task": task, "render": "json"})).await);
        let first = &payload["ranked_pivots"][0];
        assert_eq!(first["file"], file, "{task}: {payload}");
        assert_eq!(first["line"], line, "{task}: {payload}");
        assert!(
            first["inclusion_reason"]
                .as_str()
                .unwrap_or("")
                .contains(evidence),
            "{task}: the agent can see it matched exactly: {payload}"
        );
    }
}

/// `search` matched the whole request against symbol names only, so "where
/// is X defined" and pasted literals found nothing (0 of 34 such Eagle dev
/// lookups).
#[tokio::test]
async fn search_answers_definition_questions_and_literals_like_grep() {
    let fixture = DocsFixture::with_files(
        "exact-search",
        &[(
            "server/mfa/fido2.py",
            "class Fido2Verifier:\n    def begin_registration(self, upn):\n        return {}\n\n    def verify(self, assertion):\n        raise ValueError(\"failed to send push (fail closed)\")\n",
        )],
    );
    for (query, line, reason) in [
        ("where is begin_registration defined", 2, "exact_name"),
        ("failed to send push (fail closed)", 6, "exact_text"),
    ] {
        let payload = parse_tool_payload(
            &fixture
                .call_tool("search", json!({"query": query, "render": "json"}))
                .await,
        );
        let first = &payload["results"][0];
        assert_eq!(first["file"], "server/mfa/fido2.py", "{query}: {payload}");
        assert_eq!(first["line"], line, "{query}: {payload}");
        assert_eq!(first["match_reason"], reason, "{query}: {payload}");
    }
}

#[tokio::test]
async fn context_answers_exact_lookups_first() {
    let fixture = DocsFixture::with_files(
        "exact-context",
        &[
            (
                "server/mfa/fido2.py",
                "class Fido2Verifier:\n    def begin_registration(self, upn):\n        return {}\n\n    def verify(self, assertion):\n        raise ValueError(\"failed to send push (fail closed)\")\n",
            ),
            (
                "web/app.js",
                "function beginRegistrationFlow() {\n  return fetch('/register/begin');\n}\n",
            ),
        ],
    );
    for (query, line) in [
        ("where is begin_registration defined", 2),
        ("failed to send push (fail closed)", 6),
    ] {
        let payload = parse_tool_payload(
            &fixture
                .call_tool("context", json!({"query": query, "render": "json"}))
                .await,
        );
        let first = &payload["ranked_pivots"][0];
        assert_eq!(first["file"], "server/mfa/fido2.py", "{query}: {payload}");
        assert_eq!(first["line"], line, "{query}: {payload}");
    }
}

/// Trust: the answer says how sure it is and why, and when it is not sure it
/// says what to grep for instead. Every listed code item carries a reason.
#[tokio::test]
async fn the_answer_states_its_confidence_and_a_fallback_when_unsure() {
    let fixture = DocsFixture::with_files(
        "confidence",
        &[
            (
                "server/mfa/fido2.py",
                "class Fido2Verifier:\n    def begin_registration(self, upn):\n        return {}\n",
            ),
            (
                "server/utils.py",
                "def format_timestamp(value):\n    \"\"\"Format a value for the audit log.\"\"\"\n    return str(value)\n",
            ),
        ],
    );
    let exact = parse_tool_payload(
        &fixture
            .call(json!({"task": "where is begin_registration defined", "render": "json"}))
            .await,
    );
    assert_eq!(exact["confidence"]["level"], "exact", "{exact}");
    assert!(
        exact["confidence"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("begin_registration"),
        "{exact}"
    );

    let vague = parse_tool_payload(
        &fixture
            .call(json!({"task": "tidy up how values get written to the audit trail", "render": "json"}))
            .await,
    );
    assert!(vague["confidence"]["level"].is_string(), "{vague}");
    for item in vague["ranked_pivots"].as_array().into_iter().flatten() {
        assert!(
            !item["inclusion_reason"].as_str().unwrap_or("").is_empty(),
            "every listed item says why: {item}"
        );
    }

    let markdown = fixture
        .call(json!({"task": "where is begin_registration defined"}))
        .await;
    let text = markdown["content"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("- Confidence: exact"), "{text}");
}

/// Trust: the overview and the test commands describe the final answer.
/// On Eagle the overview described a file the working set did not lead with,
/// and the test commands were sorted alphabetically from tests chosen for the
/// files before fusion and exact pinning.
#[tokio::test]
async fn overview_and_verification_describe_the_final_answer() {
    let fixture = DocsFixture::with_files(
        "final-answer",
        &[
            (
                "server/policy/evaluator.py",
                "def evaluate_policy(policy, ctx):\n    return None\n",
            ),
            (
                "server/auth/session.py",
                "def open_session(user):\n    return user\n",
            ),
            (
                "server/tests/test_policy_evaluator.py",
                "from server.policy.evaluator import evaluate_policy\n\ndef test_denies():\n    assert evaluate_policy(None, None) is None\n",
            ),
            (
                "server/tests/test_auth_session.py",
                "from server.auth.session import open_session\n\ndef test_opens():\n    assert open_session('a') == 'a'\n",
            ),
        ],
    );
    let payload = parse_tool_payload(
        &fixture
            .call(json!({"task": "where is evaluate_policy defined", "render": "json"}))
            .await,
    );
    let overview = payload["overview"].as_str().unwrap_or("");
    assert!(
        overview.contains("server/policy/evaluator.py:1"),
        "the overview starts where the answer starts: {overview}"
    );
    let first_command = payload["verification_commands"][0].as_str().unwrap_or("");
    assert!(
        first_command.contains("test_policy_evaluator.py"),
        "the first test command covers the top file: {payload}"
    );
}

/// An unsure answer runs the search the agent would run next and returns it,
/// stating what was searched; a sure answer does not.
#[tokio::test]
async fn an_unsure_answer_includes_the_search_it_ran() {
    let fixture = DocsFixture::with_files(
        "search-fallback",
        &[
            (
                "server/audit/siem.py",
                "def to_cef(event):\n    return 'CEF:0|' + str(_severity(event))\n\ndef _severity(event):\n    return 9 if event.kind == 'breakglass' else 3\n",
            ),
            (
                "server/utils.py",
                "def format_timestamp(value):\n    return str(value)\n",
            ),
        ],
    );
    let unsure = parse_tool_payload(
        &fixture
            .call(json!({"task": "rotate the quarterly vendor invoices", "render": "json"}))
            .await,
    );
    let level = unsure["confidence"]["level"].as_str().unwrap_or("");
    assert!(matches!(level, "weak" | "none"), "{unsure}");
    let fallback = &unsure["search_fallback"];
    assert!(
        fallback["ran"]
            .as_str()
            .unwrap_or("")
            .starts_with("rg -i -c"),
        "{unsure}"
    );
    assert!(fallback["files_searched"].as_u64().is_some(), "{unsure}");
    assert!(fallback["results"].is_array(), "{unsure}");

    let sure = parse_tool_payload(
        &fixture
            .call(json!({"task": "where is to_cef defined", "render": "json"}))
            .await,
    );
    assert_eq!(sure["confidence"]["level"], "exact", "{sure}");
    assert!(sure.get("search_fallback").is_none(), "{sure}");

    let markdown = fixture
        .call(json!({"task": "make a breakglass event get a lower severity in the cef output"}))
        .await;
    let text = markdown["content"][0]["text"].as_str().unwrap_or("");
    if text.contains("- Confidence: weak") || text.contains("- Confidence: none") {
        assert!(text.contains("### Search results"), "{text}");
        assert!(text.contains("Ran `rg -i -c"), "{text}");
        assert!(
            !text.contains("- If unsure:"),
            "the search already ran: {text}"
        );
    }
    let unsure_markdown = fixture
        .call(json!({"task": "rotate the quarterly vendor invoices"}))
        .await;
    let text = unsure_markdown["content"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("### Search results"), "{text}");
    assert!(text.contains("Ran `rg -i -c"), "{text}");
    assert!(text.len() <= 2_000, "{} bytes", text.len());
}

#[tokio::test]
async fn default_markdown_render_names_the_governing_doc() {
    let fixture = DocsFixture::new("markdown");
    let response = fixture.call(json!({"task": TASK})).await;
    let text = response["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.contains("Governing doc: `docs/functional/policy-engine.md` § 3.1 Explicit"),
        "the default render must name the governing doc section, got:\n{text}"
    );
    assert!(
        text.contains("server/policy/evaluator.py"),
        "the default render must point at the code, got:\n{text}"
    );
}
