//! Rank code files by how well their text matches a change request.
//!
//! Symbol-name ranking misses code whose names don't repeat the request's
//! words: a readiness endpoint named `readyz`, a quota kept in a model field
//! `daily_quota_minutes`. A plain grep finds those by text. This ranks each
//! non-test code file by the request words its text uses (names, signatures,
//! bodies, comments, path), weighting rare words by inverse document
//! frequency across files, so a request's specific words outweigh words every
//! file contains.

use std::collections::{HashMap, HashSet};

use super::agent::is_test_file;
use crate::graph::{CodeGraph, GraphNode};
use crate::symbols::{Language, SymbolKind};

/// A code file ranked by text match.
#[derive(Debug, Clone, PartialEq)]
pub struct FileTextHit {
    pub file: String,
    pub score: f64,
    /// Name of the symbol in the file whose own text matches best.
    pub best_symbol: Option<String>,
    /// Line of `best_symbol`.
    pub best_line: usize,
    /// Short kind code of `best_symbol`.
    pub best_kind: String,
    /// Request words found in the file, rarest first.
    pub matched: Vec<String>,
}

/// English function words and request filler that carry no topic.
pub(crate) const STOP_WORDS: &[&str] = &[
    "a", "about", "after", "again", "all", "also", "always", "am", "an", "and", "any", "are", "as",
    "at", "be", "because", "been", "before", "being", "but", "by", "can", "cant", "could", "did",
    "didn", "do", "does", "doesn", "don", "even", "every", "for", "from", "get", "gets", "had",
    "has", "have", "how", "i", "if", "in", "into", "is", "it", "its", "just", "let", "like",
    "make", "me", "more", "most", "my", "need", "no", "not", "now", "of", "on", "only", "or",
    "other", "our", "out", "please", "should", "so", "some", "still", "such", "than", "that",
    "the", "their", "them", "then", "there", "these", "they", "this", "those", "to", "too", "up",
    "us", "very", "want", "was", "we", "were", "what", "when", "where", "which", "while", "who",
    "why", "will", "with", "would", "you", "your", "already", "anyway", "around", "back", "both",
    "down", "each", "either", "else", "ever", "instead", "never", "off", "over", "same", "through",
    "whether", "without", "yet",
];

/// Second words that join the word before into one identifier ("time out" ->
/// timeout, "log in" -> login, "set up" -> setup).
const PARTICLES: &[&str] = &["out", "in", "up", "on", "off", "over", "down", "back"];

/// Standard BM25 parameters.
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

fn fold_plural(word: &str) -> String {
    if word.len() > 4 && word.ends_with('s') && !word.ends_with("ss") {
        word[..word.len() - 1].to_string()
    } else {
        word.to_string()
    }
}

/// Split `camelCase` / `PascalCase` into lower-case parts.
fn camel_parts(piece: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = piece.chars().collect();
    for (index, ch) in chars.iter().enumerate() {
        let boundary = index > 0
            && ch.is_uppercase()
            && (chars[index - 1].is_lowercase()
                || chars.get(index + 1).is_some_and(|next| next.is_lowercase()));
        if boundary && !current.is_empty() {
            parts.push(current.to_lowercase());
            current.clear();
        }
        current.push(*ch);
    }
    if !current.is_empty() {
        parts.push(current.to_lowercase());
    }
    parts
}

/// Words in a text: every alphanumeric token, plus the snake/camel segments of
/// compound identifiers, lower-cased and plural-folded, at least 3 characters.
fn text_words(text: &str, words: &mut HashSet<String>) {
    for token in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if token.is_empty() {
            continue;
        }
        let whole = token.to_lowercase();
        if whole.len() >= 3 {
            words.insert(fold_plural(&whole));
        }
        for piece in token.split('_').filter(|piece| !piece.is_empty()) {
            for part in camel_parts(piece) {
                if part.len() >= 3 {
                    words.insert(fold_plural(&part));
                }
            }
        }
    }
}

pub(crate) fn query_words(query: &str) -> Vec<String> {
    let mut words = HashSet::new();
    text_words(query, &mut words);
    // Adjacent words often name one identifier in code ("identity store" ->
    // identitystore, "times out" -> timeout). Pairs stay within a clause and
    // join only meaningful words, or a word and a following particle, so
    // "for each" does not become `forEach`.
    let is_stop = |word: &str| STOP_WORDS.contains(&word);
    for clause in query.split(|c: char| !(c.is_alphanumeric() || c.is_whitespace() || c == '_')) {
        let tokens: Vec<String> = clause
            .split_whitespace()
            .map(|token| fold_plural(&token.to_lowercase()))
            .collect();
        for pair in tokens.windows(2) {
            let (first, second) = (pair[0].as_str(), pair[1].as_str());
            if first.len() < 2 || second.len() < 2 || is_stop(first) {
                continue;
            }
            if !is_stop(second) || PARTICLES.contains(&second) {
                words.insert(format!("{first}{second}"));
            }
        }
    }
    let mut words: Vec<String> = words
        .into_iter()
        .filter(|word| !STOP_WORDS.contains(&word.as_str()))
        .collect();
    words.sort();
    words
}

fn node_words(node: &GraphNode) -> HashSet<String> {
    let mut words = HashSet::new();
    text_words(&node.name, &mut words);
    text_words(&node.signature, &mut words);
    text_words(&node.body, &mut words);
    words
}

fn is_doc_node(node: &GraphNode) -> bool {
    node.language == Language::Markdown
        || matches!(node.kind, SymbolKind::Document | SymbolKind::Section)
}

/// Rank non-test, non-doc code files by the request words their text uses.
/// Files sharing no request word are not returned.
/// A file, every word its symbols use, and each symbol with its own words.
type FileWords<'a> = (
    &'a str,
    HashSet<String>,
    Vec<(&'a GraphNode, HashSet<String>)>,
);

pub fn rank_files_by_text(graph: &CodeGraph, query: &str, limit: usize) -> Vec<FileTextHit> {
    let words = query_words(query);
    if words.is_empty() || limit == 0 {
        return Vec::new();
    }

    let mut nodes_by_file: HashMap<&str, Vec<&GraphNode>> = HashMap::new();
    for node in graph.all_nodes() {
        if is_doc_node(node) || is_test_file(&node.file) {
            continue;
        }
        nodes_by_file
            .entry(node.file.as_str())
            .or_default()
            .push(node);
    }

    let mut files: Vec<FileWords<'_>> = Vec::with_capacity(nodes_by_file.len());
    for (file, nodes) in nodes_by_file {
        let mut file_words = HashSet::new();
        text_words(file, &mut file_words);
        let mut per_node = Vec::with_capacity(nodes.len());
        for node in nodes {
            let words = node_words(node);
            file_words.extend(words.iter().cloned());
            per_node.push((node, words));
        }
        files.push((file, file_words, per_node));
    }

    let total = files.len() as f64;
    let average_len = (files.iter().map(|(_, words, _)| words.len()).sum::<usize>() as f64
        / total.max(1.0))
    .max(1.0);
    let idf: HashMap<&str, f64> = words
        .iter()
        .filter_map(|word| {
            let df = files
                .iter()
                .filter(|(_, file_words, _)| file_words.contains(word))
                .count();
            (df > 0).then(|| (word.as_str(), (1.0 + total / df as f64).ln()))
        })
        .collect();
    if idf.is_empty() {
        return Vec::new();
    }
    let score_of = |set: &HashSet<String>| -> f64 {
        idf.iter()
            .filter(|(word, _)| set.contains(**word))
            .map(|(_, weight)| weight)
            .sum()
    };

    let mut hits: Vec<FileTextHit> = files
        .iter()
        .filter_map(|(file, file_words, per_node)| {
            // BM25 with each word counted once per file: a file that uses
            // thousands of words matches most requests by vocabulary alone.
            let length_norm = (BM25_K1 + 1.0)
                / (1.0 + BM25_K1 * (1.0 - BM25_B + BM25_B * file_words.len() as f64 / average_len));
            let score = score_of(file_words) * length_norm;
            if score <= 0.0 {
                return None;
            }
            // The most specific symbol carrying the most weight: ties go to
            // the shorter body (a method over its enclosing class).
            let best = per_node
                .iter()
                .map(|(node, words)| (node, score_of(words)))
                .filter(|(_, score)| *score > 0.0)
                .max_by(|(a, sa), (b, sb)| {
                    sa.partial_cmp(sb)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| b.body.len().cmp(&a.body.len()))
                        .then_with(|| b.line.cmp(&a.line))
                });
            let mut matched: Vec<(&str, f64)> = idf
                .iter()
                .filter(|(word, _)| file_words.contains(**word))
                .map(|(word, weight)| (*word, *weight))
                .collect();
            matched.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(b.0))
            });
            Some(FileTextHit {
                file: file.to_string(),
                score,
                best_symbol: best.map(|(node, _)| node.name.clone()),
                best_line: best.map_or(0, |(node, _)| node.line),
                best_kind: best
                    .map_or_else(String::new, |(node, _)| node.kind.short_code().to_string()),
                matched: matched
                    .into_iter()
                    .map(|(word, _)| word.to_string())
                    .collect(),
            })
        })
        .collect();
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.file.cmp(&b.file))
    });
    hits.truncate(limit);
    hits
}
