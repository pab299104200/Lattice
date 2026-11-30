//! Exact lookups: answer the way grep would when the request names a symbol
//! or quotes text that exists verbatim in the code.
//!
//! Eagle "small lookups" (cases generated from the source; grep finds all):
//! prepare_change put the right file first for 42 of 63 dev cases. Exact
//! symbol names lost to fuzzy text ranking ("where is begin_registration
//! defined" ranked app.js first) and quoted literals such as error messages or
//! CSS class strings were not matched as text at all.

use super::exact::{exact_matches, ExactKind};
use crate::graph::builder::GraphBuilder;
use crate::parser::parse_file;

fn graph() -> crate::graph::CodeGraph {
    let fido2 = r#"
class Fido2Verifier:
    def begin_registration(self, upn):
        return {}

    def verify(self, assertion):
        if assertion.count <= 0:
            raise ValueError("failed to send push (fail closed)")
        return True
"#;
    let app = r#"
function beginRegistration() {
  return fetch("/api/v1/fido2/register/begin");
}
"#;
    let tests = r#"
def test_begin_registration():
    assert "failed to send push (fail closed)"
"#;
    let docs = "# FIDO2\n\nCall `begin_registration` first.\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("server/mfa/fido2.py", fido2).unwrap());
    builder.add_file(parse_file("web/app.js", app).unwrap());
    builder.add_file(parse_file("server/tests/test_fido2.py", tests).unwrap());
    builder.add_file(parse_file("docs/fido2.md", docs).unwrap());
    builder.build()
}

#[test]
fn a_named_symbol_resolves_to_its_definition_first() {
    let graph = graph();
    for query in [
        "where is begin_registration defined",
        "begin_registration",
        "Fido2Verifier.begin_registration",
    ] {
        let hits = exact_matches(&graph, query);
        let first = hits.first().unwrap_or_else(|| panic!("{query}: no hit"));
        assert_eq!(first.file, "server/mfa/fido2.py", "{query}: {hits:?}");
        assert_eq!(first.line, 3, "{query}: definition line");
        assert_eq!(first.kind, ExactKind::Name);
        assert!(
            hits.iter().all(|hit| !hit.file.ends_with(".md")),
            "docs are not definitions: {hits:?}"
        );
    }
}

#[test]
fn quoted_text_resolves_to_the_line_that_contains_it() {
    let graph = graph();
    let hits = exact_matches(&graph, "failed to send push (fail closed)");
    let first = hits.first().expect("a text hit");
    assert_eq!(first.file, "server/mfa/fido2.py", "{hits:?}");
    assert_eq!(first.kind, ExactKind::Text);
    assert_eq!(
        first.line, 8,
        "the line holding the text, as grep reports it"
    );
    assert_eq!(first.symbol.as_deref(), Some("Fido2Verifier.verify"));
    assert!(
        hits.iter().position(|hit| hit.file.contains("/tests/"))
            > hits
                .iter()
                .position(|hit| hit.file == "server/mfa/fido2.py"),
        "implementation before tests: {hits:?}"
    );
}

#[test]
fn a_request_without_an_exact_name_or_text_has_no_exact_hits() {
    let graph = graph();
    assert!(exact_matches(&graph, "make the authenticator check more lenient").is_empty());
    assert!(
        exact_matches(&graph, "registration").is_empty(),
        "a plain word is not a symbol name"
    );
}

/// Eagle small lookups: `operator` is a local inside the `AppShell`
/// component, so no symbol has that name; grep still finds `const operator`.
#[test]
fn a_local_definition_is_found_when_no_symbol_has_the_name() {
    let mut builder = GraphBuilder::new();
    builder.add_file(
        parse_file(
            "web/App.tsx",
            "export function AppShell() {\n  const meQuery = useQuery();\n  const operator: Operator | null = meQuery.data ?? null;\n  return null;\n}\n",
        )
        .unwrap(),
    );
    let graph = builder.build();
    for query in ["where is operator defined", "operator"] {
        let hits = exact_matches(&graph, query);
        let first = hits.first().unwrap_or_else(|| panic!("{query}: no hit"));
        assert_eq!(
            (first.file.as_str(), first.line),
            ("web/App.tsx", 3),
            "{query}: {hits:?}"
        );
        assert_eq!(first.symbol.as_deref(), Some("AppShell"));
    }
}

/// Eagle small lookups: a module docstring belongs to no symbol, so text
/// search over symbol bodies cannot see it; the file's source can.
#[test]
fn module_level_text_is_found_in_the_file_source() {
    let source = "\"\"\"Request/response schemas for the authenticate endpoint.\"\"\"\n\nclass Body:\n    user: str\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("server/api/schemas.py", source).unwrap());
    let graph = builder.build();
    let query = "Request/response schemas for the authenticate endpoint.";
    assert!(
        exact_matches(&graph, query).is_empty(),
        "no symbol body holds it"
    );
    let hits = super::exact::exact_matches_in_sources(&graph, query, &[], |file| {
        (file == "server/api/schemas.py").then(|| source.to_string())
    });
    let first = hits.first().expect("found in the source");
    assert_eq!(
        (first.file.as_str(), first.line),
        ("server/api/schemas.py", 1)
    );
}

/// Eagle small lookups (held-out half): `const options` sits inside an
/// anonymous event-listener callback in `sw.js`, and `WEB_CONCURRENCY` is read
/// by module-level code in `gunicorn.conf.py`. No symbol body holds either;
/// grep reads the file, and so must the fallback.
#[test]
fn definitions_and_names_outside_any_symbol_are_found_in_the_source() {
    // Neither file has a named symbol, so neither is in the graph's nodes.
    let worker = "self.addEventListener('push', (event) => {\n  const options = { body: event.data };\n  event.waitUntil(self.registration.showNotification('x', options));\n});\n";
    let config = "import os\n\nworkers = int(os.environ.get(\"WEB_CONCURRENCY\", \"2\"))\n";
    let test = "const options = [1, 2];\ntest('renders', () => { render(options); });\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("server/pwa/sw.js", worker).unwrap());
    builder.add_file(parse_file("server/gunicorn.conf.py", config).unwrap());
    builder.add_file(parse_file("web/Select.test.tsx", test).unwrap());
    let graph = builder.build();
    let sources = |file: &str| match file {
        "server/pwa/sw.js" => Some(worker.to_string()),
        "server/gunicorn.conf.py" => Some(config.to_string()),
        "web/Select.test.tsx" => Some(test.to_string()),
        _ => None,
    };
    let indexed: Vec<String> = [
        "server/pwa/sw.js",
        "server/gunicorn.conf.py",
        "web/Select.test.tsx",
    ]
    .iter()
    .map(|file| file.to_string())
    .collect();
    let hits = super::exact::exact_matches_in_sources(
        &graph,
        "where is options defined",
        &indexed,
        sources,
    );
    let first = hits.first().expect("a definition");
    assert_eq!(
        (first.file.as_str(), first.line),
        ("server/pwa/sw.js", 2),
        "{hits:?}"
    );

    let hits = super::exact::exact_matches_in_sources(&graph, "WEB_CONCURRENCY", &indexed, sources);
    let first = hits.first().expect("a reference");
    assert_eq!(
        (first.file.as_str(), first.line),
        ("server/gunicorn.conf.py", 3),
        "{hits:?}"
    );
}

/// Eagle h22: "add a user name parameter to GET /me/sessions ...". The route
/// is defined as `@router.get("/sessions")` on a router with prefix
/// `/api/v1/me`, so the full path appears in no decorator. The handler line is
/// the answer; a client that calls the full path comes after it, and a router
/// with a different prefix that also has `/sessions` is not a match.
#[test]
fn a_route_path_resolves_to_the_handler_under_its_router_prefix() {
    let handler = "router = APIRouter(prefix=\"/api/v1/me\")\n\n@router.get(\"/record\")\ndef my_record():\n    return {}\n\n@router.get(\"/sessions\")\ndef my_sessions():\n    return []\n";
    let other = "router = APIRouter(prefix=\"/api/v1/operations\")\n\n@router.get(\"/sessions\")\ndef all_sessions():\n    return []\n";
    let client = "export const api = {\n  getMySessions: () => request(`/me/sessions`),\n};\n";
    let test = "def test_me():\n    client.get(\"/api/v1/me/sessions\")\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("server/api/auth_session.py", handler).unwrap());
    builder.add_file(parse_file("server/api/operations.py", other).unwrap());
    builder.add_file(parse_file("web/api.ts", client).unwrap());
    builder.add_file(parse_file("server/tests/test_me.py", test).unwrap());
    let graph = builder.build();
    let sources = |file: &str| match file {
        "server/api/auth_session.py" => Some(handler.to_string()),
        "server/api/operations.py" => Some(other.to_string()),
        "web/api.ts" => Some(client.to_string()),
        "server/tests/test_me.py" => Some(test.to_string()),
        _ => None,
    };
    let indexed: Vec<String> = [
        "server/api/auth_session.py",
        "server/api/operations.py",
        "web/api.ts",
        "server/tests/test_me.py",
    ]
    .iter()
    .map(|file| file.to_string())
    .collect();
    let query = "add a user name parameter to GET /me/sessions so helpdesk can see other sessions";
    let hits = super::exact::exact_matches_in_sources(&graph, query, &indexed, sources);
    let first = hits.first().expect("a route hit");
    assert_eq!(
        (first.file.as_str(), first.line, first.kind),
        ("server/api/auth_session.py", 7, ExactKind::Route),
        "{hits:?}"
    );
    assert_eq!(first.symbol.as_deref(), Some("my_sessions"), "{hits:?}");
    assert!(
        hits.iter().any(|hit| hit.file == "web/api.ts"),
        "the client calling the full path is a hit: {hits:?}"
    );
    assert!(
        hits.iter()
            .all(|hit| hit.file != "server/api/operations.py"),
        "another router's /sessions is not this route: {hits:?}"
    );
    assert!(
        hits.iter().all(|hit| !hit.file.contains("/tests/")),
        "{hits:?}"
    );
}

#[test]
fn a_slash_in_prose_is_not_a_route() {
    let graph = graph();
    for query in [
        "make it work and/or fail closed",
        "use a 1/2 second timeout",
        "/",
    ] {
        let hits = super::exact::exact_matches_in_sources(&graph, query, &[], |_| None);
        assert!(
            hits.iter().all(|hit| hit.kind != ExactKind::Route),
            "{query}: {hits:?}"
        );
    }
}

/// agents-py a14: `retry_policies` is defined in the library and used by an
/// example; hits sorted by path put `examples/basic/retry.py` first. Example
/// and test code supports the change; the library is what changes.
#[test]
fn library_definitions_lead_example_and_test_definitions() {
    let library = "def retry_policies():\n    return []\n";
    let example = "def retry_policies():\n    return ['example']\n";
    let integration = "def retry_policies():\n    return ['it']\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("examples/basic/retry.py", example).unwrap());
    builder.add_file(parse_file("integration_tests/openai/retry_checks.py", integration).unwrap());
    builder.add_file(parse_file("src/agents/retry.py", library).unwrap());
    let graph = builder.build();
    let hits = exact_matches(&graph, "add a retry_policies helper");
    assert_eq!(
        hits.first().map(|hit| hit.file.as_str()),
        Some("src/agents/retry.py"),
        "{hits:?}"
    );
    assert!(super::agent::is_supporting_code("examples/basic/retry.py"));
    assert!(super::agent::is_supporting_code(
        "integration_tests/openai/retry_checks.py"
    ));
    assert!(super::agent::is_supporting_code(
        "frontend/e2e/workflow-support.ts"
    ));
    assert!(super::agent::is_supporting_code("server/tests/test_api.py"));
    assert!(super::agent::is_supporting_code("pkg/test_widgets.py"));
    assert!(!super::agent::is_supporting_code("src/agents/retry.py"));
    assert!(!super::agent::is_supporting_code(
        "frontend/src/pages/UsersPage.tsx"
    ));
    assert!(!super::agent::is_supporting_code(
        "backend/src/soap/api/admin_ledger.py"
    ));
}

/// agents-py a14: `retry_policies = _RetryPolicies()` is a module-level
/// assignment in the library, and the only symbol bodies naming it were in
/// examples, so the examples answered and the library was never read. A
/// top-level assignment is a definition, as `rg '^retry_policies ='` finds it.
#[test]
fn a_module_level_assignment_is_the_definition_examples_are_not() {
    let library = "class _RetryPolicies:\n    def never(self):\n        return None\n\n\nretry_policies = _RetryPolicies()\n";
    let example = "def main():\n    policy = retry_policies.never()\n    return policy\n";
    let mut builder = GraphBuilder::new();
    builder.add_file(parse_file("examples/basic/retry.py", example).unwrap());
    builder.add_file(parse_file("src/agents/retry.py", library).unwrap());
    let graph = builder.build();
    let sources = |file: &str| match file {
        "examples/basic/retry.py" => Some(example.to_string()),
        "src/agents/retry.py" => Some(library.to_string()),
        _ => None,
    };
    let indexed = vec![
        "examples/basic/retry.py".to_string(),
        "src/agents/retry.py".to_string(),
    ];
    let hits = super::exact::exact_matches_in_sources(
        &graph,
        "Add a retry_policies helper that retries only on given error codes",
        &indexed,
        sources,
    );
    let first = hits.first().expect("a definition");
    assert_eq!(
        (first.file.as_str(), first.line, first.kind),
        ("src/agents/retry.py", 6, ExactKind::Name),
        "{hits:?}"
    );
}

/// sox s10: "... for the csv_population plugin ..." names a package
/// directory, `plugins/csv_population/`, not a symbol. Text matches spread
/// over seeds, tests and fixtures; the package's own modules are the answer.
#[test]
fn a_name_that_is_a_module_or_package_resolves_to_its_files() {
    let parser = "def parse_rows(text):\n    return []\n";
    let plugin = "class CsvPopulationPlugin:\n    name = 'csv_population'\n";
    let seed = "SYSTEMS = [{'plugin': 'csv_population'}]\n";
    let mut builder = GraphBuilder::new();
    builder
        .add_file(parse_file("backend/src/soap/plugins/csv_population/parser.py", parser).unwrap());
    builder
        .add_file(parse_file("backend/src/soap/plugins/csv_population/plugin.py", plugin).unwrap());
    builder.add_file(parse_file("backend/src/soap/registry/demo_seed.py", seed).unwrap());
    builder.add_file(parse_file("backend/tests/test_csv.py", seed).unwrap());
    let graph = builder.build();
    let indexed: Vec<String> = [
        "backend/src/soap/plugins/csv_population/parser.py",
        "backend/src/soap/plugins/csv_population/plugin.py",
        "backend/src/soap/registry/demo_seed.py",
        "backend/tests/test_csv.py",
    ]
    .iter()
    .map(|f| f.to_string())
    .collect();
    let hits = super::exact::exact_matches_in_sources(
        &graph,
        "Allow an optional department column for the csv_population plugin",
        &indexed,
        |_| None,
    );
    let files: Vec<&str> = hits.iter().map(|hit| hit.file.as_str()).collect();
    assert_eq!(
        files.iter().take(2).copied().collect::<Vec<_>>(),
        [
            "backend/src/soap/plugins/csv_population/parser.py",
            "backend/src/soap/plugins/csv_population/plugin.py"
        ],
        "{hits:?}"
    );
    assert!(
        hits.iter().take(2).all(|hit| hit.kind == ExactKind::Path),
        "{hits:?}"
    );
}
