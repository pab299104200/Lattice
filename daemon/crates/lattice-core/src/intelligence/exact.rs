//! Exact lookups: answer the way grep would when a request names a symbol or
//! quotes text that exists verbatim in the code.
//!
//! Fuzzy ranking is the wrong tool for "where is `begin_registration`
//! defined" or a pasted error message: the answer is known exactly, and an
//! agent can only trust a tool that returns it first, at the right line.

use std::collections::HashSet;

use super::agent::{is_supporting_code, is_test_file};
use crate::graph::{CodeGraph, GraphNode};
use crate::symbols::{Language, SymbolKind};

/// How an exact hit matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExactKind {
    /// A symbol whose name is exactly a name in the request: its definition.
    Name,
    /// Code that contains the request's text verbatim.
    Text,
    /// A handler for a route path the request names (`GET /me/sessions`),
    /// declared as a router prefix plus a path, or code using the full path.
    Route,
    /// A file whose module or package is the name the request gives
    /// (`csv_population` for `plugins/csv_population/parser.py`).
    Path,
}

/// One exact hit, located as grep would report it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExactHit {
    pub file: String,
    /// 1-based line of the definition (`Name`) or of the matching text (`Text`).
    pub line: usize,
    /// The defining symbol, or the most specific symbol containing the text.
    pub symbol: Option<String>,
    /// Short kind code of `symbol`.
    pub symbol_kind: String,
    pub kind: ExactKind,
    /// The name or text that matched.
    pub matched: String,
}

/// More files than this is not a specific answer: common text such as a
/// shared CSS class or `return None` says nothing about where to look.
const MAX_TEXT_FILES: usize = 10;
/// Shortest text treated as a literal to look up verbatim.
const MIN_TEXT_CHARS: usize = 8;
const MAX_HITS: usize = 12;

fn is_doc(node: &GraphNode) -> bool {
    node.language == Language::Markdown
        || matches!(node.kind, SymbolKind::Document | SymbolKind::Section)
}

fn is_doc_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown") || lower.ends_with(".mdx")
}

fn identifier_shaped(token: &str) -> bool {
    let chars: Vec<char> = token.chars().collect();
    token.len() >= 3
        && chars[0].is_alphabetic() | (chars[0] == '_')
        && chars
            .iter()
            .all(|c| c.is_alphanumeric() || *c == '_' || *c == '.')
        && (token.contains('_')
            || token.contains('.')
            || chars
                .windows(2)
                .any(|w| w[0].is_lowercase() && w[1].is_uppercase()))
}

fn trim_token(token: &str) -> &str {
    token
        .trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
        .trim_end_matches('.')
}

/// Names the request asks about: backticked tokens, identifier-shaped words
/// (`snake_case`, `camelCase`, `Class.method`, `UPPER_SNAKE`), the target of
/// "where is X defined" / "definition of X" / "find X", or the whole request
/// when it is a single word.
fn requested_names(query: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        let name = trim_token(name);
        if name.len() >= 3 && !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    };
    for (index, part) in query.split('`').enumerate() {
        if index % 2 == 1 && !part.contains(char::is_whitespace) {
            push(part);
        }
    }
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.len() == 1 {
        push(words[0]);
    }
    for word in &words {
        if identifier_shaped(trim_token(word)) {
            push(word);
        }
    }
    let lower: Vec<String> = words.iter().map(|word| word.to_ascii_lowercase()).collect();
    for (index, word) in lower.iter().enumerate() {
        let next = match word.as_str() {
            "is" if index > 0 && matches!(lower[index - 1].as_str(), "where") => index + 1,
            "where's" | "find" | "locate" | "of"
                if word != "of" || index > 0 && lower[index - 1] == "definition" =>
            {
                index + 1
            }
            _ => continue,
        };
        if let Some(target) = words.get(next) {
            let target = trim_token(target);
            if !matches!(
                target.to_ascii_lowercase().as_str(),
                "the" | "a" | "an" | "where"
            ) && target
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
            {
                push(target);
            }
        }
    }
    names
}

/// The request as literal text to find verbatim, if it looks like one: a
/// quoted string, or text with spaces or punctuation that is not a sentence
/// about the code (no "where is"/"how" framing).
fn requested_text(query: &str) -> Option<String> {
    let trimmed = query.trim();
    for quote in ['"', '\''] {
        if let (Some(start), Some(end)) = (trimmed.find(quote), trimmed.rfind(quote)) {
            if end > start + MIN_TEXT_CHARS {
                return Some(trimmed[start + 1..end].to_string());
            }
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    let framed = [
        "where ", "how ", "what ", "why ", "which ", "find ", "show ", "when ",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix));
    // A lone word is a word, not a literal; an identifier is matched by name.
    let literal_shaped = trimmed
        .chars()
        .any(|c| c.is_whitespace() || !(c.is_alphanumeric() || c == '_' || c == '.'));
    (trimmed.len() >= MIN_TEXT_CHARS && !framed && literal_shaped).then(|| trimmed.to_string())
}

/// Keywords that introduce a definition, as grep users search for them.
const DEFINITION_KEYWORDS: &[&str] = &[
    "const ",
    "let ",
    "var ",
    "def ",
    "async def ",
    "function ",
    "class ",
    "interface ",
    "type ",
    "enum ",
    "fn ",
    "struct ",
];

/// Definitions of names no symbol carries: locals inside functions and
/// components (`const operator = ...` inside `AppShell`). The hit is the
/// definition line, attributed to the most specific enclosing symbol.
fn local_definitions(nodes: &[&GraphNode], names: &[String]) -> Vec<ExactHit> {
    let mut best: std::collections::BTreeMap<(String, usize), (&GraphNode, String)> =
        std::collections::BTreeMap::new();
    for name in names {
        for node in nodes {
            for (offset, text) in node.body.lines().enumerate() {
                let defines = DEFINITION_KEYWORDS.iter().any(|keyword| {
                    let pattern = format!("{keyword}{name}");
                    text.match_indices(pattern.as_str()).any(|(at, _)| {
                        let before_ok = at == 0
                            || !text[..at]
                                .chars()
                                .next_back()
                                .is_some_and(|c| c.is_alphanumeric() || c == '_');
                        let after_ok = !text[at + pattern.len()..]
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_alphanumeric() || c == '_');
                        before_ok && after_ok
                    })
                });
                if !defines {
                    continue;
                }
                let key = (node.file.clone(), node.line + offset);
                let entry = best.entry(key).or_insert((node, name.clone()));
                if node.body.len() < entry.0.body.len() {
                    *entry = (node, name.clone());
                }
            }
        }
    }
    let files: HashSet<&String> = best.keys().map(|(file, _)| file).collect();
    if files.len() > MAX_TEXT_FILES {
        return Vec::new();
    }
    best.into_iter()
        .map(|((file, line), (node, name))| ExactHit {
            file,
            line,
            symbol: Some(node.name.clone()),
            symbol_kind: node.kind.short_code().to_string(),
            kind: ExactKind::Name,
            matched: name,
        })
        .collect()
}

fn name_matches(node: &GraphNode, name: &str) -> bool {
    node.name == name
        || node
            .name
            .rsplit_once('.')
            .is_some_and(|(_, short)| short == name)
}

fn sort_hits(hits: &mut [ExactHit]) {
    // Library code before the tests and examples that use it.
    hits.sort_by(|a, b| {
        is_supporting_code(&a.file)
            .cmp(&is_supporting_code(&b.file))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
}

/// Exact hits for a request, best first: definitions of the symbols it
/// names, otherwise the code containing its text verbatim. Empty when the
/// request names nothing that exists and quotes no text found in at most
/// `MAX_TEXT_FILES` files.
pub fn exact_matches(graph: &CodeGraph, query: &str) -> Vec<ExactHit> {
    let nodes: Vec<&GraphNode> = graph
        .all_nodes()
        .into_iter()
        .filter(|n| !is_doc(n))
        .collect();

    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for name in requested_names(query) {
        for node in nodes.iter().filter(|node| name_matches(node, &name)) {
            if seen.insert((node.file.clone(), node.line)) {
                hits.push(ExactHit {
                    file: node.file.clone(),
                    line: node.line,
                    symbol: Some(node.name.clone()),
                    symbol_kind: node.kind.short_code().to_string(),
                    kind: ExactKind::Name,
                    matched: name.clone(),
                });
            }
        }
    }
    if hits.is_empty() {
        hits = local_definitions(&nodes, &requested_names(query));
    }
    if !hits.is_empty() {
        sort_hits(&mut hits);
        hits.truncate(MAX_HITS);
        return hits;
    }

    // Text: a literal, or a requested name that is no symbol (an enum
    // member, a constant inside a dict, an environment variable).
    let mut texts: Vec<String> = requested_text(query).into_iter().collect();
    texts.extend(
        requested_names(query)
            .into_iter()
            .filter(|name| identifier_shaped(name)),
    );
    for text in texts {
        let mut by_file: std::collections::BTreeMap<&str, (&GraphNode, usize)> =
            std::collections::BTreeMap::new();
        for node in &nodes {
            let Some(offset) = node.body.find(text.as_str()) else {
                continue;
            };
            let line = node.line + node.body[..offset].matches('\n').count();
            // Most specific symbol: the smallest body containing the text.
            let entry = by_file.entry(node.file.as_str()).or_insert((node, line));
            if node.body.len() < entry.0.body.len() {
                *entry = (node, line);
            }
        }
        if by_file.is_empty() || by_file.len() > MAX_TEXT_FILES {
            continue;
        }
        for (file, (node, line)) in by_file {
            hits.push(ExactHit {
                file: file.to_string(),
                line,
                symbol: Some(node.name.clone()),
                symbol_kind: node.kind.short_code().to_string(),
                kind: ExactKind::Text,
                matched: text.clone(),
            });
        }
        break;
    }
    sort_hits(&mut hits);
    hits.truncate(MAX_HITS);
    hits
}

/// Indexed files above this count are not read whole for the source
/// fallback; symbol bodies still answer.
const MAX_SOURCE_SCAN_FILES: usize = 3_000;

fn defines_name(line: &str, name: &str) -> bool {
    // A module-level assignment (`retry_policies = _RetryPolicies()`,
    // `TIMEOUT: int = 30`) at column 0.
    if let Some(rest) = line.strip_prefix(name) {
        let rest = rest.trim_start();
        let assigns = rest.starts_with('=') && !rest.starts_with("==");
        let annotated = rest.starts_with(':') && rest.contains('=') && !rest.contains("==");
        if assigns || annotated {
            return true;
        }
    }
    DEFINITION_KEYWORDS.iter().any(|keyword| {
        let pattern = format!("{keyword}{name}");
        line.match_indices(pattern.as_str()).any(|(at, _)| {
            let before_ok = !line[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let after_ok = !line[at + pattern.len()..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            before_ok && after_ok
        })
    })
}

/// Route paths the request names: words such as `/me/sessions` or
/// `/api/v1/users/{id}`. A path needs a letter and at least four characters,
/// so `/`, `1/2` and `and/or` are not routes.
fn requested_routes(query: &str) -> Vec<String> {
    let mut routes: Vec<String> = Vec::new();
    for word in query.split_whitespace() {
        let word = word.trim_matches(|c: char| "`'\"(),;:!".contains(c));
        let word = word.split('?').next().unwrap_or("").trim_end_matches('.');
        let word = word.trim_end_matches('/');
        let segments: Vec<&str> = word.split('/').skip(1).collect();
        let path_shaped = word.starts_with('/')
            && word.len() >= 4
            && !segments.is_empty()
            && segments.iter().all(|segment| {
                !segment.is_empty()
                    && segment
                        .chars()
                        .all(|c| c.is_alphanumeric() || "_-{}:.<>".contains(c))
            })
            && word.chars().any(char::is_alphabetic);
        if path_shaped && !routes.iter().any(|existing| existing == word) {
            routes.push(word.to_string());
        }
    }
    routes
}

/// The 1-based line of the first quoted occurrence of `text` (`"text"`,
/// `'text'` or `` `text` ``).
fn quoted_line(source: &str, text: &str) -> Option<usize> {
    ['"', '\'', '`'].iter().find_map(|quote| {
        let pattern = format!("{quote}{text}{quote}");
        source
            .find(pattern.as_str())
            .map(|offset| 1 + source[..offset].matches('\n').count())
    })
}

/// Whether `source` holds a quoted string that ends with `prefix`, such as
/// `prefix="/api/v1/me"` for the prefix `/me`.
fn has_quoted_suffix(source: &str, prefix: &str) -> bool {
    ['"', '\'', '`'].iter().any(|quote| {
        let pattern = format!("{prefix}{quote}");
        source.match_indices(pattern.as_str()).any(|(at, _)| {
            // The prefix starts a path segment, inside a quoted string.
            source[..at]
                .chars()
                .rev()
                .take_while(|c| *c != '\n')
                .any(|c| c == *quote)
        })
    })
}

/// Handlers and users of the requested routes, outside tests. A handler is a
/// quoted path tail (`"/sessions"`) in a file that also declares the quoted
/// head (`"/api/v1/me"`): how routers split a route between a prefix and a
/// path. A user is code containing the full path. Handlers come first. More
/// than `MAX_TEXT_FILES` files is no specific answer.
fn route_hits(
    routes: &[String],
    nodes: &[&GraphNode],
    files: &std::collections::BTreeSet<&str>,
    read: &impl Fn(&str) -> Option<String>,
) -> Vec<ExactHit> {
    // The symbol at a line: the smallest one containing it, or a decorated
    // definition that starts just below it.
    let symbol_at = |file: &str, line: usize| {
        nodes
            .iter()
            .filter(|n| n.file == file && n.line <= line && line <= n.end_line.max(n.line))
            .min_by_key(|n| n.body.len())
            .or_else(|| {
                nodes
                    .iter()
                    .filter(|n| n.file == file && n.line > line && n.line <= line + 3)
                    .min_by_key(|n| n.line)
            })
            .copied()
    };
    let hit = |file: &str, line: usize, route: &str| {
        let node = symbol_at(file, line);
        ExactHit {
            file: file.to_string(),
            line,
            symbol: node.map(|n| n.name.clone()),
            symbol_kind: node.map_or_else(String::new, |n| n.kind.short_code().to_string()),
            kind: ExactKind::Route,
            matched: route.to_string(),
        }
    };
    let mut handlers = Vec::new();
    let mut users = Vec::new();
    for file in files.iter().copied().filter(|file| !is_test_file(file)) {
        let Some(source) = read(file) else {
            continue;
        };
        for route in routes {
            let segments: Vec<&str> = route.split('/').skip(1).collect();
            let handler_line = (1..segments.len()).find_map(|split| {
                let head = format!("/{}", segments[..split].join("/"));
                let tail = format!("/{}", segments[split..].join("/"));
                has_quoted_suffix(&source, &head)
                    .then(|| quoted_line(&source, &tail))
                    .flatten()
            });
            if let Some(line) = handler_line {
                handlers.push(hit(file, line, route));
                break;
            }
            if let Some(offset) = source.find(route.as_str()) {
                let line = 1 + source[..offset].matches('\n').count();
                users.push(hit(file, line, route));
                break;
            }
        }
    }
    if handlers.len() > MAX_TEXT_FILES {
        return Vec::new();
    }
    if handlers.len() + users.len() > MAX_TEXT_FILES {
        users.clear();
    }
    handlers.extend(users);
    handlers
}

/// [`exact_matches`], then the indexed files' source as `read` returns it,
/// for what no symbol body holds: definitions inside anonymous callbacks,
/// module-level code, module docstrings. The source is read only when the
/// symbol pass found nothing outside tests, and only for repositories of at
/// most `MAX_SOURCE_SCAN_FILES` indexed files.
///
/// `indexed_files` lists every indexed source file: a file with no named
/// symbol (only anonymous callbacks, or only module-level code) has no graph
/// node, so the graph alone cannot name it.
pub fn exact_matches_in_sources(
    graph: &CodeGraph,
    query: &str,
    indexed_files: &[String],
    read: impl Fn(&str) -> Option<String>,
) -> Vec<ExactHit> {
    let hits = exact_matches_in_symbols_and_sources(graph, query, indexed_files, read);
    let paths = path_hits(graph, query, indexed_files);
    if paths.is_empty() {
        return hits;
    }
    // A definition of the name leads; then the module or package it names;
    // then the rest (text, routes, supporting code).
    let (definitions, rest): (Vec<ExactHit>, Vec<ExactHit>) = hits
        .into_iter()
        .partition(|hit| hit.kind == ExactKind::Name && !is_supporting_code(&hit.file));
    let mut out = definitions;
    for hit in paths {
        if !out.iter().any(|kept| kept.file == hit.file) {
            out.push(hit);
        }
    }
    for hit in rest {
        if !out
            .iter()
            .any(|kept| kept.file == hit.file && kept.line == hit.line)
        {
            out.push(hit);
        }
    }
    out.truncate(MAX_HITS);
    out
}

/// Files whose directory or file stem is an identifier the request names:
/// `csv_population` is the package `plugins/csv_population/`, as
/// `fd csv_population` finds it. Tests, examples and docs are left out; more
/// than `MAX_TEXT_FILES` files is no specific answer.
fn path_hits(graph: &CodeGraph, query: &str, indexed_files: &[String]) -> Vec<ExactHit> {
    let names: Vec<String> = requested_names(query)
        .into_iter()
        .filter(|name| identifier_shaped(name) && !name.contains('.'))
        .map(|name| name.to_ascii_lowercase())
        .collect();
    if names.is_empty() {
        return Vec::new();
    }
    let nodes = graph.all_nodes();
    let files: std::collections::BTreeSet<&str> = nodes
        .iter()
        .map(|n| n.file.as_str())
        .chain(indexed_files.iter().map(String::as_str))
        .filter(|file| !is_doc_path(file) && !is_supporting_code(file))
        .collect();
    for name in names {
        let matched: Vec<&str> = files
            .iter()
            .copied()
            .filter(|file| {
                let lower = file.to_ascii_lowercase();
                let segments: Vec<&str> = lower.split('/').collect();
                let (dirs, last) = segments.split_at(segments.len().saturating_sub(1));
                let stem = last
                    .first()
                    .map(|base| base.split('.').next().unwrap_or(base))
                    .unwrap_or("");
                stem == name || dirs.iter().any(|dir| *dir == name)
            })
            .collect();
        if matched.is_empty() || matched.len() > MAX_TEXT_FILES {
            continue;
        }
        return matched
            .into_iter()
            .map(|file| {
                let first = nodes
                    .iter()
                    .filter(|n| n.file == file && !is_doc(n))
                    .min_by_key(|n| n.line);
                ExactHit {
                    file: file.to_string(),
                    line: first.map_or(1, |n| n.line),
                    symbol: first.map(|n| n.name.clone()),
                    symbol_kind: first
                        .map_or_else(String::new, |n| n.kind.short_code().to_string()),
                    kind: ExactKind::Path,
                    matched: name.clone(),
                }
            })
            .collect();
    }
    Vec::new()
}

fn exact_matches_in_symbols_and_sources(
    graph: &CodeGraph,
    query: &str,
    indexed_files: &[String],
    read: impl Fn(&str) -> Option<String>,
) -> Vec<ExactHit> {
    let mut hits = exact_matches(graph, query);
    let routes = requested_routes(query);
    if hits.iter().any(|hit| !is_supporting_code(&hit.file)) && routes.is_empty() {
        return hits;
    }
    let nodes: Vec<&GraphNode> = graph
        .all_nodes()
        .into_iter()
        .filter(|n| !is_doc(n))
        .collect();
    let files: std::collections::BTreeSet<&str> = nodes
        .iter()
        .map(|n| n.file.as_str())
        .chain(indexed_files.iter().map(String::as_str))
        .filter(|file| !is_doc_path(file))
        .collect();
    if files.len() > MAX_SOURCE_SCAN_FILES {
        return hits;
    }
    if !routes.is_empty() {
        let found = route_hits(&routes, &nodes, &files, &read);
        if !found.is_empty() {
            // The route leads; exact names the request also gives follow.
            let seen: HashSet<(String, usize)> = found
                .iter()
                .map(|hit| (hit.file.clone(), hit.line))
                .collect();
            hits.retain(|hit| !seen.contains(&(hit.file.clone(), hit.line)));
            sort_hits(&mut hits);
            let mut out = found;
            out.extend(hits);
            out.truncate(MAX_HITS);
            return out;
        }
        if hits.iter().any(|hit| !is_supporting_code(&hit.file)) {
            return hits;
        }
    }
    let names = requested_names(query);
    let mut texts: Vec<String> = requested_text(query).into_iter().collect();
    texts.extend(names.iter().filter(|name| identifier_shaped(name)).cloned());
    if names.is_empty() && texts.is_empty() {
        return hits;
    }
    let enclosing = |file: &str, line: usize| {
        nodes
            .iter()
            .filter(|n| n.file == file && n.line <= line && line <= n.end_line.max(n.line))
            .min_by_key(|n| n.body.len())
            .copied()
    };
    let seen: HashSet<(String, usize)> = hits
        .iter()
        .map(|hit| (hit.file.clone(), hit.line))
        .collect();
    let mut definitions = Vec::new();
    let mut text_hits: Vec<Vec<ExactHit>> = vec![Vec::new(); texts.len()];
    // Every non-test file counts toward how widespread a text is; examples
    // that hold a definition are kept and sorted after the library.
    for file in files.iter().copied().filter(|file| !is_test_file(file)) {
        let Some(source) = read(file) else {
            continue;
        };
        for (index, line_text) in source.lines().enumerate() {
            let line = index + 1;
            for name in &names {
                if defines_name(line_text, name) && !seen.contains(&(file.to_string(), line)) {
                    let node = enclosing(file, line);
                    definitions.push(ExactHit {
                        file: file.to_string(),
                        line,
                        symbol: node.map(|n| n.name.clone()),
                        symbol_kind: node
                            .map_or_else(String::new, |n| n.kind.short_code().to_string()),
                        kind: ExactKind::Name,
                        matched: name.clone(),
                    });
                }
            }
        }
        for (slot, text) in texts.iter().enumerate() {
            if text_hits[slot].iter().any(|hit| hit.file == file) {
                continue;
            }
            if let Some(offset) = source.find(text.as_str()) {
                let line = 1 + source[..offset].matches('\n').count();
                let node = enclosing(file, line);
                text_hits[slot].push(ExactHit {
                    file: file.to_string(),
                    line,
                    symbol: node.map(|n| n.name.clone()),
                    symbol_kind: node.map_or_else(String::new, |n| n.kind.short_code().to_string()),
                    kind: ExactKind::Text,
                    matched: text.clone(),
                });
            }
        }
    }
    let definition_files: HashSet<&String> = definitions.iter().map(|hit| &hit.file).collect();
    if !definitions.is_empty() && definition_files.len() <= MAX_TEXT_FILES {
        hits.extend(definitions);
    } else if hits.is_empty() {
        // First text (the literal, then each name) found in few enough files.
        if let Some(found) = text_hits
            .into_iter()
            .find(|found| !found.is_empty() && found.len() <= MAX_TEXT_FILES)
        {
            hits.extend(found);
        }
    }
    sort_hits(&mut hits);
    hits.truncate(MAX_HITS);
    hits
}
