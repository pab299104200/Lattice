//! When a `prepare_change` answer is not sure (`weak` / `none`), it runs the
//! search an agent would run next and returns the result, stating what was
//! searched. This saves the agent a second call.

use super::grep_fallback::grep_fallback;

fn sources() -> Vec<(String, String)> {
    vec![
        (
            "server/audit/siem.py".to_string(),
            "def to_cef(event):\n    severity = _severity(event)\n    return f'CEF:0|{severity}'\n\ndef _severity(event):\n    return 9 if event.kind == 'breakglass' else 3\n".to_string(),
        ),
        (
            "server/audit/shipper.py".to_string(),
            "def ship(event, target):\n    target.deliver(event)\n".to_string(),
        ),
        (
            "server/app.py".to_string(),
            "def create_app():\n    return App()\n".to_string(),
        ),
        (
            "server/tests/test_siem.py".to_string(),
            "def test_severity():\n    assert _severity(event) == 3\n".to_string(),
        ),
    ]
}

fn run(query: &str) -> super::grep_fallback::GrepFallback {
    let sources = sources();
    let files: Vec<String> = sources.iter().map(|(file, _)| file.clone()).collect();
    grep_fallback(&files, query, |file| {
        sources
            .iter()
            .find(|(path, _)| path == file)
            .map(|(_, source)| source.clone())
    })
}

#[test]
fn files_containing_more_of_the_requests_words_rank_first_with_their_lines() {
    let result = run("make a denied logon event show up at the same low severity in the siem feed");
    let first = result.files.first().expect("a match");
    assert_eq!(first.file, "server/audit/siem.py", "{result:?}");
    assert!(
        first.words.iter().any(|word| word == "severity"),
        "{result:?}"
    );
    let (line, text) = first.lines.first().expect("a matching line");
    assert!(
        *line >= 1 && text.to_lowercase().contains("severity"),
        "{result:?}"
    );
    assert!(
        result
            .files
            .iter()
            .position(|hit| hit.file.contains("/tests/"))
            .map_or(true, |test| test > 0),
        "implementation before tests: {result:?}"
    );
}

#[test]
fn the_result_states_the_equivalent_command_and_what_was_searched() {
    let result = run("make a denied logon event show up at the same low severity in the siem feed");
    assert!(result.command.starts_with("rg -i -c"), "{}", result.command);
    for word in &result.words {
        assert!(
            result.command.contains(&format!("-e '{word}'")),
            "{}",
            result.command
        );
    }
    assert_eq!(result.files_searched, 4);
    assert!(
        !result
            .words
            .iter()
            .any(|word| word == "the" || word == "make"),
        "{:?}",
        result.words
    );
}

#[test]
fn a_request_with_no_words_in_the_code_finds_nothing() {
    let result = run("rotate the quarterly vendor invoices");
    assert!(result.files.is_empty(), "{result:?}");
}
