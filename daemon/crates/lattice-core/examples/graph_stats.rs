//! Builds the code graph for a directory and prints node/edge counts plus a
//! hash of the canonical edge list, to check that the same files give the
//! same graph. Usage: cargo run --release --example graph_stats -- <dir>
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use lattice_core::graph::builder::GraphBuilder;
use lattice_core::parser::parse_file;

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if !matches!(
                name.as_str(),
                ".git" | ".lattice" | "node_modules" | ".venv" | "venv"
            ) {
                walk(root, &path, out);
            }
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().to_string());
        }
    }
}

fn main() {
    let root = std::env::args().nth(1).expect("directory");
    let root = Path::new(&root);
    let mut files = Vec::new();
    walk(root, root, &mut files);
    let mut parsed = Vec::new();
    for file in &files {
        let Ok(source) = std::fs::read_to_string(root.join(file)) else {
            continue;
        };
        if let Ok(p) = parse_file(file, &source) {
            parsed.push(p);
        }
    }
    for (label, reverse) in [("forward", false), ("reverse", true)] {
        let mut builder = GraphBuilder::new();
        let order: Vec<_> = if reverse {
            parsed.iter().rev().cloned().collect()
        } else {
            parsed.clone()
        };
        for p in order {
            builder.add_file(p);
        }
        let graph = builder.build();
        let mut edges: Vec<String> = graph
            .all_edges()
            .iter()
            .map(|(a, b, k)| {
                format!(
                    "{}:{}:{} {} {}:{}:{}",
                    a.file,
                    a.name,
                    a.line,
                    k.short_code(),
                    b.file,
                    b.name,
                    b.line
                )
            })
            .collect();
        edges.sort();
        let mut hasher = DefaultHasher::new();
        edges.hash(&mut hasher);
        println!(
            "{label}: files={} nodes={} edges={} unique_edges={} hash={:x}",
            parsed.len(),
            graph.node_count(),
            graph.edge_count(),
            {
                let mut e = edges.clone();
                e.dedup();
                e.len()
            },
            hasher.finish()
        );
    }
}
