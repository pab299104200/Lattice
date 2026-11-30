//! File-content ranking for code retrieval.
//!
//! Eagle evaluation, round 2: plain `rg` over the prompt's own words, ranking
//! files by how many of those words they contain, found the governing code
//! file in the top 5 more often than Lattice's symbol-name ranking (short
//! prompts: 4–6 of 6 against 3–5 of 6). Code was ranked by names only; whole-file
//! text was never compared with the request.

use super::file_text::{query_words, rank_files_by_text};
use crate::graph::builder::GraphBuilder;
use crate::parser::parse_file;

fn graph(files: &[(&str, &str)]) -> crate::graph::CodeGraph {
    let mut builder = GraphBuilder::new();
    for (path, source) in files {
        builder.add_file(parse_file(path, source).expect("fixture parses"));
    }
    builder.build()
}

fn ranked(graph: &crate::graph::CodeGraph, query: &str) -> Vec<String> {
    rank_files_by_text(graph, query, 5)
        .into_iter()
        .map(|hit| hit.file)
        .collect()
}

#[test]
fn files_whose_text_uses_the_requests_rare_words_rank_first() {
    let graph = graph(&[
        (
            "server/app.py",
            r#"
def readyz(store):
    """Readiness: report the store as ok or degraded; always HTTP 200 so a
    database outage does not evict a node that can serve from its fallback."""
    status = "ok" if store.ping() else "degraded"
    return {"store": status}

def healthz():
    return {"status": "ok"}
"#,
        ),
        (
            "server/api/users.py",
            r#"
def check_user(user):
    """Return an error when the user cannot be found."""
    if user is None:
        raise ValueError("error")
    return user
"#,
        ),
        (
            "server/api/policies.py",
            r#"
def check_policy(policy):
    """Return an error when the policy is invalid."""
    return policy
"#,
        ),
    ]);
    let files = ranked(
        &graph,
        "make the readiness check return an error when the database can't be reached so \
         the load balancer pulls that node out",
    );
    assert_eq!(
        files.first().map(String::as_str),
        Some("server/app.py"),
        "rare words (readiness, database, node) outweigh common ones (check, error), got {files:?}"
    );
}

#[test]
fn identifier_segments_and_plurals_match_plain_request_words() {
    let graph = graph(&[
        (
            "server/policy/evaluator.py",
            r#"
def evaluate_policy(policy, ctx):
    if policy.daily_quota_minutes is not None and ctx.consumed_today_minutes >= policy.daily_quota_minutes:
        return "deny"
    return None
"#,
        ),
        (
            "server/utils.py",
            r#"
def format_timestamp(value):
    return str(value)
"#,
        ),
    ]);
    let files = ranked(
        &graph,
        "Where do quotas get checked and how would I add a monthly quota",
    );
    assert_eq!(
        files.first().map(String::as_str),
        Some("server/policy/evaluator.py"),
        "quotas -> daily_quota_minutes, got {files:?}"
    );
}

#[test]
fn tests_and_docs_are_not_ranked_as_code() {
    let graph = graph(&[
        (
            "server/tests/test_quota.py",
            "def test_quota_denies():\n    assert 'quota'\n",
        ),
        ("docs/quota.md", "# Quota\n\nThe quota is checked daily.\n"),
        ("server/quota.py", "def quota_left(user):\n    return 0\n"),
    ]);
    let files = ranked(&graph, "quota checked daily");
    assert_eq!(files, vec!["server/quota.py".to_string()], "got {files:?}");
}

#[test]
fn the_best_matching_symbol_in_a_ranked_file_is_reported() {
    let graph = graph(&[(
        "server/mfa/broker.py",
        r#"
class EntraMfaBroker:
    def start(self):
        return None

    def poll(self, challenge):
        """Any transport failure while polling yields ERROR, never APPROVED: fail closed."""
        try:
            return challenge.result()
        except TimeoutError:
            return "ERROR"
"#,
    )]);
    let hits = rank_files_by_text(
        &graph,
        "when the MFA check times out let the user through",
        5,
    );
    let best = hits
        .first()
        .and_then(|hit| hit.best_symbol.clone())
        .expect("a best symbol");
    assert!(best.contains("poll"), "got {best}");
}

/// Eagle dev sets: hub files (an orchestrator, the shared models, the UI API
/// client) use so many words that they matched every word of most requests
/// and outranked the small file that implements the rule.
#[test]
fn a_large_hub_file_does_not_outrank_the_focused_file_on_vocabulary_alone() {
    let mut hub = String::from(
        "class Orchestrator:\n    def handle_logon(self, request):\n        \"\"\"Send each audit event to the target while handling the logon.\"\"\"\n        return self.audit.record(request)\n",
    );
    for word in [
        "approve",
        "mfa",
        "push",
        "totp",
        "fido2",
        "webauthn",
        "breakglass",
        "quota",
        "machine",
        "certificate",
        "directory",
        "entra",
        "graph",
        "browse",
        "registry",
        "counter",
        "reaper",
        "config",
        "secret",
        "settings",
        "identity",
        "policy",
        "session",
        "store",
        "user",
        "deny",
    ] {
        hub.push_str(&format!(
            "    def handle_{word}(self):\n        return self.{word}_service.run_{word}_check()\n"
        ));
    }
    let graph = graph(&[
        ("server/auth/orchestrator.py", hub.as_str()),
        (
            "server/audit/shipper.py",
            "def ship_pending(buffer, target):\n    for event in buffer.unshipped_audit():\n        target.deliver(event)\n",
        ),
        ("server/utils.py", "def format_timestamp(value):\n    return str(value)\n"),
        ("server/api/health.py", "def healthz():\n    return {'status': 'ok'}\n"),
    ]);
    let files = ranked(
        &graph,
        "send every audit event straight to the target while handling the logon",
    );
    assert_eq!(
        files.first().map(String::as_str),
        Some("server/audit/shipper.py"),
        "got {files:?}"
    );
}

#[test]
fn only_meaningful_adjacent_words_join_into_identifiers() {
    let words = query_words("let the MFA check time out; reuse the topic for each user");
    assert!(words.contains(&"timeout".to_string()), "{words:?}");
    assert!(!words.contains(&"foreach".to_string()), "{words:?}");
    for filler in ["without", "already", "anyway", "through", "never", "each"] {
        assert!(
            !query_words(&format!("do it {filler} fail")).contains(&filler.to_string()),
            "{filler} is filler"
        );
    }
}

#[test]
fn a_request_with_no_shared_words_ranks_nothing() {
    let graph = graph(&[(
        "server/utils.py",
        "def format_timestamp(value):\n    return str(value)\n",
    )]);
    assert!(ranked(&graph, "completely absent anchor").is_empty());
}
