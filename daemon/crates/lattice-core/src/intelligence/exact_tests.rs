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
    let hits = super::exact::exact_matches_in_sources(&graph, query, |file| {
        (file == "server/api/schemas.py").then(|| source.to_string())
    });
    let first = hits.first().expect("found in the source");
    assert_eq!(
        (first.file.as_str(), first.line),
        ("server/api/schemas.py", 1)
    );
}
