//! The search an agent would run next when an answer is not sure.
//!
//! When `prepare_change` reports `weak` or `none` confidence, the agent's next
//! step is a grep for the request's words. Running it here, in-process over
//! the indexed files, returns that result in the same answer and says exactly
//! what was searched. No shell is spawned and no request text reaches a
//! command line.

use std::collections::HashSet;

use super::agent::is_test_file;
use super::file_text::STOP_WORDS;

/// Words searched, at most (a safety bound; requests rarely have more).
/// Ranking files by how many of the words they contain needs many words to
/// tell files apart: on 64 Eagle change requests, searching every content
/// word put the right file in the top 5 for 53, the 6 rarest only for 35.
const MAX_WORDS: usize = 30;
/// A word found in more than this share of files says nothing about where to
/// look; it is dropped (unless the repository is tiny).
const MAX_WORD_FILE_SHARE: f64 = 0.4;
const MAX_FILES: usize = 5;
const MAX_LINES_PER_FILE: usize = 2;
const MAX_LINE_CHARS: usize = 120;
/// Repositories with more indexed files than this are not scanned.
const MAX_SCAN_FILES: usize = 3_000;

/// One file found by the search.
#[derive(Debug, Clone, PartialEq)]
pub struct GrepFileHit {
    pub file: String,
    /// Searched words the file contains.
    pub words: Vec<String>,
    /// Total matches of the searched words in the file.
    pub matches: usize,
    /// Up to two matching lines, `(line, text)`, the lines with most words first.
    pub lines: Vec<(usize, String)>,
}

/// The search that was run and what it found.
#[derive(Debug, Clone, PartialEq)]
pub struct GrepFallback {
    /// The equivalent `rg` command, so the agent knows exactly what was
    /// searched and can rerun or refine it.
    pub command: String,
    pub words: Vec<String>,
    pub files_searched: usize,
    /// Files ranked by how many of the words they contain, then by matches;
    /// tests after implementation at the same count.
    pub files: Vec<GrepFileHit>,
}

fn request_words(query: &str) -> Vec<String> {
    let mut words = Vec::new();
    for token in query.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        let word = token.to_lowercase();
        if word.chars().count() >= 4
            && !STOP_WORDS.contains(&word.as_str())
            && !words.contains(&word)
        {
            words.push(word);
        }
    }
    words
}

fn is_doc_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown") || lower.ends_with(".mdx")
}

fn truncate(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= MAX_LINE_CHARS {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(MAX_LINE_CHARS).collect();
    format!("{prefix}…")
}

/// Search the indexed code files for the request's content words, as
/// `rg -i -c -e w1 -e w2 ...` would, ranking files by how many of the words
/// they contain. `read` returns a file's source.
pub fn grep_fallback(
    indexed_files: &[String],
    query: &str,
    read: impl Fn(&str) -> Option<String>,
) -> GrepFallback {
    let mut files: Vec<&String> = indexed_files
        .iter()
        .filter(|file| !is_doc_path(file))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    files.sort();
    let candidates = request_words(query);
    let empty = |words: Vec<String>, searched: usize| GrepFallback {
        command: command_for(&words),
        words,
        files_searched: searched,
        files: Vec::new(),
    };
    if candidates.is_empty() || files.len() > MAX_SCAN_FILES {
        return empty(candidates.into_iter().take(MAX_WORDS).collect(), 0);
    }

    let sources: Vec<(&String, String)> = files
        .iter()
        .filter_map(|file| read(file).map(|source| (*file, source.to_lowercase())))
        .collect();
    let searched = sources.len();
    let max_files_per_word = ((searched as f64 * MAX_WORD_FILE_SHARE) as usize).max(2);
    let searched_words: Vec<String> = candidates.iter().take(MAX_WORDS).cloned().collect();
    let mut words: Vec<(String, usize)> = candidates
        .into_iter()
        .map(|word| {
            let df = sources
                .iter()
                .filter(|(_, source)| source.contains(&word))
                .count();
            (word, df)
        })
        .filter(|(_, df)| *df > 0 && *df <= max_files_per_word)
        .collect();
    words.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    words.truncate(MAX_WORDS);
    let words: Vec<String> = words.into_iter().map(|(word, _)| word).collect();
    if words.is_empty() {
        // None of the words is specific to any file: report what was searched.
        return empty(searched_words, searched);
    }

    let mut hits: Vec<GrepFileHit> = sources
        .iter()
        .filter_map(|(file, source)| {
            let found: Vec<String> = words
                .iter()
                .filter(|word| source.contains(word.as_str()))
                .cloned()
                .collect();
            if found.is_empty() {
                return None;
            }
            let matches = found
                .iter()
                .map(|word| source.matches(word.as_str()).count())
                .sum();
            Some(GrepFileHit {
                file: (*file).clone(),
                words: found,
                matches,
                lines: Vec::new(),
            })
        })
        .collect();
    hits.sort_by(|a, b| {
        b.words
            .len()
            .cmp(&a.words.len())
            .then_with(|| is_test_file(&a.file).cmp(&is_test_file(&b.file)))
            .then_with(|| b.matches.cmp(&a.matches))
            .then_with(|| a.file.cmp(&b.file))
    });
    hits.truncate(MAX_FILES);

    // Matching lines, from the original (not lower-cased) source.
    for hit in &mut hits {
        let Some(original) = read(&hit.file) else {
            continue;
        };
        let mut lines: Vec<(usize, usize, String)> = original
            .lines()
            .enumerate()
            .filter_map(|(index, text)| {
                let lower = text.to_lowercase();
                let count = hit
                    .words
                    .iter()
                    .filter(|word| lower.contains(word.as_str()))
                    .count();
                (count > 0).then(|| (count, index + 1, truncate(text)))
            })
            .collect();
        lines.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hit.lines = lines
            .into_iter()
            .take(MAX_LINES_PER_FILE)
            .map(|(_, line, text)| (line, text))
            .collect();
        hit.lines.sort_by_key(|(line, _)| *line);
    }

    GrepFallback {
        command: command_for(&words),
        words,
        files_searched: searched,
        files: hits,
    }
}

fn command_for(words: &[String]) -> String {
    let patterns: Vec<String> = words.iter().map(|word| format!("-e '{word}'")).collect();
    format!("rg -i -c {}", patterns.join(" "))
}
