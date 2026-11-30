use lattice_core::indexer::BatchIndexReport;
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::SystemTime;

/// The bounded, user-visible truth about files that could not be traversed,
/// read, or parsed into the currently published shard. It is intentionally
/// independent from watcher availability.
#[derive(Debug, Default)]
pub(crate) struct IndexHealth {
    failed_files: Mutex<BTreeSet<String>>,
    resource_limited: Mutex<Option<String>>,
    /// When the published index last changed (a full index or a watcher batch).
    updated_at: Mutex<Option<SystemTime>>,
    /// Saved files the watcher has seen but not yet indexed.
    pending: Mutex<BTreeSet<String>>,
}

/// How fresh the published index is, as answers report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct IndexFreshness {
    pub(crate) updated_secs_ago: Option<u64>,
    pub(crate) pending: usize,
    pub(crate) pending_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct IndexHealthSnapshot {
    pub(crate) is_partial: bool,
    pub(crate) parse_failures: usize,
    pub(crate) failed_files: Vec<String>,
    pub(crate) resource_limited: Option<String>,
}

impl IndexHealth {
    /// Replace state after a full index. Files absent from a full report are
    /// known-good (or absent), so retaining old failures would be stale.
    pub(crate) fn replace_from_report(&self, report: &BatchIndexReport) {
        let Ok(mut failed_files) = self.failed_files.lock() else {
            return;
        };
        *failed_files = failed_file_paths(report).collect();
        if let Ok(mut limited) = self.resource_limited.lock() {
            *limited = None;
        }
        self.mark_updated();
    }

    fn mark_updated(&self) {
        if let Ok(mut updated) = self.updated_at.lock() {
            *updated = Some(SystemTime::now());
        }
    }

    pub(crate) fn mark_pending(&self, files: impl IntoIterator<Item = String>) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.extend(files);
        }
    }

    pub(crate) fn clear_pending(&self, files: &[String]) {
        if let Ok(mut pending) = self.pending.lock() {
            for file in files {
                pending.remove(file);
            }
        }
    }

    pub(crate) fn freshness(&self, file_limit: usize) -> IndexFreshness {
        let updated_secs_ago = self.updated_at.lock().ok().and_then(|updated| {
            updated.map(|at| at.elapsed().map(|age| age.as_secs()).unwrap_or(0))
        });
        let (pending, pending_files) = self
            .pending
            .lock()
            .map(|files| {
                (
                    files.len(),
                    files.iter().take(file_limit).cloned().collect(),
                )
            })
            .unwrap_or_default();
        IndexFreshness {
            updated_secs_ago,
            pending,
            pending_files,
        }
    }

    pub(crate) fn mark_resource_limited(&self, reason: String) {
        if let Ok(mut limited) = self.resource_limited.lock() {
            *limited = Some(reason);
        }
    }

    /// Merge a watcher batch into existing state. A successful reparse and a
    /// deletion both resolve a prior failure; a new failure adds the affected
    /// file. This preserves failures from untouched files.
    pub(crate) fn merge_change_report(&self, report: &BatchIndexReport) {
        let Ok(mut failed_files) = self.failed_files.lock() else {
            return;
        };
        for file in report
            .indexed_files
            .iter()
            .chain(report.removed_files.iter())
        {
            failed_files.remove(file);
        }
        failed_files.extend(failed_file_paths(report));
        drop(failed_files);
        self.mark_updated();
    }

    pub(crate) fn snapshot(&self, failed_file_limit: usize) -> IndexHealthSnapshot {
        let (parse_failures, failed_files) = self
            .failed_files
            .lock()
            .map(|files| {
                (
                    files.len(),
                    files.iter().take(failed_file_limit).cloned().collect(),
                )
            })
            .unwrap_or_default();
        let resource_limited = self
            .resource_limited
            .lock()
            .ok()
            .and_then(|reason| reason.clone());
        IndexHealthSnapshot {
            is_partial: parse_failures > 0 || resource_limited.is_some(),
            parse_failures,
            failed_files,
            resource_limited,
        }
    }
}

fn failed_file_paths(report: &BatchIndexReport) -> impl Iterator<Item = String> + '_ {
    report.failures.iter().map(|failure| failure.file.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_core::indexer::{IndexFailure, IndexFailureKind};

    fn report(
        indexed_files: &[&str],
        removed_files: &[&str],
        failed_files: &[&str],
    ) -> BatchIndexReport {
        BatchIndexReport {
            requested_count: indexed_files.len() + failed_files.len(),
            indexed_count: indexed_files.len(),
            is_partial: !failed_files.is_empty(),
            indexed_files: indexed_files.iter().map(ToString::to_string).collect(),
            removed_files: removed_files.iter().map(ToString::to_string).collect(),
            failures: failed_files
                .iter()
                .map(|file| IndexFailure {
                    file: (*file).to_string(),
                    kind: IndexFailureKind::ParseError,
                    message: "invalid source".to_string(),
                })
                .collect(),
        }
    }

    /// Answers say how fresh the index is: when it last changed and which
    /// saved files are not indexed yet, so an agent knows what to read itself.
    #[test]
    fn freshness_reports_pending_files_until_they_are_indexed() {
        let health = IndexHealth::default();
        assert_eq!(health.freshness(3).updated_secs_ago, None, "never indexed");
        health.replace_from_report(&report(&["a.rs"], &[], &[]));
        assert_eq!(health.freshness(3).updated_secs_ago, Some(0));

        health.mark_pending(["src/z.rs".to_string(), "src/b.rs".to_string()]);
        health.mark_pending(["src/b.rs".to_string()]);
        let fresh = health.freshness(1);
        assert_eq!(fresh.pending, 2);
        assert_eq!(fresh.pending_files, ["src/b.rs"], "sorted, bounded");

        health.clear_pending(&["src/b.rs".to_string(), "src/z.rs".to_string()]);
        assert_eq!(health.freshness(3).pending, 0);
    }

    #[test]
    fn change_reports_merge_failures_and_clear_successes_or_deletions() {
        let health = IndexHealth::default();
        health.replace_from_report(&report(&[], &[], &["z.rs", "a.rs"]));
        health.merge_change_report(&report(&["a.rs"], &["z.rs"], &["m.rs"]));

        assert_eq!(
            health.snapshot(10),
            IndexHealthSnapshot {
                is_partial: true,
                parse_failures: 1,
                failed_files: vec!["m.rs".to_string()],
                resource_limited: None,
            }
        );
    }

    #[test]
    fn snapshot_is_deterministic_and_bounded() {
        let health = IndexHealth::default();
        health.replace_from_report(&report(&[], &[], &["z.rs", "a.rs", "m.rs"]));

        assert_eq!(
            health.snapshot(2).failed_files,
            vec!["a.rs".to_string(), "m.rs".to_string()]
        );
    }
}
