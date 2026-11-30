use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, MutexGuard};
use tracing::Instrument;

use lattice_core::consolidation::{
    EpisodeOutcome, EpisodeTemplate, SessionConsolidationConfig, SessionConsolidator,
};
use lattice_core::embeddings::{
    embedding_runtime_status, EmbeddingProvider, EmbeddingRuntimeStatus,
};
use lattice_core::events::{
    BranchRef, EventKind, EventPage, EventQuery, EventReader, EventWriter, QueryOrder, SessionId,
};
use lattice_core::git_intelligence::GitIntelligenceSnapshot;
use lattice_core::git_intelligence_consumers::{
    missing_cochange_partners, secondary_ranking_evidence, GitIntelligenceView,
};
use lattice_core::graph::model::CodeGraph;
use lattice_core::health::complexity_facts::FileComplexityFacts;
use lattice_core::health::dead_symbol_facts::{
    DeadSymbolExclusionInputs, DeadSymbolFactProducer, DeadSymbolFactsSnapshot,
};
use lattice_core::health::graph_facts::{GraphFactProducer, GraphFactsSnapshot};
use lattice_core::health::scoring::HealthFactIndex;
use lattice_core::health::test_proximity_facts::{
    TestProximityFactProducer, TestProximitySnapshot,
};
use lattice_core::health_consumers::{
    health_section, health_status, order_impact_within_tier_by_defect_risk, select_health_warnings,
    untested_changes, HealthImpactCandidate, HealthStatusInputs, MAX_HEALTH_SECTION_FILES,
};
use lattice_core::identity::MemoryId;
use lattice_core::indexer::Indexer;
use lattice_core::intelligence::{
    diagnose_failure, expand_context, find_relevant_tests, find_stale_docs, get_backlinks,
    get_docs_capsule, get_outgoing_links, get_repo_playbook, get_working_set_context,
    impact_from_diff, plan_edit, prepare_change, summarize_subsystem, trace_scenario, BundleMode,
    DocsTargetKind, ExpandContextSeed, FailureDiagnosis, MemoryHighlight, PlanEditBundle,
    RepoPlaybook, RulesDetector, ScenarioTraceBundle, SubsystemSummary, TaskBundle,
    WorkingSetContext,
};
use lattice_core::memory::model::MemoryStructuredFields;
use lattice_core::memory::retrieval::retention_stale_by_id;
use lattice_core::memory::{
    AttributionAccessInput, AttributionDisposition as StoredAttributionDisposition,
    AttributionEventFact, AttributionEventKind, AttributionRetrievalInput, DeliveryBinding, Memory,
    MemoryClass, MemoryQueryAuthority, MemoryRecallTier, MemoryScope, MemoryStore,
    MemoryStoreAvailability, MemoryStoreFailureKind, MemoryStoreRouter, MemoryType,
    MemoryVerificationStatus, PendingAttributionCursor, PendingAttributionMetric, RecallOptions,
};
use lattice_core::memory_graph::MemoryAccessId;
use lattice_core::query::engine::{QueryAdmission, QueryAdmissionError};
use lattice_core::query::{ContextCapsule, QueryEngine, QueryProgress};
use lattice_core::storage::{GraphStore, SharedVectorIndex, StoredGitIntelligenceSnapshot};
use lattice_core::symbols::stable_file_handle;
use lattice_core::verification::ScopeFilter;
use lattice_core::watcher::should_index_file;
use lattice_core::working_memory::{summarize_state, CheckpointScope, WorkingMemoryState};
use lattice_core::workspace::WorkspaceManager;

use super::context_cache::ContextHandleCache;
use super::event_capture::{EventCapture, ToolOutcome};
use super::memory_v2;
use super::metrics_surface::MetricsSurface;
use super::server::RequestHandler;
use super::session_metrics::{SessionMetrics, SessionMetricsReport, ToolCallMetadata};
use super::workflow_v2::outcome_capture::WorkflowOutcomeRecorder;
use super::workflow_v2::{
    self, VecEventSink, WorkflowBundle, WorkflowRenderChoice, WorkflowRequest,
};
use super::working_memory_tool;
use crate::adoption_metrics::{
    source_from_arguments, suggested_files_from_tool_result, AdoptionMetricsStore,
    HealthEvidenceRecord, MemoryRetrievalRecord, MemoryUseRecord, ToolCallRecord,
};
use crate::index_health::IndexHealth;
use crate::index_work::IndexWorkCoordinator;
use crate::index_work::RuntimeWorkTracker;
use crate::memory_attribution::{
    derive_access_id, derive_metric_id, derive_retrieval_id, AccessDisposition,
    MemoryAttributionMetrics, RetrievedMemory,
};
use crate::repo_state::{resolve_repo_state, RepoStateTracker, ValidationOutcome};
use crate::rpc::request_control;
use crate::runtime_support::{
    background_vector_sync_enabled, build_incremental_index_for_roots_with_cache_budgeted,
    load_incremental_manifest, max_warm_graph_bytes, max_warm_graph_files,
    persist_incremental_cache, IncrementalIndexResult, ParsedCacheRuntime,
    WARM_GRAPH_BYTE_LIMIT_ENV, WARM_GRAPH_FILE_LIMIT_ENV,
};
use crate::trusted_check_runner::{
    load_verification_config, observation_matches_current_state, run_explicit_check,
    TrustedCheckRequest, TrustedCheckStatus,
};
use crate::watcher_health::WatcherHealth;
use crate::workspace_identity::WorkspaceIdentity;

/// MCP (Model Context Protocol) handler that routes JSON-RPC methods
/// to the appropriate tool implementations.
pub struct McpHandler {
    engine: Arc<Mutex<QueryEngine>>,
    /// The shared, non-queueing CPU query gate. A blocking worker owns its
    /// permit until it exits, so caller cancellation cannot create hidden
    /// background work beyond the configured bound.
    query_admission: QueryAdmission,
    indexer: Arc<Mutex<Indexer>>,
    memory_store: Arc<Mutex<MemoryStore>>,
    shared_memory: Option<SharedMemoryRuntime>,
    shared_memory_error: Option<String>,
    graph_store: Arc<Mutex<GraphStore>>,
    embedding_engine: Arc<OnceLock<Arc<dyn EmbeddingProvider>>>,
    vector_index: Option<SharedVectorIndex>,
    workspace_root: PathBuf,
    /// Canonical repository identity used only for durable memory scope. The
    /// checkout root remains the source/graph boundary.
    memory_workspace_id: String,
    checkout_id: String,
    parsed_cache: ParsedCacheRuntime,
    session_id: String,
    #[allow(dead_code)]
    workspace_manager: Option<Arc<Mutex<WorkspaceManager>>>,
    workspace_roots: Vec<PathBuf>,
    indexing: Arc<AtomicBool>,
    index_work: Arc<IndexWorkCoordinator>,
    runtime_work: Arc<RuntimeWorkTracker>,
    /// How long a graph-reading tool call waits for a workspace's first graph
    /// while it is being indexed (`LATTICE_BOOTSTRAP_WAIT_SECS`).
    first_graph_wait: std::time::Duration,
    /// How long a query job waits for a free worker before the request is
    /// answered "busy".
    query_admission_wait: std::time::Duration,
    context_cache: Arc<Mutex<ContextHandleCache>>,
    session_metrics: Arc<Mutex<SessionMetrics>>,
    adoption_metrics: Arc<AdoptionMetricsStore>,
    memory_attribution: Option<Arc<McpMemoryAttributionRuntime>>,
    memory_attribution_error: Option<String>,
    /// Monotonic per-handler sequence so every observed retrieval has a
    /// durable, joinable id without exposing internal ledger details on MCP.
    memory_retrieval_sequence: AtomicU64,
    attribution_metric_cursor: StdMutex<Option<PendingAttributionCursor>>,
    client_name: Arc<Mutex<Option<String>>>,
    event_capture: Option<Arc<EventCapture>>,
    workflow_outcome_recorder: Arc<WorkflowOutcomeRecorder>,
    session_consolidator: Option<Arc<StdMutex<SessionConsolidator>>>,
    working_memory_states: Arc<Mutex<HashMap<String, WorkingMemoryState>>>,
    working_memory_snapshots: Arc<Mutex<HashMap<String, WorkingMemoryState>>>,
    working_memory_checkpoint_hashes: Arc<Mutex<HashMap<String, String>>>,
    verify_explain_reports:
        Arc<Mutex<HashMap<String, memory_v2::verify_explain_memory::ExplainReport>>>,
    default_focus_files: Vec<String>,
    default_focus_dirs: Vec<String>,
    repo_state: Arc<Mutex<RepoStateTracker>>,
    refresh_running: Arc<AtomicBool>,
    watcher_health: Arc<WatcherHealth>,
    index_health: Arc<IndexHealth>,
    /// Read-only, in-memory view of snapshots already published by the Git
    /// intelligence runtime. MCP must never mine history or reopen graph.db.
    git_intelligence: Option<GitIntelligenceSnapshotHandle>,
    /// Read-only, in-memory view of health fact generations already published
    /// by the health facts runtime. MCP must never reopen graph.db to read
    /// them; a family absent here is derived from the live graph instead.
    health_facts: Option<HealthFactsSnapshotHandle>,
}

/// Runtime-to-MCP handoff for already-published Git-intelligence snapshots.
///
/// The runtime owns publication and freshness transitions. Request handling
/// only clones a bounded in-memory snapshot, so presenting history evidence
/// cannot perform repository traversal or database I/O.
#[derive(Clone, Default)]
pub(crate) struct GitIntelligenceSnapshotHandle {
    snapshots: Arc<StdMutex<HashMap<String, McpGitIntelligenceSnapshot>>>,
}

#[derive(Clone)]
struct McpGitIntelligenceSnapshot {
    generation: i64,
    snapshot: Arc<GitIntelligenceSnapshot>,
    is_fresh: bool,
}

#[allow(dead_code)]
impl GitIntelligenceSnapshotHandle {
    pub(crate) fn publish(
        &self,
        stored: StoredGitIntelligenceSnapshot,
        is_fresh: bool,
    ) -> Result<(), String> {
        let mut snapshots = self
            .snapshots
            .lock()
            .map_err(|_| "Git-intelligence snapshot handoff lock was poisoned".to_string())?;
        snapshots.insert(
            stored.repository_id,
            McpGitIntelligenceSnapshot {
                generation: stored.generation,
                snapshot: Arc::new(stored.snapshot),
                is_fresh,
            },
        );
        Ok(())
    }

    pub(crate) fn mark_stale(&self, repository_id: &str) -> Result<(), String> {
        let mut snapshots = self
            .snapshots
            .lock()
            .map_err(|_| "Git-intelligence snapshot handoff lock was poisoned".to_string())?;
        if let Some(snapshot) = snapshots.get_mut(repository_id) {
            snapshot.is_fresh = false;
        }
        Ok(())
    }

    fn read(&self, repository_id: &str) -> Result<Option<McpGitIntelligenceSnapshot>, String> {
        self.snapshots
            .lock()
            .map_err(|_| "Git-intelligence snapshot handoff lock was poisoned".to_string())
            .map(|snapshots| snapshots.get(repository_id).cloned())
    }
}

/// Runtime-to-MCP handoff for already-published health fact generations.
///
/// The health facts runtime owns publication; request handling only clones a
/// bounded set of `Arc`s. This exists for the same reason
/// [`GitIntelligenceSnapshotHandle`] does: `rpc::mcp` must never reopen
/// `graph.db` mid-request, so a store-backed generation can only reach a
/// request through an in-memory handoff the runtime filled in advance.
///
/// Each family is independently optional. A family with no active generation
/// is simply absent, and the read path falls back to deriving it from the live
/// graph exactly as it did before this handoff existed — so a cold start never
/// loses availability, it only loses speed
/// (`docs/architecture/2026-08-13-health-engine.md`).
#[derive(Clone, Default)]
pub(crate) struct HealthFactsSnapshotHandle {
    published: Arc<StdMutex<HashMap<String, PublishedHealthFacts>>>,
}

/// One repository's published fact families, as the read path consumes them.
///
/// Complexity has no live fallback anywhere: producing it means re-parsing file
/// contents, which request handling must not do. Before this handoff existed it
/// was therefore permanently absent and reported through `inputs_missing` on
/// every score. A published generation here is the only way it ever becomes
/// available at runtime.
#[derive(Clone, Default)]
pub(crate) struct PublishedHealthFacts {
    pub(crate) graph: Option<Arc<GraphFactsSnapshot>>,
    pub(crate) complexity: Option<Arc<BTreeMap<String, FileComplexityFacts>>>,
    pub(crate) test_proximity: Option<Arc<TestProximitySnapshot>>,
    pub(crate) dead_symbols: Option<Arc<DeadSymbolFactsSnapshot>>,
}

impl PublishedHealthFacts {
    /// Whether any family at all has an active generation.
    fn is_empty(&self) -> bool {
        self.graph.is_none()
            && self.complexity.is_none()
            && self.test_proximity.is_none()
            && self.dead_symbols.is_none()
    }
}

#[allow(dead_code)]
impl HealthFactsSnapshotHandle {
    /// Replaces the published families for one repository.
    pub(crate) fn publish(
        &self,
        repository_id: &str,
        facts: PublishedHealthFacts,
    ) -> Result<(), String> {
        let mut published = self
            .published
            .lock()
            .map_err(|_| "health fact snapshot handoff lock was poisoned".to_string())?;
        published.insert(repository_id.to_string(), facts);
        Ok(())
    }

    fn read(&self, repository_id: &str) -> Result<Option<PublishedHealthFacts>, String> {
        self.published
            .lock()
            .map_err(|_| "health fact snapshot handoff lock was poisoned".to_string())
            .map(|published| {
                published
                    .get(repository_id)
                    .filter(|facts| !facts.is_empty())
                    .cloned()
            })
    }
}

#[derive(Clone)]
struct SharedMemoryRuntime {
    store: Arc<Mutex<MemoryStore>>,
    organization_id: String,
}

struct McpMemoryAttributionRuntime {
    workspace_id: String,
    branch: String,
    session_id: String,
    event_writer: Arc<EventWriter>,
}

struct McpAttributionMetrics<'a> {
    store: &'a AdoptionMetricsStore,
    session_id: &'a str,
    client: String,
    channel: String,
}

impl McpMemoryAttributionRuntime {
    fn open(
        workspace_id: String,
        branch: String,
        session_id: String,
        event_writer: Arc<EventWriter>,
    ) -> Result<Self, String> {
        Ok(Self {
            workspace_id,
            branch,
            session_id,
            event_writer,
        })
    }

    fn exact_event(
        &self,
        event: &lattice_core::identity::EventId,
    ) -> Result<lattice_core::events::EventEnvelopeRow, String> {
        if event.workspace_id != self.workspace_id {
            return Err(format!(
                "event workspace `{}` does not match runtime workspace `{}`",
                event.workspace_id, self.workspace_id
            ));
        }
        let row = self
            .event_writer
            .store()
            .query_event_by_identity(&event.workspace_id, &event.ulid)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "event is absent or has been compacted".to_string())?;
        if row.branch != self.branch || row.session_id != self.session_id {
            return Err(
                "event branch or session does not match the active retrieval session".into(),
            );
        }
        Ok(row)
    }
}

impl MemoryAttributionMetrics for McpAttributionMetrics<'_> {
    fn record_retrieval(
        &self,
        metric_id: &str,
        retrieval_id: &str,
        retrieved_count: u64,
    ) -> Result<(), String> {
        self.store
            .record_memory_retrieval_once(
                metric_id,
                MemoryRetrievalRecord {
                    session_id: self.session_id.to_string(),
                    client: self.client.clone(),
                    channel: self.channel.clone(),
                    retrieval_id: retrieval_id.to_string(),
                    retrieved_count,
                },
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn record_use(
        &self,
        metric_id: &str,
        retrieval_id: &str,
        used_count: u64,
    ) -> Result<(), String> {
        self.store
            .record_memory_use_once(
                metric_id,
                MemoryUseRecord {
                    retrieval_id: retrieval_id.to_string(),
                    used_count,
                },
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

#[derive(Debug, Default)]
struct SharedMemoryConfig {
    organization_id: Option<String>,
    shared_store_path: Option<PathBuf>,
}

impl SharedMemoryRuntime {
    /// Shared-memory authority is process configuration only. In particular,
    /// repository files and MCP request arguments never grant organization
    /// access. C1 supplies the canonical repository identity to the handler.
    fn from_environment() -> Result<Option<Self>, String> {
        let config = load_shared_memory_config()?;
        let organization_id = match std::env::var("LATTICE_ORGANIZATION_ID") {
            Ok(value) if !value.trim().is_empty() => Some(value),
            Ok(_) => return Err("LATTICE_ORGANIZATION_ID must not be empty".to_string()),
            Err(std::env::VarError::NotPresent) => config.organization_id,
            Err(error) => return Err(format!("failed to read LATTICE_ORGANIZATION_ID: {error}")),
        };
        let Some(organization_id) = organization_id else {
            return Ok(None);
        };
        let path = match std::env::var_os("LATTICE_SHARED_MEMORY_PATH") {
            Some(value) => {
                let path = PathBuf::from(value);
                if !path.is_absolute() {
                    return Err("LATTICE_SHARED_MEMORY_PATH must be absolute".to_string());
                }
                path
            }
            None => config.shared_store_path.unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|home| home.join(".lattice/shared/memories.db"))
                    .unwrap_or_default()
            }),
        };
        if !path.is_absolute() {
            return Err("shared memory path must be absolute".to_string());
        }
        let parent = path.parent().ok_or_else(|| {
            format!(
                "shared memory path {} has no parent directory",
                path.display()
            )
        })?;
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "failed to create shared memory directory {}: {error}",
                parent.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).map_err(
                |error| {
                    format!(
                        "failed to protect shared memory directory {}: {error}",
                        parent.display()
                    )
                },
            )?;
        }
        let store = MemoryStore::open(&path).map_err(|error| {
            format!(
                "failed to open shared memory store {}: {error}",
                path.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(
                |error| {
                    format!(
                        "failed to protect shared memory database {}: {error}",
                        path.display()
                    )
                },
            )?;
        }
        crate::memory_retention_runtime::register(&path).map_err(|error| {
            format!(
                "failed to register shared memory retention owner {}: {error}",
                path.display()
            )
        })?;
        Ok(Some(Self {
            store: Arc::new(Mutex::new(store)),
            organization_id,
        }))
    }

    fn query_authority(
        &self,
        repository_id: &str,
        checkout_id: &str,
        branch: Option<String>,
        session_id: &str,
    ) -> Result<MemoryQueryAuthority, String> {
        MemoryQueryAuthority::new(
            repository_id.to_string(),
            checkout_id.to_string(),
            branch,
            session_id.to_string(),
            Some(self.organization_id.clone()),
        )
        .map_err(|error| error.to_string())
    }
}

fn load_shared_memory_config() -> Result<SharedMemoryConfig, String> {
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(SharedMemoryConfig::default());
    };
    let path = PathBuf::from(home).join(".lattice/config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SharedMemoryConfig::default())
        }
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    parse_shared_memory_config(&text)
}

fn parse_shared_memory_config(text: &str) -> Result<SharedMemoryConfig, String> {
    let mut config = SharedMemoryConfig::default();
    let mut in_memory_section = false;
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_memory_section = line == "[memory]";
            continue;
        }
        if !in_memory_section {
            continue;
        }
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            return Err("invalid [memory] configuration line; expected key = value".to_string());
        };
        let key = raw_key.trim();
        let value = raw_value.trim().trim_matches('"').trim_matches('\'');
        if value.is_empty() {
            return Err(format!("[memory].{key} must not be empty"));
        }
        match key {
            "organization_id" => config.organization_id = Some(value.to_string()),
            "shared_store_path" => config.shared_store_path = Some(PathBuf::from(value)),
            _ => {}
        }
    }
    if config
        .shared_store_path
        .as_ref()
        .is_some_and(|path| !path.is_absolute())
    {
        return Err("[memory].shared_store_path must be absolute".to_string());
    }
    Ok(config)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestedBundleMode {
    Auto,
    Compact,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkflowBudget {
    Auto,
    Tiny,
    Compact,
    Full,
}

impl WorkflowBudget {
    fn as_str(self) -> &'static str {
        match self {
            WorkflowBudget::Auto => "auto",
            WorkflowBudget::Tiny => "tiny",
            WorkflowBudget::Compact => "compact",
            WorkflowBudget::Full => "full",
        }
    }
}

const TINY_WORKFLOW_TOKEN_CAP: usize = 260;
const COMPACT_WORKFLOW_TOKEN_CAP: usize = 850;
const FULL_WORKFLOW_TOKEN_CAP: usize = 2600;

pub(crate) const AGENT_CONTEXT_MODE_DEFAULT: &str = "auto";
pub(crate) const AGENT_IMPACT_LIMIT_DEFAULT: u64 = 12;
pub(crate) const AGENT_RECALL_MODE_DEFAULT: &str = "search";
pub(crate) const AGENT_STATUS_SCOPE_DEFAULT: &str = "index";

fn current_unix_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .min(i64::MAX as u64) as i64
}

fn attribution_event_fact(
    row: &lattice_core::events::EventEnvelopeRow,
    checkout_id: &str,
    kind: AttributionEventKind,
) -> AttributionEventFact {
    AttributionEventFact {
        event_id: lattice_core::identity::EventId {
            workspace_id: row.workspace_id.clone(),
            ulid: row.event_uuid.clone(),
        },
        kind,
        checkout_id: checkout_id.to_string(),
        session_id: row.session_id.clone(),
        branch: Some(row.branch.clone()),
        sequence: row.event_id.max(0) as u64,
        observed_at: row.ts_unix_micros.max(0) as u64 / 1_000_000,
    }
}

fn attach_feedback_status(result: &mut Result<Value, (i32, String)>, status: Value) {
    let Some(response) = result.as_mut().ok() else {
        return;
    };
    let Some(mut payload) = unwrap_tool_text_json(response) else {
        return;
    };
    if let Some(object) = payload.as_object_mut() {
        object.insert("memory_feedback".to_string(), status);
        replace_wrapped_tool_payload(response, &payload);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkflowWireFormat {
    Auto,
    Standard,
    Dense,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkflowRenderMode {
    Json,
    Markdown,
}

#[derive(Debug, Clone)]
struct WorkflowResponseOptions {
    budget: WorkflowBudget,
    max_tokens: Option<usize>,
    wire_format: WorkflowWireFormat,
    render: WorkflowRenderMode,
}

#[derive(Debug, Clone)]
struct WorkflowRunMetadata {
    delivery_mode: String,
    wire_format: String,
    single_anchor_used: bool,
    _mode_reason: String,
    semantic_fallback_used: bool,
    outcome_memory_reuse_count: usize,
}

#[derive(Debug, Clone, Copy, Default)]
struct SessionPruningProfile {
    prefer_tiny: bool,
    prune_memory_highlights: bool,
    prefer_dense: bool,
}

struct StatusSnapshot {
    stats: lattice_core::graph::GraphStats,
    languages: Option<std::collections::HashMap<String, usize>>,
}

const MAX_CONCURRENT_QUERY_JOBS: usize = 2;
/// A query job waits this long for a free worker before its request is
/// answered "busy". Jobs take well under a second, so several agents calling
/// at once are served in turn; the bound keeps a stuck worker from building a
/// queue of stale requests.
const QUERY_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(8);
const QUERY_ADMISSION_POLL: std::time::Duration = std::time::Duration::from_millis(15);

#[derive(Debug, PartialEq, Eq)]
enum QueryJobError {
    Indexing,
    Busy,
    Panicked(String),
}

impl McpHandler {
    async fn drain_memory_attribution_metrics(&self) {
        let after = self
            .attribution_metric_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let pending = match self
            .memory_store
            .lock()
            .await
            .pending_attribution_metrics(after.as_ref(), 256)
        {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "memory attribution metric replay deferred");
                return;
            }
        };
        *self
            .attribution_metric_cursor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = pending.next_cursor.clone();
        for item in pending.items {
            match item {
                PendingAttributionMetric::Retrieval {
                    retrieval_id,
                    session_id,
                    metric_client,
                    metric_channel,
                    retrieved_count,
                    ..
                } => {
                    let metrics = McpAttributionMetrics {
                        store: self.adoption_metrics.as_ref(),
                        session_id: &session_id,
                        client: metric_client,
                        channel: metric_channel,
                    };
                    if let Ok(metric_id) = derive_metric_id("retrieval", &retrieval_id, None) {
                        if metrics
                            .record_retrieval(&metric_id, &retrieval_id, retrieved_count as u64)
                            .is_ok()
                        {
                            let _ = self
                                .memory_store
                                .lock()
                                .await
                                .mark_attribution_retrieval_metric_recorded(&retrieval_id);
                        }
                    }
                }
                PendingAttributionMetric::Access {
                    retrieval_id,
                    access_id,
                    was_used,
                    terminal_event_id,
                    metric_client,
                    metric_channel,
                    session_id,
                    ..
                } => {
                    let metrics = McpAttributionMetrics {
                        store: self.adoption_metrics.as_ref(),
                        session_id: &session_id,
                        client: metric_client,
                        channel: metric_channel,
                    };
                    let emitted = if was_used {
                        let typed = MemoryAccessId(access_id.clone());
                        derive_metric_id("use", &retrieval_id, Some((&typed, &terminal_event_id)))
                            .ok()
                            .is_some_and(|id| metrics.record_use(&id, &retrieval_id, 1).is_ok())
                    } else {
                        true
                    };
                    if emitted {
                        let _ = self
                            .memory_store
                            .lock()
                            .await
                            .mark_attribution_access_metrics_recorded(std::slice::from_ref(
                                &access_id,
                            ));
                    }
                }
            }
        }
    }

    /// Create a new McpHandler with all shared state.
    #[allow(dead_code)]
    pub fn new(
        engine: Arc<Mutex<QueryEngine>>,
        indexer: Arc<Mutex<Indexer>>,
        memory_store: Arc<Mutex<MemoryStore>>,
        graph_store: Arc<Mutex<GraphStore>>,
        embedding_engine: Arc<OnceLock<Arc<dyn EmbeddingProvider>>>,
        vector_index: Option<SharedVectorIndex>,
        workspace_root: PathBuf,
        context_cache_path: PathBuf,
        session_id: String,
        workspace_manager: Option<Arc<Mutex<WorkspaceManager>>>,
        workspace_roots: Vec<PathBuf>,
        indexing: Arc<AtomicBool>,
        event_writer: Option<Arc<EventWriter>>,
        default_focus_files: Vec<String>,
        default_focus_dirs: Vec<String>,
    ) -> Self {
        let repo_state = Arc::new(Mutex::new(RepoStateTracker::new(&workspace_root)));
        let memory_workspace_id = workspace_root.to_string_lossy().to_string();
        let memory_db_path = workspace_root.join(".lattice").join("memories.db");
        Self::new_with_shared_repo_state(
            engine,
            indexer,
            memory_store,
            graph_store,
            embedding_engine,
            vector_index,
            workspace_root,
            memory_workspace_id,
            memory_db_path,
            context_cache_path,
            session_id,
            workspace_manager,
            workspace_roots,
            indexing,
            event_writer,
            default_focus_files,
            default_focus_dirs,
            repo_state,
            IndexWorkCoordinator::from_env(),
            Arc::new(WatcherHealth::default()),
            Arc::new(IndexHealth::default()),
        )
    }

    pub(crate) fn new_with_shared_repo_state(
        engine: Arc<Mutex<QueryEngine>>,
        indexer: Arc<Mutex<Indexer>>,
        memory_store: Arc<Mutex<MemoryStore>>,
        graph_store: Arc<Mutex<GraphStore>>,
        embedding_engine: Arc<OnceLock<Arc<dyn EmbeddingProvider>>>,
        vector_index: Option<SharedVectorIndex>,
        workspace_root: PathBuf,
        memory_workspace_id: String,
        memory_db_path: PathBuf,
        context_cache_path: PathBuf,
        session_id: String,
        workspace_manager: Option<Arc<Mutex<WorkspaceManager>>>,
        workspace_roots: Vec<PathBuf>,
        indexing: Arc<AtomicBool>,
        event_writer: Option<Arc<EventWriter>>,
        default_focus_files: Vec<String>,
        default_focus_dirs: Vec<String>,
        repo_state: Arc<Mutex<RepoStateTracker>>,
        index_work: Arc<IndexWorkCoordinator>,
        watcher_health: Arc<WatcherHealth>,
        index_health: Arc<IndexHealth>,
    ) -> Self {
        let workspace_id = memory_workspace_id.clone();
        let (shared_memory, shared_memory_error) = match SharedMemoryRuntime::from_environment() {
            Ok(shared_memory) => (shared_memory, None),
            Err(error) => {
                tracing::error!(%error, "organization memory disabled due to invalid daemon configuration");
                (None, Some(error))
            }
        };
        let refresh_running = Arc::new(AtomicBool::new(false));
        let branch = resolve_repo_state(&workspace_root)
            .and_then(|snapshot| snapshot.head_ref)
            .and_then(|head_ref| {
                head_ref
                    .strip_prefix("refs/heads/")
                    .map(ToString::to_string)
            })
            .unwrap_or_else(|| "unknown".to_string());
        let event_capture = event_writer.as_ref().and_then(|writer| {
            match EventCapture::new(
                writer.clone(),
                workspace_id,
                branch.clone(),
                SessionId {
                    value: session_id.clone(),
                },
            ) {
                Ok(capture) => Some(Arc::new(capture)),
                Err(error) => {
                    tracing::warn!(%error, "event capture disabled for session");
                    None
                }
            }
        });
        let session_consolidator = event_writer.as_ref().and_then(|writer| {
            if !memory_db_path.exists() {
                return None;
            }
            match SessionConsolidator::open(
                writer.store(),
                &memory_db_path,
                SessionConsolidationConfig::default(),
            ) {
                Ok(consolidator) => Some(Arc::new(StdMutex::new(consolidator))),
                Err(error) => {
                    tracing::warn!(%error, "session consolidation disabled for workspace");
                    None
                }
            }
        });
        let adoption_metrics = Arc::new(AdoptionMetricsStore::new(&workspace_root));
        let (memory_attribution, memory_attribution_error) = match event_writer.as_ref() {
            Some(writer) => match McpMemoryAttributionRuntime::open(
                memory_workspace_id.clone(),
                branch.clone(),
                session_id.clone(),
                writer.clone(),
            ) {
                Ok(runtime) => (Some(Arc::new(runtime)), None),
                Err(error) => {
                    tracing::error!(%error, "memory attribution disabled for session");
                    (None, Some(error))
                }
            },
            None => (
                None,
                Some("event capture is unavailable for this MCP session".to_string()),
            ),
        };
        Self {
            engine,
            query_admission: QueryAdmission::new(MAX_CONCURRENT_QUERY_JOBS)
                .expect("fixed query admission capacity must be positive"),
            indexer,
            memory_store,
            shared_memory,
            shared_memory_error,
            graph_store,
            embedding_engine,
            vector_index,
            workspace_root: workspace_root.clone(),
            memory_workspace_id,
            checkout_id: workspace_root.to_string_lossy().to_string(),
            parsed_cache: ParsedCacheRuntime::in_memory(),
            session_id,
            workspace_manager,
            workspace_roots,
            indexing,
            index_work,
            runtime_work: Arc::new(RuntimeWorkTracker::default()),
            first_graph_wait: first_graph_wait_from_env(),
            query_admission_wait: QUERY_ADMISSION_WAIT,
            context_cache: Arc::new(Mutex::new(ContextHandleCache::new_with_persistence(
                context_cache_path,
            ))),
            session_metrics: Arc::new(Mutex::new(SessionMetrics::new())),
            adoption_metrics,
            memory_attribution,
            memory_attribution_error,
            memory_retrieval_sequence: AtomicU64::new(0),
            attribution_metric_cursor: StdMutex::new(None),
            client_name: Arc::new(Mutex::new(None)),
            event_capture,
            workflow_outcome_recorder: Arc::new(WorkflowOutcomeRecorder::new()),
            session_consolidator,
            working_memory_states: Arc::new(Mutex::new(HashMap::new())),
            working_memory_snapshots: Arc::new(Mutex::new(HashMap::new())),
            working_memory_checkpoint_hashes: Arc::new(Mutex::new(HashMap::new())),
            verify_explain_reports: Arc::new(Mutex::new(HashMap::new())),
            default_focus_files,
            default_focus_dirs,
            repo_state,
            refresh_running,
            watcher_health,
            index_health,
            git_intelligence: None,
            health_facts: None,
        }
    }

    /// Installs the runtime-owned, in-memory Git-intelligence read handle.
    /// Construction without this handoff remains valid and presents history as
    /// unavailable rather than performing request-path recovery or I/O.
    #[allow(dead_code)]
    pub(crate) fn with_git_intelligence_snapshot_handle(
        mut self,
        handle: GitIntelligenceSnapshotHandle,
    ) -> Self {
        self.git_intelligence = Some(handle);
        self
    }

    pub(crate) fn with_health_facts_snapshot_handle(
        mut self,
        handle: HealthFactsSnapshotHandle,
    ) -> Self {
        self.health_facts = Some(handle);
        self
    }

    pub(crate) fn with_checkout_storage(
        mut self,
        checkout_id: String,
        parsed_cache: ParsedCacheRuntime,
    ) -> Self {
        self.checkout_id = checkout_id;
        self.parsed_cache = parsed_cache;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_query_admission_wait(mut self, wait: std::time::Duration) -> Self {
        self.query_admission_wait = wait;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_first_graph_wait(mut self, wait: std::time::Duration) -> Self {
        self.first_graph_wait = wait;
        self
    }

    pub(crate) fn with_runtime_work_tracker(
        mut self,
        runtime_work: Arc<RuntimeWorkTracker>,
    ) -> Self {
        self.runtime_work = runtime_work;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_trusted_check_authority(
        mut self,
        repository_id: String,
        checkout_id: String,
    ) -> Self {
        self.memory_workspace_id = repository_id;
        self.checkout_id = checkout_id;
        self
    }

    fn git_intelligence_snapshot(&self) -> Option<McpGitIntelligenceSnapshot> {
        let handle = self.git_intelligence.as_ref()?;
        match handle.read(&self.memory_workspace_id) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::warn!(%error, "Git-intelligence presentation disabled for request");
                None
            }
        }
    }

    /// One health fact index for this request, built from the graph the engine
    /// already holds plus any usable published history window.
    ///
    /// Takes and releases the engine lock on its own, so a caller must not be
    /// holding it. Built once per request rather than once per section: a score
    /// walks every input weight and the index ranks the whole file population.
    async fn health_fact_index_for_request(
        &self,
        git: Option<&McpGitIntelligenceSnapshot>,
    ) -> HealthFactIndex {
        let published = self.published_health_facts();
        let engine = self.engine.lock().await;
        health_fact_index(engine.graph(), git, published.as_ref(), false)
    }

    /// The health fact generations the runtime has already published, if any.
    ///
    /// Read before the engine lock is taken: this touches only an in-memory
    /// map, and holding the engine lock across it would serialize requests
    /// behind work that does not need the graph at all.
    fn published_health_facts(&self) -> Option<PublishedHealthFacts> {
        let handle = self.health_facts.as_ref()?;
        match handle.read(&self.memory_workspace_id) {
            Ok(published) => published,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Published health facts unavailable for request; \
                     falling back to deriving them from the live graph"
                );
                None
            }
        }
    }

    /// `status{scope:"health"}` (spec H4.5).
    ///
    /// Reports fact freshness and coverage per family, the band histogram and
    /// the heaviest files per axis, the weights version scores were computed
    /// under, and the committed backtest report those weights came from. The
    /// `incomplete_analysis` list states every known gap in plain words, so an
    /// agent can distrust the numbers correctly instead of inferring
    /// degradation from a silence.
    async fn tool_health_status(&self, args: &Value) -> Result<Value, (i32, String)> {
        let top_files = (args["limit"].as_u64().unwrap_or(5) as usize).clamp(1, 25);
        let git_intelligence = self.git_intelligence_snapshot();
        let view = git_intelligence_view(git_intelligence.as_ref());
        let metadata = view.metadata();
        let index_health = self.index_health.snapshot(0);

        let health = self
            .health_fact_index_for_request(git_intelligence.as_ref())
            .await;
        let inputs = HealthStatusInputs {
            index_complete: !index_health.is_partial,
            parse_failures: index_health.parse_failures as u32,
            git_availability: serde_json::to_value(&metadata)
                .ok()
                .and_then(|value| {
                    value
                        .get("file_history_availability")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "unavailable".to_string()),
            git_window_commits: serde_json::to_value(&metadata)
                .ok()
                .and_then(|value| value.get("window_commits").and_then(Value::as_u64))
                .unwrap_or(0) as u32,
            git_generation: git_intelligence
                .as_ref()
                .map(|published| published.generation),
        };

        let report = health_status(Some(&health), &inputs, top_files);
        let mut value = serde_json::to_value(&report)
            .map_err(|error| (-32603, format!("Serialization error: {error}")))?;
        if let Some(object) = value.as_object_mut() {
            object.insert("git_generation".to_string(), json!(inputs.git_generation));
            object.insert("git_intelligence".to_string(), json!(metadata));
            object.insert("coverage_basis".to_string(), json!({
                "denominator": "all_indexed_files",
                "test_proximity": "production_files_only; test and test-support files are excluded",
                "complexity": "files with executable control flow; documentation is not applicable"
            }));
        }
        Ok(wrap_tool_result(value))
    }

    fn embed_query_for_fallback(&self, query: &str) -> Option<Vec<f32>> {
        self.embedding_engine
            .get()
            .and_then(|eng| eng.embed(query).ok())
    }

    fn semantic_retrieval_status(&self, is_indexing: bool) -> Value {
        if self.embedding_engine.get().is_some() {
            return json!({ "status": "available" });
        }
        if let EmbeddingRuntimeStatus::Disabled { reason } = embedding_runtime_status() {
            return json!({
                "status": "lexical_fallback",
                "reason": reason
            });
        }
        if is_indexing {
            return json!({
                "status": "initializing",
                "reason": "embedding initialization is pending; lexical retrieval remains available"
            });
        }
        json!({
            "status": "lexical_fallback",
            "reason": "embedding engine is unavailable; lexical retrieval remains available. Install a compatible ONNX Runtime library beside lattice or set ORT_DYLIB_PATH"
        })
    }

    /// Every parsed source file, including files without a named symbol (the
    /// graph has no node for those). Never waits on a busy indexer: without
    /// the list, the files that do have symbols are still searched.
    fn indexed_source_files(&self) -> Vec<String> {
        self.indexer
            .try_lock()
            .map(|indexer| indexer.parsed_files().keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Wait up to `first_graph_wait` while the workspace is indexing and no
    /// graph has been published yet. Returns at once otherwise.
    async fn wait_for_first_graph(&self) {
        let deadline = Instant::now() + self.first_graph_wait;
        loop {
            if !self.is_indexing() {
                return;
            }
            // The indexer may hold the engine lock while it publishes; treat
            // a busy lock as "not yet" rather than blocking on it.
            if let Ok(engine) = self.engine.try_lock() {
                if !workflow_graph_is_empty(engine.graph()) {
                    return;
                }
            }
            if Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(FIRST_GRAPH_POLL_INTERVAL).await;
        }
    }

    fn is_indexing(&self) -> bool {
        self.indexing.load(Ordering::Relaxed)
            || self
                .index_work
                .workspace_is_busy(&self.workspace_root.to_string_lossy())
    }

    async fn validate_repo_epoch_for_graph_reads(&self) -> ValidationOutcome {
        let outcome = {
            let mut repo_state = self.repo_state.lock().await;
            repo_state.validate(&self.workspace_root)
        };
        if outcome != ValidationOutcome::Fresh {
            self.indexing.store(true, Ordering::Relaxed);
            self.spawn_workspace_refresh_if_needed();
        }
        outcome
    }

    fn spawn_workspace_refresh_if_needed(&self) {
        if self
            .refresh_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let workspace_roots = self.workspace_roots.clone();
        let engine = Arc::clone(&self.engine);
        let indexer = Arc::clone(&self.indexer);
        let graph_store = Arc::clone(&self.graph_store);
        let workspace_manager = self.workspace_manager.clone();
        let embedding_engine = Arc::clone(&self.embedding_engine);
        let vector_index = self.vector_index.clone();
        let repo_state = Arc::clone(&self.repo_state);
        let indexing = Arc::clone(&self.indexing);
        let refresh_running = Arc::clone(&self.refresh_running);
        let index_work = Arc::clone(&self.index_work);
        let index_health = Arc::clone(&self.index_health);
        let parsed_cache_runtime = self.parsed_cache.clone();
        let workspace_key = self.workspace_root.to_string_lossy().to_string();
        let runtime_work = Arc::clone(&self.runtime_work);
        let task_work = runtime_work.begin();

        tokio::spawn(async move {
            let _task_work = task_work;
            loop {
                let index_permit = Arc::new(
                    index_work
                        .acquire(workspace_key.clone(), "workspace_refresh")
                        .await
                        .expect("index work coordinator remains open for the process lifetime"),
                );
                let resource_budget = index_work.resource_budget();
                let target_epoch = {
                    let repo_state = repo_state.lock().await;
                    repo_state.current_epoch()
                };

                let manifest = load_incremental_manifest(&graph_store).await;
                let roots = workspace_roots.clone();
                let parsed_cache_runtime = parsed_cache_runtime.clone();
                let child_work = runtime_work.begin();
                let child_permit = Arc::clone(&index_permit);
                let incremental = match tokio::task::spawn_blocking(move || {
                    let (_child_work, _child_permit) = (child_work, child_permit);
                    build_incremental_index_for_roots_with_cache_budgeted(
                        &roots,
                        Some(&manifest),
                        HashMap::new(),
                        &parsed_cache_runtime,
                        Some(&resource_budget),
                    )
                })
                .await
                {
                    Ok(Ok(incremental)) => incremental,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "Workspace refresh deferred by resource admission; keeping the published graph");
                        index_health.mark_resource_limited(error.to_string());
                        break;
                    }
                    Err(error) => {
                        tracing::error!(%error, "Workspace refresh indexing worker failed; keeping the previously published graph");
                        break;
                    }
                };

                let Some(incremental) = persist_incremental_cache(&graph_store, incremental).await
                else {
                    break;
                };
                let IncrementalIndexResult {
                    graph: incremental_graph,
                    parsed_files,
                    index_report,
                    ..
                } = incremental;
                index_health.replace_from_report(&index_report);
                let new_graph = if let Some(manager) = &workspace_manager {
                    {
                        let mut manager = manager.lock().await;
                        for root in &workspace_roots {
                            let repo_name = crate::repo_name_for_root(root);
                            if let Err(error) = manager.add_repo(repo_name.clone(), root.clone()) {
                                tracing::warn!(
                                    "Failed to add repo {} during workspace refresh: {}",
                                    repo_name,
                                    error
                                );
                                continue;
                            }
                            let repo_prefix = format!("{}/", repo_name);
                            let repo_files: HashMap<String, lattice_core::symbols::ParsedFile> =
                                parsed_files
                                    .iter()
                                    .filter(|(file, _)| file.starts_with(&repo_prefix))
                                    .map(|(file, parsed)| (file.clone(), parsed.clone()))
                                    .collect();
                            manager.replace_repo_parsed_files(&repo_name, repo_files);
                        }
                        manager.detect_cross_repo_edges();
                    }
                    let manager = manager.lock().await;
                    Arc::new(manager.unified_graph())
                } else {
                    {
                        let mut indexer = indexer.lock().await;
                        indexer.replace_shared_index(Arc::clone(&incremental_graph), parsed_files);
                    }
                    incremental_graph
                };

                let publish_allowed = {
                    let repo_state = repo_state.lock().await;
                    repo_state.can_publish_epoch(target_epoch)
                };
                if !publish_allowed {
                    continue;
                }

                {
                    let mut engine = engine.lock().await;
                    engine.update_graph_arc(Arc::clone(&new_graph));
                }

                {
                    let mut repo_state = repo_state.lock().await;
                    repo_state.mark_published_epoch(target_epoch);
                }
                indexing.store(false, Ordering::Relaxed);
                // The graph is published; embeddings follow without the
                // index-work slot, giving way to any index work that starts.
                drop(index_permit);
                if background_vector_sync_enabled() {
                    if let (Some(embedding_engine), Some(vector_index)) =
                        (embedding_engine.get(), vector_index.as_ref())
                    {
                        let graph_for_sync = Arc::clone(&new_graph);
                        let embedding_for_sync = Arc::clone(embedding_engine);
                        let vector_for_sync = Arc::clone(vector_index);
                        let index_work_for_sync = Arc::clone(&index_work);
                        let child_work = runtime_work.begin();
                        match tokio::task::spawn_blocking(move || {
                            let _child_work = child_work;
                            crate::vector_sync::sync_full_graph_embeddings_paced(
                                &graph_for_sync,
                                embedding_for_sync.as_ref(),
                                vector_for_sync.as_ref(),
                                &|| index_work_for_sync.snapshot().active_jobs > 0,
                                crate::vector_sync::BACKGROUND_YIELD_POLL,
                            )
                        })
                        .await
                        {
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => tracing::warn!(
                                "Failed to refresh semantic index after workspace refresh: {}",
                                error
                            ),
                            Err(error) => tracing::warn!(
                                "Workspace refresh semantic sync worker failed: {}",
                                error
                            ),
                        }
                    }
                }
                break;
            }
            refresh_running.store(false, Ordering::Release);
            let still_switching = {
                let repo_state = repo_state.lock().await;
                repo_state.branch_switching()
            };
            if still_switching {
                indexing.store(true, Ordering::Relaxed);
            }
        });
    }

    async fn workflow_repo_state_placeholder(
        &self,
        tool_name: &str,
        query: &str,
        render: WorkflowRenderMode,
    ) -> Option<Value> {
        match self.validate_repo_epoch_for_graph_reads().await {
            ValidationOutcome::Fresh => None,
            ValidationOutcome::BranchSwitch => Some(wrap_workflow_tool_result(
                indexing_workflow_response(tool_name, query, "branch_switch"),
                render,
            )),
            ValidationOutcome::WorkspaceChange => Some(wrap_workflow_tool_result(
                indexing_workflow_response(tool_name, query, "workspace_change"),
                render,
            )),
        }
    }

    async fn current_repo_epoch(&self) -> u64 {
        let repo_state = self.repo_state.lock().await;
        repo_state.indexed_epoch()
    }

    fn current_memory_scope_filter(&self) -> ScopeFilter {
        let branch = current_git_branch(&self.workspace_root).map(|name| BranchRef { name });
        ScopeFilter::new(self.memory_workspace_id.clone(), branch, None)
            .for_session(self.session_id.clone())
    }

    async fn lock_query_engine_for_workflow(&self) -> Result<MutexGuard<'_, QueryEngine>, ()> {
        if self.is_indexing() {
            if let Ok(engine) = self.engine.try_lock() {
                return Ok(engine);
            }
            return tokio::time::timeout(std::time::Duration::from_millis(75), self.engine.lock())
                .await
                .map_err(|_| ());
        }

        Ok(self.engine.lock().await)
    }

    async fn query_engine_snapshot_for_workflow(&self) -> Result<QueryEngine, QueryJobError> {
        let engine = self
            .lock_query_engine_for_workflow()
            .await
            .map_err(|()| QueryJobError::Indexing)?;
        // The live query engine is the published immutable generation. While
        // an indexer builds privately, retain this snapshot rather than copying
        // its mutable graph into a request-local engine.
        if self.is_indexing() && workflow_graph_is_empty(engine.graph()) {
            return Err(QueryJobError::Indexing);
        }
        Ok(engine.snapshot())
    }

    async fn run_query_job<T, F>(&self, job: F) -> Result<T, QueryJobError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        // Wait, bounded, for a free worker: several agents calling at once
        // are served in turn instead of being told to retry. The wait is a
        // plain await, so a cancelled request leaves the queue at once.
        let admission_deadline = Instant::now() + self.query_admission_wait;
        let permit = loop {
            match self.query_admission.try_acquire() {
                Ok(permit) => break permit,
                Err(QueryAdmissionError::CapacityExhausted { .. }) => {
                    if Instant::now() >= admission_deadline {
                        return Err(QueryJobError::Busy);
                    }
                    tokio::time::sleep(QUERY_ADMISSION_POLL).await;
                }
                Err(QueryAdmissionError::InvalidCapacity) => {
                    unreachable!("McpHandler constructs query admission with a positive capacity")
                }
            }
        };
        let runtime_work = self.runtime_work.begin();
        tokio::task::spawn_blocking(move || {
            let (_permit, _runtime_work) = (permit, runtime_work);
            job()
        })
        .await
        .map_err(|error| QueryJobError::Panicked(error.to_string()))
    }

    fn query_job_error_response(
        &self,
        tool_name: &str,
        query: &str,
        render: WorkflowRenderMode,
        error: QueryJobError,
    ) -> Result<Value, (i32, String)> {
        match error {
            QueryJobError::Indexing => Ok(wrap_workflow_tool_result(
                indexing_workflow_response(tool_name, query, "indexing"),
                render,
            )),
            QueryJobError::Busy => Ok(wrap_workflow_tool_result(
                busy_query_workflow_response(tool_name, query),
                render,
            )),
            QueryJobError::Panicked(message) => Err((
                -32603,
                format!("{tool_name} query worker failed: {message}"),
            )),
        }
    }

    // ── MCP Protocol Methods ──────────────────────────────────────────

    async fn remember_client_info(&self, params: &Value) {
        let Some(name) = params
            .get("clientInfo")
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
        else {
            return;
        };
        let mut client = self.client_name.lock().await;
        *client = Some(name.to_string());
    }

    pub(crate) fn protocol_initialize_response() -> Value {
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": "lattice",
                "version": env!("CARGO_PKG_VERSION")
            }
        })
    }

    fn try_live_status_snapshot(&self, include_languages: bool) -> Option<StatusSnapshot> {
        if let Some(wm) = &self.workspace_manager {
            if let Ok(wm) = wm.try_lock() {
                let repo_stats = wm.repo_stats();
                return Some(StatusSnapshot {
                    stats: lattice_core::graph::GraphStats {
                        node_count: repo_stats.iter().map(|s| s.node_count).sum(),
                        edge_count: repo_stats.iter().map(|s| s.edge_count).sum(),
                        file_count: repo_stats.iter().map(|s| s.file_count).sum(),
                    },
                    // Avoid building a merged graph while indexing. Multi-repo status must
                    // stay cheap even when one repo has a large transient graph.
                    languages: None,
                });
            }
        }

        if let Ok(indexer) = self.indexer.try_lock() {
            return Some(status_snapshot_from_graph(
                indexer.graph(),
                include_languages,
            ));
        }

        None
    }

    async fn current_status_snapshot(&self, include_languages: bool) -> StatusSnapshot {
        if self.is_indexing() {
            if let Some(snapshot) = self.try_live_status_snapshot(include_languages) {
                return snapshot;
            }
        }

        if let Ok(engine) = self.engine.try_lock() {
            return status_snapshot_from_graph(engine.graph(), include_languages);
        }

        let engine = self.engine.lock().await;
        status_snapshot_from_graph(engine.graph(), include_languages)
    }

    async fn memory_store_status(&self) -> Value {
        let store = self.memory_store.lock().await;
        memory_store_status_value(store.availability())
    }

    pub(crate) fn agent_tools_list_response() -> Value {
        json!({
            "tools": [
                {
                    "name": "context",
                    "description": "Finds the relevant code, docs, rules, or prior handle for a task before you know exact strings — the working set grep cannot rank. Do not use for exact literal lookup.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "query": { "type": "string", "description": "Natural language query for retrieval modes." },
                            "mode": {
                                "type": "string",
                                "description": "Context mode.",
                                "enum": ["auto", "focused", "subsystem", "docs", "skeleton", "working_set", "rules", "expand", "repo"],
                                "default": AGENT_CONTEXT_MODE_DEFAULT
                            },
                            "files": { "type": "array", "items": { "type": "string" } },
                            "symbols": { "type": "array", "items": { "type": "string" } },
                            "file": { "type": "string", "description": "File for skeleton mode." },
                            "handle": { "type": "string", "description": "Context handle for expand mode." },
                            "focus": { "type": "string", "description": "Expansion focus for expand mode." },
                            "max_tokens": { "type": "integer" },
                            "budget": { "type": "string", "enum": ["tiny", "compact", "full"] },
                            "render": { "type": "string", "enum": ["json", "markdown"], "default": "markdown" },
                            "wire_format": { "type": "string", "enum": ["standard", "dense"] }
                        }
                    }
                },
                {
                    "name": "prepare_change",
                    "description": "Builds the edit plan, likely files, tests, risks, and memory for a change — the implementation map grep cannot assemble. Call before non-trivial fixes, features, or refactors.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "task": { "type": "string", "description": "Natural language task." },
                            "query": { "type": "string", "description": "Alias for task." },
                            "mode": {
                                "type": "string",
                                "enum": ["prepare", "plan_edit", "trace", "auto", "compact", "full"],
                                "default": "prepare"
                            },
                            "entry_files": { "type": "array", "items": { "type": "string" } },
                            "entry_symbols": { "type": "array", "items": { "type": "string" } },
                            "budget": { "type": "string", "enum": ["tiny", "compact", "full"] },
                            "max_tokens": { "type": "integer" },
                            "render": { "type": "string", "enum": ["json", "markdown"], "default": "markdown" },
                            "wire_format": { "type": "string", "enum": ["standard", "dense"] }
                        },
                        "required": ["task"]
                    }
                },
                {
                    "name": "impact",
                    "description": "Returns every symbol, file, and test affected by changing a target — the blast radius grep cannot compute. Call before multi-file or non-obvious changes.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "target": { "description": "Symbol/file/diff target. May be a string or object.", "oneOf": [{ "type": "string" }, { "type": "object" }] },
                            "direction": { "type": "string", "enum": ["dependents", "dependencies", "both", "diff", "tests"], "default": "dependents" },
                            "include_tests": { "type": "boolean", "default": true },
                            "name": { "type": "string" },
                            "file": { "type": "string" },
                            "diff": { "type": "string" },
                            "files": { "type": "array", "items": { "type": "string" } },
                            "symbols": { "type": "array", "items": { "type": "string" } },
                            "hops": { "type": "integer", "default": 3 },
                            "limit": { "type": "integer", "default": AGENT_IMPACT_LIMIT_DEFAULT },
                            "budget": { "type": "string", "enum": ["tiny", "compact", "full"] },
                            "max_tokens": { "type": "integer" },
                            "render": { "type": "string", "enum": ["json", "markdown"], "default": "markdown" },
                            "wire_format": { "type": "string", "enum": ["standard", "dense"] }
                        }
                    }
                },
                {
                    "name": "diagnose",
                    "description": "Maps compiler, test, and runtime failure text to likely culprit code and tests — the failure path grep cannot infer. Call before opening files from a stack trace.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "failure_text": { "type": "string" },
                            "input": { "type": "string", "description": "Alias for failure_text." },
                            "context_files": { "type": "array", "items": { "type": "string" } },
                            "kind": { "type": "string" },
                            "budget": { "type": "string", "enum": ["tiny", "compact", "full"] },
                            "mode": { "type": "string", "enum": ["auto", "compact", "full"], "default": "auto" },
                            "max_tokens": { "type": "integer" },
                            "render": { "type": "string", "enum": ["json", "markdown"], "default": "markdown" },
                            "wire_format": { "type": "string", "enum": ["standard", "dense"] }
                        },
                        "required": ["failure_text"]
                    }
                },
                {
                    "name": "search",
                    "description": "Searches symbols, call paths, and docs links using graph identity; use a literal text search when exact content is required.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "query": { "type": "string" },
                            "kind": { "type": "string", "enum": ["symbol", "flow", "links", "symbol_detail"], "default": "symbol" },
                            "name": { "type": "string" },
                            "file": { "type": "string" },
                            "from": { "type": "string" },
                            "to": { "type": "string" },
                            "from_file": { "type": "string" },
                            "to_file": { "type": "string" },
                            "target": { "type": "string" },
                            "direction": { "type": "string", "enum": ["backlinks", "outgoing"], "default": "backlinks" },
                            "limit": { "type": "integer" },
                            "detail": { "type": "string", "enum": ["summary", "full"] },
                            "max_depth": { "type": "integer" }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "remember",
                    "description": "Stores durable task memory, workflow outcomes, or auditable memory-evolution proposals and decisions for future sessions.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "content": { "type": "string" },
                            "kind": { "type": "string", "enum": ["quick", "durable", "outcome", "evolution"], "default": "quick" },
                            "action": { "type": "string", "enum": ["propose", "apply", "reject"] },
                            "proposal_id": { "type": "string" },
                            "memory_id": { "type": "string" },
                            "task": { "type": "string" },
                            "summary": { "type": "string" },
                            "status": { "type": "string", "enum": ["success", "failure"] },
                            "scope": { "type": "string" },
                            "confidence": { "type": "number" },
                            "confidence_reason": { "type": "string" },
                            "freshness_policy": { "type": "string" },
                            "memory_class": { "type": "string" },
                            "assertion_type": { "type": "string" },
                            "linked_files": { "type": "array", "items": { "type": "string" } },
                            "linked_symbols": { "type": "array", "items": { "type": "string" } },
                            "linked_docs": { "type": "array", "items": { "type": "string" } },
                            "linked_tests": { "type": "array", "items": { "type": "string" } },
                            "linked_memories": { "type": "array", "items": { "type": "string" } },
                            "validity_conditions": { "type": "array", "items": { "type": "string" } },
                            "invalidation_triggers": { "type": "array", "items": { "type": "string" } },
                            "provenance_event_ids": { "type": "array", "items": { "type": "string" } },
                            "evidence": { "type": "array", "items": { "type": "object" } },
                            "source_query": { "type": "string" },
                            "refresh_key": { "type": "string" },
                            "branch": { "type": "string" },
                            "organization_id": { "type": "string" },
                            "task_id": { "type": "string" },
                            "task_statement": { "type": "string" },
                            "context_handle": { "type": "string" },
                            "dry_run": { "type": "boolean" },
                            "superseded_by_memory_id": { "type": "string" },
                            "invalidate_reason": { "type": "string" },
                            "reason": { "type": "string" },
                            "decided_by": { "type": "string" },
                            "files": { "type": "array", "items": { "type": "string" } },
                            "symbols": { "type": "array", "items": { "type": "string" } },
                            "tests": { "type": "array", "items": { "type": "string" } },
                            "memory_attribution": {
                                "type": "object",
                                "description": "Optional exact attribution claim from a prior recall result. No memory use is inferred when omitted.",
                                "properties": {
                                    "retrieval_id": { "type": "string" },
                                    "access_ids": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                                    "disposition": { "type": "string", "enum": ["used", "not_used"] }
                                },
                                "required": ["retrieval_id", "access_ids", "disposition"],
                                "additionalProperties": false
                            }
                        },
                        "additionalProperties": false,
                        "oneOf": [
                            {"required": ["content"], "properties": {"kind": {"enum": ["quick"]}}},
                            {"required": ["kind", "content"], "properties": {"kind": {"const": "durable"}}},
                            {"required": ["kind", "task", "status", "summary"], "properties": {"kind": {"const": "outcome"}}},
                            {
                                "required": ["kind", "action"],
                                "properties": {"kind": {"const": "evolution"}},
                                "oneOf": [
                                    {
                                        "required": ["memory_id"],
                                        "properties": {"action": {"const": "propose"}},
                                        "anyOf": [
                                            {"required": ["content"]}, {"required": ["linked_files"]},
                                            {"required": ["linked_symbols"]}, {"required": ["linked_docs"]},
                                            {"required": ["linked_tests"]}, {"required": ["linked_memories"]},
                                            {"required": ["validity_conditions"]}, {"required": ["invalidation_triggers"]},
                                            {"required": ["superseded_by_memory_id"]}, {"required": ["invalidate_reason"]}
                                        ]
                                    },
                                    {"required": ["proposal_id"], "properties": {"action": {"enum": ["apply", "reject"]}}}
                                ]
                            }
                        ]
                    }
                },
                {
                    "name": "recall",
                    "description": "Retrieves and verifies prior task memory with trust signals — the historical context grep cannot recover. Treat retrieved memory as recall until verified.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "query": { "type": "string" },
                            "mode": { "type": "string", "enum": ["search", "task", "verify", "acknowledge_delivery"], "default": AGENT_RECALL_MODE_DEFAULT },
                            "task_id": { "type": "string" },
                            "task_statement": { "type": "string" },
                            "memory_id": { "type": "string" },
                            "run_check": { "type": "string", "description": "Only with mode=verify: explicitly execute this repository-declared check for the scoped target memory." },
                            "authority": { "type": "string", "description": "Receipt authority returned by a prior memory delivery." },
                            "delivery_id": { "type": "string", "description": "Opaque receipt id returned by a prior memory delivery." },
                            "payload_hash": { "type": "string", "description": "Exact payload hash returned by a prior memory delivery." },
                            "include_retention_stale": { "type": "boolean", "description": "Include retention-stale records for explicit lifecycle inspection; automatic briefings exclude them.", "default": false },
                            "limit": { "type": "integer" },
                            "budget_tokens": { "type": "integer" },
                            "focus_files": { "type": "array", "items": { "type": "string" } },
                            "focus_dirs": { "type": "array", "items": { "type": "string" } },
                            "intent_hint": { "type": "string" },
                            "render_mode": { "type": "string", "enum": ["compact", "full", "diagnostic"] }
                        }
                    }
                },
                {
                    "name": "status",
                    "description": "Reports indexing, stale-doc, stale-memory, conflict, and code-health state — the operational state grep cannot see. Call when results look incomplete, memory may be stale, or you need to know how far to trust a risk band.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "_lattice_client": { "type": "string", "description": "Optional client identity for adoption metrics." },
                            "_lattice_channel": { "type": "string", "description": "Optional channel identity for adoption metrics." },
                            "scope": { "type": "string", "enum": ["index", "docs", "memory", "conflicts", "health", "storage"], "default": AGENT_STATUS_SCOPE_DEFAULT },
                            "query": { "type": "string" },
                            "files": { "type": "array", "items": { "type": "string" } },
                            "symbols": { "type": "array", "items": { "type": "string" } },
                            "anchor": { "type": "string" },
                            "limit": { "type": "integer" },
                            "cursor": { "type": "integer" },
                            "render_mode": { "type": "string", "enum": ["compact", "full", "diagnostic"] }
                        }
                    }
                }
            ]
        })
    }

    async fn handle_agent_tools_call(&self, params: &Value) -> Result<Value, (i32, String)> {
        self.drain_memory_attribution_metrics().await;
        let tool_name = params["name"]
            .as_str()
            .ok_or((-32602, "Missing tool name".to_string()))?;
        let arguments = &params["arguments"];
        if !(tool_name == "remember" && arguments["kind"].as_str() == Some("evolution")) {
            self.drain_pending_consolidation_events().await;
        }
        validate_memory_attribution_arguments(tool_name, arguments)?;
        let span = tracing::info_span!("tool", name = tool_name);
        let tool_called_event = self.capture_tool_called(tool_name, arguments);
        let started = Instant::now();
        // Before the retrieval deadline starts: a call made during the first
        // index waits, bounded, for the first graph instead of answering
        // "indexing" at once.
        if tool_reads_graph(tool_name) {
            self.wait_for_first_graph().await;
        }
        let request_control = request_control::RequestControl::retrieval();
        let mut result = request_control::scope(request_control, async {
            match tool_name {
                "context" => self.tool_agent_context(arguments).await,
                "prepare_change" => self.tool_agent_prepare_change(arguments).await,
                "impact" => self.tool_agent_impact(arguments).await,
                "diagnose" => self.tool_agent_diagnose(arguments).await,
                "search" => self.tool_agent_search(arguments).await,
                "remember" => self.tool_agent_remember(arguments).await,
                "recall" => self.tool_agent_recall(arguments).await,
                "status" => self.tool_agent_status(arguments).await,
                _ => Err((-32602, format!("Unknown tool: {}", tool_name))),
            }
        })
        .instrument(span)
        .await;

        self.attach_memory_attribution(
            tool_name,
            arguments,
            tool_called_event.as_ref(),
            &mut result,
        )
        .await;

        if let Ok(ref value) = result {
            self.record_tool_metrics(tool_name, value).await;
        }
        self.record_adoption_tool_call(
            tool_name,
            arguments,
            result.as_ref().ok(),
            started.elapsed(),
        )
        .await;
        self.capture_tool_result(tool_name, arguments, &mut result, tool_called_event)
            .await;

        result
    }

    async fn drain_pending_consolidation_events(&self) {
        let Some(capture) = self.event_capture.as_ref() else {
            return;
        };
        let store = self.memory_store.lock().await;
        if let Err(error) =
            lattice_core::consolidation::drain_event_outbox(&store, capture.writer().as_ref(), 64)
        {
            tracing::warn!(
                tool = "consolidation_event_outbox_recovery",
                %error,
                "failed to publish pending consolidation audit events; later public requests will retry"
            );
        }
    }

    async fn tool_agent_context(&self, args: &Value) -> Result<Value, (i32, String)> {
        let mode = args["mode"].as_str().unwrap_or(AGENT_CONTEXT_MODE_DEFAULT);
        let mut routed = clone_object_value(args);
        match mode {
            "focused" => {
                set_string(&mut routed, "mode", "focused");
                self.tool_query_context(&routed).await
            }
            "subsystem" => self.tool_summarize_subsystem(&routed).await,
            "docs" => self.tool_get_docs_capsule(&routed).await,
            "skeleton" => {
                if routed.get("file").is_none() {
                    if let Some(file) = first_string(args, &["target", "query"]) {
                        set_value(&mut routed, "file", Value::String(file));
                    }
                }
                self.tool_get_file_context(&routed).await
            }
            "working_set" => self.tool_get_working_set_context(&routed).await,
            "rules" => self.tool_get_project_rules(&routed).await,
            "expand" => self.tool_expand_context(&routed).await,
            "repo" => self.tool_get_repo_playbook(&routed).await,
            "auto" | _ => {
                set_string(&mut routed, "mode", "full");
                self.tool_query_context(&routed).await
            }
        }
    }

    async fn tool_agent_prepare_change(&self, args: &Value) -> Result<Value, (i32, String)> {
        let route_mode = args["mode"].as_str().unwrap_or("prepare");
        let mut routed = clone_object_value(args);
        copy_first_string(&mut routed, args, &["query", "task"], "query");
        match route_mode {
            "plan_edit" => self.tool_plan_edit(&routed).await,
            "trace" => {
                copy_first_string(
                    &mut routed,
                    args,
                    &["scenario", "task", "query"],
                    "scenario",
                );
                self.tool_trace_scenario(&routed).await
            }
            "compact" | "full" => {
                set_string(&mut routed, "mode", route_mode);
                self.tool_prepare_change(&routed).await
            }
            "prepare" | "auto" | _ => {
                remove_key(&mut routed, "mode");
                self.tool_prepare_change(&routed).await
            }
        }
    }

    async fn tool_agent_impact(&self, args: &Value) -> Result<Value, (i32, String)> {
        let mut routed = clone_object_value(args);
        normalize_target_fields(&mut routed, args);
        let direction = args["direction"].as_str().unwrap_or("dependents");
        if routed.get("diff").and_then(Value::as_str).is_some() || direction == "diff" {
            return self.tool_impact_from_diff(&routed).await;
        }
        let mut changed_paths = parse_string_array(&routed, "files");
        if let Some(file) = routed.get("file").and_then(Value::as_str) {
            changed_paths.push(file.to_string());
        }
        changed_paths.sort();
        changed_paths.dedup();
        let git_intelligence = self.git_intelligence_snapshot();
        let health = self
            .health_fact_index_for_request(git_intelligence.as_ref())
            .await;
        if direction == "tests" {
            let mut result = self.tool_find_relevant_tests(&routed).await?;
            enrich_impact_tool_result_with_git_intelligence(
                &mut result,
                git_intelligence.as_ref(),
                Some(&health),
                &changed_paths,
            );
            return Ok(result);
        }

        let impact = if routed["name"].as_str().is_none() && routed["file"].as_str().is_some() {
            self.tool_file_impact(&routed, direction).await?
        } else {
            match direction {
                "dependencies" => self.tool_get_dependencies(&routed).await?,
                "both" => json!({
                    "dependents": self.tool_get_dependents(&routed).await?,
                    "dependencies": self.tool_get_dependencies(&routed).await?
                }),
                _ => self.tool_blast_radius(&routed).await?,
            }
        };
        let mut result = if args["include_tests"].as_bool().unwrap_or(true) {
            let tests = self.tool_find_relevant_tests(&routed).await?;
            wrap_tool_result(json!({
                "impact": unwrap_tool_text_json(&impact).unwrap_or(impact),
                "tests": unwrap_tool_text_json(&tests).unwrap_or(tests)
            }))
        } else {
            impact
        };
        enrich_impact_tool_result_with_git_intelligence(
            &mut result,
            git_intelligence.as_ref(),
            Some(&health),
            &changed_paths,
        );
        Ok(result)
    }

    async fn tool_file_impact(
        &self,
        args: &Value,
        direction: &str,
    ) -> Result<Value, (i32, String)> {
        let file = args["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;
        let hops = (args["hops"].as_u64().unwrap_or(3) as usize).min(10);
        let symbol_limit =
            (args["limit"].as_u64().unwrap_or(AGENT_IMPACT_LIMIT_DEFAULT) as usize).min(50);
        let relation_limit = 25usize;

        let engine = self.engine.lock().await;
        let file_nodes = engine.file_symbols(file);
        let mut affected_files = HashSet::new();
        let mut symbol_impacts = Vec::new();

        for node in file_nodes.iter().take(symbol_limit) {
            let dependents = if direction == "dependencies" {
                Vec::new()
            } else {
                engine.graph().get_transitive_dependents(&node.id, hops)
            };
            let dependencies = if direction == "dependents" {
                Vec::new()
            } else {
                engine
                    .graph()
                    .get_dependencies(&node.id)
                    .into_iter()
                    .map(|(dep, _)| dep.clone())
                    .collect::<Vec<_>>()
            };

            let dependent_values: Vec<Value> = dependents
                .iter()
                .take(relation_limit)
                .map(|dep| {
                    affected_files.insert(dep.file.clone());
                    json!({
                        "s": dep.name,
                        "k": dep.kind.short_code(),
                        "f": dep.file,
                        "l": dep.line,
                    })
                })
                .collect();
            let dependency_values: Vec<Value> = dependencies
                .iter()
                .take(relation_limit)
                .map(|dep| {
                    affected_files.insert(dep.file.clone());
                    json!({
                        "s": dep.name,
                        "k": dep.kind.short_code(),
                        "f": dep.file,
                        "l": dep.line,
                    })
                })
                .collect();

            let mut item = json!({
                "symbol": node.name,
                "kind": node.kind.short_code(),
                "line": node.line,
            });
            if direction != "dependencies" {
                set_value(
                    &mut item,
                    "dependents",
                    json!({
                        "items": dependent_values,
                        "count": dependents.len(),
                        "truncated": dependents.len() > relation_limit,
                    }),
                );
            }
            if direction != "dependents" {
                set_value(
                    &mut item,
                    "dependencies",
                    json!({
                        "items": dependency_values,
                        "count": dependencies.len(),
                        "truncated": dependencies.len() > relation_limit,
                    }),
                );
            }
            symbol_impacts.push(item);
        }

        let mut files: Vec<String> = affected_files.into_iter().collect();
        files.sort();

        Ok(wrap_tool_result(json!({
            "file": file,
            "direction": direction,
            "hops": hops,
            "symbols": symbol_impacts,
            "symbol_count": file_nodes.len(),
            "symbols_truncated": file_nodes.len() > symbol_limit,
            "files": files,
            "count": files.len(),
        })))
    }

    async fn tool_agent_diagnose(&self, args: &Value) -> Result<Value, (i32, String)> {
        let mut routed = clone_object_value(args);
        copy_first_string(&mut routed, args, &["input", "failure_text"], "input");
        self.tool_diagnose_failure(&routed).await
    }

    async fn tool_agent_search(&self, args: &Value) -> Result<Value, (i32, String)> {
        let kind = args["kind"].as_str().unwrap_or("symbol");
        let mut routed = clone_object_value(args);
        match kind {
            "flow" => self.tool_search_logic_flow(&routed).await,
            "links" => {
                if routed.get("target").is_none() {
                    copy_first_string(&mut routed, args, &["target", "query"], "target");
                }
                if args["direction"].as_str() == Some("outgoing") {
                    self.tool_get_outgoing_links(&routed).await
                } else {
                    self.tool_get_backlinks(&routed).await
                }
            }
            "symbol_detail" => {
                copy_first_string(&mut routed, args, &["name", "query"], "name");
                self.tool_get_symbol(&routed).await
            }
            "symbol" | _ => {
                copy_first_string(&mut routed, args, &["pattern", "query"], "pattern");
                self.tool_search_symbols(&routed).await
            }
        }
    }

    async fn tool_agent_remember(&self, args: &Value) -> Result<Value, (i32, String)> {
        match args["kind"].as_str().unwrap_or("quick") {
            "durable" => self.tool_save_memory_v2(args).await,
            "outcome" => self.tool_record_workflow_outcome(args).await,
            "evolution" => self.tool_propose_memory_evolution_v2(args).await,
            "quick" => self.tool_save_quick_memory_v2(args).await,
            kind => Err((-32602, format!("Unknown remember kind: {kind}"))),
        }
    }

    async fn tool_agent_recall(&self, args: &Value) -> Result<Value, (i32, String)> {
        match args["mode"].as_str().unwrap_or(AGENT_RECALL_MODE_DEFAULT) {
            "task" => self.tool_get_task_memory_v2(args).await,
            "verify" => self.tool_verify_explain_memory(args).await,
            "acknowledge_delivery" => self.tool_acknowledge_memory_delivery(args).await,
            "search" | _ => self.tool_search_memory(args).await,
        }
    }

    async fn tool_acknowledge_memory_delivery(&self, args: &Value) -> Result<Value, (i32, String)> {
        let authority = args
            .get("authority")
            .and_then(Value::as_str)
            .ok_or((-32602, "Missing authority".to_string()))?;
        let delivery_id = args
            .get("delivery_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "Missing delivery_id".to_string()))?;
        let payload_hash = args
            .get("payload_hash")
            .and_then(Value::as_str)
            .ok_or((-32602, "Missing payload_hash".to_string()))?;
        let binding = DeliveryBinding {
            delivery_id,
            repository_id: authority,
            session_id: &self.session_id,
            payload_hash,
        };
        let repository_authority = format!("repository:{}", self.memory_workspace_id);
        let result = if authority == repository_authority {
            self.memory_store
                .lock()
                .await
                .acknowledge_memory_delivery(&binding, current_unix_seconds())
        } else if let Some(runtime) = self.shared_memory.as_ref() {
            if authority != format!("organization:{}", runtime.organization_id) {
                return Err((
                    -32602,
                    "Delivery authority is not configured for this trusted repository session"
                        .to_string(),
                ));
            }
            runtime
                .store
                .lock()
                .await
                .acknowledge_memory_delivery(&binding, current_unix_seconds())
        } else {
            return Err((
                -32602,
                "Delivery authority is not configured for this trusted repository session"
                    .to_string(),
            ));
        };
        let acknowledged = result.map_err(|error| {
            (
                -32602,
                format!("Delivery acknowledgement was rejected or expired: {error}"),
            )
        })?;
        let replayed = if acknowledged == 0 {
            let acknowledged_before = if authority == repository_authority {
                self.memory_store
                    .lock()
                    .await
                    .memory_delivery_acknowledgement_was_recorded(&binding, current_unix_seconds())
            } else {
                self.shared_memory
                    .as_ref()
                    .expect("organization authority was checked")
                    .store
                    .lock()
                    .await
                    .memory_delivery_acknowledgement_was_recorded(&binding, current_unix_seconds())
            }
            .map_err(|error| {
                (
                    -32602,
                    format!("Delivery acknowledgement was rejected or expired: {error}"),
                )
            })?;
            if !acknowledged_before {
                return Err((
                    -32602,
                    "Delivery acknowledgement was rejected or expired".to_string(),
                ));
            }
            true
        } else {
            false
        };
        Ok(wrap_tool_result(
            json!({"authority": authority, "delivery_id": delivery_id, "acknowledged_count": acknowledged, "replayed": replayed}),
        ))
    }

    async fn tool_agent_status(&self, args: &Value) -> Result<Value, (i32, String)> {
        match args["scope"].as_str().unwrap_or(AGENT_STATUS_SCOPE_DEFAULT) {
            "storage" => Ok(
                json!({"content":[{"type":"text","text":crate::storage_operator::status_payload(&self.workspace_root).to_string()}]}),
            ),
            "health" => self.tool_health_status(args).await,
            "docs" => self.tool_find_stale_docs(args).await,
            "memory" => self.tool_list_stale_memories(args).await,
            "conflicts" => self.tool_list_memory_conflicts(args).await,
            "freshness" => self.tool_path_freshness(args).await,
            "index" | _ => self.tool_index_status(args).await,
        }
    }

    fn handle_tools_list(&self) -> Value {
        let mut result = json!({
            "tools": [
                {
                    "name": "get_context_capsule",
                    "description": "First discovery tool when you do not yet know which files matter. Returns the most relevant source pivots plus nearby symbols, along with a reusable context_handle and suggested_expand target, so you can avoid broad file reads.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Natural language query describing what you need context for"
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'full' (default, multiple pivots + context) or 'focused' (max 1 pivot, max 5 context, minimal budget)",
                                "enum": ["full", "focused"],
                                "default": "full"
                            },
                            "render": {
                                "type": "string",
                                "description": "Result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "prepare_change",
                    "description": "First workflow tool for fix/add/refactor tasks once you know the area. Returns likely edit files, symbols, tests, risks, and reusable memory in one bundle.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Natural language task such as 'fix login timeout' or 'add OAuth refresh'"
                            },
                            "entry_files": {
                                "type": "array",
                                "description": "Optional files to bias the change plan toward",
                                "items": { "type": "string" }
                            },
                            "entry_symbols": {
                                "type": "array",
                                "description": "Optional symbols to bias the change plan toward",
                                "items": { "type": "string" }
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "plan_edit",
                    "description": "Patch-oriented planning bundle that returns likely edit files, candidate spans, affected callers/dependencies, relevant docs, and recommended tests in one assistant-facing plan.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Natural language task such as 'fix login timeout' or 'add OAuth refresh'"
                            },
                            "entry_files": {
                                "type": "array",
                                "description": "Optional files to bias the edit plan toward",
                                "items": { "type": "string" }
                            },
                            "entry_symbols": {
                                "type": "array",
                                "description": "Optional symbols to bias the edit plan toward",
                                "items": { "type": "string" }
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "trace_scenario",
                    "description": "Scenario-focused debugging bundle that traces likely execution paths, guards, side effects, and failure branches from a behavior description.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "scenario": {
                                "type": "string",
                                "description": "Behavior description such as 'why does login fail after refresh'"
                            },
                            "entry_files": {
                                "type": "array",
                                "description": "Optional files to bias scenario tracing toward",
                                "items": { "type": "string" }
                            },
                            "entry_symbols": {
                                "type": "array",
                                "description": "Optional symbols to bias scenario tracing toward",
                                "items": { "type": "string" }
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": ["scenario"]
                    }
                },
                {
                    "name": "find_relevant_tests",
                    "description": "Find tests that are most relevant to a set of files, symbols, or a diff.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "files": {
                                "type": "array",
                                "description": "Optional source files to anchor test selection",
                                "items": { "type": "string" }
                            },
                            "symbols": {
                                "type": "array",
                                "description": "Optional symbols to anchor test selection",
                                "items": { "type": "string" }
                            },
                            "diff": {
                                "type": "string",
                                "description": "Optional unified diff text; file paths will be extracted from it"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum tests to return (default: 8)",
                                "default": 8
                            }
                        }
                    }
                },
                {
                    "name": "impact_from_diff",
                    "description": "First review tool for a local diff. Summarizes changed symbols, downstream impact, risks, review checklist, and relevant tests.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "diff": {
                                "type": "string",
                                "description": "Unified diff text to analyze"
                            },
                            "files": {
                                "type": "array",
                                "description": "Optional extra files to bias impact and test selection",
                                "items": { "type": "string" }
                            },
                            "symbols": {
                                "type": "array",
                                "description": "Optional extra symbols to bias impact and test selection",
                                "items": { "type": "string" }
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            },
                            "hops": {
                                "type": "integer",
                                "description": "Dependent traversal depth (default: 2)",
                                "default": 2
                            }
                        },
                        "required": ["diff"]
                    }
                },
                {
                    "name": "get_working_set_context",
                    "description": "Use when several files are already open or known, not as the first discovery call. Compresses the working set into one bundle of files, symbols, tests, and memory.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Optional task hint used to bias nearby symbols and memory recall"
                            },
                            "files": {
                                "type": "array",
                                "description": "Files already in the active working set, such as open editors or recently changed files",
                                "items": { "type": "string" }
                            },
                            "symbols": {
                                "type": "array",
                                "description": "Focused symbols already in the working set",
                                "items": { "type": "string" }
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": []
                    }
                },
                {
                    "name": "summarize_subsystem",
                    "description": "Summary-first map for an unfamiliar subsystem. Returns key files, symbols, tests, and durable memory without loading full source.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Natural language subsystem or domain you want summarized"
                            },
                            "files": {
                                "type": "array",
                                "description": "Optional files to anchor the subsystem summary",
                                "items": { "type": "string" }
                            },
                            "symbols": {
                                "type": "array",
                                "description": "Optional symbols to anchor the subsystem summary",
                                "items": { "type": "string" }
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "get_repo_playbook",
                    "description": "Repo-wide startup summary of architecture, conventions, high-signal files, and durable patterns.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": []
                    }
                },
                {
                    "name": "get_docs_capsule",
                    "description": "Return the most relevant Markdown docs and sections for a query, plus related code symbols mentioned from those docs.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Natural language question or topic to find docs for"
                            },
                            "files": {
                                "type": "array",
                                "description": "Optional source files to bias the doc ranking toward",
                                "items": { "type": "string" }
                            },
                            "symbols": {
                                "type": "array",
                                "description": "Optional symbols to bias the doc ranking toward",
                                "items": { "type": "string" }
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum docs or sections to return (default: 6)",
                                "default": 6
                            }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "get_backlinks",
                    "description": "Return inbound Markdown references to a symbol, file, document, or section.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "target": {
                                "type": "string",
                                "description": "Target symbol, file path, doc path, or section reference such as docs/guide.md#Setup"
                            },
                            "kind": {
                                "type": "string",
                                "description": "Optional target kind hint",
                                "enum": ["auto", "file", "symbol", "doc", "section"],
                                "default": "auto"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum backlinks to return (default: 12)",
                                "default": 12
                            }
                        },
                        "required": ["target"]
                    }
                },
                {
                    "name": "get_outgoing_links",
                    "description": "Return outgoing Markdown links and code mentions from a document, section, or file target.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "target": {
                                "type": "string",
                                "description": "Target doc path, section reference, symbol, or file path"
                            },
                            "kind": {
                                "type": "string",
                                "description": "Optional target kind hint",
                                "enum": ["auto", "file", "symbol", "doc", "section"],
                                "default": "auto"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum outgoing links to return (default: 12)",
                                "default": 12
                            }
                        },
                        "required": ["target"]
                    }
                },
                {
                    "name": "find_stale_docs",
                    "description": "Find Markdown docs and sections that likely need review because they mention changed symbols, changed files, or changed docs.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "files": {
                                "type": "array",
                                "description": "Changed file paths to check docs against",
                                "items": { "type": "string" }
                            },
                            "symbols": {
                                "type": "array",
                                "description": "Changed symbol names to check docs against",
                                "items": { "type": "string" }
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum stale docs or sections to return (default: 12)",
                                "default": 12
                            }
                        },
                        "required": []
                    }
                },
                {
                    "name": "diagnose_failure",
                    "description": "First failure tool for compiler errors, failing tests, and stack traces. Turns raw failure text into suspects, related code, tests, and next steps.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "input": {
                                "type": "string",
                                "description": "Raw error text, stack trace, failing test output, or compiler diagnostic"
                            },
                            "kind": {
                                "type": "string",
                                "description": "Optional hint such as 'compiler', 'test', or 'runtime'"
                            },
                            "mode": {
                                "type": "string",
                                "description": "Result mode: 'auto' (default), 'compact', or 'full'",
                                "enum": ["auto", "compact", "full"],
                                "default": "auto"
                            },
                            "budget": {
                                "type": "string",
                                "description": "Output budget: 'tiny', 'compact', or 'full' (default auto chooses for you)",
                                "enum": ["tiny", "compact", "full"]
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Optional approximate hard cap for the returned payload"
                            },
                            "wire_format": {
                                "type": "string",
                                "description": "Response wire format: 'standard' or 'dense' (optional; auto may choose dense for strict budgets)",
                                "enum": ["standard", "dense"]
                            },
                            "render": {
                                "type": "string",
                                "description": "Workflow result rendering: bounded Markdown summary by default, or structured JSON on request.",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": ["input"]
                    }
                },
                {
                    "name": "record_workflow_outcome",
                    "description": "Distill a successful or failed coding outcome into durable repo or branch memory for future agent workflows.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "task": {
                                "type": "string",
                                "description": "Short task label such as 'fix login timeout'"
                            },
                            "status": {
                                "type": "string",
                                "description": "Outcome status",
                                "enum": ["success", "failure"],
                                "default": "success"
                            },
                            "summary": {
                                "type": "string",
                                "description": "Optional terse summary of what worked or failed"
                            },
                            "context_handle": {
                                "type": "string",
                                "description": "Optional workflow context handle to inherit files, symbols, tests, and task intent"
                            },
                            "files": {
                                "type": "array",
                                "description": "Optional source files changed or confirmed relevant",
                                "items": { "type": "string" }
                            },
                            "symbols": {
                                "type": "array",
                                "description": "Optional symbols that proved relevant",
                                "items": { "type": "string" }
                            },
                            "tests": {
                                "type": "array",
                                "description": "Optional tests that verified the outcome",
                                "items": { "type": "string" }
                            },
                            "memory_attribution": {
                                "type": "object",
                                "description": "Optional exact attribution claim from a prior recall result. No memory use is inferred when omitted.",
                                "properties": {
                                    "retrieval_id": { "type": "string" },
                                    "access_ids": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
                                    "disposition": { "type": "string", "enum": ["used", "not_used"] }
                                },
                                "required": ["retrieval_id", "access_ids", "disposition"],
                                "additionalProperties": false
                            },
                            "dry_run": {
                                "type": "boolean",
                                "description": "When true, compute the durable memory content, refresh key, identifiers, and scope without writing memory. Use for live MCP verification probes.",
                                "default": false
                            }
                        },
                        "required": ["task"]
                    }
                },
                {
                    "name": "expand_context",
                    "description": "Follow-up to a result with a context_handle, including get_context_capsule and the workflow tools. Expands one suggested file, symbol, test, or memory target without repeating the broad search.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "handle": {
                                "type": "string",
                                "description": "A context handle returned by a prior result such as get_context_capsule, prepare_change, plan_edit, trace_scenario, or get_working_set_context"
                            },
                            "focus": {
                                "type": "string",
                                "description": "Target to expand, such as symbol_id:{...}, file_id:src/auth.ts, symbol:loginUser, file:src/auth.ts, test:tests/auth.test.ts, or memory:0"
                            },
                            "max_tokens": {
                                "type": "integer",
                                "description": "Approximate maximum response size budget (default: 1200)",
                                "default": 1200
                            }
                        },
                        "required": ["handle", "focus"]
                    }
                },
                {
                    "name": "get_symbol",
                    "description": "Get detailed information about a specific symbol by name and file.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Symbol name"
                            },
                            "file": {
                                "type": "string",
                                "description": "File path containing the symbol"
                            },
                            "detail": {
                                "type": "string",
                                "description": "Detail level: 'summary' (default) or 'full' (includes source, end_line, is_exported, dep lists)",
                                "enum": ["summary", "full"],
                                "default": "summary"
                            }
                        },
                        "required": ["name", "file"]
                    }
                },
                {
                    "name": "get_dependents",
                    "description": "Get all symbols that depend on the given symbol (incoming edges).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Symbol name"
                            },
                            "file": {
                                "type": "string",
                                "description": "File path containing the symbol"
                            }
                        },
                        "required": ["name", "file"]
                    }
                },
                {
                    "name": "get_dependencies",
                    "description": "Get all symbols that the given symbol depends on (outgoing edges).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Symbol name"
                            },
                            "file": {
                                "type": "string",
                                "description": "File path containing the symbol"
                            }
                        },
                        "required": ["name", "file"]
                    }
                },
                {
                    "name": "get_impact_graph",
                    "description": "What breaks if a symbol changes — all transitive dependents up to N hops.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "name": {
                                "type": "string",
                                "description": "Symbol name"
                            },
                            "file": {
                                "type": "string",
                                "description": "File path containing the symbol"
                            },
                            "hops": {
                                "type": "integer",
                                "description": "Number of hops to traverse (default: 3)",
                                "default": 3
                            }
                        },
                        "required": ["name", "file"]
                    }
                },
                {
                    "name": "search_symbols",
                    "description": "Search for symbols by name pattern across the code graph.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "pattern": {
                                "type": "string",
                                "description": "Substring to search for in symbol names (case-insensitive)"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum number of results (default: 20)",
                                "default": 20
                            },
                            "detail": {
                                "type": "string",
                                "description": "Detail level: 'summary' (default) or 'full' (adds kind, exported, signature)",
                                "enum": ["summary", "full"],
                                "default": "summary"
                            }
                        },
                        "required": ["pattern"]
                    }
                },
                {
                    "name": "get_skeleton",
                    "description": "Token-efficient file structure view — symbols, kinds, and dependent counts.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "file": {
                                "type": "string",
                                "description": "File path to get context for"
                            }
                        },
                        "required": ["file"]
                    }
                },
                {
                    "name": "search_memory",
                    "description": "Search all sessions for memories matching a query.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Query to search memories with"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum number of memories to return (default: 10)",
                                "default": 10
                            },
                            "include_retention_stale": {
                                "type": "boolean",
                                "description": "Include retention-stale records for explicit lifecycle inspection; automatic briefings exclude them.",
                                "default": false
                            }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "search_logic_flow",
                    "description": "Execution paths between functions — finds call chains from one symbol to another.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "from": {
                                "type": "string",
                                "description": "Source symbol name"
                            },
                            "to": {
                                "type": "string",
                                "description": "Target symbol name"
                            },
                            "from_file": {
                                "type": "string",
                                "description": "Optional file path to disambiguate source symbol"
                            },
                            "to_file": {
                                "type": "string",
                                "description": "Optional file path to disambiguate target symbol"
                            },
                            "max_depth": {
                                "type": "integer",
                                "description": "Maximum path depth (default: 5)",
                                "default": 5
                            }
                        },
                        "required": ["from", "to"]
                    }
                },
                {
                    "name": "submit_lsp_edges",
                    "description": "Submit high-confidence edges from LSP call hierarchy to enrich the graph.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "edges": {
                                "type": "array",
                                "description": "Array of edges to add",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "from_name": { "type": "string" },
                                        "from_file": { "type": "string" },
                                        "to_name": { "type": "string" },
                                        "to_file": { "type": "string" },
                                        "kind": { "type": "string", "default": "Calls" }
                                    },
                                    "required": ["from_name", "from_file", "to_name", "to_file"]
                                }
                            }
                        },
                        "required": ["edges"]
                    }
                },
                {
                    "name": "workspace_setup",
                    "description": "Get workspace conventions, language breakdown, and recommended configuration.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "format": {
                                "type": "string",
                                "description": "Output format: 'json' or 'markdown' (default: 'markdown')",
                                "enum": ["json", "markdown"],
                                "default": "markdown"
                            }
                        },
                        "required": []
                    }
                },
                {
                    "name": "index_status",
                    "description": "Get current indexing status, graph stats, and language breakdown.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {},
                        "required": []
                    }
                },
                {
                    "name": "get_session_metrics",
                    "description": "Inspect live assistant-session workflow metrics such as tool-call counts, payload sizes, handle reuse, and automatic memory writes.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {},
                        "required": []
                    }
                },
                {
                    "name": "get_project_rules",
                    "description": "Get project-specific rules and conventions.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {},
                        "required": []
                    }
                },
                working_memory_tool::tool_definition(),
                {
                    "name": "list_stale_memories",
                    "description": "List stale memories that likely need review or refresh.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Optional keyword filter applied to memory content, linked symbols, and linked files"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum number of results to return (default: 50, max: 200)",
                                "default": 50
                            }
                        },
                        "required": []
                    }
                }
            ]
        });
        if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
            tools.extend([
                memory_v2::consolidate_session::tool_definition(),
                memory_v2::get_memory_metrics::tool_definition(),
                memory_v2::get_event_trace::tool_definition(),
                memory_v2::get_task_memory::tool_definition(),
                memory_v2::save_quick_memory::tool_definition(),
                memory_v2::save_memory::tool_definition(),
                memory_v2::propose_memory_evolution::tool_definition(),
                memory_v2::verify_explain_memory::tool_definition(),
                memory_v2::list_memory_conflicts::tool_definition(),
            ]);
        }
        result
    }

    async fn handle_tools_call(&self, params: &Value) -> Result<Value, (i32, String)> {
        self.drain_memory_attribution_metrics().await;
        let tool_name = params["name"]
            .as_str()
            .ok_or((-32602, "Missing tool name".to_string()))?;
        let arguments = &params["arguments"];
        validate_memory_attribution_arguments(tool_name, arguments)?;
        let span = tracing::info_span!("tool", name = tool_name);
        let tool_called_event = self.capture_tool_called(tool_name, arguments);
        let started = Instant::now();

        let mut result = async {
            match tool_name {
                "get_context_capsule" => self.tool_query_context(arguments).await,
                "prepare_change" => self.tool_prepare_change(arguments).await,
                "plan_edit" => self.tool_plan_edit(arguments).await,
                "trace_scenario" => self.tool_trace_scenario(arguments).await,
                "find_relevant_tests" => self.tool_find_relevant_tests(arguments).await,
                "impact_from_diff" => self.tool_impact_from_diff(arguments).await,
                "get_working_set_context" => self.tool_get_working_set_context(arguments).await,
                "summarize_subsystem" => self.tool_summarize_subsystem(arguments).await,
                "get_repo_playbook" => self.tool_get_repo_playbook(arguments).await,
                "get_docs_capsule" => self.tool_get_docs_capsule(arguments).await,
                "get_backlinks" => self.tool_get_backlinks(arguments).await,
                "get_outgoing_links" => self.tool_get_outgoing_links(arguments).await,
                "find_stale_docs" => self.tool_find_stale_docs(arguments).await,
                "diagnose_failure" => self.tool_diagnose_failure(arguments).await,
                "record_workflow_outcome" => self.tool_record_workflow_outcome(arguments).await,
                "expand_context" => self.tool_expand_context(arguments).await,
                "get_symbol" => self.tool_get_symbol(arguments).await,
                "get_dependents" => self.tool_get_dependents(arguments).await,
                "get_dependencies" => self.tool_get_dependencies(arguments).await,
                "get_impact_graph" => self.tool_blast_radius(arguments).await,
                "search_symbols" => self.tool_search_symbols(arguments).await,
                "get_skeleton" => self.tool_get_file_context(arguments).await,
                "search_memory" => self.tool_search_memory(arguments).await,
                "list_stale_memories" => self.tool_list_stale_memories(arguments).await,
                "search_logic_flow" => self.tool_search_logic_flow(arguments).await,
                "submit_lsp_edges" => self.tool_submit_lsp_edges(arguments).await,
                "workspace_setup" => self.tool_workspace_setup(arguments).await,
                "index_status" => self.tool_index_status(arguments).await,
                "get_session_metrics" => self.tool_get_session_metrics(arguments).await,
                "get_project_rules" => self.tool_get_project_rules(arguments).await,
                "inspect_working_memory" => self.tool_inspect_working_memory(arguments).await,
                "consolidate_session" => self.tool_consolidate_session_v2(arguments).await,
                "get_memory_metrics" => self.tool_get_memory_metrics_v2(arguments).await,
                "get_event_trace" => self.tool_get_event_trace_v2(arguments).await,
                "get_task_memory" => self.tool_get_task_memory_v2(arguments).await,
                "save_quick_memory" => self.tool_save_quick_memory_v2(arguments).await,
                "save_memory" => self.tool_save_memory_v2(arguments).await,
                "propose_memory_evolution" => {
                    self.tool_propose_memory_evolution_v2(arguments).await
                }
                "verify_explain_memory" => self.tool_verify_explain_memory(arguments).await,
                "list_memory_conflicts" => self.tool_list_memory_conflicts(arguments).await,
                _ => Err((-32602, format!("Unknown tool: {}", tool_name))),
            }
        }
        .instrument(span)
        .await;

        self.attach_memory_attribution(
            tool_name,
            arguments,
            tool_called_event.as_ref(),
            &mut result,
        )
        .await;

        if let Ok(ref value) = result {
            if tool_name != "get_session_metrics" {
                self.record_tool_metrics(tool_name, value).await;
            }
        }
        if tool_name != "get_session_metrics" {
            self.record_adoption_tool_call(
                tool_name,
                arguments,
                result.as_ref().ok(),
                started.elapsed(),
            )
            .await;
        }
        self.capture_tool_result(tool_name, arguments, &mut result, tool_called_event)
            .await;

        result
    }

    fn capture_tool_called(
        &self,
        tool_name: &str,
        arguments: &Value,
    ) -> Option<lattice_core::identity::EventId> {
        let capture = self.event_capture.as_ref()?;
        if let Err(error) = capture.ensure_task_started("MCP tool-call session") {
            tracing::warn!(tool = tool_name, %error, "failed to capture task start event");
        }
        match capture.record_tool_called(tool_name, arguments) {
            Ok(event_id) => Some(event_id),
            Err(error) => {
                tracing::warn!(tool = tool_name, %error, "failed to capture tool call event");
                None
            }
        }
    }

    async fn attach_memory_attribution(
        &self,
        tool_name: &str,
        arguments: &Value,
        tool_called_event: Option<&lattice_core::identity::EventId>,
        result: &mut Result<Value, (i32, String)>,
    ) {
        if !tool_attempts_memory_retrieval(tool_name, arguments) {
            return;
        }
        let Some(response) = result.as_mut().ok() else {
            return;
        };
        let Some(mut payload) = unwrap_tool_text_json(response) else {
            return;
        };
        let Some(retrieved) =
            extract_attributable_memories(&payload, &self.memory_workspace_id, tool_name)
        else {
            return;
        };
        // An empty public result has no attributable delivery.  Do not turn a
        // successful miss (including stale or foreign-only filtering) into an
        // attribution validator error, event, or diagnostic.
        if retrieved.is_empty() {
            return;
        }

        let Some(runtime) = self.memory_attribution.as_ref() else {
            if let Some(error) = self.memory_attribution_error.as_deref() {
                attach_memory_attribution_diagnostic(&mut payload, error);
                replace_wrapped_tool_payload(response, &payload);
            }
            return;
        };
        let Some(tool_called_event) = tool_called_event else {
            attach_memory_attribution_diagnostic(
                &mut payload,
                "the durable tool-call event was not recorded",
            );
            replace_wrapped_tool_payload(response, &payload);
            return;
        };
        let Some(capture) = self.event_capture.as_ref() else {
            return;
        };
        let ids = retrieved
            .iter()
            .map(|memory| memory.memory_id.clone())
            .collect::<Vec<_>>();
        let reasons = retrieved
            .iter()
            .map(|memory| memory.inclusion_reason.clone())
            .collect::<Vec<_>>();
        let retrieval_event = match capture.record_memory_retrieved(&ids, &reasons) {
            Ok(event) => event,
            Err(error) => {
                attach_memory_attribution_diagnostic(
                    &mut payload,
                    &format!("failed to persist retrieval event: {error}"),
                );
                replace_wrapped_tool_payload(response, &payload);
                return;
            }
        };
        let default_client = self
            .client_name
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| "mcp".to_string());
        let source = source_from_arguments(arguments, &default_client, "mcp");
        let metrics = McpAttributionMetrics {
            store: self.adoption_metrics.as_ref(),
            session_id: &self.session_id,
            client: source.client,
            channel: source.channel,
        };
        let pending = (|| -> Result<_, String> {
            let tool_row = runtime.exact_event(tool_called_event)?;
            let retrieval_row = runtime.exact_event(&retrieval_event)?;
            if tool_row.kind != EventKind::ToolCalled.as_str()
                || retrieval_row.kind != EventKind::MemoryRetrieved.as_str()
                || retrieval_row.event_id <= tool_row.event_id
            {
                return Err("retrieval event facts have the wrong kind or order".into());
            }
            let retrieval_id = derive_retrieval_id(&retrieval_event).map_err(|e| e.to_string())?;
            let accesses = retrieved
                .iter()
                .map(|memory| {
                    Ok(AttributionAccessInput {
                        access_id: derive_access_id(&retrieval_event, &memory.memory_id)
                            .map_err(|e| e.to_string())?,
                        local_memory_id: memory.memory_id.ulid.clone(),
                        inclusion_reason: memory.inclusion_reason.clone(),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            let input = AttributionRetrievalInput {
                retrieval_id: retrieval_id.clone(),
                repository_id: self.memory_workspace_id.clone(),
                checkout_id: self.checkout_id.clone(),
                session_id: self.session_id.clone(),
                branch: Some(runtime.branch.clone()),
                tool_event: attribution_event_fact(
                    &tool_row,
                    &self.checkout_id,
                    AttributionEventKind::ToolCalled,
                ),
                retrieval_event: attribution_event_fact(
                    &retrieval_row,
                    &self.checkout_id,
                    AttributionEventKind::MemoryRetrieved,
                ),
                accessor: "daemon".into(),
                metric_client: metrics.client.clone(),
                metric_channel: metrics.channel.clone(),
                accesses,
            };
            Ok((retrieval_id, input))
        })();
        let pending = match pending {
            Ok((retrieval_id, input)) => {
                let outcome = self
                    .memory_store
                    .lock()
                    .await
                    .record_attribution_retrieval(&input)
                    .map_err(|e| e.to_string());
                outcome.map(|outcome| (retrieval_id, outcome))
            }
            Err(error) => Err(error),
        };
        match pending {
            Ok((retrieval_id, pending)) => {
                if pending.metric_pending {
                    let metric_id = derive_metric_id("retrieval", &retrieval_id, None)
                        .map_err(|e| e.to_string());
                    if let Ok(metric_id) = metric_id {
                        if metrics
                            .record_retrieval(
                                &metric_id,
                                &retrieval_id,
                                pending.access_ids.len() as u64,
                            )
                            .is_ok()
                        {
                            let _ = self
                                .memory_store
                                .lock()
                                .await
                                .mark_attribution_retrieval_metric_recorded(&retrieval_id);
                        }
                    }
                }
                let accesses = retrieved
                    .iter()
                    .zip(pending.access_ids.iter())
                    .map(|(memory, access_id)| {
                        json!({
                            "memory_id": memory.memory_id.ulid,
                            "access_id": access_id.as_str(),
                        })
                    })
                    .collect::<Vec<_>>();
                if let Some(object) = payload.as_object_mut() {
                    object.insert(
                        "memory_attribution".to_string(),
                        json!({
                            "status": "recorded",
                            "retrieval_id": retrieval_id,
                            "retrieval_event_id": retrieval_event,
                            "accesses": accesses,
                        }),
                    );
                }
            }
            Err(error) => attach_memory_attribution_diagnostic(&mut payload, &error),
        }
        replace_wrapped_tool_payload(response, &payload);
    }

    async fn resolve_explicit_memory_attribution(
        &self,
        arguments: &Value,
        terminal_event: lattice_core::identity::EventId,
    ) -> Option<Value> {
        let Some(claim) = parse_memory_attribution_claim(arguments) else {
            return None;
        };
        let Some(runtime) = self.memory_attribution.as_ref() else {
            tracing::warn!(
                error = self
                    .memory_attribution_error
                    .as_deref()
                    .unwrap_or("unavailable"),
                "explicit memory attribution could not be resolved"
            );
            return Some(json!({"status":"unavailable","error":self.memory_attribution_error}));
        };
        let metrics = McpAttributionMetrics {
            store: self.adoption_metrics.as_ref(),
            session_id: &self.session_id,
            client: "mcp".to_string(),
            channel: "mcp".to_string(),
        };
        let result = (|| -> Result<AttributionEventFact, String> {
            let row = runtime.exact_event(&terminal_event)?;
            let kind = match row.kind.as_str() {
                "workflow_succeeded" => AttributionEventKind::WorkflowSucceeded,
                "workflow_failed" => AttributionEventKind::WorkflowFailed,
                _ => return Err("terminal attribution event has the wrong kind".into()),
            };
            Ok(attribution_event_fact(&row, &self.checkout_id, kind))
        })();
        let result = match result {
            Ok(fact) => self
                .memory_store
                .lock()
                .await
                .resolve_attribution(
                    &claim.retrieval_id,
                    &fact,
                    match claim.disposition {
                        AccessDisposition::Used => StoredAttributionDisposition::Applied,
                        AccessDisposition::NotUsed => StoredAttributionDisposition::Ignored,
                    },
                    &claim
                        .access_ids
                        .iter()
                        .map(|id| id.as_str().to_string())
                        .collect::<Vec<_>>(),
                )
                .map_err(|error| error.to_string()),
            Err(error) => Err(error),
        };
        match result {
            Ok(outcome) => {
                let persisted_terminal = self
                    .memory_store
                    .lock()
                    .await
                    .load_attribution_retrieval(&claim.retrieval_id)
                    .ok()
                    .flatten()
                    .and_then(|stored| stored.terminal_event)
                    .map(|fact| fact.event_id)
                    .unwrap_or_else(|| terminal_event.clone());
                for access_id in &outcome.access_metric_pending_ids {
                    let should_record_use = claim.disposition == AccessDisposition::Used
                        && claim
                            .access_ids
                            .iter()
                            .any(|cited| cited.as_str() == access_id);
                    if !should_record_use {
                        let _ = self
                            .memory_store
                            .lock()
                            .await
                            .mark_attribution_access_metrics_recorded(std::slice::from_ref(
                                access_id,
                            ));
                        continue;
                    }
                    let metric_id = derive_metric_id(
                        "use",
                        &claim.retrieval_id,
                        Some((
                            &lattice_core::memory_graph::MemoryAccessId(access_id.clone()),
                            &persisted_terminal,
                        )),
                    )
                    .map_err(|e| e.to_string());
                    if let Ok(metric_id) = metric_id {
                        if metrics
                            .record_use(&metric_id, &claim.retrieval_id, 1)
                            .is_ok()
                        {
                            let _ = self
                                .memory_store
                                .lock()
                                .await
                                .mark_attribution_access_metrics_recorded(std::slice::from_ref(
                                    access_id,
                                ));
                        }
                    }
                }
                Some(
                    json!({"status":"recorded","retrieval_id":claim.retrieval_id,"newly_resolved":matches!(outcome.status, lattice_core::memory::AttributionResolutionStatus::NewlyResolved)}),
                )
            }
            Err(error) => {
                tracing::warn!(%error, retrieval_id = claim.retrieval_id, "explicit memory attribution resolution failed");
                Some(
                    json!({"status":"error","retrieval_id":claim.retrieval_id,"error":error,"retryable":true}),
                )
            }
        }
    }

    async fn capture_tool_result(
        &self,
        tool_name: &str,
        arguments: &Value,
        result: &mut Result<Value, (i32, String)>,
        tool_called_event: Option<lattice_core::identity::EventId>,
    ) {
        let Some(capture) = self.event_capture.as_ref() else {
            if parse_memory_attribution_claim(arguments).is_some() {
                attach_feedback_status(
                    result,
                    json!({"status":"unavailable","error":"event capture is unavailable","retryable":true}),
                );
            }
            return;
        };
        let Some(parent) = tool_called_event else {
            if parse_memory_attribution_claim(arguments).is_some() {
                attach_feedback_status(
                    result,
                    json!({"status":"error","error":"the durable tool-call event was not recorded","retryable":true}),
                );
            }
            return;
        };
        let outcome = match result {
            Ok(value) => ToolOutcome::Success(value.clone()),
            Err((code, message)) => ToolOutcome::Error {
                code: *code,
                message: message.clone(),
            },
        };
        let tool_result = match capture.record_tool_result(tool_name, &outcome, parent) {
            Ok(event_id) => event_id,
            Err(error) => {
                tracing::warn!(tool = tool_name, %error, "failed to capture tool result event");
                return;
            }
        };
        let terminal_event = if !WorkflowOutcomeRecorder::should_record(tool_name) {
            let captured = if result_contains_recorded_memory_attribution(result) {
                capture
                    .record_workflow_outcome(
                        result.is_ok(),
                        tool_name,
                        &result_summary_for_attribution(result),
                        std::slice::from_ref(&tool_result),
                    )
                    .map(|event| vec![event])
            } else {
                capture.record_workflow_events(tool_name, &outcome, tool_result)
            };
            match captured {
                Ok(events) => events.last().cloned(),
                Err(error) => {
                    tracing::warn!(tool = tool_name, %error, "failed to capture workflow outcome events");
                    None
                }
            }
        } else {
            let mut metrics = self.session_metrics.lock().await;
            match self.workflow_outcome_recorder.record(
                capture,
                &mut metrics,
                tool_name,
                arguments,
                result,
                &tool_result,
            ) {
                Ok(event) => Some(event),
                Err(error) => {
                    tracing::warn!(tool = tool_name, %error, "failed to capture workflow outcome events");
                    None
                }
            }
        };
        if let Some(terminal_event) = terminal_event {
            if let Some(status) = self
                .resolve_explicit_memory_attribution(arguments, terminal_event)
                .await
            {
                attach_feedback_status(result, status);
            }
        } else if parse_memory_attribution_claim(arguments).is_some() {
            attach_feedback_status(
                result,
                json!({"status":"error","error":"a durable terminal workflow event was not recorded","retryable":true}),
            );
        }
    }

    // ── Tool Implementations ──────────────────────────────────────────

    async fn tool_query_context(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: query".to_string()))?;
        let render_choice = WorkflowRenderChoice::from_mode_str(args["mode"].as_str());
        let response_options = parse_workflow_response_options(args)?;
        if let Some(response) = self
            .workflow_repo_state_placeholder("get_context_capsule", query, response_options.render)
            .await
        {
            return Ok(response);
        }

        let mut engine = match self.query_engine_snapshot_for_workflow().await {
            Ok(engine) => engine,
            Err(error) => {
                return self.query_job_error_response(
                    "get_context_capsule",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let query_owned = query.to_string();
        let workspace_root = self.workspace_root.to_string_lossy().to_string();
        let exact_files = self.indexed_source_files();
        let deadline = request_control::current().map(|control| control.deadline());
        // Q2: opt-in to the principled retrieval_v1 ranker for the context tool,
        // adapted into the same capsule schema. Default OFF — the heuristic
        // engine remains authoritative until a fixture comparison justifies the
        // switch (docs/plans/2026-09-30-q2-r2-design.md). When ON, we need the
        // file manifest to resolve anchors; load it once, outside the job.
        let use_retrieval_v1 = retrieval_v1_for_context_enabled();
        let workspace_id = self.memory_workspace_id.clone();
        let bridge_file_index = if use_retrieval_v1 {
            Some(load_incremental_manifest(&self.graph_store).await)
        } else {
            None
        };
        // Q2 input parity: feed the principled ranker the SAME inputs the
        // heuristic/semantic path gets — the query embedding (semantic
        // candidates), the memory store (memory candidates), and the vector
        // index — so a Phase-2 fixture comparison measures ranking quality, not
        // a ranker running blind. Compute the embedding here (sync, outside the
        // blocking job); move an Arc<Mutex<MemoryStore>> clone and the vector
        // index into the job and lock the store inside, matching run_query_job's
        // Send + 'static bound.
        let bridge_embedding = if use_retrieval_v1 {
            self.embed_query_for_fallback(query)
        } else {
            None
        };
        let bridge_memory_store = use_retrieval_v1.then(|| Arc::clone(&self.memory_store));
        let bridge_vector_index = if use_retrieval_v1 {
            self.vector_index.clone()
        } else {
            None
        };
        let (mut bundle, seed, progress) = match self
            .run_query_job(move || {
                let (capsule, progress) = if let Some(file_index) = bridge_file_index {
                    // Principled path: retrieval_v1 → ContextCapsule adapter.
                    let memory_guard = bridge_memory_store.as_ref().map(|store| store.blocking_lock());
                    let resources = lattice_core::retrieval_v1::context_bridge::ContextBridgeResources {
                        workspace_id: &workspace_id,
                        graph: engine.graph(),
                        file_index: &file_index,
                        memory_store: memory_guard.as_deref(),
                        vector_index: bridge_vector_index.as_deref(),
                    };
                    let capsule = lattice_core::retrieval_v1::context_bridge::context_capsule_via_retrieval_v1(
                        &query_owned,
                        &resources,
                        bridge_embedding.as_deref(),
                        if matches!(render_choice, WorkflowRenderChoice::Focused) { 160 } else { 320 },
                    );
                    drop(memory_guard);
                    // The bridge runs to completion, so report all stages done
                    // and no deadline overrun.
                    let progress = QueryProgress {
                        completed_stages: Vec::new(),
                        deadline_reached: false,
                    };
                    (capsule, progress)
                } else {
                    engine.query_with_progress(
                        &query_owned,
                        None,
                        matches!(render_choice, WorkflowRenderChoice::Focused),
                        deadline,
                    )
                };
                let mut capsule = capsule;
                let exact =
                    lattice_core::intelligence::exact_matches_in_sources(
                        engine.graph(),
                        &query_owned,
                        &exact_files,
                        workspace_source_reader(std::path::Path::new(&workspace_root)),
                    );
                pin_exact_hits_in_capsule(&mut capsule, &exact);
                let request = workflow_v2::WorkflowRequest {
                    input: query_owned,
                    entry_files: Vec::new(),
                    entry_symbols: Vec::new(),
                    render_mode: format!("{:?}", render_choice).to_lowercase(),
                };
                let bundle = workflow_v2::context_capsule::build_bundle(
                    engine.graph(),
                    &workspace_root,
                    &request,
                    &capsule,
                    render_choice,
                );
                let seed = workflow_v2::build_expand_seed(&bundle);
                (bundle, seed, progress)
            })
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return self.query_job_error_response(
                    "get_context_capsule",
                    query,
                    response_options.render,
                    error,
                )
            }
        };

        let handle = self.store_context_handle("get_context_capsule", seed).await;
        self.enrich_workflow_bundle_relevance(
            "get_context_capsule",
            &handle.legacy_handle,
            None,
            &mut bundle,
        )
        .await;
        let git_intelligence = self.git_intelligence_snapshot();
        let health = self
            .health_fact_index_for_request(git_intelligence.as_ref())
            .await;
        enrich_context_bundle_with_git_intelligence(
            &mut bundle,
            git_intelligence.as_ref(),
            Some(&health),
        );
        let mut value = serde_json::to_value(&bundle)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        attach_context_handle(&mut value, &handle.legacy_handle, "get_context_capsule");
        attach_query_progress_metadata(&mut value, &progress);

        let metadata = WorkflowRunMetadata {
            delivery_mode: format!("{:?}", render_choice).to_lowercase(),
            wire_format: "standard".to_string(),
            single_anchor_used: false,
            _mode_reason: "context capsule defaults to bounded first-pass retrieval".to_string(),
            semantic_fallback_used: false,
            outcome_memory_reuse_count: 0,
        };

        self.finalize_workflow_value(
            "get_context_capsule",
            args,
            value,
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_prepare_change(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: query".to_string()))?;
        let requested_mode = parse_requested_bundle_mode(args);
        let response_options = parse_workflow_response_options(args)?;
        let entry_files = merge_unique_strings(
            merge_unique_strings(
                parse_string_array(args, "entry_files"),
                extract_workspace_file_references(query, &self.workspace_root),
            ),
            self.default_focus_files.clone(),
        );
        let entry_symbols = parse_string_array(args, "entry_symbols");
        if let Some(response) = self
            .workflow_repo_state_placeholder("prepare_change", query, response_options.render)
            .await
        {
            return Ok(response);
        }

        let engine = match self.query_engine_snapshot_for_workflow().await {
            Ok(engine) => engine,
            Err(error) => {
                return self.query_job_error_response(
                    "prepare_change",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        // A change request must be answered the same way every time it is
        // asked. The shared query history grows the budget per repeat, so each
        // request starts from an empty one.
        let engine = engine.snapshot_without_history();
        let query_owned = query.to_string();
        let mut query_engine = engine.clone();
        let (mut capsule, project_rules) = match self
            .run_query_job(move || {
                let project_rules = detect_project_rules(query_engine.graph());
                let capsule = query_engine.query(&query_owned, None, false);
                (capsule, project_rules)
            })
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return self.query_job_error_response(
                    "prepare_change",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let mut semantic_fallback_used = false;
        if !self.is_indexing()
            && should_try_prepare_change_semantic_fallback(&capsule, &entry_files, &entry_symbols)
        {
            if let Some(embedding) = self.embed_query_for_fallback(query) {
                let mut semantic_engine = engine.clone();
                let query_owned = query.to_string();
                let semantic_capsule = match self
                    .run_query_job(move || {
                        semantic_engine.query(&query_owned, Some(embedding.as_slice()), false)
                    })
                    .await
                {
                    Ok(capsule) => capsule,
                    Err(error) => {
                        return self.query_job_error_response(
                            "prepare_change",
                            query,
                            response_options.render,
                            error,
                        )
                    }
                };
                if prepare_change_capsule_quality(&semantic_capsule, &entry_files, &entry_symbols)
                    > prepare_change_capsule_quality(&capsule, &entry_files, &entry_symbols)
                {
                    capsule = semantic_capsule;
                    semantic_fallback_used = true;
                }
            }
        }

        capsule.memories = self
            .augment_memory_values_with_outcomes(
                query,
                &entry_files,
                &entry_symbols,
                self.load_relevant_memory_values(Some(query), &entry_files, &entry_symbols, 5)
                    .await?,
                5,
            )
            .await?;
        let outcome_memory_reuse_count = count_outcome_memory_reuse(&capsule.memories);
        // Docs are ranked by the docs ranker and returned in `docs`. Unless the
        // task is about the docs themselves, Markdown files leave the delivered
        // code lists (below). They stay in the capsule: a governing section's
        // links to the code it names are how a request reaches that code.
        let docs_targeted = task_targets_docs(query, &entry_files);
        let entry_files_for_bundle = entry_files.clone();
        let entry_symbols_for_bundle = entry_symbols.clone();
        let mut capsule_for_bundle = capsule.clone();
        let query_for_docs = query.to_string();
        let exact_root = self.workspace_root.clone();
        let exact_files = self.indexed_source_files();
        let exact_files_for_search = exact_files.clone();
        let git_intelligence = self.git_intelligence_snapshot();
        let published_health = self.published_health_facts();
        // Symbols nearest the request by embedding: a third ranking beside
        // symbol names and file text, for requests whose words differ from
        // the code's ("security monitoring feed" for `siem.py`).
        let semantic_hits: Vec<lattice_core::storage::VectorSearchResult> =
            if semantic_fusion_enabled() {
                match (self.embed_query_for_fallback(query), engine.vector_index()) {
                    (Some(embedding), Some(index)) => index
                        .search_in_scope(
                            &embedding,
                            SEMANTIC_FUSION_SYMBOLS,
                            lattice_core::storage::VectorScope::Symbol,
                        )
                        .unwrap_or_default(),
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            };
        let (
            bundle,
            delivery_mode,
            mode_reason,
            health_presentation,
            (docs_report, confidence, search_fallback),
        ) = match self
            .run_query_job(move || {
                // Built once per request rather than once per bundle mode: a
                // score walks every input weight and the index ranks the whole
                // file population.
                let health = health_fact_index(
                    engine.graph(),
                    git_intelligence.as_ref(),
                    published_health.as_ref(),
                    false,
                );
                // Rank the governing docs first: the code their top sections
                // name joins the code query's results, so a request reaches
                // the implementing file through its spec.
                let docs_report = get_docs_capsule(
                    engine.graph(),
                    &query_for_docs,
                    &entry_files_for_bundle,
                    &entry_symbols_for_bundle,
                    PREPARE_CHANGE_DOC_LIMIT,
                );
                add_doc_referenced_code(&mut capsule_for_bundle, &docs_report);
                // Files whose text uses the request's rare words, as grep
                // would find them; symbol-name matches alone miss code such as
                // a `readyz` endpoint or a `daily_quota_minutes` field.
                let text_hits = lattice_core::intelligence::rank_files_by_text(
                    engine.graph(),
                    &query_for_docs,
                    TEXT_RANKED_PIVOT_FILES + TEXT_RANKED_CONTEXT_FILES,
                );
                add_text_ranked_code(&mut capsule_for_bundle, &text_hits);
                let semantic_ranked = add_semantic_ranked_code(
                    &mut capsule_for_bundle,
                    engine.graph(),
                    &semantic_hits,
                );
                let mut compact_bundle = prepare_change(
                    engine.graph(),
                    &capsule_for_bundle,
                    &entry_files_for_bundle,
                    &entry_symbols_for_bundle,
                    &project_rules,
                    BundleMode::Compact,
                    Some(&health),
                );
                // The mode is chosen on the code the answer will deliver: Markdown
                // leaves the code lists below, so a compact answer whose strong files
                // were docs is not strong.
                if !docs_targeted {
                    remove_markdown_from_bundle(&mut compact_bundle);
                }
                let (delivery_mode, mode_reason) =
                    select_task_bundle_mode(requested_mode, &compact_bundle);
                let mut bundle = if matches!(delivery_mode, BundleMode::Full) {
                    prepare_change(
                        engine.graph(),
                        &capsule_for_bundle,
                        &entry_files_for_bundle,
                        &entry_symbols_for_bundle,
                        &project_rules,
                        BundleMode::Full,
                        Some(&health),
                    )
                } else {
                    compact_bundle
                };
                if !docs_targeted {
                    remove_markdown_from_bundle(&mut bundle);
                }
                let text_ranked: Vec<&str> =
                    text_hits.iter().map(|hit| hit.file.as_str()).collect();
                let name_ranked: Vec<String> = bundle
                    .primary_files
                    .iter()
                    .chain(&bundle.secondary_files)
                    .map(|file| file.file.clone())
                    .collect();
                let semantic_ranked: Vec<&str> =
                    semantic_ranked.iter().map(String::as_str).collect();
                fuse_bundle_with_rankings(&mut bundle, &[&text_ranked, &semantic_ranked]);
                put_change_targets_first(&mut bundle);
                // An exact symbol name or verbatim text in the request is the
                // answer grep would give; it leads, at grep's line.
                let exact = lattice_core::intelligence::exact_matches_in_sources(
                    engine.graph(),
                    &query_for_docs,
                    &exact_files,
                    workspace_source_reader(&exact_root),
                );
                pin_exact_hits(&mut bundle, &exact);
                fill_missing_evidence(&mut bundle, &text_hits);
                describe_final_answer(&mut bundle, engine.graph(), &project_rules);
                let mut confidence =
                    answer_confidence(&bundle, &name_ranked, &text_hits, &exact, &query_for_docs);
                // Not sure: run the search the agent would run next, here,
                // and return it with what was searched.
                let top_file = bundle
                    .symbols
                    .first()
                    .map(|symbol| symbol.file.clone())
                    .or_else(|| bundle.primary_files.first().map(|file| file.file.clone()));
                let search_fallback = search_fallback_needed(&confidence).then(|| {
                    let found = lattice_core::intelligence::grep_fallback(
                        &exact_files_for_search,
                        &query_for_docs,
                        workspace_source_reader(&exact_root),
                    );
                    confirm_with_search(&mut confidence, top_file.as_deref(), &found);
                    if let Some(object) = confidence.as_object_mut() {
                        object.insert("fallback".into(), json!(found.command));
                    }
                    search_fallback_value(&found)
                });
                // Scored inside the job: the index borrows the graph snapshot
                // this closure owns, and only the rendered section escapes.
                let health_presentation =
                    change_set_health_presentation(Some(&health), task_bundle_change_set(&bundle));
                (
                    bundle,
                    delivery_mode,
                    mode_reason,
                    health_presentation,
                    (docs_report, confidence, search_fallback),
                )
            })
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return self.query_job_error_response(
                    "prepare_change",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let metadata = WorkflowRunMetadata {
            delivery_mode: delivery_mode.as_str().to_string(),
            wire_format: "standard".to_string(),
            single_anchor_used: false,
            _mode_reason: mode_reason,
            semantic_fallback_used,
            outcome_memory_reuse_count,
        };
        let handle = self
            .store_context_handle("prepare_change", seed_from_task_bundle(&bundle))
            .await;
        let request = WorkflowRequest {
            input: query.to_string(),
            entry_files: entry_files.clone(),
            entry_symbols: entry_symbols.clone(),
            render_mode: metadata.delivery_mode.clone(),
        };
        let mut sink = VecEventSink::default();
        let mut workflow_bundle = workflow_v2::prepare_change::run(
            &self.workspace_root.to_string_lossy(),
            &request,
            &bundle,
            &capsule,
            &mut sink,
        );
        self.enrich_workflow_bundle_relevance(
            "prepare_change",
            &handle.legacy_handle,
            None,
            &mut workflow_bundle,
        )
        .await;
        attach_health_presentation(&mut workflow_bundle.structured_payload, health_presentation);
        let answer = workflow_v2::prepare_change::PrepareChangeAnswer {
            bundle: workflow_bundle,
            confidence,
            search_fallback,
            docs: docs_report
                .docs
                .iter()
                .map(workflow_v2::docs_capsule::doc_pivot)
                .collect(),
        };

        self.serialize_workflow_with_context_handle(
            "prepare_change",
            args,
            answer,
            &handle.legacy_handle,
            "prepare_change",
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_plan_edit(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: query".to_string()))?;
        let requested_mode = parse_requested_bundle_mode(args);
        let response_options = parse_workflow_response_options(args)?;
        let entry_files = merge_unique_strings(
            parse_string_array(args, "entry_files"),
            self.default_focus_files.clone(),
        );
        let entry_symbols = parse_string_array(args, "entry_symbols");
        if let Some(response) = self
            .workflow_repo_state_placeholder("plan_edit", query, response_options.render)
            .await
        {
            return Ok(response);
        }

        let engine = match self.query_engine_snapshot_for_workflow().await {
            Ok(engine) => engine,
            Err(error) => {
                return self.query_job_error_response(
                    "plan_edit",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let query_owned = query.to_string();
        let mut query_engine = engine.clone();
        let (mut capsule, project_rules) = match self
            .run_query_job(move || {
                let project_rules = detect_project_rules(query_engine.graph());
                let capsule = query_engine.query(&query_owned, None, false);
                (capsule, project_rules)
            })
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return self.query_job_error_response(
                    "plan_edit",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let mut semantic_fallback_used = false;
        if !self.is_indexing()
            && should_try_prepare_change_semantic_fallback(&capsule, &entry_files, &entry_symbols)
        {
            if let Some(embedding) = self.embed_query_for_fallback(query) {
                let mut semantic_engine = engine.clone();
                let query_owned = query.to_string();
                let semantic_capsule = match self
                    .run_query_job(move || {
                        semantic_engine.query(&query_owned, Some(embedding.as_slice()), false)
                    })
                    .await
                {
                    Ok(capsule) => capsule,
                    Err(error) => {
                        return self.query_job_error_response(
                            "plan_edit",
                            query,
                            response_options.render,
                            error,
                        )
                    }
                };
                if prepare_change_capsule_quality(&semantic_capsule, &entry_files, &entry_symbols)
                    > prepare_change_capsule_quality(&capsule, &entry_files, &entry_symbols)
                {
                    capsule = semantic_capsule;
                    semantic_fallback_used = true;
                }
            }
        }

        capsule.memories = self
            .augment_memory_values_with_outcomes(
                query,
                &entry_files,
                &entry_symbols,
                self.load_relevant_memory_values(Some(query), &entry_files, &entry_symbols, 5)
                    .await?,
                5,
            )
            .await?;
        let outcome_memory_reuse_count = count_outcome_memory_reuse(&capsule.memories);

        let entry_files_for_bundle = entry_files.clone();
        let entry_symbols_for_bundle = entry_symbols.clone();
        let capsule_for_bundle = capsule.clone();
        let git_intelligence = self.git_intelligence_snapshot();
        let published_health = self.published_health_facts();
        let (bundle, delivery_mode, mode_reason, health_presentation) = match self
            .run_query_job(move || {
                // See `tool_prepare_change`: one index per request.
                let health = health_fact_index(
                    engine.graph(),
                    git_intelligence.as_ref(),
                    published_health.as_ref(),
                    false,
                );
                let compact_bundle = plan_edit(
                    engine.graph(),
                    &capsule_for_bundle,
                    &entry_files_for_bundle,
                    &entry_symbols_for_bundle,
                    &project_rules,
                    BundleMode::Compact,
                    Some(&health),
                );
                let (delivery_mode, mode_reason) =
                    select_plan_edit_mode(requested_mode, &compact_bundle);
                let bundle = if matches!(delivery_mode, BundleMode::Full) {
                    plan_edit(
                        engine.graph(),
                        &capsule_for_bundle,
                        &entry_files_for_bundle,
                        &entry_symbols_for_bundle,
                        &project_rules,
                        BundleMode::Full,
                        Some(&health),
                    )
                } else {
                    compact_bundle
                };

                // `edit_files` is the literal change set this plan proposes,
                // which is exactly the scope spec H4.3 bounds health to.
                let health_presentation = change_set_health_presentation(
                    Some(&health),
                    bundle.edit_files.iter().map(|file| file.file.as_str()),
                );
                (bundle, delivery_mode, mode_reason, health_presentation)
            })
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return self.query_job_error_response(
                    "plan_edit",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let metadata = WorkflowRunMetadata {
            delivery_mode: delivery_mode.as_str().to_string(),
            wire_format: "standard".to_string(),
            single_anchor_used: false,
            _mode_reason: mode_reason,
            semantic_fallback_used,
            outcome_memory_reuse_count,
        };
        let handle = self
            .store_context_handle("plan_edit", seed_from_plan_edit_bundle(&bundle))
            .await;
        let request = WorkflowRequest {
            input: query.to_string(),
            entry_files: entry_files.clone(),
            entry_symbols: entry_symbols.clone(),
            render_mode: metadata.delivery_mode.clone(),
        };
        let mut sink = VecEventSink::default();
        let mut workflow_bundle = workflow_v2::plan_edit::run(
            &self.workspace_root.to_string_lossy(),
            &request,
            &bundle,
            &capsule,
            &mut sink,
        );
        self.enrich_workflow_bundle_relevance(
            "plan_edit",
            &handle.legacy_handle,
            None,
            &mut workflow_bundle,
        )
        .await;
        attach_health_presentation(&mut workflow_bundle.structured_payload, health_presentation);

        self.serialize_workflow_with_context_handle(
            "plan_edit",
            args,
            workflow_bundle,
            &handle.legacy_handle,
            "plan_edit",
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_trace_scenario(&self, args: &Value) -> Result<Value, (i32, String)> {
        let scenario = args["scenario"]
            .as_str()
            .or_else(|| args["query"].as_str())
            .ok_or((-32602, "Missing required parameter: scenario".to_string()))?;
        let requested_mode = parse_requested_bundle_mode(args);
        let response_options = parse_workflow_response_options(args)?;
        let entry_files = parse_string_array(args, "entry_files");
        let entry_symbols = parse_string_array(args, "entry_symbols");
        if let Some(response) = self
            .workflow_repo_state_placeholder("trace_scenario", scenario, response_options.render)
            .await
        {
            return Ok(response);
        }

        let (bundle, metadata) = {
            let engine = self.engine.lock().await;
            let project_rules = detect_project_rules(engine.graph());
            let compact_bundle = trace_scenario(
                engine.graph(),
                scenario,
                &entry_files,
                &entry_symbols,
                &project_rules,
                BundleMode::Compact,
            );
            let (delivery_mode, mode_reason) =
                select_trace_scenario_mode(requested_mode, &compact_bundle);
            let bundle = if matches!(delivery_mode, BundleMode::Full) {
                trace_scenario(
                    engine.graph(),
                    scenario,
                    &entry_files,
                    &entry_symbols,
                    &project_rules,
                    BundleMode::Full,
                )
            } else {
                compact_bundle
            };

            (
                bundle,
                WorkflowRunMetadata {
                    delivery_mode: delivery_mode.as_str().to_string(),
                    wire_format: "standard".to_string(),
                    single_anchor_used: false,
                    _mode_reason: mode_reason,
                    semantic_fallback_used: false,
                    outcome_memory_reuse_count: 0,
                },
            )
        };

        let handle = self
            .store_context_handle("trace_scenario", seed_from_trace_scenario_bundle(&bundle))
            .await;
        let request = WorkflowRequest {
            input: scenario.to_string(),
            entry_files: entry_files.clone(),
            entry_symbols: entry_symbols.clone(),
            render_mode: metadata.delivery_mode.clone(),
        };
        let mut sink = VecEventSink::default();
        let mut workflow_bundle = workflow_v2::trace_scenario::run(
            &self.workspace_root.to_string_lossy(),
            &request,
            &bundle,
            &[],
            &mut sink,
        );
        self.enrich_workflow_bundle_relevance(
            "trace_scenario",
            &handle.legacy_handle,
            None,
            &mut workflow_bundle,
        )
        .await;

        self.serialize_workflow_with_context_handle(
            "trace_scenario",
            args,
            workflow_bundle,
            &handle.legacy_handle,
            "trace_scenario",
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_find_relevant_tests(&self, args: &Value) -> Result<Value, (i32, String)> {
        let files = merge_unique_strings(
            parse_string_array(args, "files"),
            self.default_focus_files.clone(),
        );
        let symbols = parse_string_array(args, "symbols");
        let diff = args["diff"].as_str();
        let limit = (args["limit"].as_u64().unwrap_or(8) as usize).min(50);
        let render_choice = WorkflowRenderChoice::from_mode_str(args["mode"].as_str());
        let response_options = parse_workflow_response_options(args)?;
        if let Some(response) = self
            .workflow_repo_state_placeholder(
                "find_relevant_tests",
                diff.unwrap_or("relevant tests"),
                response_options.render,
            )
            .await
        {
            return Ok(response);
        }

        let mut bundle = {
            let engine = self.engine.lock().await;
            let project_rules = detect_project_rules(engine.graph());
            let report = find_relevant_tests(
                engine.graph(),
                &files,
                &symbols,
                diff,
                &project_rules,
                limit,
            );
            let request = workflow_v2::WorkflowRequest {
                input: diff.unwrap_or("relevant tests").to_string(),
                entry_files: files.clone(),
                entry_symbols: symbols.clone(),
                render_mode: format!("{:?}", render_choice).to_lowercase(),
            };
            workflow_v2::relevant_tests::build_bundle(
                &self.workspace_root.to_string_lossy(),
                &request,
                &report,
                render_choice,
            )
        };
        let handle = self
            .store_context_handle(
                "find_relevant_tests",
                workflow_v2::build_expand_seed(&bundle),
            )
            .await;
        self.enrich_workflow_bundle_relevance(
            "find_relevant_tests",
            &handle.legacy_handle,
            None,
            &mut bundle,
        )
        .await;

        self.serialize_workflow_with_context_handle(
            "find_relevant_tests",
            args,
            bundle,
            &handle.legacy_handle,
            "find_relevant_tests",
            &WorkflowRunMetadata {
                delivery_mode: format!("{:?}", render_choice).to_lowercase(),
                wire_format: "standard".to_string(),
                single_anchor_used: false,
                _mode_reason: "ranked tests default to compact verification guidance".to_string(),
                semantic_fallback_used: false,
                outcome_memory_reuse_count: 0,
            },
            &response_options,
        )
        .await
    }

    async fn tool_impact_from_diff(&self, args: &Value) -> Result<Value, (i32, String)> {
        let diff = args["diff"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: diff".to_string()))?;
        let files = merge_unique_strings(
            parse_string_array(args, "files"),
            self.default_focus_files.clone(),
        );
        let symbols = parse_string_array(args, "symbols");
        let render_choice = WorkflowRenderChoice::from_mode_str(args["mode"].as_str());
        let response_options = parse_workflow_response_options(args)?;
        let hops = (args["hops"].as_u64().unwrap_or(2) as usize).min(5);
        if let Some(response) = self
            .workflow_repo_state_placeholder("impact_from_diff", diff, response_options.render)
            .await
        {
            return Ok(response);
        }

        let git_intelligence = self.git_intelligence_snapshot();
        let published_health = self.published_health_facts();
        let (bundle, metadata) = {
            let engine = self.engine.lock().await;
            let project_rules = detect_project_rules(engine.graph());
            let health = health_fact_index(
                engine.graph(),
                git_intelligence.as_ref(),
                published_health.as_ref(),
                false,
            );
            let report = impact_from_diff(
                engine.graph(),
                diff,
                &files,
                &symbols,
                &project_rules,
                if matches!(
                    render_choice,
                    WorkflowRenderChoice::Full | WorkflowRenderChoice::Diagnostic
                ) {
                    BundleMode::Full
                } else {
                    BundleMode::Compact
                },
                hops,
                Some(&health),
            );
            let request = workflow_v2::WorkflowRequest {
                input: diff.to_string(),
                entry_files: files.clone(),
                entry_symbols: symbols.clone(),
                render_mode: format!("{:?}", render_choice).to_lowercase(),
            };
            let mut bundle = workflow_v2::impact_from_diff::build_bundle(
                engine.graph(),
                &self.workspace_root.to_string_lossy(),
                &request,
                &report,
                render_choice,
            );
            let changed_paths = report
                .changed_files
                .iter()
                .map(|changed| changed.file.as_str())
                .collect::<Vec<_>>();
            enrich_impact_bundle_with_git_intelligence(
                &mut bundle,
                git_intelligence.as_ref(),
                Some(&health),
                changed_paths,
            );

            (
                bundle,
                WorkflowRunMetadata {
                    delivery_mode: format!("{:?}", render_choice).to_lowercase(),
                    wire_format: "standard".to_string(),
                    single_anchor_used: false,
                    _mode_reason: "bounded diff impact traversal".to_string(),
                    semantic_fallback_used: false,
                    outcome_memory_reuse_count: 0,
                },
            )
        };
        let handle = self
            .store_context_handle("impact_from_diff", workflow_v2::build_expand_seed(&bundle))
            .await;
        let mut bundle = bundle;
        self.enrich_workflow_bundle_relevance(
            "impact_from_diff",
            &handle.legacy_handle,
            None,
            &mut bundle,
        )
        .await;

        self.serialize_workflow_with_context_handle(
            "impact_from_diff",
            args,
            bundle,
            &handle.legacy_handle,
            "impact_from_diff",
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_get_working_set_context(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"].as_str();
        let files = merge_unique_strings(
            parse_string_array(args, "files"),
            self.default_focus_files.clone(),
        );
        let symbols = parse_string_array(args, "symbols");
        let requested_mode = parse_requested_bundle_mode(args);
        let response_options = parse_workflow_response_options(args)?;
        let memory_limit = if matches!(requested_mode, RequestedBundleMode::Full) {
            8
        } else {
            5
        };
        if let Some(response) = self
            .workflow_repo_state_placeholder(
                "get_working_set_context",
                query.unwrap_or("working set"),
                response_options.render,
            )
            .await
        {
            return Ok(response);
        }
        let memory_query = build_memory_query(query, &files, &symbols);

        let memories = self
            .augment_memory_values_with_outcomes(
                query.unwrap_or(memory_query.as_deref().unwrap_or("working set")),
                &files,
                &symbols,
                self.load_relevant_memory_values(query, &files, &symbols, memory_limit)
                    .await?,
                memory_limit,
            )
            .await?;
        let outcome_memory_reuse_count = count_outcome_memory_reuse(&memories);
        let (report, metadata) = {
            let engine = self.engine.lock().await;
            let project_rules = detect_project_rules(engine.graph());
            let compact_report = get_working_set_context(
                engine.graph(),
                &files,
                &symbols,
                query,
                &memories,
                &project_rules,
                BundleMode::Compact,
            );
            let (delivery_mode, mode_reason) =
                select_working_set_mode(requested_mode, &compact_report);
            let report = if matches!(delivery_mode, BundleMode::Full) {
                get_working_set_context(
                    engine.graph(),
                    &files,
                    &symbols,
                    query,
                    &memories,
                    &project_rules,
                    BundleMode::Full,
                )
            } else {
                compact_report
            };

            (
                report,
                WorkflowRunMetadata {
                    delivery_mode: delivery_mode.as_str().to_string(),
                    wire_format: "standard".to_string(),
                    single_anchor_used: false,
                    _mode_reason: mode_reason,
                    semantic_fallback_used: false,
                    outcome_memory_reuse_count,
                },
            )
        };
        let handle = self
            .store_context_handle(
                "get_working_set_context",
                seed_from_working_set_context(&report),
            )
            .await;

        self.serialize_workflow_with_context_handle(
            "get_working_set_context",
            args,
            report,
            &handle.legacy_handle,
            "get_working_set_context",
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_summarize_subsystem(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: query".to_string()))?;
        let mut files = parse_string_array(args, "files");
        let mut symbols = parse_string_array(args, "symbols");
        let requested_mode = parse_requested_bundle_mode(args);
        let response_options = parse_workflow_response_options(args)?;
        let memory_limit = if matches!(requested_mode, RequestedBundleMode::Full) {
            6
        } else {
            4
        };
        if let Some(response) = self
            .workflow_repo_state_placeholder("summarize_subsystem", query, response_options.render)
            .await
        {
            return Ok(response);
        }
        let mut memories = self
            .augment_memory_values_with_outcomes(
                query,
                &files,
                &symbols,
                self.load_relevant_memory_values(Some(query), &files, &symbols, memory_limit)
                    .await?,
                memory_limit,
            )
            .await?;

        let engine = match self.query_engine_snapshot_for_workflow().await {
            Ok(engine) => engine,
            Err(error) => {
                return self.query_job_error_response(
                    "summarize_subsystem",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let compact_engine = engine.clone();
        let compact_query = query.to_string();
        let compact_files = files.clone();
        let compact_symbols = symbols.clone();
        let compact_memories = memories.clone();
        let mut compact_report = match self
            .run_query_job(move || {
                let project_rules = detect_project_rules(compact_engine.graph());
                summarize_subsystem(
                    compact_engine.graph(),
                    &compact_query,
                    &compact_files,
                    &compact_symbols,
                    &compact_memories,
                    &project_rules,
                    BundleMode::Compact,
                )
            })
            .await
        {
            Ok(report) => report,
            Err(error) => {
                return self.query_job_error_response(
                    "summarize_subsystem",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let mut semantic_fallback_used = false;

        if !self.is_indexing()
            && should_try_subsystem_semantic_fallback(&compact_report, &files, &symbols)
        {
            if let Some(embedding) = self.embed_query_for_fallback(query) {
                let mut semantic_engine = engine.clone();
                let semantic_query = query.to_string();
                let semantic_capsule = match self
                    .run_query_job(move || {
                        semantic_engine.query(&semantic_query, Some(embedding.as_slice()), false)
                    })
                    .await
                {
                    Ok(capsule) => capsule,
                    Err(error) => {
                        return self.query_job_error_response(
                            "summarize_subsystem",
                            query,
                            response_options.render,
                            error,
                        )
                    }
                };
                let candidate_files = merge_anchor_files_from_capsule(&files, &semantic_capsule);
                let candidate_symbols =
                    merge_anchor_symbols_from_capsule(&symbols, &semantic_capsule);

                if candidate_files != files || candidate_symbols != symbols {
                    let candidate_memories = self
                        .augment_memory_values_with_outcomes(
                            query,
                            &candidate_files,
                            &candidate_symbols,
                            self.load_relevant_memory_values(
                                Some(query),
                                &candidate_files,
                                &candidate_symbols,
                                memory_limit,
                            )
                            .await?,
                            memory_limit,
                        )
                        .await?;
                    let candidate_engine = engine.clone();
                    let candidate_query = query.to_string();
                    let candidate_files_for_report = candidate_files.clone();
                    let candidate_symbols_for_report = candidate_symbols.clone();
                    let candidate_memories_for_report = candidate_memories.clone();
                    let candidate_report = match self
                        .run_query_job(move || {
                            let project_rules = detect_project_rules(candidate_engine.graph());
                            summarize_subsystem(
                                candidate_engine.graph(),
                                &candidate_query,
                                &candidate_files_for_report,
                                &candidate_symbols_for_report,
                                &candidate_memories_for_report,
                                &project_rules,
                                BundleMode::Compact,
                            )
                        })
                        .await
                    {
                        Ok(report) => report,
                        Err(error) => {
                            return self.query_job_error_response(
                                "summarize_subsystem",
                                query,
                                response_options.render,
                                error,
                            )
                        }
                    };

                    if subsystem_summary_quality(&candidate_report)
                        > subsystem_summary_quality(&compact_report)
                    {
                        files = candidate_files;
                        symbols = candidate_symbols;
                        memories = candidate_memories;
                        compact_report = candidate_report;
                        semantic_fallback_used = true;
                    }
                }
            }
        }

        let outcome_memory_reuse_count = count_outcome_memory_reuse(&memories);
        let final_query = query.to_string();
        let final_files = files.clone();
        let final_symbols = symbols.clone();
        let final_memories = memories.clone();
        let (report, delivery_mode, mode_reason) = match self
            .run_query_job(move || {
                let project_rules = detect_project_rules(engine.graph());
                let (delivery_mode, mode_reason) =
                    select_subsystem_summary_mode(requested_mode, &compact_report);
                let report = if matches!(delivery_mode, BundleMode::Full) {
                    summarize_subsystem(
                        engine.graph(),
                        &final_query,
                        &final_files,
                        &final_symbols,
                        &final_memories,
                        &project_rules,
                        BundleMode::Full,
                    )
                } else {
                    compact_report
                };

                (report, delivery_mode, mode_reason)
            })
            .await
        {
            Ok(output) => output,
            Err(error) => {
                return self.query_job_error_response(
                    "summarize_subsystem",
                    query,
                    response_options.render,
                    error,
                )
            }
        };
        let metadata = WorkflowRunMetadata {
            delivery_mode: delivery_mode.as_str().to_string(),
            wire_format: "standard".to_string(),
            single_anchor_used: false,
            _mode_reason: mode_reason,
            semantic_fallback_used,
            outcome_memory_reuse_count,
        };
        let handle = self
            .store_context_handle("summarize_subsystem", seed_from_subsystem_summary(&report))
            .await;

        let mut value = serde_json::to_value(&report)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        attach_context_handle(&mut value, &handle.legacy_handle, "summarize_subsystem");
        self.finalize_workflow_value(
            "summarize_subsystem",
            args,
            value,
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_get_repo_playbook(&self, args: &Value) -> Result<Value, (i32, String)> {
        let requested_mode = parse_requested_bundle_mode(args);
        let response_options = parse_workflow_response_options(args)?;
        let memory_limit = if matches!(requested_mode, RequestedBundleMode::Full) {
            8
        } else {
            5
        };
        if let Some(response) = self
            .workflow_repo_state_placeholder(
                "get_repo_playbook",
                "repo playbook",
                response_options.render,
            )
            .await
        {
            return Ok(response);
        }
        let memories = self.load_durable_memory_values(memory_limit).await?;
        let outcome_memory_reuse_count = count_outcome_memory_reuse(&memories);
        let (report, metadata) = {
            let engine = self.engine.lock().await;
            let project_rules = detect_project_rules(engine.graph());
            let compact_report = get_repo_playbook(
                engine.graph(),
                &memories,
                &project_rules,
                BundleMode::Compact,
            );
            let (delivery_mode, mode_reason) =
                select_repo_playbook_mode(requested_mode, &compact_report);
            let report = if matches!(delivery_mode, BundleMode::Full) {
                get_repo_playbook(engine.graph(), &memories, &project_rules, BundleMode::Full)
            } else {
                compact_report
            };

            (
                report,
                WorkflowRunMetadata {
                    delivery_mode: delivery_mode.as_str().to_string(),
                    wire_format: "standard".to_string(),
                    single_anchor_used: false,
                    _mode_reason: mode_reason,
                    semantic_fallback_used: false,
                    outcome_memory_reuse_count,
                },
            )
        };
        let handle = self
            .store_context_handle("get_repo_playbook", seed_from_repo_playbook(&report))
            .await;

        let mut value = serde_json::to_value(&report)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        attach_context_handle(&mut value, &handle.legacy_handle, "get_repo_playbook");
        self.finalize_workflow_value(
            "get_repo_playbook",
            args,
            value,
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_get_docs_capsule(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: query".to_string()))?;
        let files = parse_string_array(args, "files");
        let symbols = parse_string_array(args, "symbols");
        let limit = (args["limit"].as_u64().unwrap_or(6) as usize).clamp(1, 20);
        let render_choice = WorkflowRenderChoice::from_mode_str(args["mode"].as_str());
        let response_options = parse_workflow_response_options(args)?;
        if let Some(response) = self
            .workflow_repo_state_placeholder("get_docs_capsule", query, response_options.render)
            .await
        {
            return Ok(response);
        }

        let mut bundle = {
            let engine = self.engine.lock().await;
            let report = get_docs_capsule(engine.graph(), query, &files, &symbols, limit);
            let request = workflow_v2::WorkflowRequest {
                input: query.to_string(),
                entry_files: files.clone(),
                entry_symbols: symbols.clone(),
                render_mode: format!("{:?}", render_choice).to_lowercase(),
            };
            workflow_v2::docs_capsule::build_bundle(
                &self.workspace_root.to_string_lossy(),
                &request,
                &report,
                render_choice,
            )
        };
        let handle = self
            .store_context_handle("get_docs_capsule", workflow_v2::build_expand_seed(&bundle))
            .await;
        self.enrich_workflow_bundle_relevance(
            "get_docs_capsule",
            &handle.legacy_handle,
            None,
            &mut bundle,
        )
        .await;

        self.serialize_workflow_with_context_handle(
            "get_docs_capsule",
            args,
            bundle,
            &handle.legacy_handle,
            "get_docs_capsule",
            &WorkflowRunMetadata {
                delivery_mode: format!("{:?}", render_choice).to_lowercase(),
                wire_format: "standard".to_string(),
                single_anchor_used: false,
                _mode_reason: "docs capsules prefer authoritative markdown pivots".to_string(),
                semantic_fallback_used: false,
                outcome_memory_reuse_count: 0,
            },
            &response_options,
        )
        .await
    }

    async fn tool_get_backlinks(&self, args: &Value) -> Result<Value, (i32, String)> {
        let target = args["target"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: target".to_string()))?;
        let kind = DocsTargetKind::from_str(args["kind"].as_str());
        let limit = (args["limit"].as_u64().unwrap_or(12) as usize).clamp(1, 50);

        let engine = self.engine.lock().await;
        let report = get_backlinks(engine.graph(), target, kind, limit).ok_or((
            -32602,
            format!("Unable to resolve backlinks target: {}", target),
        ))?;
        let value = serde_json::to_value(&report)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        Ok(wrap_tool_result(value))
    }

    async fn tool_get_outgoing_links(&self, args: &Value) -> Result<Value, (i32, String)> {
        let target = args["target"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: target".to_string()))?;
        let kind = DocsTargetKind::from_str(args["kind"].as_str());
        let limit = (args["limit"].as_u64().unwrap_or(12) as usize).clamp(1, 50);

        let engine = self.engine.lock().await;
        let report = get_outgoing_links(engine.graph(), target, kind, limit).ok_or((
            -32602,
            format!("Unable to resolve outgoing-links target: {}", target),
        ))?;
        let value = serde_json::to_value(&report)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        Ok(wrap_tool_result(value))
    }

    async fn tool_find_stale_docs(&self, args: &Value) -> Result<Value, (i32, String)> {
        let files = parse_string_array(args, "files");
        let symbols = parse_string_array(args, "symbols");
        let limit = (args["limit"].as_u64().unwrap_or(12) as usize).clamp(1, 50);

        let engine = self.engine.lock().await;
        let report = find_stale_docs(engine.graph(), &files, &symbols, limit);
        let value = serde_json::to_value(&report)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        Ok(wrap_tool_result(value))
    }

    async fn tool_diagnose_failure(&self, args: &Value) -> Result<Value, (i32, String)> {
        let input = args["input"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: input".to_string()))?;
        let kind = args["kind"].as_str();
        let requested_mode = parse_requested_bundle_mode(args);
        let response_options = parse_workflow_response_options(args)?;
        if let Some(response) = self
            .workflow_repo_state_placeholder("diagnose_failure", input, response_options.render)
            .await
        {
            return Ok(response);
        }

        let git_intelligence = self.git_intelligence_snapshot();
        let published_health = self.published_health_facts();
        let (mut report, metadata_mode_reason) = {
            let engine = self.engine.lock().await;
            let project_rules = detect_project_rules(engine.graph());
            // See `tool_prepare_change`: one index per request.
            let health = health_fact_index(
                engine.graph(),
                git_intelligence.as_ref(),
                published_health.as_ref(),
                false,
            );
            let compact_report = diagnose_failure(
                engine.graph(),
                input,
                kind,
                &project_rules,
                BundleMode::Compact,
                Some(&health),
            );
            let (delivery_mode, mode_reason) =
                select_failure_diagnosis_mode(requested_mode, &compact_report);
            let report = if matches!(delivery_mode, BundleMode::Full) {
                diagnose_failure(
                    engine.graph(),
                    input,
                    kind,
                    &project_rules,
                    BundleMode::Full,
                    Some(&health),
                )
            } else {
                compact_report
            };
            (report, (delivery_mode, mode_reason))
        };

        let memories = self
            .augment_memory_values_with_outcomes(
                input,
                &report.extracted_files,
                &report.extracted_symbols,
                self.load_relevant_memory_values(
                    Some(input),
                    &report.extracted_files,
                    &report.extracted_symbols,
                    4,
                )
                .await?,
                4,
            )
            .await?;
        let outcome_memory_reuse_count = count_outcome_memory_reuse(&memories);
        report.memory_highlights = report_memory_highlights(&memories, 1);
        report.overview =
            build_failure_overview_value(&report.overview, report.memory_highlights.first());
        let metadata = WorkflowRunMetadata {
            delivery_mode: metadata_mode_reason.0.as_str().to_string(),
            wire_format: "standard".to_string(),
            single_anchor_used: false,
            _mode_reason: metadata_mode_reason.1,
            semantic_fallback_used: false,
            outcome_memory_reuse_count,
        };
        let handle = self
            .store_context_handle("diagnose_failure", seed_from_failure_diagnosis(&report))
            .await;
        let request = WorkflowRequest {
            input: input.to_string(),
            entry_files: report.extracted_files.clone(),
            entry_symbols: report.extracted_symbols.clone(),
            render_mode: metadata.delivery_mode.clone(),
        };
        let mut sink = VecEventSink::default();
        let mut workflow_bundle = workflow_v2::diagnose_failure::run(
            &self.workspace_root.to_string_lossy(),
            &request,
            &report,
            &memories,
            &mut sink,
        );
        self.enrich_workflow_bundle_relevance(
            "diagnose_failure",
            &handle.legacy_handle,
            None,
            &mut workflow_bundle,
        )
        .await;

        self.serialize_workflow_with_context_handle(
            "diagnose_failure",
            args,
            workflow_bundle,
            &handle.legacy_handle,
            "diagnose_failure",
            &metadata,
            &response_options,
        )
        .await
    }

    async fn tool_record_workflow_outcome(&self, args: &Value) -> Result<Value, (i32, String)> {
        let task = args["task"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: task".to_string()))?;
        let status = args["status"].as_str().unwrap_or("success");
        let summary = args["summary"]
            .as_str()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty());
        let mut files = parse_string_array(args, "files");
        let mut symbols = parse_string_array(args, "symbols");
        let mut tests = parse_string_array(args, "tests");
        let context_handle = args["context_handle"].as_str();
        let dry_run = args["dry_run"].as_bool().unwrap_or(false);

        let inherited_query = if let Some(handle) = context_handle {
            let cached = {
                let mut cache = self.context_cache.lock().await;
                cache.get(handle).ok_or((
                    -32602,
                    format!("Unknown or expired context handle: {}", handle),
                ))?
            };
            files.extend(cached.seed.files);
            symbols.extend(cached.seed.symbols);
            tests.extend(cached.seed.tests);
            cached.seed.query
        } else {
            None
        };

        files.retain(|file| is_queryable_workflow_file(file));
        tests.retain(|file| !file.trim().is_empty());
        dedupe_string_values(&mut files);
        dedupe_string_values(&mut symbols);
        dedupe_string_values(&mut tests);

        let source_query =
            combined_workflow_source_query(task, summary, inherited_query.as_deref());
        let mut refresh_inputs = files.clone();
        if let Some(source_query) = source_query.as_ref() {
            refresh_inputs.push(source_query.clone());
        }
        let refresh_key = format!(
            "workflow_outcome::{}",
            stable_refresh_key(task, &refresh_inputs, &symbols)
        );
        let mut content =
            summarize_workflow_outcome_content(task, status, summary, &files, &symbols, &tests);
        let identifiers =
            workflow_outcome_identifiers(task, summary, source_query.as_deref(), &files);
        if !identifiers.is_empty() {
            content.push_str(&format!(" Identifiers: {}.", identifiers.join(", ")));
        }
        let workspace_id = self.memory_workspace_id.clone();
        let branch = current_git_branch(&self.workspace_root);
        let scope = if branch.is_some() {
            MemoryScope::Branch
        } else {
            MemoryScope::Repo
        };

        if dry_run {
            return Ok(wrap_tool_result(json!({
                "status": "dry_run",
                "would_store": true,
                "scope": scope.as_str(),
                "workspace_id": workspace_id,
                "branch": branch,
                "refresh_key": refresh_key,
                "content": content,
                "identifiers": identifiers,
                "files": files,
                "symbols": symbols,
                "tests": tests,
                "source_query": source_query
            })));
        }

        let store = self.memory_store.lock().await;
        let existing = store
            .find_by_refresh_key(&refresh_key, Some(&workspace_id), branch.as_deref())
            .map_err(|e| {
                (
                    -32603,
                    format!("Failed to find workflow outcome memory: {}", e),
                )
            })?;

        let value = if let Some(existing) = existing {
            let refreshed = store
                .refresh_memory(
                    &existing.id,
                    Some(&content),
                    Some(MemoryType::Pattern),
                    Some(scope.clone()),
                    Some(&symbols),
                    Some(&files),
                    Some(&workspace_id),
                    branch.as_deref(),
                    Some(&refresh_key),
                    source_query.as_deref(),
                    Some(if status == "success" { 0.96 } else { 0.72 }),
                )
                .map_err(|e| {
                    (
                        -32603,
                        format!("Failed to refresh workflow outcome memory: {}", e),
                    )
                })?;
            json!({
                "status": "refreshed",
                "id": refreshed.id,
                "scope": refreshed.scope.as_str(),
                "refresh_key": refresh_key,
                "files": files,
                "symbols": symbols,
                "tests": tests,
            })
        } else {
            let id = store
                .store(Memory {
                    id: String::new(),
                    session_id: self.session_id.clone(),
                    content,
                    memory_type: MemoryType::Pattern,
                    scope: scope.clone(),
                    confidence: if status == "success" { 0.96 } else { 0.72 },
                    linked_symbols: symbols.clone(),
                    linked_files: files.clone(),
                    workspace_id: Some(workspace_id.clone()),
                    branch: branch.clone(),
                    scope_organization_id: None,
                    refresh_key: Some(refresh_key.clone()),
                    source_query,
                    created_at: 0,
                    last_accessed: 0,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .map_err(|e| {
                    (
                        -32603,
                        format!("Failed to store workflow outcome memory: {}", e),
                    )
                })?;
            json!({
                "status": "stored",
                "id": id,
                "scope": scope.as_str(),
                "refresh_key": refresh_key,
                "files": files,
                "symbols": symbols,
                "tests": tests,
            })
        };
        drop(store);
        self.record_auto_memory_write(1).await;
        self.record_outcome_pattern_write(1).await;
        self.trigger_session_consolidation(task, status);

        Ok(wrap_tool_result(value))
    }

    fn trigger_session_consolidation(&self, task: &str, status: &str) {
        let Some(consolidator) = self.session_consolidator.as_ref().cloned() else {
            return;
        };
        let Some(capture) = self.event_capture.as_ref() else {
            tracing::warn!("session consolidation requires trusted event capture authority");
            return;
        };
        let workspace_id = self.memory_workspace_id.clone();
        let checkout_id = self.checkout_id.clone();
        let branch = capture.branch_name().to_string();
        let task_id = task.to_string();
        let outcome = match status {
            "failure" | "failed" => EpisodeOutcome::Failure,
            "abandoned" => EpisodeOutcome::Abandoned,
            _ => EpisodeOutcome::Success,
        };
        let runtime_work = self.runtime_work.begin();
        tokio::task::spawn_blocking(move || {
            let _runtime_work = runtime_work;
            let mut consolidator = match consolidator.lock() {
                Ok(guard) => guard,
                Err(_) => {
                    tracing::warn!("session consolidation lock was poisoned");
                    return;
                }
            };
            let authority = lattice_core::consolidation::EvolutionAuthority {
                repository_id: &workspace_id,
                checkout_id: &checkout_id,
                branch: &branch,
            };
            if let Err(error) = consolidator.on_task_complete(
                &authority,
                &lattice_core::events::TaskId {
                    value: task_id.clone(),
                },
                outcome,
            ) {
                tracing::warn!(task_id = task_id.as_str(), %error, "session consolidation failed");
            }
        });
    }

    #[allow(dead_code)]
    pub(crate) async fn auto_checkpoint_active_states(
        &self,
        reason: &str,
    ) -> Result<usize, (i32, String)> {
        let states = self.working_memory_states.lock().await.clone();
        let mut checkpointed = 0usize;
        for (task_id, state) in states {
            if self
                .checkpoint_working_memory_state(&task_id, &state, reason, false)
                .await?
                .is_some()
            {
                checkpointed += 1;
            }
        }
        Ok(checkpointed)
    }

    #[allow(dead_code)]
    pub(crate) async fn auto_flush_session_state(&self) {
        let _ = self.auto_checkpoint_active_states("shutdown").await;
        let task_ids: Vec<String> = self
            .working_memory_states
            .lock()
            .await
            .keys()
            .cloned()
            .collect();
        for task_id in task_ids {
            self.trigger_session_consolidation(&task_id, "success");
        }
    }

    async fn tool_expand_context(&self, args: &Value) -> Result<Value, (i32, String)> {
        let handle = args["handle"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: handle".to_string()))?;
        let focus = args["focus"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: focus".to_string()))?;
        let max_tokens = (args["max_tokens"].as_u64().unwrap_or(1200) as usize).clamp(200, 4000);

        let cached = {
            let mut cache = self.context_cache.lock().await;
            cache.peek(handle).ok_or((
                -32602,
                format!("Unknown or expired context handle: {}", handle),
            ))?
        };

        if self.validate_repo_epoch_for_graph_reads().await != ValidationOutcome::Fresh {
            return Err((
                -32001,
                format!(
                    "Context handle {} is stale because the workspace trust epoch changed; retry the parent workflow after refresh completes.",
                    handle
                ),
            ));
        }
        if cached.repo_epoch != self.current_repo_epoch().await {
            return Err((
                -32001,
                format!(
                    "Context handle {} was created for repo epoch {} and is stale for the current workspace state.",
                    handle, cached.repo_epoch
                ),
            ));
        }

        if let Some(key) = focus.strip_prefix("relevance:") {
            let detail = cached.relevance_detail.as_ref().ok_or((
                -32602,
                "This handle has no typed relevance snapshot; rerun the parent workflow."
                    .to_string(),
            ))?;
            if key.is_empty() || detail.key != key {
                return Err((
                    -32602,
                    format!("Unknown relevance focus {focus}; use the exact focus from the parent workflow."),
                ));
            }
            if detail.kind == "memory" {
                let reference = detail.memory_reference.as_ref().ok_or((
                    -32602,
                    "The cached memory relevance snapshot has no canonical memory reference; rerun the parent workflow."
                        .to_string(),
                ))?;
                let _ = self.load_context_memory_reference(reference).await?;
            } else if detail.kind != "pivot" {
                return Err((
                    -32602,
                    "The cached relevance snapshot kind is invalid; rerun the parent workflow."
                        .to_string(),
                ));
            }
            let value = json!({
                "focus": focus,
                "focus_type": "relevance",
                "relevance": {
                    "kind": detail.kind,
                    "key": detail.key,
                    "total_score": detail.total_score,
                    "ranking_signals": detail.ranking_signals,
                    "explanation": "This snapshot records the original retrieval ranking signals; it is not a current verification result."
                },
                "context_handle": handle,
                "context_origin": cached.origin,
            });
            if serde_json::to_vec(&value)
                .map(|bytes| bytes.len().div_ceil(4))
                .unwrap_or(usize::MAX)
                > max_tokens
            {
                return Err((
                    -32603,
                    format!("The complete relevance snapshot cannot fit the requested {max_tokens}-token budget; retry with a larger max_tokens value."),
                ));
            }
            self.context_cache.lock().await.renew(handle);
            return Ok(wrap_tool_result(value));
        }

        let mut seed = cached.seed.clone();
        let mut expansion_delivery = None;
        let expands_memory = if let Some(target) = focus.strip_prefix("memory:") {
            if let Ok(index) = target.parse::<usize>() {
                Some(index)
            } else {
                let matches = cached
                    .memory_references
                    .iter()
                    .enumerate()
                    .filter_map(|(index, reference)| {
                        let reference = reference.as_ref()?;
                        let encoded = format!("{}:{}", reference.authority, reference.memory_id);
                        (encoded == target).then_some(index)
                    })
                    .collect::<Vec<_>>();
                if matches.len() != 1 {
                    return Err((
                        -32602,
                        format!(
                            "Invalid or unavailable exact memory expansion focus: {focus}; use a memory target from the parent workflow."
                        ),
                    ));
                }
                matches.first().copied()
            }
        } else {
            None
        };
        if let Some(index) = expands_memory {
            let reference = cached
                .memory_references
                .get(index)
                .and_then(Option::as_ref)
                .ok_or((
                    -32602,
                    format!(
                        "Memory position {index} is unavailable for context handle {handle}; retry the parent workflow to obtain current memory references."
                    ),
                ))?;
            let (memory, digest) = self.load_context_memory_reference(reference).await?;
            seed.memories = vec![memory];
            expansion_delivery = Some((reference.clone(), digest));
        }

        let engine = self.engine.lock().await;
        let report = expand_context(
            engine.graph(),
            &seed,
            if expands_memory.is_some() {
                "memory:0"
            } else {
                focus
            },
            max_tokens,
        );
        drop(engine);

        let mut value = serde_json::to_value(&report)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        attach_context_handle(&mut value, handle, &cached.origin);
        if expands_memory.is_some() {
            if let Some(object) = value.as_object_mut() {
                object.insert("focus".into(), Value::String(focus.to_string()));
                object.insert(
                    "rationale".into(),
                    json!(["Resolved the exact cached memory reference against current authority and lifecycle state."]),
                );
            }
            self.fit_expanded_memory_delivery(&mut value, max_tokens)?;
            let (reference, digest) = expansion_delivery.expect("memory expansion binding");
            self.bind_expanded_memory_delivery(&mut value, &reference, digest)
                .await?;
        }
        self.context_cache.lock().await.renew(handle);
        Ok(wrap_tool_result(value))
    }

    async fn load_context_memory_reference(
        &self,
        reference: &super::context_cache::CachedMemoryReference,
    ) -> Result<(Value, [u8; 32]), (i32, String)> {
        let repository_authority = format!("repository:{}", self.memory_workspace_id);
        if reference.authority == repository_authority {
            let store = self.memory_store.lock().await;
            let memory = store
                .get_by_id_scoped_for_checkout(
                    &reference.memory_id,
                    &self.current_memory_scope_filter(),
                    &self.checkout_id,
                )
                .map_err(|error| (-32603, format!("Failed to resolve current memory: {error}")))?
                .filter(memory_is_delivery_eligible)
                .ok_or((
                    -32001,
                    format!(
                        "Memory {} is no longer available under the current repository, checkout, branch, and session authority; retry the parent workflow.",
                        reference.memory_id
                    ),
                ))?;
            let stale = store
                .with_connection(|connection| {
                    retention_stale_by_id(connection, [reference.memory_id.clone()])
                })
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to validate memory retention state: {error}"),
                    )
                })?
                .get(&reference.memory_id)
                .copied()
                .unwrap_or(true);
            if stale {
                return Err((
                    -32001,
                    format!(
                        "Memory {} is no longer available under the current retention policy; retry the parent workflow.",
                        reference.memory_id
                    ),
                ));
            }
            let fields = store
                .get_structured_fields(&reference.memory_id)
                .map_err(|error| (-32603, format!("Failed to load memory metadata: {error}")))?
                .ok_or((
                    -32001,
                    "Memory metadata is no longer available; retry the parent workflow."
                        .to_string(),
                ))?;
            let digest = MemoryStore::expansion_delivery_digest_for(
                &memory,
                &fields,
                &self.memory_workspace_id,
            )
            .map_err(|error| (-32603, format!("Failed to bind memory snapshot: {error}")))?;
            let mut value = serialize_memory_value(&store, &memory, true)?;
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "memory_id".into(),
                    json!({"workspace_id": self.memory_workspace_id, "ulid": reference.memory_id}),
                );
            }
            return Ok((value, digest));
        }

        let Some(runtime) = self.shared_memory.as_ref() else {
            return Err((
                -32001,
                "Organization memory is unavailable because no shared memory authority is configured."
                    .to_string(),
            ));
        };
        let expected = format!("organization:{}", runtime.organization_id);
        if reference.authority != expected {
            return Err((
                -32001,
                "The cached memory reference belongs to a different memory authority; retry the parent workflow."
                    .to_string(),
            ));
        }
        let store = runtime.store.lock().await;
        let memory = store
            .get_by_id(&reference.memory_id)
            .map_err(|error| (-32603, format!("Failed to resolve current shared memory: {error}")))?
            .filter(memory_is_delivery_eligible)
            .filter(|memory| {
                memory.scope == MemoryScope::Organization
                    && memory.scope_organization_id.as_deref()
                        == Some(runtime.organization_id.as_str())
            })
            .ok_or((
                -32001,
                format!(
                    "Memory {} is no longer available under the configured organization authority; retry the parent workflow.",
                    reference.memory_id
                ),
            ))?;
        let stale = store
            .with_connection(|connection| {
                retention_stale_by_id(connection, [reference.memory_id.clone()])
            })
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to validate shared memory retention state: {error}"),
                )
            })?
            .get(&reference.memory_id)
            .copied()
            .unwrap_or(true);
        if stale {
            return Err((
                -32001,
                format!(
                    "Memory {} is no longer available under the configured organization retention policy; retry the parent workflow.",
                    reference.memory_id
                ),
            ));
        }
        let fields = store
            .get_structured_fields(&reference.memory_id)
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to load shared memory metadata: {error}"),
                )
            })?
            .ok_or((
                -32001,
                "Shared memory metadata is no longer available; retry the parent workflow."
                    .to_string(),
            ))?;
        let digest_repository = memory.workspace_id.as_deref().ok_or((
            -32001,
            "Shared memory provenance is no longer available; retry the parent workflow."
                .to_string(),
        ))?;
        let digest =
            MemoryStore::expansion_delivery_digest_for(&memory, &fields, digest_repository)
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to bind shared memory snapshot: {error}"),
                    )
                })?;
        let mut value = serialize_memory_value(&store, &memory, true)?;
        let verification_status = value["verification_status"]
            .as_str()
            .unwrap_or("unverified")
            .to_string();
        annotate_shared_memory_value(
            &mut value,
            &format!("{}:{}", reference.authority, reference.memory_id),
            "organization",
            memory.workspace_id.as_deref() != Some(self.memory_workspace_id.as_str()),
            memory.workspace_id.as_deref(),
            None,
            &verification_status,
            "resolved from current organization memory",
        );
        Ok((value, digest))
    }

    async fn bind_expanded_memory_delivery(
        &self,
        value: &mut Value,
        reference: &super::context_cache::CachedMemoryReference,
        expected_digest: [u8; 32],
    ) -> Result<(), (i32, String)> {
        let entries = rendered_workflow_memory_entries(value);
        if entries.len() != 1 {
            return Err((
                -32603,
                "Memory expansion did not produce one exact current memory projection.".to_string(),
            ));
        }
        let projection = vec![entries[0].1.clone()];
        let receipt =
            memory_delivery_receipt_value(&reference.authority, &self.session_id, &projection);
        let binding = DeliveryBinding {
            delivery_id: receipt["delivery_id"].as_str().unwrap_or_default(),
            repository_id: &reference.authority,
            session_id: &self.session_id,
            payload_hash: receipt["payload_hash"].as_str().unwrap_or_default(),
        };
        let organization_id = reference.authority.strip_prefix("organization:");
        let result = if organization_id.is_some() {
            let runtime = self.shared_memory.as_ref().ok_or((
                -32001,
                "Organization memory authority is no longer configured; retry the parent workflow."
                    .to_string(),
            ))?;
            runtime
                .store
                .lock()
                .await
                .attempt_expansion_memory_delivery(
                    &binding,
                    &reference.memory_id,
                    expected_digest,
                    None,
                    None,
                    None,
                    &self.session_id,
                    organization_id,
                    current_unix_seconds(),
                )
        } else {
            self.memory_store
                .lock()
                .await
                .attempt_expansion_memory_delivery(
                    &binding,
                    &reference.memory_id,
                    expected_digest,
                    Some(&self.memory_workspace_id),
                    Some(&self.checkout_id),
                    current_git_branch(&self.workspace_root).as_deref(),
                    &self.session_id,
                    None,
                    current_unix_seconds(),
                )
        };
        result.map_err(|error| {
            (
                -32001,
                format!("Memory is no longer available for expansion delivery: {error}; retry the parent workflow."),
            )
        })?;
        value
            .as_object_mut()
            .expect("expanded context object")
            .insert("memory_deliveries".into(), Value::Array(vec![receipt]));
        Ok(())
    }

    fn fit_expanded_memory_delivery(
        &self,
        value: &Value,
        max_tokens: usize,
    ) -> Result<(), (i32, String)> {
        if self.workflow_memory_delivery_preview_fits(
            value,
            max_tokens,
            WorkflowRenderMode::Json,
            WorkflowWireFormat::Standard,
        ) {
            Ok(())
        } else {
            Err((
                -32603,
                format!(
                    "The current memory and its delivery receipt cannot fit the requested {max_tokens}-token expansion budget; retry with a larger max_tokens value."
                ),
            ))
        }
    }

    async fn store_context_handle(
        &self,
        origin: &str,
        seed: ExpandContextSeed,
    ) -> super::context_cache::HandleRecord {
        let repo_epoch = self.current_repo_epoch().await;
        let mut cache = self.context_cache.lock().await;
        cache.insert_with_memory_authority(
            origin,
            seed,
            &self.workspace_root.to_string_lossy(),
            &self.session_id,
            repo_epoch,
            &format!("repository:{}", self.memory_workspace_id),
        )
    }

    async fn store_relevance_context_handle(
        &self,
        detail: super::context_cache::CachedRelevanceDetail,
        seed: ExpandContextSeed,
    ) -> super::context_cache::HandleRecord {
        let repo_epoch = self.current_repo_epoch().await;
        self.context_cache.lock().await.insert_relevance_detail(
            "relevance_detail",
            seed,
            &self.workspace_root.to_string_lossy(),
            &self.session_id,
            repo_epoch,
            detail,
        )
    }

    async fn serialize_workflow_with_context_handle<T: serde::Serialize>(
        &self,
        tool_name: &str,
        arguments: &Value,
        report: T,
        handle: &str,
        origin: &str,
        metadata: &WorkflowRunMetadata,
        response_options: &WorkflowResponseOptions,
    ) -> Result<Value, (i32, String)> {
        let mut value = serde_json::to_value(&report)
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))?;
        attach_context_handle(&mut value, handle, origin);
        self.finalize_workflow_value(tool_name, arguments, value, metadata, response_options)
            .await
    }

    async fn finalize_workflow_value(
        &self,
        tool_name: &str,
        arguments: &Value,
        mut value: Value,
        metadata: &WorkflowRunMetadata,
        response_options: &WorkflowResponseOptions,
    ) -> Result<Value, (i32, String)> {
        attach_retrieval_completion_metadata(&mut value, request_control::current());
        if let Some(object) = value.as_object_mut() {
            let head = crate::repo_state::resolve_repo_state(&self.workspace_root);
            object.insert(
                "index".to_string(),
                index_freshness_value(
                    head.as_ref().and_then(|head| head.head_ref.as_deref()),
                    head.as_ref().and_then(|head| head.head_oid.as_deref()),
                    &self.index_health.freshness(INDEX_PENDING_FILES_SHOWN),
                ),
            );
        }
        if self.is_indexing() {
            let snapshot_id = self.current_repo_epoch().await;
            attach_indexing_freshness(&mut value, snapshot_id);
        }
        if let Some(retrieved_count) = workflow_memory_result_count(&value) {
            self.record_memory_retrieval(tool_name, arguments, retrieved_count)
                .await;
        }
        // Reload exact canonical snapshots before budget pruning. Candidate
        // prose and trust summaries cannot authorize final memory delivery.
        let had_memory_candidates = !rendered_workflow_memory_entries(&value).is_empty();
        let (
            complete_memory_contents,
            workflow_memory_snapshots,
            memory_load_failure,
            memory_missing,
        ) = self.load_complete_workflow_memories(&value).await;
        if had_memory_candidates {
            // A still-eligible lesson can change after ranking. Its old prose
            // summaries are not covered by the newly loaded snapshot digest.
            remove_memory_derived_workflow_summaries(&mut value);
        }
        let pruning_profile = self.session_pruning_profile().await;
        let mut metadata = metadata.clone();
        // Health is evidence *about* the answer, so it must not be what decides
        // how much of the answer is delivered. It is lifted out for the budget
        // decision and reinstated afterwards, then pruned to the budget that
        // was chosen and counted against the hard token cap like everything
        // else (`docs/architecture/2026-08-13-render-response-contract.md`,
        // § "Target contract -> Rendering": bounded summary behaviour and
        // budget metadata are preserved in every mode).
        let detached_health = detach_health_section(&mut value);
        let mut budget = select_workflow_budget(
            tool_name,
            &value,
            &metadata,
            response_options,
            pruning_profile,
        );
        reattach_health_section(&mut value, detached_health);
        apply_workflow_budget(
            tool_name,
            &mut value,
            budget,
            pruning_profile,
            &mut metadata,
        );
        attach_agent_retrieval_guidance(tool_name, &mut value);

        let effective_token_cap = response_options
            .max_tokens
            .unwrap_or_else(|| default_workflow_token_cap(budget));
        let (fitted_budget, mut truncated) = fit_workflow_value_to_cap(
            tool_name,
            &mut value,
            budget,
            effective_token_cap,
            pruning_profile,
            &mut metadata,
        );
        budget = fitted_budget;

        let mut wire_format = select_workflow_wire_format(
            response_options,
            pruning_profile,
            budget,
            approx_value_tokens(&value),
        );
        if approx_value_tokens(&value) > effective_token_cap {
            wire_format = WorkflowWireFormat::Dense;
        }

        if matches!(wire_format, WorkflowWireFormat::Dense) {
            let dense_preview = densify_workflow_value(value.clone());
            if approx_value_tokens(&dense_preview) <= effective_token_cap {
                value = dense_preview;
            }
        }

        if approx_value_tokens(&value) > effective_token_cap {
            trim_value_for_token_budget(&mut value, effective_token_cap);
            truncated = true;
        }
        synchronize_nested_workflow_memories(&mut value);

        if approx_value_tokens(&value) > effective_token_cap {
            trim_value_for_token_budget(&mut value, effective_token_cap);
            synchronize_nested_workflow_memories(&mut value);
            truncated = true;
        }

        metadata.wire_format = match wire_format {
            WorkflowWireFormat::Dense => "dense".to_string(),
            _ => "standard".to_string(),
        };
        attach_workflow_metadata(&mut value, &metadata);
        attach_workflow_budget_metadata(&mut value, budget, effective_token_cap, truncated);

        restore_complete_workflow_memories(&mut value, &complete_memory_contents);
        if memory_missing {
            remove_memory_derived_workflow_summaries(&mut value);
            if complete_memory_contents.is_empty() {
                remove_rendered_workflow_memory(&mut value);
                if let Some(object) = value.as_object_mut() {
                    object.insert("memory_delivery".into(), json!({
                        "status": "degraded",
                        "reason": "memory content withheld because the selected memories are no longer available under current authority or lifecycle constraints"
                    }));
                }
            }
        }
        if let Some(error) = memory_load_failure {
            remove_rendered_workflow_memory(&mut value);
            remove_memory_derived_workflow_summaries(&mut value);
            if let Some(object) = value.as_object_mut() {
                object.insert("memory_delivery".into(), json!({
                    "status": "degraded",
                    "reason": format!("memory content withheld because its canonical snapshot could not be loaded: {error}")
                }));
            }
        }

        if matches!(response_options.render, WorkflowRenderMode::Markdown) {
            prepare_markdown_memory_projection(&mut value);
        }
        if !rendered_workflow_memory_entries(&value).is_empty()
            && !self.workflow_memory_delivery_preview_fits(
                &value,
                effective_token_cap,
                response_options.render,
                wire_format,
            )
        {
            // Make room for the lesson. Keep the top ranked item if the lesson
            // still fits beside it; otherwise the lesson wins, as before.
            let listed_before = ranked_list_totals(&value);
            trim_final_workflow_projection(&mut value, true);
            if !self.workflow_memory_delivery_preview_fits(
                &value,
                effective_token_cap,
                response_options.render,
                wire_format,
            ) {
                trim_final_workflow_projection(&mut value, false);
            }
            record_omitted_items(&mut value, listed_before);
            set_workflow_truncated(&mut value);
            refresh_workflow_approx_tokens(&mut value, response_options.render, wire_format);
        }
        self.bind_rendered_workflow_memory_delivery(
            &mut value,
            effective_token_cap,
            response_options.render,
            wire_format,
            &workflow_memory_snapshots,
        )
        .await;
        refresh_workflow_approx_tokens(&mut value, response_options.render, wire_format);

        fit_rendered_workflow_projection(
            &mut value,
            effective_token_cap,
            response_options.render,
            wire_format,
        );

        if rendered_workflow_text_tokens(&value, response_options.render, wire_format)
            > effective_token_cap
        {
            return Err((
                -32603,
                format!(
                    "The workflow response cannot fit the requested {effective_token_cap}-token budget while preserving its context handle and delivery proof; retry with a larger max_tokens value."
                ),
            ));
        }

        if matches!(wire_format, WorkflowWireFormat::Dense) {
            value = densify_workflow_value(value);
        }

        Ok(wrap_workflow_tool_result(value, response_options.render))
    }

    /// Persist the receipt binding for the memory entries that survived final
    /// workflow pruning. If persistence fails, remove those entries before the
    /// lexical workflow response is serialized.
    async fn bind_rendered_workflow_memory_delivery(
        &self,
        value: &mut Value,
        effective_token_cap: usize,
        render: WorkflowRenderMode,
        wire_format: WorkflowWireFormat,
        snapshots: &HashMap<String, (super::context_cache::CachedMemoryReference, [u8; 32])>,
    ) {
        let (groups, organization_authority) = self.workflow_memory_delivery_groups(value);
        if groups.is_empty() {
            return;
        }
        let projected_receipts = groups
            .iter()
            .map(|(authority, (_, projection))| {
                memory_delivery_receipt_value(authority, &self.session_id, projection)
            })
            .collect::<Vec<_>>();
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "memory_deliveries".into(),
                Value::Array(projected_receipts.clone()),
            );
        }
        if rendered_workflow_text_tokens(value, render, wire_format) > effective_token_cap {
            remove_rendered_workflow_memory(value);
            remove_memory_derived_workflow_summaries(value);
            if let Some(object) = value.as_object_mut() {
                object.remove("memory_deliveries");
                object.insert(
                    "memory_expansion_available".into(),
                    Value::String(
                        "A relevant memory exceeded the response budget; use `recall` with the task and file anchor to inspect it."
                            .to_string(),
                    ),
                );
                object.insert("truncated".into(), Value::Bool(true));
            }
            return;
        }

        let mut receipts = Vec::new();
        let mut failure = None;
        for (authority, (ids, projection)) in groups {
            let receipt = memory_delivery_receipt_value(&authority, &self.session_id, &projection);
            let binding = DeliveryBinding {
                delivery_id: receipt["delivery_id"].as_str().unwrap_or_default(),
                repository_id: &authority,
                session_id: &self.session_id,
                payload_hash: receipt["payload_hash"].as_str().unwrap_or_default(),
            };
            let targets = ids
                .iter()
                .filter_map(|id| {
                    snapshots
                        .values()
                        .find(|(reference, _)| {
                            reference.authority == authority && reference.memory_id == *id
                        })
                        .map(|(_, digest)| (id.clone(), *digest))
                })
                .collect::<Vec<_>>();
            if targets.len() != ids.len() {
                failure = Some("a complete canonical memory snapshot was unavailable".to_string());
                break;
            }
            let result = if organization_authority.as_deref() == Some(authority.as_str()) {
                match self.shared_memory.as_ref() {
                    Some(runtime) => {
                        let store = runtime.store.lock().await;
                        store
                            .attempt_expansion_memories_delivery(
                                &binding,
                                &targets,
                                None,
                                None,
                                None,
                                &self.session_id,
                                Some(&runtime.organization_id),
                                current_unix_seconds(),
                            )
                            .map(|_| receipt.clone())
                            .map_err(|error| error.to_string())
                    }
                    None => Err("organization memory store is unavailable".to_string()),
                }
            } else {
                let store = self.memory_store.lock().await;
                store
                    .attempt_expansion_memories_delivery(
                        &binding,
                        &targets,
                        Some(&self.memory_workspace_id),
                        Some(&self.checkout_id),
                        current_git_branch(&self.workspace_root).as_deref(),
                        &self.session_id,
                        None,
                        current_unix_seconds(),
                    )
                    .map(|_| receipt)
                    .map_err(|error| error.to_string())
            };
            match result {
                Ok(receipt) => receipts.push(receipt),
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if let Some(error) = failure {
            remove_rendered_workflow_memory(value);
            remove_memory_derived_workflow_summaries(value);
            if let Some(object) = value.as_object_mut() {
                object.remove("memory_deliveries");
                object.remove("memory_expansion_available");
                object.insert("memory_delivery".into(), json!({
                    "status": "degraded",
                    "reason": format!("memory content withheld because its receipt could not be persisted: {error}")
                }));
            }
        } else {
            if let Some(object) = value.as_object_mut() {
                object.insert("memory_deliveries".into(), Value::Array(receipts));
            }
        }
    }

    fn workflow_memory_delivery_groups(
        &self,
        value: &Value,
    ) -> (BTreeMap<String, (Vec<String>, Vec<Value>)>, Option<String>) {
        let repository_authority = format!("repository:{}", self.memory_workspace_id);
        let repository_prefix = format!("{repository_authority}:");
        let organization_authority = self
            .shared_memory
            .as_ref()
            .map(|runtime| format!("organization:{}", runtime.organization_id));
        let mut groups: BTreeMap<String, (Vec<String>, Vec<Value>)> = BTreeMap::new();
        for (external_id, projection) in rendered_workflow_memory_entries(value) {
            let (authority, local_id) =
                if let Some(local) = external_id.strip_prefix(&repository_prefix) {
                    (repository_authority.clone(), local.to_string())
                } else if let Some(authority) = organization_authority.as_ref() {
                    let prefix = format!("{authority}:");
                    match external_id.strip_prefix(&prefix) {
                        Some(local) => (authority.clone(), local.to_string()),
                        None => (repository_authority.clone(), external_id),
                    }
                } else {
                    (repository_authority.clone(), external_id)
                };
            let group = groups.entry(authority).or_default();
            if !group.0.contains(&local_id) {
                group.0.push(local_id);
            }
            if !group.1.contains(&projection) {
                group.1.push(projection);
            }
        }
        (groups, organization_authority)
    }

    async fn load_complete_workflow_memories(
        &self,
        value: &Value,
    ) -> (
        HashMap<String, Value>,
        HashMap<String, (super::context_cache::CachedMemoryReference, [u8; 32])>,
        Option<String>,
        bool,
    ) {
        let repository_authority = format!("repository:{}", self.memory_workspace_id);
        let organization_authority = self
            .shared_memory
            .as_ref()
            .map(|runtime| format!("organization:{}", runtime.organization_id));
        let mut contents = HashMap::new();
        let mut snapshots = HashMap::new();
        let mut failure = None;
        let mut missing = false;
        for (external_id, _) in rendered_workflow_memory_entries(value) {
            if snapshots.contains_key(&external_id) {
                continue;
            }
            let reference = if let Some(local) =
                external_id.strip_prefix(&format!("{repository_authority}:"))
            {
                super::context_cache::CachedMemoryReference {
                    authority: repository_authority.clone(),
                    memory_id: local.to_string(),
                }
            } else if let Some(authority) = organization_authority.as_ref() {
                if let Some(local) = external_id.strip_prefix(&format!("{authority}:")) {
                    super::context_cache::CachedMemoryReference {
                        authority: authority.clone(),
                        memory_id: local.to_string(),
                    }
                } else if external_id.starts_with("repository:")
                    || external_id.starts_with("organization:")
                {
                    missing = true;
                    continue;
                } else {
                    super::context_cache::CachedMemoryReference {
                        authority: repository_authority.clone(),
                        memory_id: external_id.clone(),
                    }
                }
            } else if external_id.starts_with("repository:")
                || external_id.starts_with("organization:")
            {
                missing = true;
                continue;
            } else {
                super::context_cache::CachedMemoryReference {
                    authority: repository_authority.clone(),
                    memory_id: external_id.clone(),
                }
            };
            let (memory, digest) = match self.load_context_memory_reference(&reference).await {
                Ok(snapshot) => snapshot,
                Err((-32001, _)) => {
                    missing = true;
                    continue;
                }
                Err((_, error)) => {
                    failure = Some(error);
                    continue;
                }
            };
            let Some(content) = memory.get("content").and_then(Value::as_str) else {
                missing = true;
                continue;
            };
            if content.trim().is_empty() {
                missing = true;
                continue;
            }
            contents.insert(external_id.clone(), memory);
            snapshots.insert(external_id, (reference, digest));
        }
        (contents, snapshots, failure, missing)
    }

    fn workflow_memory_delivery_preview_fits(
        &self,
        value: &Value,
        effective_token_cap: usize,
        render: WorkflowRenderMode,
        wire_format: WorkflowWireFormat,
    ) -> bool {
        let (groups, _) = self.workflow_memory_delivery_groups(value);
        let mut preview = value.clone();
        if let Some(object) = preview.as_object_mut() {
            object.insert(
                "memory_deliveries".into(),
                Value::Array(
                    groups
                        .iter()
                        .map(|(authority, (_, projection))| {
                            memory_delivery_receipt_value(authority, &self.session_id, projection)
                        })
                        .collect(),
                ),
            );
        }
        rendered_workflow_text_tokens(&preview, render, wire_format) <= effective_token_cap
    }

    async fn session_pruning_profile(&self) -> SessionPruningProfile {
        let metrics = self.session_metrics.lock().await;
        derive_session_pruning_profile(&metrics.snapshot())
    }

    async fn load_relevant_memory_values(
        &self,
        query: Option<&str>,
        files: &[String],
        symbols: &[String],
        limit: usize,
    ) -> Result<Vec<Value>, (i32, String)> {
        let memory_query = build_memory_query(query, files, symbols);
        if let Some(runtime) = &self.shared_memory {
            let authority = runtime
                .query_authority(
                    &self.memory_workspace_id,
                    &self.workspace_root.to_string_lossy(),
                    current_git_branch(&self.workspace_root),
                    &self.session_id,
                )
                .map_err(|error| (-32602, error))?;
            let repository_store = self.memory_store.lock().await;
            let shared_store = runtime.store.lock().await;
            let router = MemoryStoreRouter::new(&repository_store, Some(&shared_store), authority)
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to initialize memory router: {error}"),
                    )
                })?;
            let recalled = router
                .recall(memory_query.as_deref(), limit.max(1))
                .map_err(|error| (-32603, format!("Failed to recall scoped memories: {error}")))?;
            let mut values = Vec::with_capacity(recalled.len());
            for result in recalled {
                let store = match result.source_tier {
                    MemoryRecallTier::Repository => &*repository_store,
                    MemoryRecallTier::Organization => &*shared_store,
                };
                let mut value = serialize_memory_value(store, &result.memory, true)?;
                if let Some(object) = value.as_object_mut() {
                    object.insert("memory_id".into(), json!(result.memory_id.encoded()));
                    object.insert(
                        "source_tier".into(),
                        json!(match result.source_tier {
                            MemoryRecallTier::Repository => "repository",
                            MemoryRecallTier::Organization => "organization",
                        }),
                    );
                }
                values.push(value);
            }
            return Ok(values);
        }
        let store = self.memory_store.lock().await;
        let branch = current_git_branch(&self.workspace_root);
        let scope_filter = self.current_memory_scope_filter();
        let memories = store
            .recall_candidates(
                memory_query.as_deref(),
                limit.max(1),
                &scope_filter,
                Some(&self.checkout_id),
                RecallOptions::default(),
            )
            .map_err(|e| (-32603, format!("Failed to recall scoped memories: {e}")))?;
        let mut values = serialize_memory_values(&store, &memories, true)?;

        sort_memory_values_for_recall(&mut values, branch.as_deref());
        dedupe_memory_values(&mut values);
        Ok(values)
    }

    async fn load_durable_memory_values(&self, limit: usize) -> Result<Vec<Value>, (i32, String)> {
        let branch = current_git_branch(&self.workspace_root);
        let mut values = self
            .load_relevant_memory_values(None, &[], &[], limit.max(1).saturating_mul(8))
            .await?;
        values.retain(|value| value.get("scope").and_then(Value::as_str) != Some("session"));
        sort_memory_values_for_recall(&mut values, branch.as_deref());
        dedupe_memory_values(&mut values);
        values.truncate(limit.max(1));
        Ok(values)
    }

    async fn augment_memory_values_with_outcomes(
        &self,
        query: &str,
        files: &[String],
        symbols: &[String],
        mut values: Vec<Value>,
        limit: usize,
    ) -> Result<Vec<Value>, (i32, String)> {
        let outcomes = self
            .load_outcome_memory_values(query, files, symbols)
            .await?;
        let branch = current_git_branch(&self.workspace_root);
        values.splice(0..0, outcomes);
        sort_memory_values_for_recall(&mut values, branch.as_deref());
        dedupe_memory_values(&mut values);
        values.truncate(limit.max(1));
        Ok(values)
    }

    async fn load_outcome_memory_values(
        &self,
        query: &str,
        files: &[String],
        symbols: &[String],
    ) -> Result<Vec<Value>, (i32, String)> {
        let workspace_id = self.memory_workspace_id.clone();
        let branch = current_git_branch(&self.workspace_root);
        let refresh_key = format!(
            "workflow_outcome::{}",
            stable_refresh_key(query, files, symbols)
        );

        let store = self.memory_store.lock().await;
        let mut values = Vec::new();

        if let Some(memory) = store
            .find_by_refresh_key(&refresh_key, Some(&workspace_id), branch.as_deref())
            .map_err(|e| {
                (
                    -32603,
                    format!("Failed to load workflow outcome memory: {}", e),
                )
            })?
            .filter(memory_is_delivery_eligible)
        {
            values.push(serialize_memory_value(&store, &memory, true)?);
        }

        if branch.is_some() {
            if let Some(memory) = store
                .find_by_refresh_key(&refresh_key, Some(&workspace_id), None)
                .map_err(|e| (-32603, format!("Failed to load repo outcome memory: {}", e)))?
                .filter(memory_is_delivery_eligible)
            {
                values.push(serialize_memory_value(&store, &memory, true)?);
            }
        }

        if values.len() < 2 {
            if let Some(keyword) = build_memory_query(Some(query), files, symbols) {
                let scope_filter = self.current_memory_scope_filter();
                let mut searched = store
                    .recall_candidates(
                        Some(&keyword),
                        2,
                        &scope_filter,
                        None,
                        RecallOptions::default(),
                    )
                    .map_err(|e| {
                        (
                            -32603,
                            format!("Failed to search scoped outcome memories: {}", e),
                        )
                    })?;
                searched.retain(|memory| {
                    memory.session_id != self.session_id
                        && memory.workspace_id.as_deref() == Some(workspace_id.as_str())
                        && memory
                            .refresh_key
                            .as_deref()
                            .map(|key| key.starts_with("workflow_outcome::"))
                            .unwrap_or(false)
                });
                values.extend(serialize_memory_values(&store, &searched, true)?);
            }
        }

        let states = store
            .with_connection(|conn| {
                lattice_core::memory::retrieval::retention_stale_by_id(
                    conn,
                    values.iter().filter_map(|value| {
                        value.get("id").and_then(Value::as_str).map(str::to_owned)
                    }),
                )
            })
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to inspect outcome retention: {error}"),
                )
            })?;
        values.retain(|value| {
            value
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| states.get(id) == Some(&false))
        });
        sort_memory_values_for_recall(&mut values, branch.as_deref());
        dedupe_memory_values(&mut values);
        values.truncate(2);
        Ok(values)
    }

    async fn record_auto_memory_write(&self, count: usize) {
        let mut metrics = self.session_metrics.lock().await;
        metrics.record_auto_memory_write(count);
    }

    async fn record_outcome_pattern_write(&self, count: usize) {
        let mut metrics = self.session_metrics.lock().await;
        metrics.record_outcome_pattern_write(count);
    }

    async fn record_tool_metrics(&self, tool_name: &str, value: &Value) {
        let (payload_bytes, approx_tokens, context_handle, context_origin, metadata) =
            extract_wrapped_tool_metrics(value);
        let mut metrics = self.session_metrics.lock().await;
        metrics.record_tool_call(
            tool_name,
            payload_bytes,
            approx_tokens,
            context_handle.as_deref(),
            context_origin.as_deref(),
            metadata,
        );
    }

    async fn record_adoption_tool_call(
        &self,
        tool_name: &str,
        arguments: &Value,
        result: Option<&Value>,
        elapsed: Duration,
    ) {
        let default_client = self
            .client_name
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| "mcp".to_string());
        let source = source_from_arguments(arguments, &default_client, "mcp");
        let latency_ms = elapsed.as_millis().min(u128::from(u64::MAX)) as u64;
        let suggested_files = result
            .map(|value| suggested_files_from_tool_result(tool_name, value))
            .unwrap_or_default();
        let cited_files = result
            .map(health_cited_files_from_tool_result)
            .unwrap_or_default();
        if let Err(error) = self.adoption_metrics.record(ToolCallRecord {
            session_id: self.session_id.clone(),
            client: source.client.clone(),
            channel: source.channel.clone(),
            tool: tool_name.to_string(),
            latency_ms,
            suggested_files,
        }) {
            tracing::warn!(%error, tool = tool_name, "failed to record adoption metrics");
        }
        // Spec H4.5: whether injected health evidence was followed. Recorded
        // through the same ledger and the same edit-follow-through join the
        // other rows use, so there is one attribution pipeline and not two.
        if !cited_files.is_empty() {
            if let Err(error) = self
                .adoption_metrics
                .record_health_evidence(HealthEvidenceRecord {
                    session_id: self.session_id.clone(),
                    client: source.client,
                    channel: source.channel,
                    tool: tool_name.to_string(),
                    cited_files,
                })
            {
                tracing::warn!(%error, tool = tool_name, "failed to record health evidence metrics");
            }
        }
    }

    async fn record_memory_retrieval(
        &self,
        tool_name: &str,
        arguments: &Value,
        retrieved_count: usize,
    ) {
        let default_client = self
            .client_name
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| "mcp".to_string());
        let source = source_from_arguments(arguments, &default_client, "mcp");
        let sequence = self
            .memory_retrieval_sequence
            .fetch_add(1, Ordering::Relaxed);
        let retrieval_id = format!("{}-{tool_name}-{sequence}", self.session_id);
        if let Err(error) = self
            .adoption_metrics
            .record_memory_retrieval(MemoryRetrievalRecord {
                session_id: self.session_id.clone(),
                client: source.client,
                channel: source.channel,
                retrieval_id,
                retrieved_count: retrieved_count as u64,
            })
        {
            tracing::warn!(%error, tool = tool_name, "failed to record memory retrieval metrics");
        }
    }

    async fn tool_get_symbol(&self, args: &Value) -> Result<Value, (i32, String)> {
        let name = args["name"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: name".to_string()))?;
        let file = args["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;
        let detail = args["detail"].as_str().unwrap_or("summary");

        let engine = self.engine.lock().await;

        let node = engine
            .graph()
            .all_nodes()
            .into_iter()
            .find(|n| n.name == name && n.file == file);

        match node {
            Some(n) => {
                let dependents = engine.graph().get_dependents(&n.id);
                let dependencies = engine.graph().get_dependencies(&n.id);

                let mut result = json!({
                    "symbol": n.name,
                    "kind": n.kind.short_code(),
                    "file": n.file,
                    "line": n.line,
                    "signature": n.signature,
                    "dependents": dependents.len(),
                    "dependencies": dependencies.len()
                });

                if detail == "full" {
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert("source".to_string(), json!(n.body));
                        obj.insert("end_line".to_string(), json!(n.end_line));
                        obj.insert("is_exported".to_string(), json!(n.is_exported));
                        obj.insert(
                            "dep_list".to_string(),
                            json!(dependents
                                .iter()
                                .map(|(dep, edge)| json!({
                                    "s": dep.name, "f": dep.file, "e": edge.short_code()
                                }))
                                .collect::<Vec<_>>()),
                        );
                        obj.insert(
                            "deps_list".to_string(),
                            json!(dependencies
                                .iter()
                                .map(|(dep, edge)| json!({
                                    "s": dep.name, "f": dep.file, "e": edge.short_code()
                                }))
                                .collect::<Vec<_>>()),
                        );
                    }
                }

                Ok(wrap_tool_result(result))
            }
            None => Ok(wrap_tool_result(json!({
                "error": format!("Symbol '{}' not found in '{}'", name, file)
            }))),
        }
    }

    async fn tool_get_dependents(&self, args: &Value) -> Result<Value, (i32, String)> {
        let name = args["name"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: name".to_string()))?;
        let file = args["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;

        let engine = self.engine.lock().await;

        let node = engine
            .graph()
            .all_nodes()
            .into_iter()
            .find(|n| n.name == name && n.file == file);

        match node {
            Some(n) => {
                let dependents = engine.graph().get_dependents_with_confidence(&n.id);
                let name_only_count = dependents
                    .iter()
                    .filter(|(_, _, confidence)| {
                        *confidence == lattice_core::graph::EdgeConfidence::NameOnly
                    })
                    .count();
                let dep_values: Vec<Value> = dependents
                    .iter()
                    .map(|(dep, edge, confidence)| {
                        json!({
                            "s": dep.name,
                            "k": dep.kind.short_code(),
                            "f": dep.file,
                            "l": dep.line,
                            "e": edge.short_code(),
                            // Confidence that this edge points at the real
                            // target: "resolved" (structural/import/same-file or
                            // unique name) vs "name_only" (cross-file match on an
                            // ambiguous name — may be the wrong same-named symbol).
                            "c": confidence.as_str()
                        })
                    })
                    .collect();

                Ok(wrap_tool_result(json!({
                    "symbol": name,
                    "file": file,
                    "dependents": dep_values,
                    "count": dep_values.len(),
                    "name_only_count": name_only_count
                })))
            }
            None => Ok(wrap_tool_result(json!({
                "error": format!("Symbol '{}' not found in '{}'", name, file)
            }))),
        }
    }

    async fn tool_get_dependencies(&self, args: &Value) -> Result<Value, (i32, String)> {
        let name = args["name"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: name".to_string()))?;
        let file = args["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;

        let engine = self.engine.lock().await;

        let node = engine
            .graph()
            .all_nodes()
            .into_iter()
            .find(|n| n.name == name && n.file == file);

        match node {
            Some(n) => {
                let dependencies = engine.graph().get_dependencies(&n.id);
                let dep_values: Vec<Value> = dependencies
                    .iter()
                    .map(|(dep, edge)| {
                        json!({
                            "s": dep.name,
                            "k": dep.kind.short_code(),
                            "f": dep.file,
                            "l": dep.line,
                            "e": edge.short_code()
                        })
                    })
                    .collect();

                Ok(wrap_tool_result(json!({
                    "symbol": name,
                    "file": file,
                    "dependencies": dep_values,
                    "count": dep_values.len()
                })))
            }
            None => Ok(wrap_tool_result(json!({
                "error": format!("Symbol '{}' not found in '{}'", name, file)
            }))),
        }
    }

    async fn tool_blast_radius(&self, args: &Value) -> Result<Value, (i32, String)> {
        let name = args["name"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: name".to_string()))?;
        let file = args["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;
        let hops = (args["hops"].as_u64().unwrap_or(3) as usize).min(10);

        let engine = self.engine.lock().await;

        let node = engine
            .graph()
            .all_nodes()
            .into_iter()
            .find(|n| n.name == name && n.file == file);

        match node {
            Some(n) => {
                let affected = engine.graph().get_transitive_dependents(&n.id, hops);
                let affected_files: HashSet<&str> =
                    affected.iter().map(|a| a.file.as_str()).collect();

                let affected_values: Vec<Value> = affected
                    .iter()
                    .map(|a| {
                        json!({
                            "s": a.name,
                            "k": a.kind.short_code(),
                            "f": a.file,
                            "l": a.line
                        })
                    })
                    .collect();

                Ok(wrap_tool_result(json!({
                    "symbol": name,
                    "file": file,
                    "hops": hops,
                    "affected": affected_values,
                    "files": affected_files.into_iter().collect::<Vec<_>>(),
                    "count": affected_values.len()
                })))
            }
            None => Ok(wrap_tool_result(json!({
                "error": format!("Symbol '{}' not found in '{}'", name, file)
            }))),
        }
    }

    async fn tool_search_symbols(&self, args: &Value) -> Result<Value, (i32, String)> {
        let pattern = args["pattern"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: pattern".to_string()))?;
        let limit = (args["limit"].as_u64().unwrap_or(20) as usize).min(200);
        let detail = args["detail"].as_str().unwrap_or("summary");

        let engine = self.engine.lock().await;
        let pattern_lower = pattern.to_lowercase();
        let pattern_terms = normalized_search_terms(pattern);

        let mut matches = engine
            .graph()
            .all_nodes()
            .into_iter()
            .filter_map(|node| {
                search_node_match(&pattern_lower, &pattern_terms, &node.name, &node.file)
                    .map(|(score, reason)| (node, score, reason))
            })
            .collect::<Vec<_>>();
        matches.sort_by(|(left, left_score, _), (right, right_score, _)| {
            right_score
                .cmp(left_score)
                .then_with(|| left.file.cmp(&right.file))
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.line.cmp(&right.line))
        });

        // Exact hits lead, as grep would answer them: the definition of a
        // named symbol, or the line holding verbatim text.
        let exact_files = self.indexed_source_files();
        let exact = lattice_core::intelligence::exact_matches_in_sources(
            engine.graph(),
            pattern,
            &exact_files,
            workspace_source_reader(&self.workspace_root),
        );
        let mut results: Vec<Value> = exact
            .iter()
            .map(|hit| {
                json!({
                    "symbol": hit.symbol,
                    "file": hit.file,
                    "line": hit.line,
                    "kind": hit.symbol_kind,
                    "match_reason": match hit.kind {
                        lattice_core::intelligence::ExactKind::Name => "exact_name",
                        lattice_core::intelligence::ExactKind::Text => "exact_text",
                        lattice_core::intelligence::ExactKind::Route => "exact_route",
                        lattice_core::intelligence::ExactKind::Path => "exact_path",
                    },
                })
            })
            .collect();
        let exact_locations: std::collections::HashSet<(String, usize)> = exact
            .iter()
            .map(|hit| (hit.file.clone(), hit.line))
            .collect();
        matches.retain(|(node, _, _)| !exact_locations.contains(&(node.file.clone(), node.line)));
        let remaining = limit.saturating_sub(results.len());
        results.extend(
            matches
                .into_iter()
                .take(remaining)
                .map(|(n, _, match_reason)| {
                    let mut obj = json!({
                        "symbol": n.name,
                        "file": n.file,
                        "line": n.line,
                        "kind": n.kind.short_code(),
                        "match_reason": match_reason,
                    });
                    if detail == "full" {
                        if let Some(m) = obj.as_object_mut() {
                            m.insert("exported".to_string(), json!(n.is_exported));
                            m.insert("signature".to_string(), json!(n.signature));
                        }
                    }
                    obj
                }),
        );
        results.truncate(limit);

        Ok(wrap_tool_result(json!({
            "pattern": pattern,
            "results": results,
            "count": results.len()
        })))
    }

    async fn tool_get_file_context(&self, args: &Value) -> Result<Value, (i32, String)> {
        let file = args["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;

        let engine = self.engine.lock().await;

        // Direct graph lookup: all symbols in the file
        let file_nodes = engine.file_symbols(file);
        let symbols: Vec<Value> = file_nodes
            .iter()
            .map(|n| {
                let dep_count = engine.graph().get_dependents(&n.id).len();
                json!({
                    "symbol": n.name,
                    "kind": n.kind.short_code(),
                    "line": n.line,
                    "exported": n.is_exported,
                    "dependents": dep_count
                })
            })
            .collect();

        Ok(wrap_tool_result(json!({
            "file": file,
            "symbols": symbols,
            "count": symbols.len()
        })))
    }

    async fn tool_search_memory(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: query".to_string()))?;
        let focus_files = args
            .get("focus_files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        let memory_query = build_memory_query(Some(query), &focus_files, &[]);
        let limit = (args["limit"].as_u64().unwrap_or(10) as usize).min(100);
        if limit == 0 {
            return Ok(wrap_tool_result(json!({
                "query": query,
                "memories": [],
                "count": 0,
                "memory_deliveries": [],
                "diagnostics": bounded_recall_diagnostics(query, &[]),
            })));
        }

        if self.shared_memory.is_some() {
            return self.tool_search_memory_merged(query, limit, args).await;
        }

        let authority = MemoryQueryAuthority::new(
            self.memory_workspace_id.clone(),
            self.checkout_id.clone(),
            current_git_branch(&self.workspace_root),
            self.session_id.clone(),
            None,
        )
        .map_err(|error| (-32602, error.to_string()))?;
        let include_retention_stale = args
            .get("include_retention_stale")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let store = self.memory_store.lock().await;
        let recalled = {
            let router = MemoryStoreRouter::new(&store, None, authority).map_err(|error| {
                (
                    -32603,
                    format!("Failed to initialize memory router: {error}"),
                )
            })?;
            router
                .recall_with_options(
                    memory_query.as_deref(),
                    limit,
                    RecallOptions {
                        include_retention_stale,
                    },
                )
                .map_err(|error| (-32603, format!("Failed to recall scoped memory: {error}")))?
        };

        let mut values = Vec::with_capacity(recalled.len());
        let mut delivery_entries = Vec::with_capacity(recalled.len());
        let mut delivered_memories = Vec::with_capacity(recalled.len());
        let exact_terms = memory_v2::get_task_memory::structured_query_terms(query, None);
        for result in recalled {
            if !memory_matches_exact_terms(&store, &result.memory, &exact_terms)? {
                continue;
            }
            let mut value = serialize_memory_value(&store, &result.memory, true)?;
            annotate_shared_memory_value(
                &mut value,
                &result.memory_id.encoded(),
                "repository",
                false,
                result.origin_repository_id.as_deref(),
                result.origin_checkout_id.as_deref(),
                result.effective_verification_status.as_str(),
                &result.trust_reason,
            );
            if let Some(object) = value.as_object_mut() {
                object.insert("assertion_key".to_string(), json!(result.assertion_key));
                object.insert(
                    "origin_verification_status".to_string(),
                    json!(result.origin_verification_status.as_str()),
                );
                object.insert("retention_stale".to_string(), json!(result.retention_stale));
            }
            delivered_memories.push(result.memory.clone());
            delivery_entries.push((
                result.memory.id.clone(),
                json!({"id": result.memory_id.encoded(), "content": result.memory.content}),
            ));
            values.push(value);
        }
        annotate_memory_freshness_values(&mut values, &delivered_memories, &self.workspace_root);

        let mut memory_deliveries = Vec::new();
        if !delivery_entries.is_empty() {
            let authority = format!("repository:{}", self.memory_workspace_id);
            let payload_hash = format!(
                "sha256:{:x}",
                Sha256::digest(
                    serde_json::to_vec(
                        &delivery_entries
                            .iter()
                            .map(|(_, value)| value)
                            .collect::<Vec<_>>()
                    )
                    .unwrap_or_default()
                )
            );
            let delivery_id = format!(
                "mdel_{:x}",
                Sha256::digest(
                    format!("{}\0{}\0{}", self.session_id, authority, payload_hash).as_bytes()
                )
            );
            let ids = delivery_entries
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>();
            store
                .attempt_memory_delivery(
                    &DeliveryBinding {
                        delivery_id: &delivery_id,
                        repository_id: &authority,
                        session_id: &self.session_id,
                        payload_hash: &payload_hash,
                    },
                    &ids,
                    current_unix_seconds(),
                )
                .map_err(|error| (-32603, format!("Failed to record memory delivery: {error}")))?;
            memory_deliveries.push(json!({
                "authority": authority,
                "delivery_id": delivery_id,
                "payload_hash": payload_hash,
                "ack_required": true,
            }));
        }
        let diagnostics = bounded_recall_diagnostics(query, &values);
        let retrieved_count = values.len();
        drop(store);
        if self.memory_attribution.is_none() {
            self.record_memory_retrieval("search_memory", args, retrieved_count)
                .await;
        }
        Ok(wrap_tool_result(json!({
            "query": query,
            "memories": values,
            "count": retrieved_count,
            "memory_deliveries": memory_deliveries,
            "diagnostics": diagnostics,
        })))
    }

    async fn tool_search_memory_merged(
        &self,
        query: &str,
        limit: usize,
        args: &Value,
    ) -> Result<Value, (i32, String)> {
        let focus_files = args
            .get("focus_files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        let memory_query = build_memory_query(Some(query), &focus_files, &[]);
        let runtime = self.shared_memory.as_ref().expect("checked above");
        let authority = runtime
            .query_authority(
                &self.memory_workspace_id,
                &self.workspace_root.to_string_lossy(),
                current_git_branch(&self.workspace_root),
                &self.session_id,
            )
            .map_err(|error| (-32602, error))?;
        let repository_store = self.memory_store.lock().await;
        let shared_store = runtime.store.lock().await;
        let (values, memory_deliveries) = {
            let router = MemoryStoreRouter::new(&repository_store, Some(&shared_store), authority)
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to initialize shared memory router: {error}"),
                    )
                })?;
            let include_retention_stale = args
                .get("include_retention_stale")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let recalled = router
                .recall_with_options(
                    memory_query.as_deref(),
                    limit,
                    RecallOptions {
                        include_retention_stale,
                    },
                )
                .map_err(|error| (-32603, format!("Failed to recall scoped memory: {error}")))?;
            let mut values = Vec::with_capacity(recalled.len());
            let mut repository_delivery = Vec::new();
            let mut organization_delivery = Vec::new();
            for result in recalled {
                let store = match result.source_tier {
                    MemoryRecallTier::Repository => &*repository_store,
                    MemoryRecallTier::Organization => &*shared_store,
                };
                let exact_terms = memory_v2::get_task_memory::structured_query_terms(query, None);
                if !memory_matches_exact_terms(store, &result.memory, &exact_terms)? {
                    continue;
                }
                let mut value = serialize_memory_value(store, &result.memory, true)?;
                annotate_shared_memory_value(
                    &mut value,
                    &result.memory_id.encoded(),
                    match result.source_tier {
                        MemoryRecallTier::Repository => "repository",
                        MemoryRecallTier::Organization => "organization",
                    },
                    result.cross_repo,
                    result.origin_repository_id.as_deref(),
                    result.origin_checkout_id.as_deref(),
                    result.effective_verification_status.as_str(),
                    &result.trust_reason,
                );
                if matches!(result.source_tier, MemoryRecallTier::Repository) {
                    annotate_memory_freshness_values(
                        std::slice::from_mut(&mut value),
                        std::slice::from_ref(&result.memory),
                        &self.workspace_root,
                    );
                }
                if let Some(object) = value.as_object_mut() {
                    object.insert("assertion_key".to_string(), json!(result.assertion_key));
                    object.insert(
                        "origin_verification_status".to_string(),
                        json!(result.origin_verification_status.as_str()),
                    );
                    object.insert("retention_stale".to_string(), json!(result.retention_stale));
                }
                let projection =
                    json!({"id": result.memory_id.encoded(), "content": result.memory.content});
                match result.source_tier {
                    MemoryRecallTier::Repository => {
                        repository_delivery.push((result.memory.id.clone(), projection))
                    }
                    MemoryRecallTier::Organization => {
                        organization_delivery.push((result.memory.id.clone(), projection))
                    }
                }
                values.push(value);
            }
            let mut deliveries = Vec::new();
            for (authority, store, entries) in [
                (
                    format!("repository:{}", self.memory_workspace_id),
                    &*repository_store,
                    repository_delivery,
                ),
                (
                    format!("organization:{}", runtime.organization_id),
                    &*shared_store,
                    organization_delivery,
                ),
            ] {
                if entries.is_empty() {
                    continue;
                }
                let payload_hash = format!(
                    "sha256:{:x}",
                    Sha256::digest(
                        serde_json::to_vec(
                            &entries.iter().map(|(_, value)| value).collect::<Vec<_>>()
                        )
                        .unwrap_or_default()
                    )
                );
                let delivery_id = format!(
                    "mdel_{:x}",
                    Sha256::digest(
                        format!("{}\0{}\0{}", self.session_id, authority, payload_hash).as_bytes()
                    )
                );
                let ids = entries.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
                let binding = DeliveryBinding {
                    delivery_id: &delivery_id,
                    repository_id: &authority,
                    session_id: &self.session_id,
                    payload_hash: &payload_hash,
                };
                store
                    .attempt_memory_delivery(&binding, &ids, current_unix_seconds())
                    .map_err(|error| {
                        (-32603, format!("Failed to record memory delivery: {error}"))
                    })?;
                deliveries.push(json!({"authority": authority, "delivery_id": delivery_id, "payload_hash": payload_hash, "ack_required": true}));
            }
            (values, deliveries)
        };
        let retrieved_count = values.len();
        drop(shared_store);
        drop(repository_store);
        if self.memory_attribution.is_none() {
            self.record_memory_retrieval("search_memory", args, retrieved_count)
                .await;
        }
        Ok(wrap_tool_result(json!({
            "query": query,
            "memories": values,
            "count": values.len(),
            "memory_deliveries": memory_deliveries,
            "diagnostics": {
                "repository_id": self.memory_workspace_id,
                "organization_id": runtime.organization_id,
                "search_tiers": ["repository", "organization"],
                "partial": false
            }
        })))
    }

    async fn tool_list_stale_memories(&self, args: &Value) -> Result<Value, (i32, String)> {
        let query = args["query"].as_str();
        let limit = (args["limit"].as_u64().unwrap_or(50) as usize).min(200);

        let store = self.memory_store.lock().await;
        let scope_filter = self.current_memory_scope_filter();
        let memories = store
            .list_stale_scoped(query, limit, &scope_filter)
            .map_err(|e| (-32603, format!("Failed to list stale memories: {}", e)))?;
        let retention = store
            .with_connection(|connection| {
                retention_stale_by_id(connection, memories.iter().map(|memory| memory.id.clone()))
            })
            .map_err(|e| (-32603, format!("Failed to inspect memory retention: {e}")))?;
        let mut entries = serialize_memory_values(&store, &memories, true)?;
        for entry in &mut entries {
            if let Some(object) = entry.as_object_mut() {
                let stale = object
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| retention.get(id))
                    .copied()
                    .unwrap_or(false);
                object.insert("retention_stale".into(), json!(stale));
            }
        }
        let mut memory_deliveries = Vec::new();
        if !entries.is_empty() {
            let authority = format!("repository:{}", self.memory_workspace_id);
            let projection = entries
                .iter()
                .filter_map(|entry| {
                    Some(json!({
                        "id": entry.get("id")?.as_str()?, "content": entry.get("content")?.as_str()?
                    }))
                })
                .collect::<Vec<_>>();
            let payload_hash = format!(
                "sha256:{:x}",
                Sha256::digest(serde_json::to_vec(&projection).unwrap_or_default())
            );
            let delivery_id = format!(
                "mdel_{:x}",
                Sha256::digest(
                    format!("{}\0{}\0{}", self.session_id, authority, payload_hash).as_bytes()
                )
            );
            let ids = memories
                .iter()
                .map(|memory| memory.id.clone())
                .collect::<Vec<_>>();
            let binding = DeliveryBinding {
                delivery_id: &delivery_id,
                repository_id: &authority,
                session_id: &self.session_id,
                payload_hash: &payload_hash,
            };
            store
                .attempt_memory_delivery(&binding, &ids, current_unix_seconds())
                .map_err(|e| {
                    (
                        -32603,
                        format!("Failed to record stale-memory delivery: {e}"),
                    )
                })?;
            memory_deliveries.push(json!({"authority":authority,"delivery_id":delivery_id,"payload_hash":payload_hash,"ack_required":true}));
        }

        Ok(wrap_tool_result(json!({
            "count": entries.len(),
            "query": query,
            "memories": entries,
            "memory_deliveries": memory_deliveries
        })))
    }

    async fn tool_submit_lsp_edges(&self, args: &Value) -> Result<Value, (i32, String)> {
        let edges = args["edges"].as_array().ok_or((
            -32602,
            "Missing required parameter: edges (array)".to_string(),
        ))?;

        let mut added = 0usize;
        let mut skipped = 0usize;
        let mut skip_reasons: Vec<Value> = Vec::new();

        if self.workspace_manager.is_some() {
            let new_graph = {
                let mut engine = self.engine.lock().await;
                for edge in edges {
                    apply_lsp_edge_to_graph(
                        engine.graph_mut(),
                        edge,
                        &mut added,
                        &mut skipped,
                        &mut skip_reasons,
                    );
                }
                std::sync::Arc::new(engine.graph().clone())
            };

            let graph_store = self.graph_store.lock().await;
            let _ = graph_store.save_graph(&new_graph);
        } else {
            let new_graph = {
                let mut indexer = self.indexer.lock().await;
                for edge in edges {
                    apply_lsp_edge_to_graph(
                        indexer.graph_mut(),
                        edge,
                        &mut added,
                        &mut skipped,
                        &mut skip_reasons,
                    );
                }
                indexer.graph_arc()
            };

            {
                let graph_store = self.graph_store.lock().await;
                let _ = graph_store.save_graph(&new_graph);
            }

            let mut engine = self.engine.lock().await;
            engine.update_graph_arc(new_graph);
        }

        Ok(wrap_tool_result(json!({
            "added": added,
            "skipped": skipped,
            "skip_reasons": skip_reasons
        })))
    }

    async fn tool_workspace_setup(&self, args: &Value) -> Result<Value, (i32, String)> {
        let format = args["format"].as_str().unwrap_or("markdown");

        let engine = self.engine.lock().await;
        let all_nodes = engine.graph().all_nodes();
        let stats = engine.graph().stats();

        // Collect unique files and language breakdown
        let mut file_set = HashSet::new();
        let mut lang_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for node in &all_nodes {
            file_set.insert(node.file.clone());
            *lang_counts
                .entry(format!("{:?}", node.language))
                .or_insert(0) += 1;
        }
        let files: Vec<String> = file_set.into_iter().collect();

        // Detect project rules
        let detector = lattice_core::intelligence::RulesDetector::new();
        let rules = detector.detect_rules(&files);

        if format == "markdown" {
            let mut md = String::new();
            md.push_str(&format!("# Workspace Setup\n\n"));
            md.push_str(&format!(
                "**Files:** {} | **Symbols:** {} | **Edges:** {}\n\n",
                stats.file_count, stats.node_count, stats.edge_count
            ));
            md.push_str("## Languages\n\n");
            for (lang, count) in &lang_counts {
                md.push_str(&format!("- {}: {} symbols\n", lang, count));
            }
            md.push_str("\n## Detected Conventions\n\n");
            for rule in &rules {
                md.push_str(&format!(
                    "- {} (confidence: {:.0}%, {} occurrences)\n",
                    rule.description,
                    rule.confidence * 100.0,
                    rule.occurrences
                ));
            }
            Ok(wrap_tool_result(json!({ "markdown": md })))
        } else {
            let rule_values: Vec<Value> = rules
                .iter()
                .map(|r| {
                    json!({
                        "description": r.description,
                        "confidence": r.confidence,
                        "occurrences": r.occurrences,
                    })
                })
                .collect();

            Ok(wrap_tool_result(json!({
                "files": stats.file_count,
                "symbols": stats.node_count,
                "edges": stats.edge_count,
                "languages": lang_counts,
                "rules": rule_values
            })))
        }
    }

    async fn tool_index_status(&self, _args: &Value) -> Result<Value, (i32, String)> {
        let is_indexing = self.is_indexing();
        let snapshot = self.current_status_snapshot(true).await;
        let index_work = self.index_work.snapshot();
        let file_limit = max_warm_graph_files();
        let byte_limit = max_warm_graph_bytes();
        let (
            persisted_files,
            persisted_bytes,
            graph_storage_state,
            warm_load_error,
            graph_storage_diagnostic,
        ) = if let Ok(graph_store) = self.graph_store.try_lock() {
            let persisted_files = graph_store.persisted_graph_file_count();
            let persisted_bytes = graph_store.persisted_graph_disk_bytes();
            match (persisted_files, persisted_bytes) {
                (Ok(files), Ok(bytes)) => (
                    Some(files),
                    bytes,
                    graph_store.recovery().as_str(),
                    None,
                    None,
                ),
                (Err(error), _) => (
                    None,
                    None,
                    "unhealthy",
                    Some(error.to_string()),
                    Some(error.to_string()),
                ),
                (_, Err(error)) => (
                    None,
                    None,
                    "unhealthy",
                    Some(error.to_string()),
                    Some(error.to_string()),
                ),
            }
        } else {
            (
                None,
                None,
                "busy",
                None,
                Some("graph store is publishing an index snapshot".to_string()),
            )
        };
        let file_limit_hit = persisted_files.is_some_and(|count| count > file_limit);
        let byte_limit_hit = persisted_bytes.is_some_and(|bytes| bytes > byte_limit);
        let warm_load_skipped = warm_load_error.is_some() || file_limit_hit || byte_limit_hit;
        let warm_load_skip_reason = if warm_load_error.is_some() {
            Some("validation_error")
        } else if file_limit_hit {
            Some("file_limit")
        } else if byte_limit_hit {
            Some("byte_limit")
        } else {
            None
        };
        let effective_files = persisted_files.unwrap_or(snapshot.stats.file_count);
        let watcher_health = self.watcher_health.snapshot();
        let index_health = self.index_health.snapshot(10);
        let memory_store = self.memory_store_status().await;

        let mut result = json!({
            "status": if is_indexing { "indexing" } else { "ready" },
            "version": env!("CARGO_PKG_VERSION"),
            "workspace": self.workspace_root.to_string_lossy(),
            "repository_id": self.memory_workspace_id,
            "checkout_id": self.checkout_id,
            "parsed_file_cache": self.parsed_cache.metrics.snapshot(),
            "workspace_role": "shard",
            "workspace_field_meaning": "shard_workspace",
            "request_workspace": self.workspace_root.to_string_lossy(),
            "semantic_retrieval": self.semantic_retrieval_status(is_indexing),
            "memory_store": memory_store,
            "nodes": snapshot.stats.node_count,
            "edges": snapshot.stats.edge_count,
            "files": snapshot.stats.file_count,
            "languages": snapshot.languages.unwrap_or_default(),
            "warm_load_skipped": warm_load_skipped,
            "warm_load_skip_reason": warm_load_skip_reason,
            "persisted_files": persisted_files,
            "graph_storage_state": graph_storage_state,
            "limit": file_limit,
            "env_var": WARM_GRAPH_FILE_LIMIT_ENV,
            "persisted_bytes": persisted_bytes,
            "byte_limit": byte_limit,
            "byte_env_var": WARM_GRAPH_BYTE_LIMIT_ENV,
            "effective_files": effective_files,
            "index_work": index_work,
            "watch_degraded": watcher_health.watch_degraded,
            "watch_degraded_reason": watcher_health.reason,
            "watch_poll_interval_secs": watcher_health.polling_interval_secs,
            "watch_last_poll_epoch_secs": watcher_health.last_poll_epoch_secs,
            "is_partial": index_health.is_partial,
            "parse_failures": index_health.parse_failures,
            "failed_files": index_health.failed_files
        });
        if let Some(error) = warm_load_error {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("warm_load_error".to_string(), json!(error));
            }
        }
        if let Some(diagnostic) = graph_storage_diagnostic {
            if let Some(obj) = result.as_object_mut() {
                obj.insert("graph_storage_diagnostic".to_string(), json!(diagnostic));
            }
        }

        // Add multi-repo info if applicable
        if self.workspace_roots.len() > 1 {
            let obj = match result.as_object_mut() {
                Some(o) => o,
                None => return Ok(result),
            };
            let roots: Vec<String> = self
                .workspace_roots
                .iter()
                .map(|r| r.to_string_lossy().to_string())
                .collect();
            obj.insert("workspaces".to_string(), json!(roots));
            obj.insert("multi_repo".to_string(), json!(true));

            if let Some(wm) = &self.workspace_manager {
                if let Ok(wm) = wm.try_lock() {
                    let repo_stats: Vec<Value> = wm
                        .repo_stats()
                        .iter()
                        .map(|s| {
                            json!({
                                "name": s.name,
                                "files": s.file_count,
                                "nodes": s.node_count,
                                "edges": s.edge_count
                            })
                        })
                        .collect();
                    obj.insert("repos".to_string(), json!(repo_stats));
                } else {
                    obj.insert("repos_pending".to_string(), json!(true));
                }
            }
        }

        Ok(wrap_tool_result(result))
    }

    /// Freshness contract: for each requested repository-relative path, report
    /// whether Lattice's indexed view is current, so an agent can branch on a
    /// definitive answer instead of guessing whether to re-read. A path is:
    ///   - "current": in the indexed manifest and its on-disk content hash
    ///     matches what was indexed;
    ///   - "stale": indexed, but the file on disk now differs (an edit the
    ///     graph has not absorbed yet), or indexing is in flight;
    ///   - "unindexed": not present in the indexed manifest;
    ///   - "unreadable": the path could not be read under the workspace policy.
    async fn tool_path_freshness(&self, args: &Value) -> Result<Value, (i32, String)> {
        let paths = parse_string_array(args, "paths");
        if paths.is_empty() {
            return Ok(wrap_tool_result(json!({
                "error": "status --scope freshness requires a non-empty `paths` array of repository-relative paths"
            })));
        }
        let is_indexing = self.is_indexing();
        let manifest = load_incremental_manifest(&self.graph_store).await;

        let mut results = Vec::with_capacity(paths.len());
        let mut stale = 0usize;
        for path in &paths {
            let indexed = manifest.get(path);
            let state = if is_indexing {
                // A reindex is in flight; the manifest is not authoritative yet.
                "stale"
            } else {
                match indexed {
                    None => "unindexed",
                    Some(entry) => {
                        match lattice_core::security::workspace::read_source(
                            &self.workspace_root,
                            std::path::Path::new(path),
                        ) {
                            Ok(content) => {
                                let current =
                                    lattice_core::storage::content_sha256(content.as_bytes());
                                if current == entry.content_hash {
                                    "current"
                                } else {
                                    "stale"
                                }
                            }
                            Err(_) => "unreadable",
                        }
                    }
                }
            };
            if state == "stale" {
                stale += 1;
            }
            results.push(json!({ "path": path, "state": state }));
        }

        Ok(wrap_tool_result(json!({
            "indexing": is_indexing,
            "all_current": stale == 0 && !is_indexing,
            "stale_count": stale,
            "paths": results
        })))
    }

    async fn tool_get_session_metrics(&self, _args: &Value) -> Result<Value, (i32, String)> {
        let metrics = self.session_metrics.lock().await;
        let report = metrics.snapshot();
        serde_json::to_value(&report)
            .map(|value| wrap_tool_result(value))
            .map_err(|e| (-32603, format!("Serialization error: {}", e)))
    }

    async fn tool_get_project_rules(&self, _args: &Value) -> Result<Value, (i32, String)> {
        let engine = self.engine.lock().await;
        let all_nodes = engine.graph().all_nodes();

        // Collect unique file paths from the graph
        let files: Vec<String> = {
            let mut file_set = HashSet::new();
            for node in &all_nodes {
                file_set.insert(node.file.clone());
            }
            file_set.into_iter().collect()
        };

        let detector = lattice_core::intelligence::RulesDetector::new();
        let rules = detector.detect_rules(&files);

        let rule_values: Vec<Value> = rules
            .iter()
            .map(|r| {
                json!({
                    "description": r.description,
                    "confidence": r.confidence,
                    "occurrences": r.occurrences,
                    "example_files": r.example_files
                })
            })
            .collect();

        Ok(wrap_tool_result(json!({
            "status": "ok",
            "rules": rule_values,
            "count": rule_values.len()
        })))
    }

    async fn tool_inspect_working_memory(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed = working_memory_tool::parse_args(args).map_err(|message| (-32602, message))?;
        let (state, checkpoint_id) = self
            .load_working_memory_state(&parsed.task_id)
            .await?
            .ok_or_else(|| {
                (
                    -32004,
                    format!(
                        "No active or checkpointed working memory state exists for task `{}`",
                        parsed.task_id
                    ),
                )
            })?;
        let expansion_handle = self
            .store_working_memory_snapshot(&parsed.task_id, &state)
            .await;
        let value = match parsed.mode {
            working_memory_tool::InspectWorkingMemoryMode::Compact => {
                working_memory_tool::compact_response_value(
                    parsed.task_id,
                    checkpoint_id,
                    expansion_handle,
                    summarize_state(&state),
                )
            }
            working_memory_tool::InspectWorkingMemoryMode::Diagnostic => {
                let mut diagnostic_state = state.clone();
                if !parsed.include_excluded {
                    diagnostic_state.excluded_memories.clear();
                }
                working_memory_tool::diagnostic_response_value(
                    parsed.task_id,
                    checkpoint_id,
                    expansion_handle,
                    diagnostic_state,
                )
            }
        }
        .map_err(|message| (-32603, message))?;
        Ok(wrap_tool_result(value))
    }

    async fn tool_get_task_memory_v2(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed =
            memory_v2::get_task_memory::parse_args(args).map_err(|message| (-32602, message))?;
        let effective_focus_files =
            merge_unique_strings(parsed.focus_files.clone(), self.default_focus_files.clone());
        let effective_focus_dirs =
            merge_unique_strings(parsed.focus_dirs.clone(), self.default_focus_dirs.clone());
        let (mut state, checkpoint_id) =
            match self.load_working_memory_state(&parsed.task_id).await? {
                Some(existing) => existing,
                None => {
                    let created = self.build_implicit_working_memory_state(
                        &parsed.task_id,
                        parsed.task_statement.as_deref(),
                        parsed.intent_hint.as_deref(),
                        &effective_focus_files,
                    );
                    self.working_memory_states
                        .lock()
                        .await
                        .insert(parsed.task_id.clone(), created.clone());
                    (created, None)
                }
            };
        if let Some(statement) = parsed
            .task_statement
            .as_deref()
            .map(str::trim)
            .filter(|statement| !statement.is_empty())
        {
            state.task_statement = statement.to_string();
        }
        self.apply_task_focus_to_state(&mut state, &effective_focus_files);
        self.working_memory_states
            .lock()
            .await
            .insert(parsed.task_id.clone(), state.clone());
        let _ = self
            .checkpoint_working_memory_state(&parsed.task_id, &state, "access", false)
            .await?;
        let mut candidate_anchors = effective_focus_files.clone();
        candidate_anchors.extend(effective_focus_dirs.iter().cloned());
        let has_retrieval_context = parsed
            .task_statement
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            || parsed
                .intent_hint
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
            || !candidate_anchors.is_empty();
        let has_retrieval_context = has_retrieval_context
            || (!state.task_statement.trim().is_empty()
                && state.task_statement.trim() != parsed.task_id.trim());
        let task_query = (!state.task_statement.trim().is_empty())
            .then_some(state.task_statement.as_str())
            .or(parsed.intent_hint.as_deref());
        let candidate_query = build_memory_query(task_query, &candidate_anchors, &[]);
        let scope_filter = self.current_memory_scope_filter();
        let store = self.memory_store.lock().await;
        let candidates = if has_retrieval_context && candidate_query.is_some() {
            store
                .recall_candidates(
                    candidate_query.as_deref(),
                    256,
                    &scope_filter,
                    Some(&self.checkout_id),
                    RecallOptions::default(),
                )
                .map_err(|error| (-32603, format!("Failed to recall scoped memories: {error}")))?
        } else {
            Vec::new()
        };
        let ranked = memory_v2::get_task_memory::rank_memories(
            &store,
            &self.memory_workspace_id,
            &state,
            candidates,
            parsed.intent_hint.as_deref(),
            &effective_focus_files,
            &effective_focus_dirs,
            current_git_branch(&self.workspace_root).as_deref(),
        )
        .map_err(|error| (-32603, error))?;
        let clipped = memory_v2::get_task_memory::clip_to_budget(&ranked, parsed.budget_tokens);
        let bundle = memory_v2::get_task_memory::build_bundle(
            &store,
            &self.memory_workspace_id,
            parsed.task_id,
            checkpoint_id,
            &state,
            clipped,
        )
        .map_err(|error| (-32603, error))?;
        let retrieved_count = bundle.memories.len();
        drop(store);
        if self.memory_attribution.is_none() {
            if let Some(capture) = &self.event_capture {
                let ids: Vec<_> = bundle
                    .memories
                    .iter()
                    .map(|memory| MemoryId {
                        workspace_id: self.memory_workspace_id.clone(),
                        ulid: memory.id.clone(),
                    })
                    .collect();
                let reasons: Vec<String> = bundle
                    .memories
                    .iter()
                    .map(|memory| memory.inclusion_reason.clone())
                    .collect();
                if let Err(error) = capture.record_memory_retrieved(&ids, &reasons) {
                    tracing::warn!(tool = "get_task_memory", %error, "failed to capture memory retrieval");
                }
            }
            self.record_memory_retrieval("get_task_memory", args, retrieved_count)
                .await;
        }
        serde_json::to_value(&bundle)
            .map(wrap_tool_result)
            .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn tool_save_quick_memory_v2(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed =
            memory_v2::save_quick_memory::parse_args(args).map_err(|message| (-32602, message))?;
        memory_v2::save_quick_memory::validate_args(&parsed)
            .map_err(|message| (-32602, message))?;
        let workspace_id = self.memory_workspace_id.clone();
        let task_state = if let Some(task_id) = parsed.task_id.as_deref() {
            self.load_working_memory_state(task_id)
                .await?
                .map(|(state, _)| state)
        } else {
            None
        };
        let save_args = memory_v2::save_quick_memory::build_save_memory_args(
            parsed,
            task_state.as_ref(),
            &workspace_id,
            &self.default_focus_files,
            &self.default_focus_dirs,
        );
        memory_v2::save_memory::validate_args(&save_args).map_err(|message| (-32602, message))?;
        let (memory, structured) =
            memory_v2::save_memory::build_memory(&self.session_id, &workspace_id, &save_args);
        let store = self.memory_store.lock().await;
        let memory_id = store
            .store(memory)
            .map_err(|error| (-32603, format!("Failed to store memory: {error}")))?;
        store
            .update_structured_fields(&memory_id, &structured)
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to persist structured memory fields: {error}"),
                )
            })?;
        let verification_job_id = store
            .enqueue_verification_job(&workspace_id, &memory_id)
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to enqueue verification job: {error}"),
                )
            })?;
        let response = memory_v2::save_memory::build_response(
            &store,
            &workspace_id,
            &memory_id,
            verification_job_id,
        )
        .map_err(|error| (-32603, error))?;
        if let Some(capture) = &self.event_capture {
            let memory_identity = MemoryId {
                workspace_id: workspace_id.clone(),
                ulid: memory_id.clone(),
            };
            if let Err(error) = capture.record_memory_created(memory_identity, &[]) {
                tracing::warn!(tool = "save_quick_memory", %error, "failed to capture memory creation");
            }
        }
        serde_json::to_value(&response)
            .map(wrap_tool_result)
            .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn tool_save_memory_v2(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed =
            memory_v2::save_memory::parse_args(args).map_err(|message| (-32602, message))?;
        memory_v2::save_memory::validate_args(&parsed).map_err(|message| (-32602, message))?;
        let workspace_id = self.memory_workspace_id.clone();
        let (memory, structured) =
            memory_v2::save_memory::build_memory(&self.session_id, &workspace_id, &parsed);
        if matches!(
            parsed.scope,
            memory_v2::save_memory::MemoryScopeArg::Organization
        ) {
            let runtime = self.shared_memory.as_ref().ok_or_else(|| {
                (
                    -32602,
                    self.shared_memory_error.clone().unwrap_or_else(|| {
                        "organization memory requires trusted daemon configuration: set LATTICE_ORGANIZATION_ID and optional LATTICE_SHARED_MEMORY_PATH".to_string()
                    }),
                )
            })?;
            let authority = runtime
                .query_authority(
                    &self.memory_workspace_id,
                    &self.workspace_root.to_string_lossy(),
                    current_git_branch(&self.workspace_root),
                    &self.session_id,
                )
                .map_err(|error| (-32602, error))?;
            let repository_store = self.memory_store.lock().await;
            let shared_store = runtime.store.lock().await;
            let router = MemoryStoreRouter::new(&repository_store, Some(&shared_store), authority)
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to initialize shared memory router: {error}"),
                    )
                })?;
            let qualified_id = router
                .remember(memory, &structured, parsed.organization_id.as_deref())
                .map_err(|error| {
                    (
                        -32602,
                        format!("Failed to store organization memory: {error}"),
                    )
                })?;
            let verification_job_id = shared_store
                .enqueue_verification_job(&self.memory_workspace_id, &qualified_id.local_id)
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to enqueue organization memory verification: {error}"),
                    )
                })?;
            let response = memory_v2::save_memory::build_response(
                &shared_store,
                &self.memory_workspace_id,
                &qualified_id.local_id,
                verification_job_id,
            )
            .map_err(|error| (-32603, error))?;
            let mut value = serde_json::to_value(response)
                .map_err(|error| (-32603, format!("Serialization error: {error}")))?;
            annotate_shared_memory_value(
                &mut value,
                &qualified_id.encoded(),
                "organization",
                false,
                Some(self.memory_workspace_id.as_str()),
                Some(self.workspace_root.to_string_lossy().as_ref()),
                "unverified",
                "organization memory is unverified until evidence is verified for this repository",
            );
            return Ok(wrap_tool_result(value));
        }
        let store = self.memory_store.lock().await;
        let memory_id = store
            .store(memory)
            .map_err(|error| (-32603, format!("Failed to store memory: {error}")))?;
        store
            .update_structured_fields(&memory_id, &structured)
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to persist structured memory fields: {error}"),
                )
            })?;
        let verification_job_id = store
            .enqueue_verification_job(&workspace_id, &memory_id)
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to enqueue verification job: {error}"),
                )
            })?;
        let response = memory_v2::save_memory::build_response(
            &store,
            &workspace_id,
            &memory_id,
            verification_job_id,
        )
        .map_err(|error| (-32603, error))?;
        if let Some(capture) = &self.event_capture {
            let memory_identity = MemoryId {
                workspace_id: workspace_id.clone(),
                ulid: memory_id.clone(),
            };
            if let Err(error) = capture.record_memory_created(memory_identity, &[]) {
                tracing::warn!(tool = "save_memory", %error, "failed to capture memory creation");
            }
        }
        serde_json::to_value(&response)
            .map(wrap_tool_result)
            .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn tool_propose_memory_evolution_v2(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed = memory_v2::propose_memory_evolution::parse_args(args)
            .map_err(|message| (-32602, message))?;
        memory_v2::propose_memory_evolution::validate_args(&parsed)
            .map_err(|message| (-32602, message))?;
        let capture = self.event_capture.as_ref().ok_or((
            -32603,
            "Event capture is not configured for this session; memory evolution requires trusted branch authority".to_string(),
        ))?;
        let branch = capture.branch_name().to_string();
        let workspace_id = self.memory_workspace_id.clone();
        let store = self.memory_store.lock().await;
        match parsed.action {
            memory_v2::EvolutionAction::Propose => {
                let proposal = memory_v2::propose_memory_evolution::build_proposal(
                    &workspace_id,
                    &self.checkout_id,
                    &branch,
                    &store,
                    &parsed,
                )
                .map_err(|error| (-32603, error))?;
                let proposal_kind = proposal.proposal_kind;
                let proposal_id = proposal.proposal_id.clone();
                let prior_state = proposal.prior_state.clone();
                let proposed_state = proposal.proposed_state.clone();
                let authority = lattice_core::consolidation::EvolutionAuthority {
                    repository_id: &workspace_id,
                    checkout_id: &self.checkout_id,
                    branch: &branch,
                };
                lattice_core::consolidation::persist_pending_proposal(
                    &store,
                    &authority,
                    proposal_kind.as_str(),
                    lattice_core::consolidation::ConsolidationJobMode::SynchronousPostTask,
                    &proposal,
                )
                .map_err(|error| (-32603, format!("Failed to persist proposal: {error}")))?;
                let response = memory_v2::EvolutionProposal {
                    proposal_id,
                    action: parsed.action,
                    source_memory_id: parsed.memory_id,
                    proposal_kind: proposal_kind.as_str().to_string(),
                    decision: "pending".to_string(),
                    prior_state,
                    proposed_state,
                };
                serde_json::to_value(&response)
                    .map(wrap_tool_result)
                    .map_err(|error| (-32603, format!("Serialization error: {error}")))
            }
            memory_v2::EvolutionAction::Apply | memory_v2::EvolutionAction::Reject => {
                let proposal_id = parsed
                    .proposal_id
                    .as_deref()
                    .ok_or((-32602, "Missing proposal_id".to_string()))?;
                let writer = capture.writer();
                let decided_by = parsed.decided_by.as_deref().unwrap_or("assistant");
                store
                    .with_connection(|conn| {
                        let tx = conn.unchecked_transaction().map_err(|error| {
                            lattice_core::LatticeError::Storage(format!(
                                "Failed to begin proposal decision transaction: {error}"
                            ))
                        })?;
                        let proposal_record =
                            lattice_core::consolidation::ConsolidationProposal::load_record(
                                &tx,
                                proposal_id,
                            )?
                            .ok_or_else(|| {
                                lattice_core::LatticeError::Storage(format!(
                                    "Proposal `{proposal_id}` was not found"
                                ))
                            })?;
                        if proposal_record.workspace_id != workspace_id {
                            return Err(lattice_core::LatticeError::Storage(format!(
                                "Proposal `{proposal_id}` does not belong to repository authority `{workspace_id}`"
                            )));
                        }
                        let authority = lattice_core::consolidation::EvolutionAuthority {
                            repository_id: &workspace_id,
                            checkout_id: &self.checkout_id,
                            branch: &branch,
                        };
                        let proposal = lattice_core::consolidation::ConsolidationProposal::load(
                            &tx,
                            proposal_id,
                        )?
                        .ok_or_else(|| {
                            lattice_core::LatticeError::Storage(format!(
                                "Proposal `{proposal_id}` was not found"
                            ))
                        })?;
                        if let Some(target_id) = proposal.target.memory_id() {
                            let target = store.get_by_id(target_id)?.ok_or_else(|| {
                                lattice_core::LatticeError::Storage(format!(
                                    "Proposal `{proposal_id}` target memory `{target_id}` was not found"
                                ))
                            })?;
                            memory_v2::propose_memory_evolution::validate_memory_authority(
                                &store,
                                target_id,
                                &target,
                                &workspace_id,
                                &self.checkout_id,
                            )
                            .map_err(lattice_core::LatticeError::Storage)?;
                        }
                        match parsed.action {
                            memory_v2::EvolutionAction::Apply => {
                                let outcome = proposal.apply_transactional(
                                    &tx,
                                    &store,
                                    &authority,
                                    decided_by,
                                    parsed.reason.as_deref(),
                                )?;
                                if let lattice_core::consolidation::ApplyOutcome::AlreadyDecided { decision } = outcome {
                                    if decision != lattice_core::consolidation::ProposalDecision::Applied {
                                        return Err(lattice_core::LatticeError::Storage(format!(
                                            "Proposal `{proposal_id}` was already decided as {} and cannot be applied",
                                            decision.as_str()
                                        )));
                                    }
                                }
                            }
                            memory_v2::EvolutionAction::Reject => {
                                let outcome = proposal.reject_transactional(
                                    &tx,
                                    &authority,
                                    decided_by,
                                    parsed.reason.as_deref(),
                                )?;
                                if let lattice_core::consolidation::RejectOutcome::AlreadyDecided { decision } = outcome {
                                    if decision != lattice_core::consolidation::ProposalDecision::Rejected {
                                        return Err(lattice_core::LatticeError::Storage(format!(
                                            "Proposal `{proposal_id}` was already decided as {} and cannot be rejected",
                                            decision.as_str()
                                        )));
                                    }
                                }
                            }
                            memory_v2::EvolutionAction::Propose => {}
                        }
                        tx.commit().map_err(|error| {
                            lattice_core::LatticeError::Storage(format!(
                                "Failed to commit proposal decision transaction: {error}"
                            ))
                        })?;
                        Ok(())
                    })
                    .map_err(|error| (-32603, format!("Failed to decide proposal: {error}")))?;
                let proposal_event_was_pending = if matches!(
                    parsed.action,
                    memory_v2::EvolutionAction::Apply
                ) {
                    store
                        .with_connection(|conn| {
                            conn.query_row(
                                "SELECT EXISTS(SELECT 1 FROM consolidation_event_outbox WHERE proposal_id=?1)",
                                [proposal_id],
                                |row| row.get::<_, bool>(0),
                            )
                            .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))
                        })
                        .map_err(|error| (-32603, format!("Failed to inspect proposal audit event: {error}")))?
                } else {
                    false
                };
                let publication =
                    lattice_core::consolidation::drain_event_outbox(&store, writer.as_ref(), 64)
                    .map_err(|error| {
                        (
                            -32603,
                            format!(
                                "Proposal decision committed but audit event publication is pending: {error}"
                            ),
                        )
                    })?;
                let proposal_event_is_pending = if proposal_event_was_pending {
                    store
                        .with_connection(|conn| {
                            conn.query_row(
                                "SELECT EXISTS(SELECT 1 FROM consolidation_event_outbox WHERE proposal_id=?1)",
                                [proposal_id],
                                |row| row.get::<_, bool>(0),
                            )
                            .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))
                        })
                        .map_err(|error| (-32603, format!("Failed to inspect proposal audit event: {error}")))?
                } else {
                    false
                };
                let record = store
                    .with_connection(|conn| {
                        lattice_core::consolidation::ConsolidationProposal::load_record(
                            conn,
                            proposal_id,
                        )
                        .map_err(Into::into)
                        .and_then(|value| {
                            value.ok_or_else(|| {
                                lattice_core::LatticeError::Storage(format!(
                                    "Proposal `{proposal_id}` was not found after decision"
                                ))
                            })
                        })
                    })
                    .map_err(|error| (-32603, format!("Failed to reload proposal: {error}")))?;
                let response = memory_v2::EvolutionProposal {
                    proposal_id: record.proposal_id.clone(),
                    action: parsed.action,
                    source_memory_id: record.target_memory_id.clone(),
                    proposal_kind: record.proposal_kind.as_str().to_string(),
                    decision: record.decision.as_str().to_string(),
                    prior_state: record.prior_state.clone(),
                    proposed_state: record.proposed_state.clone(),
                };
                let mut value = serde_json::to_value(&response)
                    .map_err(|error| (-32603, format!("Serialization error: {error}")))?;
                value["audit_event"] = match parsed.action {
                    memory_v2::EvolutionAction::Apply => json!({
                        "status": if proposal_event_is_pending { "pending" } else { "published" },
                        "published_in_this_request": proposal_event_was_pending && !proposal_event_is_pending,
                        "has_more_pending": publication.has_more,
                    }),
                    memory_v2::EvolutionAction::Reject => json!({"status": "not_applicable"}),
                    memory_v2::EvolutionAction::Propose => unreachable!(),
                };
                Ok(wrap_tool_result(value))
            }
        }
    }

    async fn tool_consolidate_session_v2(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed = memory_v2::consolidate_session::parse_args(args)
            .map_err(|message| (-32602, message))?;
        memory_v2::consolidate_session::validate_args(&parsed)
            .map_err(|message| (-32602, message))?;
        let render_mode = parsed.render_mode.unwrap_or_default();
        let mode = parsed.mode.unwrap_or_default();
        let workspace_id = self.memory_workspace_id.clone();
        let capture = self.event_capture.as_ref().ok_or((
            -32603,
            "Event capture is not configured for this session".to_string(),
        ))?;
        let reader = EventReader::new(capture.writer().store());
        let events = reader
            .execute(
                EventQuery::new()
                    .session(parsed.session_id.clone())
                    .workspace(workspace_id.clone())
                    .order(QueryOrder::OldestFirst)
                    .limit(1_000),
            )
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to read session event trace: {error}"),
                )
            })?;
        let slices = memory_v2::consolidate_session::group_task_slices(&events);
        let mut store = self.memory_store.lock().await;
        let proposals = persist_session_consolidation_proposals(
            &workspace_id,
            &self.checkout_id,
            capture.branch_name(),
            &mut store,
            &slices,
            mode,
        )?;
        emit_consolidation_proposal_events(capture, &workspace_id, &proposals)?;
        tracing::info!(
            tool = "consolidate_session",
            scope = parsed.session_id.as_str(),
            proposal_count = proposals.len(),
            "session consolidation proposals generated"
        );
        serde_json::to_value(build_consolidation_report(
            parsed,
            mode,
            render_mode,
            proposals,
        ))
        .map(wrap_tool_result)
        .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn tool_get_memory_metrics_v2(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed =
            memory_v2::get_memory_metrics::parse_args(args).map_err(|message| (-32602, message))?;
        let render_mode = parsed.render_mode.unwrap_or_default();
        let scope = parsed
            .scope
            .unwrap_or(memory_v2::get_memory_metrics::MetricScopeKind::Session);
        let events = self
            .load_metric_scope_events(scope, parsed.time_range.as_ref())
            .await?;
        let collector = lattice_core::metrics::MetricsCollector::new().with_events(events.clone());
        let session_snapshot = self.session_metrics.lock().await.snapshot();
        let surface = MetricsSurface::new(
            self.workspace_root.to_string_lossy(),
            collector,
            Some(session_snapshot),
        );
        let metric_scope = self.build_metric_scope(scope, parsed.time_range.clone());
        let signals = surface.collect(
            metric_scope,
            &memory_v2::get_memory_metrics::requested_signals(&parsed),
        );
        let incomplete = signals.iter().any(|signal| signal.incomplete)
            || signals
                .iter()
                .any(|signal| signal.source == lattice_core::metrics::MetricSource::SessionMetrics);
        let notes = build_metric_snapshot_notes(&signals);
        tracing::info!(
            tool = "get_memory_metrics",
            scope = ?scope,
            event_count = events.len(),
            "memory metrics snapshot generated"
        );
        serde_json::to_value(memory_v2::get_memory_metrics::MetricSnapshot {
            scope,
            render_mode,
            signals,
            incomplete,
            notes,
        })
        .map(wrap_tool_result)
        .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn tool_get_event_trace_v2(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed =
            memory_v2::get_event_trace::parse_args(args).map_err(|message| (-32602, message))?;
        memory_v2::get_event_trace::validate_args(&parsed).map_err(|message| (-32602, message))?;
        let workspace_id = self.workspace_root.to_string_lossy().to_string();
        if parsed
            .workspace_id
            .as_deref()
            .is_some_and(|value| value != workspace_id)
        {
            return Err((
                -32011,
                format!(
                    "Event trace scope `{}` is outside the active workspace",
                    parsed.workspace_id.unwrap_or_default()
                ),
            ));
        }
        let capture = self.event_capture.as_ref().ok_or((
            -32603,
            "Event capture is not configured for this session".to_string(),
        ))?;
        let render_mode = parsed.render_mode.unwrap_or_default();
        let limit = parsed.limit.unwrap_or(25).min(100);
        let reader = EventReader::new(capture.writer().store());
        let query = build_event_trace_query(
            &parsed,
            &workspace_id,
            current_git_branch(&self.workspace_root).as_deref(),
            limit,
        );
        let cursor = parsed
            .cursor
            .as_deref()
            .map(memory_v2::get_event_trace::decode_cursor)
            .transpose()
            .map_err(|message| (-32602, message))?;
        let EventPage {
            events,
            next_cursor_row_id,
        } = reader
            .execute_page(query, cursor)
            .map_err(|error| (-32603, format!("Failed to load event trace page: {error}")))?;
        tracing::info!(
            tool = "get_event_trace",
            scope = event_trace_scope_kind(&parsed),
            event_count = events.len(),
            "event trace page generated"
        );
        serde_json::to_value(build_event_trace_page(
            parsed,
            render_mode,
            events,
            next_cursor_row_id,
            limit,
        ))
        .map(wrap_tool_result)
        .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn load_metric_scope_events(
        &self,
        scope: memory_v2::get_memory_metrics::MetricScopeKind,
        time_range: Option<&memory_v2::get_memory_metrics::MetricTimeRange>,
    ) -> Result<Vec<lattice_core::events::EventEnvelope>, (i32, String)> {
        let capture = self.event_capture.as_ref().ok_or((
            -32603,
            "Event capture is not configured for this session".to_string(),
        ))?;
        let workspace_id = self.workspace_root.to_string_lossy().to_string();
        let mut query = match scope {
            memory_v2::get_memory_metrics::MetricScopeKind::Session => EventQuery::new()
                .session(self.session_id.clone())
                .workspace(workspace_id),
            memory_v2::get_memory_metrics::MetricScopeKind::Branch
            | memory_v2::get_memory_metrics::MetricScopeKind::Repo => {
                let branch =
                    current_git_branch(&self.workspace_root).unwrap_or_else(|| "main".to_string());
                EventQuery::new().workspace(workspace_id).branch(branch)
            }
            memory_v2::get_memory_metrics::MetricScopeKind::User
            | memory_v2::get_memory_metrics::MetricScopeKind::Organization => {
                return Ok(Vec::new());
            }
        }
        .order(QueryOrder::OldestFirst)
        .limit(1_000);
        if let Some(range) = time_range {
            if let Some(since) = range.since {
                query = query.after(since);
            }
            if let Some(until) = range.until {
                query = query.before(until);
            }
        }
        EventReader::new(capture.writer().store())
            .execute(query)
            .map_err(|error| (-32603, format!("Failed to read metric events: {error}")))
    }

    fn build_metric_scope(
        &self,
        scope: memory_v2::get_memory_metrics::MetricScopeKind,
        time_range: Option<memory_v2::get_memory_metrics::MetricTimeRange>,
    ) -> lattice_core::metrics::MetricScope {
        let scope = match scope {
            memory_v2::get_memory_metrics::MetricScopeKind::Session => {
                lattice_core::metrics::MetricScope::session(self.session_id.clone())
            }
            memory_v2::get_memory_metrics::MetricScopeKind::Branch => {
                let branch =
                    current_git_branch(&self.workspace_root).unwrap_or_else(|| "main".to_string());
                lattice_core::metrics::MetricScope::branch(
                    self.workspace_root.to_string_lossy(),
                    branch,
                )
            }
            memory_v2::get_memory_metrics::MetricScopeKind::Repo => {
                lattice_core::metrics::MetricScope::repo(self.workspace_root.to_string_lossy())
            }
            memory_v2::get_memory_metrics::MetricScopeKind::User => {
                let mut scope =
                    lattice_core::metrics::MetricScope::session(self.session_id.clone());
                scope.kind = lattice_core::metrics::MetricScopeKind::User;
                scope.session_id = None;
                scope
            }
            memory_v2::get_memory_metrics::MetricScopeKind::Organization => {
                let mut scope =
                    lattice_core::metrics::MetricScope::session(self.session_id.clone());
                scope.kind = lattice_core::metrics::MetricScopeKind::Organization;
                scope.session_id = None;
                scope
            }
        };
        if let Some(range) = time_range {
            return scope.with_time_range(range.since, range.until);
        }
        scope
    }

    async fn enrich_workflow_bundle_relevance(
        &self,
        tool_name: &str,
        call_id: &str,
        request_scope: Option<String>,
        bundle: &mut WorkflowBundle,
    ) {
        let session_snapshot = self.session_metrics.lock().await.snapshot();
        let mut surface = MetricsSurface::new(
            self.workspace_root.to_string_lossy(),
            lattice_core::metrics::MetricsCollector::new(),
            Some(session_snapshot),
        );
        let report = surface.build_call_relevance_report(
            call_id.to_string(),
            tool_name,
            request_scope,
            bundle,
        );
        surface.record_call(report.clone());
        let Ok(report) = surface.collect_for_call(call_id, tool_name) else {
            return;
        };
        bundle.workflow_record.excluded_high_scoring_candidates = report
            .excluded_high_scoring_candidates
            .iter()
            .map(|candidate| format!("{}: {}", candidate.label, candidate.rejection_reason))
            .collect();
        let compact_mode = matches!(
            bundle.render_choice.mode.as_str(),
            "compact" | "focused" | "tiny"
        );

        for (pivot, detail) in bundle.ranked_pivots.iter_mut().zip(report.pivots.iter()) {
            let focus = format!("relevance:{}", detail.pivot_key);
            let seed = ExpandContextSeed {
                query: None,
                files: pivot.file.clone().into_iter().collect(),
                symbols: pivot.symbol.clone().into_iter().collect(),
                tests: Vec::new(),
                memories: Vec::new(),
            };
            let handle = self
                .store_relevance_context_handle(
                    super::context_cache::CachedRelevanceDetail {
                        key: detail.pivot_key.clone(),
                        kind: "pivot".to_string(),
                        total_score: detail.breakdown.total_score,
                        ranking_signals: detail.breakdown.ranking_signals.clone(),
                        memory_reference: None,
                    },
                    seed,
                )
                .await;
            pivot.relevance_detail_handle = Some(handle.legacy_handle);
            pivot.relevance_detail_focus = Some(focus);
            if compact_mode {
                pivot.relevance_summary =
                    Some(surface.summarize_for_compact_mode(&detail.breakdown));
                pivot.relevance_breakdown = None;
            } else {
                pivot.relevance_summary = None;
                pivot.relevance_breakdown = Some(detail.breakdown.clone());
            }
        }

        for (memory, detail) in bundle
            .memory_highlights
            .iter_mut()
            .zip(report.memories.iter())
        {
            let focus = format!("relevance:{}", detail.memory_key);
            let seed = ExpandContextSeed {
                query: None,
                files: Vec::new(),
                symbols: Vec::new(),
                tests: Vec::new(),
                memories: Vec::new(),
            };
            let handle = self
                .store_relevance_context_handle(
                    super::context_cache::CachedRelevanceDetail {
                        key: detail.memory_key.clone(),
                        kind: "memory".to_string(),
                        total_score: detail.breakdown.total_score,
                        ranking_signals: detail.breakdown.ranking_signals.clone(),
                        memory_reference: cached_memory_reference_from_qualified(
                            &detail.memory_key,
                            &self.memory_workspace_id,
                        ),
                    },
                    seed,
                )
                .await;
            memory.relevance_detail_handle = Some(handle.legacy_handle);
            memory.relevance_detail_focus = Some(focus);
            if compact_mode {
                memory.relevance_summary =
                    Some(surface.summarize_for_compact_mode(&detail.breakdown));
                memory.relevance_breakdown = None;
            } else {
                memory.relevance_summary = None;
                memory.relevance_breakdown = Some(detail.breakdown.clone());
            }
        }
    }

    pub(crate) async fn process_pending_memory_verifications(&self) -> Result<usize, String> {
        if self.is_indexing() {
            return Ok(0);
        }
        let scope = self.current_memory_scope_filter();
        let store = self.memory_store.lock().await;
        let indexer = self.indexer.lock().await;
        let graph = self.graph_store.lock().await;
        let micros = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_micros()
            .min(i64::MAX as u128) as i64;
        memory_v2::verification_queue::drain(
            &store,
            &indexer,
            &graph,
            &self.workspace_root,
            &scope,
            &self.checkout_id,
            micros,
        )
    }

    async fn tool_verify_explain_memory(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed = memory_v2::verify_explain_memory::parse_args(args)
            .map_err(|message| (-32602, message))?;
        let scope_filter = self.current_memory_scope_filter();
        let mut behavioral = Vec::new();
        let mut behavioral_revision = None;
        let mut explicit_target_binding: Option<([u8; 32], String)> = None;
        let mut observed_set_binding: Option<(
            String,
            [u8; 32],
            Vec<lattice_core::memory::store::TrustedCheckObservationRecord>,
        )> = None;
        if let Some(check_id) = parsed.run_check.clone() {
            if matches!(
                parsed.mode,
                memory_v2::verify_explain_memory::VerifyExplainMode::Explain
            ) {
                return Err((-32602, "run_check is invalid with mode=explain".into()));
            }
            let target = parsed
                .memory_id
                .clone()
                .into_memory_id(&scope_filter.workspace_id);
            let workspace = WorkspaceIdentity::resolve(&self.workspace_root).map_err(|error| {
                (
                    -32603,
                    format!("Cannot resolve trusted-check authority: {error:#}"),
                )
            })?;
            if workspace.repository_id != self.memory_workspace_id
                || workspace.checkout_id != self.checkout_id
            {
                return Err((
                    -32603,
                    "Trusted-check workspace authority changed; retry after workspace refresh"
                        .into(),
                ));
            }
            let (evidence_reference, target_digest) = {
                let store = self.memory_store.lock().await;
                let memory = store
                    .get_by_id_scoped(&target.ulid, &scope_filter)
                    .map_err(|error| (-32603, format!("Failed to inspect trusted-check target: {error}")))?
                    .ok_or_else(|| (-32602, "Trusted-check target is missing or outside the active repository scope".into()))?;
                if matches!(memory.scope, MemoryScope::Organization) {
                    return Err((
                        -32602,
                        "run_check does not support organization-owned memories".into(),
                    ));
                }
                let fields = store
                    .get_structured_fields(&memory.id)
                    .map_err(|error| {
                        (
                            -32603,
                            format!("Failed to inspect trusted-check evidence: {error}"),
                        )
                    })?
                    .unwrap_or_default();
                let config = load_verification_config(&workspace.checkout_root)
                    .map_err(|error| (-32602, error.to_string()))?;
                let declared = config.checks.iter().find(|item| item.id == check_id)
                    .ok_or_else(|| (-32602, format!("verification check `{check_id}` is not declared by this repository")))?;
                let reference = declared.evidence_reference.clone().ok_or_else(|| (-32602, format!("verification check `{check_id}` has no evidence_reference and cannot verify a memory")))?;
                let linked = fields.linked_tests.iter().any(|item| item == &reference)
                    || fields
                        .evidence
                        .iter()
                        .any(|item| item.reference.as_deref() == Some(reference.as_str()));
                if !linked {
                    return Err((-32602, format!("verification check `{check_id}` is not linked as evidence for memory `{}`", memory.id)));
                }
                let digest = lattice_core::memory::MemoryStore::verification_target_digest_for(
                    &memory,
                    &fields,
                    &workspace.repository_id,
                )
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to bind trusted-check target: {error}"),
                    )
                })?;
                (reference, digest)
            };
            explicit_target_binding = Some((target_digest, target.ulid.clone()));
            let generation = self.indexer.lock().await.graph_snapshot_id();
            let request_workspace = workspace.clone();
            let request_check = check_id.clone();
            let runtime_work = self.runtime_work.begin();
            let observation = tokio::task::spawn_blocking(move || {
                let _runtime_work = runtime_work;
                run_explicit_check(TrustedCheckRequest {
                    check_id: &request_check,
                    workspace: &request_workspace,
                    graph_generation: generation,
                    max_timeout: Duration::from_secs(10 * 60),
                })
            })
            .await
            .map_err(|error| (-32603, format!("Trusted check worker failed: {error}")))?
            .map_err(|error| (-32603, error.to_string()))?;
            if observation.evidence_reference.as_deref() != Some(evidence_reference.as_str())
                || !observation_matches_current_state(&observation, &workspace, generation)
                    .map_err(|error| (-32603, error.to_string()))?
            {
                return Err((
                    -32603,
                    "Trusted-check source or evidence authority changed; result was discarded"
                        .into(),
                ));
            }
            {
                let store = self.memory_store.lock().await;
                let current_digest = store
                    .verification_target_digest(&target.ulid, &workspace.repository_id)
                    .map_err(|error| {
                        (
                            -32603,
                            format!("Failed to revalidate trusted-check target: {error}"),
                        )
                    })?;
                if current_digest != target_digest {
                    return Err((-32603, "Target memory or its verification evidence changed while the check ran; result was discarded".into()));
                }
                store
                    .record_trusted_check_observation(
                        &lattice_core::memory::store::TrustedCheckObservationRecord {
                            observation_id: None,
                            memory_id: target.ulid.clone(),
                            repository_id: observation.repository_id.clone(),
                            checkout_id: observation.checkout_id.clone(),
                            check_id: observation.check_id.clone(),
                            evidence_reference: observation.evidence_reference.clone(),
                            passed: observation.status == TrustedCheckStatus::Passed,
                            revision: observation.revision.clone(),
                            graph_generation: observation.graph_generation,
                            source_fingerprint: observation.source_fingerprint,
                            target_digest,
                            observed_at: observation.observed_at,
                            exit_code: observation.exit_code,
                        },
                    )
                    .map_err(|error| {
                        (
                            -32603,
                            format!("Failed to persist trusted check observation: {error}"),
                        )
                    })?;
            }
            if self.indexer.lock().await.graph_snapshot_id() != generation
                || !observation_matches_current_state(&observation, &workspace, generation)
                    .map_err(|error| (-32603, error.to_string()))?
            {
                return Err((
                    -32603,
                    "Trusted-check observation became stale before verification".into(),
                ));
            }
        }
        if !matches!(
            parsed.mode,
            memory_v2::verify_explain_memory::VerifyExplainMode::Explain
        ) {
            let target = parsed
                .memory_id
                .clone()
                .into_memory_id(&scope_filter.workspace_id);
            let (stored, current_target_digest) = {
                let store = self.memory_store.lock().await;
                let records = store
                    .trusted_check_observations(&target.ulid)
                    .map_err(|error| {
                        (
                            -32603,
                            format!("Failed to load trusted check observations: {error}"),
                        )
                    })?;
                let digest = store
                    .verification_target_digest(&target.ulid, &self.memory_workspace_id)
                    .map_err(|error| {
                        (
                            -32603,
                            format!("Failed to bind verification target: {error}"),
                        )
                    })?;
                (records, digest)
            };
            observed_set_binding =
                Some((target.ulid.clone(), current_target_digest, stored.clone()));
            if !stored.is_empty() {
                let workspace =
                    WorkspaceIdentity::resolve(&self.workspace_root).map_err(|error| {
                        (
                            -32603,
                            format!("Cannot resolve trusted-check authority: {error:#}"),
                        )
                    })?;
                let generation = self.indexer.lock().await.graph_snapshot_id();
                for record in stored {
                    if record.target_digest != current_target_digest {
                        continue;
                    }
                    let observation = crate::trusted_check_runner::TrustedCheckObservation {
                        repository_id: record.repository_id.clone(),
                        checkout_id: record.checkout_id.clone(),
                        check_id: record.check_id,
                        evidence_reference: record.evidence_reference.clone(),
                        status: if record.passed {
                            TrustedCheckStatus::Passed
                        } else {
                            TrustedCheckStatus::Failed
                        },
                        revision: record.revision.clone(),
                        graph_generation: record.graph_generation,
                        source_fingerprint: record.source_fingerprint,
                        observed_at: record.observed_at,
                        exit_code: record.exit_code,
                        elapsed: Duration::ZERO,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    };
                    if observation_matches_current_state(&observation, &workspace, generation)
                        .map_err(|error| (-32603, error.to_string()))?
                    {
                        if behavioral_revision.is_none() {
                            behavioral_revision = record.revision.clone();
                        }
                        behavioral.push(lattice_core::memory::BehavioralValidationRecord {
                            repository_id: record.repository_id,
                            checkout_id: record.checkout_id,
                            evidence_reference: record.evidence_reference.unwrap_or_default(),
                            status: if record.passed {
                                lattice_core::memory::BehavioralValidationStatus::Passed
                            } else {
                                lattice_core::memory::BehavioralValidationStatus::Failed
                            },
                            revision: record.revision,
                            graph_generation: Some(record.graph_generation),
                            observed_at: record.observed_at,
                        });
                    }
                }
            }
        }
        let store = self.memory_store.lock().await;
        if let Some((memory_id, expected_digest, expected)) = &observed_set_binding {
            let actual_digest = store
                .verification_target_digest(memory_id, &self.memory_workspace_id)
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to revalidate verification target: {error}"),
                    )
                })?;
            if &actual_digest != expected_digest {
                return Err((
                    -32603,
                    "Target memory changed while stored check observations were revalidated; retry"
                        .into(),
                ));
            }
            let actual = store
                .trusted_check_observations(memory_id)
                .map_err(|error| {
                    (
                        -32603,
                        format!("Failed to revalidate trusted observation set: {error}"),
                    )
                })?;
            if &actual != expected {
                return Err((-32603, "Trusted-check observations changed during verification; retry with the current result set".into()));
            }
        }
        if let Some((expected, memory_id)) = &explicit_target_binding {
            let actual = store.verification_target_digest(memory_id, &self.memory_workspace_id)
                .map_err(|error| (-32603, format!("Failed to revalidate trusted-check target before verification: {error}")))?;
            if &actual != expected {
                return Err((-32603, "Target memory changed before verification; the check observation was not applied".into()));
            }
        }
        let commit_binding = observed_set_binding
            .as_ref()
            .map(|(_, digest, observations)| {
                lattice_core::memory::store::VerificationCommitBinding {
                    repository_id: self.memory_workspace_id.clone(),
                    checkout_id: self.checkout_id.clone(),
                    branch: scope_filter
                        .branch
                        .as_ref()
                        .map(|branch| branch.name.clone())
                        .unwrap_or_else(|| "unknown".to_string()),
                    target_digest: *digest,
                    observations: observations.clone(),
                }
            });
        let indexer = self.indexer.lock().await;
        let graph_store = self.graph_store.lock().await;
        let mut reports = self.verify_explain_reports.lock().await;
        let execution = memory_v2::verify_explain_memory::execute_with_behavioral_validations(
            &store,
            &indexer,
            &graph_store,
            &self.workspace_root,
            &scope_filter,
            &mut reports,
            parsed.clone(),
            &behavioral,
            Some(&self.memory_workspace_id),
            Some(&self.checkout_id),
            behavioral_revision.as_deref(),
            commit_binding.as_ref(),
        )
        .map_err(|message| (-32603, message))?;
        drop(reports);
        drop(graph_store);
        drop(indexer);
        drop(store);

        let handle = self
            .store_context_handle("verify_explain_memory", execution.expansion_seed.clone())
            .await;
        let response = memory_v2::verify_explain_memory::render_response(
            &execution.report,
            parsed.render_mode,
            handle.legacy_handle,
        );
        tracing::info!(
            tool = "verify_explain_memory",
            memory_id = execution.memory_id.ulid.as_str(),
            scope = execution.memory_id.workspace_id.as_str(),
            status = execution.report.status.as_str(),
            check_count = response.checks.len(),
            "memory verification completed"
        );
        if let Some(capture) = &self.event_capture {
            let reason = vec![format!(
                "verify_explain_memory:{}",
                execution.report.status.as_str()
            )];
            if let Err(error) =
                capture.record_memory_retrieved(&[execution.memory_id.clone()], &reason)
            {
                tracing::warn!(tool = "verify_explain_memory", %error, "failed to capture memory retrieval");
            }
            if execution.prior_status == lattice_core::verification::VerificationStatus::Verified
                && execution.report.status
                    != lattice_core::verification::VerificationStatus::Verified
            {
                if let Err(error) = capture.record_memory_invalidated(
                    execution.memory_id.clone(),
                    execution
                        .report
                        .summary_lines
                        .first()
                        .map(String::as_str)
                        .unwrap_or("verification status changed away from verified"),
                ) {
                    tracing::warn!(tool = "verify_explain_memory", %error, "failed to capture invalidation");
                }
            }
        }
        serde_json::to_value(&response)
            .map(wrap_tool_result)
            .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn tool_list_memory_conflicts(&self, args: &Value) -> Result<Value, (i32, String)> {
        let parsed = memory_v2::list_memory_conflicts::parse_args(args)
            .map_err(|message| (-32602, message))?;
        let scope_filter = self.current_memory_scope_filter();
        let store = self.memory_store.lock().await;
        let execution = memory_v2::list_memory_conflicts::execute(
            &store,
            &scope_filter,
            Some(&self.checkout_id),
            parsed,
        )
        .map_err(|message| (-32603, message))?;
        tracing::info!(
            tool = "list_memory_conflicts",
            scope = scope_filter.workspace_id.as_str(),
            status = "ok",
            check_count = execution.response.conflicts.len(),
            "memory conflicts listed"
        );
        if let Some(capture) = &self.event_capture {
            let reasons =
                vec!["list_memory_conflicts".to_string(); execution.surfaced_memory_ids.len()];
            if let Err(error) =
                capture.record_memory_retrieved(&execution.surfaced_memory_ids, &reasons)
            {
                tracing::warn!(tool = "list_memory_conflicts", %error, "failed to capture conflict retrieval");
            }
        }
        serde_json::to_value(&execution.response)
            .map(wrap_tool_result)
            .map_err(|error| (-32603, format!("Serialization error: {error}")))
    }

    async fn load_working_memory_state(
        &self,
        task_id: &str,
    ) -> Result<Option<(WorkingMemoryState, Option<i64>)>, (i32, String)> {
        if let Some(state) = self
            .working_memory_states
            .lock()
            .await
            .get(task_id)
            .cloned()
        {
            return Ok(Some((state, None)));
        }

        let scope = CheckpointScope::new(
            self.workspace_root.to_string_lossy().to_string(),
            self.session_id.clone(),
            task_id.to_string(),
        );
        let checkpoint = self
            .memory_store
            .lock()
            .await
            .load_latest_working_memory_checkpoint(&scope)
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to load working memory checkpoint for `{task_id}`: {error}"),
                )
            })?;
        if let Some((checkpoint_id, state)) = checkpoint {
            self.working_memory_states
                .lock()
                .await
                .insert(task_id.to_string(), state.clone());
            return Ok(Some((state, Some(checkpoint_id))));
        }
        Ok(None)
    }

    fn build_implicit_working_memory_state(
        &self,
        task_id: &str,
        task_statement: Option<&str>,
        intent_hint: Option<&str>,
        focus_files: &[String],
    ) -> WorkingMemoryState {
        let statement = task_statement
            .filter(|value| !value.trim().is_empty())
            .or(intent_hint.filter(|value| !value.trim().is_empty()))
            .unwrap_or(task_id);
        let mut state = WorkingMemoryState::new(statement);
        self.apply_task_focus_to_state(&mut state, focus_files);
        state
    }

    fn apply_task_focus_to_state(&self, state: &mut WorkingMemoryState, focus_files: &[String]) {
        let workspace_id = self.workspace_root.to_string_lossy().to_string();
        for path in focus_files {
            let trimmed = path.trim();
            if trimmed.is_empty() {
                continue;
            }
            state.active_files.insert(lattice_core::identity::FileId {
                workspace_id: workspace_id.clone(),
                repo_relative_path: trimmed.to_string(),
                content_hash: "focus".to_string(),
            });
        }
    }

    async fn store_working_memory_snapshot(
        &self,
        task_id: &str,
        state: &WorkingMemoryState,
    ) -> String {
        let handle = self
            .store_context_handle(
                "inspect_working_memory",
                ExpandContextSeed {
                    query: Some(format!("inspect working memory {task_id}")),
                    files: Vec::new(),
                    symbols: Vec::new(),
                    tests: Vec::new(),
                    memories: Vec::new(),
                },
            )
            .await;
        self.working_memory_snapshots
            .lock()
            .await
            .insert(handle.legacy_handle.clone(), state.clone());
        handle.legacy_handle
    }

    async fn checkpoint_working_memory_state(
        &self,
        task_id: &str,
        state: &WorkingMemoryState,
        reason: &str,
        force: bool,
    ) -> Result<Option<i64>, (i32, String)> {
        let state_hash = serde_json::to_string(state).map_err(|error| {
            (
                -32603,
                format!("Failed to serialize working memory state: {error}"),
            )
        })?;
        if !force {
            let hashes = self.working_memory_checkpoint_hashes.lock().await;
            if hashes.get(task_id) == Some(&state_hash) {
                return Ok(None);
            }
        }
        let scope = CheckpointScope::new(
            self.workspace_root.to_string_lossy().to_string(),
            self.session_id.clone(),
            task_id.to_string(),
        );
        let checkpoint_id = self
            .memory_store
            .lock()
            .await
            .save_working_memory_checkpoint_for_scope(state, &format!("auto:{reason}"), &scope)
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to save working memory checkpoint for `{task_id}`: {error}"),
                )
            })?;
        self.working_memory_checkpoint_hashes
            .lock()
            .await
            .insert(task_id.to_string(), state_hash);
        Ok(Some(checkpoint_id))
    }

    #[cfg(test)]
    pub(crate) async fn remember_working_memory_state_for_test(
        &self,
        task_id: &str,
        state: WorkingMemoryState,
    ) {
        self.working_memory_states
            .lock()
            .await
            .insert(task_id.to_string(), state);
    }

    #[cfg(test)]
    pub(crate) async fn resolve_working_memory_snapshot_for_test(
        &self,
        handle: &str,
    ) -> Option<WorkingMemoryState> {
        self.working_memory_snapshots
            .lock()
            .await
            .get(handle)
            .cloned()
    }

    async fn tool_search_logic_flow(&self, args: &Value) -> Result<Value, (i32, String)> {
        let from_name = args["from"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: from".to_string()))?;
        let to_name = args["to"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: to".to_string()))?;
        let from_file = args["from_file"].as_str();
        let to_file = args["to_file"].as_str();
        let max_depth = (args["max_depth"].as_u64().unwrap_or(5) as usize).min(15);

        let engine = self.engine.lock().await;
        let all_nodes = engine.graph().all_nodes();

        // Find source symbol — supports exact, qualified (Class.method), and suffix matching
        let from_node = find_symbol_fuzzy(&all_nodes, from_name, from_file);
        // Find target symbol
        let to_node = find_symbol_fuzzy(&all_nodes, to_name, to_file);

        let (from_node, to_node) = match (from_node, to_node) {
            (Some(f), Some(t)) => (f, t),
            (None, _) => {
                return Ok(wrap_tool_result(json!({
                    "error": format!("Source symbol '{}' not found", from_name)
                })))
            }
            (_, None) => {
                return Ok(wrap_tool_result(json!({
                    "error": format!("Target symbol '{}' not found", to_name)
                })))
            }
        };

        let paths = engine
            .graph()
            .find_call_paths(&from_node.id, &to_node.id, max_depth, 10);

        let path_values: Vec<Value> = paths
            .iter()
            .map(|path| {
                json!(path
                    .iter()
                    .map(|n| json!({
                        "s": n.name,
                        "f": n.file,
                        "l": n.line,
                        "k": n.kind.short_code()
                    }))
                    .collect::<Vec<_>>())
            })
            .collect();

        Ok(wrap_tool_result(json!({
            "from": from_name,
            "to": to_name,
            "paths": path_values,
            "count": path_values.len()
        })))
    }

    // ── Daemon Method Handlers ────────────────────────────────────────

    /// Handle `lattice/file_symbols` — symbols in a specific file with dependent counts.
    async fn handle_file_symbols(&self, params: &Value) -> Result<Value, (i32, String)> {
        let file = params["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;

        let engine = self.engine.lock().await;
        let mut file_nodes = engine.file_symbols(file);
        file_nodes.sort_by(|left, right| {
            left.line
                .cmp(&right.line)
                .then_with(|| left.name.cmp(&right.name))
        });

        let symbols: Vec<Value> = file_nodes
            .iter()
            .map(|n| {
                let dependents = engine.graph().get_dependents(&n.id);
                let dependent_files: HashSet<&str> =
                    dependents.iter().map(|(d, _)| d.file.as_str()).collect();
                let dependent_file_count = dependent_files.len();

                json!({
                    "name": n.name,
                    "line": n.line,
                    "character": 0,
                    "kind": n.kind.short_code(),
                    "dependentCount": dependents.len(),
                    "dependentFileCount": dependent_file_count,
                    "fileCount": dependent_file_count
                })
            })
            .collect();

        Ok(json!({ "symbols": symbols }))
    }

    /// Handle `lattice/symbol_info` — detailed info about a single symbol.
    async fn handle_symbol_info(&self, params: &Value) -> Result<Value, (i32, String)> {
        let name = params["name"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: name".to_string()))?;
        let file = params["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;
        let _line = params["line"].as_u64().unwrap_or(0);

        let engine = self.engine.lock().await;
        let node = engine
            .graph()
            .all_nodes()
            .into_iter()
            .find(|n| n.name == name && n.file == file);

        match node {
            Some(n) => {
                let dependents = engine.graph().get_dependents(&n.id);
                let cross_repo_count = 0usize; // Cross-repo is 0 for single workspace

                // Top 3 callers: dependents that call this symbol
                let top_callers: Vec<String> = dependents
                    .iter()
                    .take(3)
                    .map(|(d, _)| format!("{}:{}", d.file, d.name))
                    .collect();

                Ok(json!({
                    "name": n.name,
                    "dependentCount": dependents.len(),
                    "crossRepoCount": cross_repo_count,
                    "topCallers": top_callers,
                    "lastModified": n.last_modified.to_string()
                }))
            }
            None => Err((-32602, format!("Symbol '{}' not found in '{}'", name, file))),
        }
    }

    /// Handle `lattice/dependents` — list of dependent symbols.
    async fn handle_dependents(&self, params: &Value) -> Result<Value, (i32, String)> {
        let name = params["name"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: name".to_string()))?;
        let file = params["file"]
            .as_str()
            .ok_or((-32602, "Missing required parameter: file".to_string()))?;

        let engine = self.engine.lock().await;
        let node = engine
            .graph()
            .all_nodes()
            .into_iter()
            .find(|n| n.name == name && n.file == file);

        match node {
            Some(n) => {
                let dependents = engine.graph().get_dependents(&n.id);
                let dep_values: Vec<Value> = dependents
                    .iter()
                    .map(|(dep, edge)| {
                        json!({
                            "name": dep.name,
                            "file": dep.file,
                            "line": dep.line,
                            "edge": format!("{:?}", edge)
                        })
                    })
                    .collect();

                Ok(json!(dep_values))
            }
            None => Err((-32602, format!("Symbol '{}' not found in '{}'", name, file))),
        }
    }

    /// Handle `lattice/clear_memory` or `lattice/clear` — clear all memories.
    async fn handle_clear_memory(&self) -> Result<Value, (i32, String)> {
        let store = self.memory_store.lock().await;
        let cleared = store
            .clear_all()
            .map_err(|e| (-32603, format!("Failed to clear memories: {}", e)))?;

        Ok(json!({
            "status": "ok",
            "cleared": cleared
        }))
    }

    /// Handle `lattice/reindex` — spawn background re-scan, return immediately.
    async fn handle_reindex(&self) -> Result<Value, (i32, String)> {
        if self
            .refresh_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(json!({
                "status": "already_running",
                "message": "A workspace refresh is already running or queued"
            }));
        }
        let workspace_roots = self.workspace_roots.clone();
        let indexer = Arc::clone(&self.indexer);
        let engine = Arc::clone(&self.engine);
        let graph_store = Arc::clone(&self.graph_store);
        let indexing = Arc::clone(&self.indexing);
        let embedding_engine = Arc::clone(&self.embedding_engine);
        let vector_index = self.vector_index.clone();
        let index_work = Arc::clone(&self.index_work);
        let refresh_running = Arc::clone(&self.refresh_running);
        let index_health = Arc::clone(&self.index_health);
        let parsed_cache_runtime = self.parsed_cache.clone();
        let workspace_key = self.workspace_root.to_string_lossy().to_string();
        let runtime_work = Arc::clone(&self.runtime_work);
        let task_work = runtime_work.begin();

        indexing.store(true, Ordering::Relaxed);
        tokio::spawn(async move {
            let _task_work = task_work;
            let index_permit = Arc::new(
                index_work
                    .acquire(workspace_key, "explicit_reindex")
                    .await
                    .expect("index work coordinator remains open for the process lifetime"),
            );
            let resource_budget = index_work.resource_budget();
            let manifest = load_incremental_manifest(&graph_store).await;
            let roots = workspace_roots.clone();
            let child_work = runtime_work.begin();
            let child_permit = Arc::clone(&index_permit);
            let incremental = match tokio::task::spawn_blocking(move || {
                let (_child_work, _child_permit) = (child_work, child_permit);
                build_incremental_index_for_roots_with_cache_budgeted(
                    &roots,
                    Some(&manifest),
                    HashMap::new(),
                    &parsed_cache_runtime,
                    Some(&resource_budget),
                )
            })
            .await
            {
                Ok(Ok(incremental)) => incremental,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "Explicit reindex deferred by resource admission; keeping the published graph");
                    index_health.mark_resource_limited(error.to_string());
                    indexing.store(false, Ordering::Relaxed);
                    refresh_running.store(false, Ordering::Release);
                    return;
                }
                Err(error) => {
                    tracing::error!(%error, "Reindex worker failed; keeping the previously published graph");
                    indexing.store(false, Ordering::Relaxed);
                    refresh_running.store(false, Ordering::Release);
                    return;
                }
            };

            let Some(incremental) = persist_incremental_cache(&graph_store, incremental).await
            else {
                indexing.store(false, Ordering::Relaxed);
                refresh_running.store(false, Ordering::Release);
                return;
            };
            let IncrementalIndexResult {
                graph: new_graph,
                parsed_files,
                file_index,
                index_report,
                ..
            } = incremental;
            index_health.replace_from_report(&index_report);
            {
                let mut idx = indexer.lock().await;
                idx.replace_shared_index(Arc::clone(&new_graph), parsed_files);
            }

            let mut eng = engine.lock().await;
            eng.update_graph_arc(std::sync::Arc::clone(&new_graph));
            drop(eng);
            // Answer from the new graph now; embeddings follow without the
            // index-work slot, giving way to any index work that starts.
            indexing.store(false, Ordering::Relaxed);
            drop(index_permit);

            if let (Some(embedding_engine), Some(vector_index)) =
                (embedding_engine.get(), vector_index.as_ref())
            {
                let graph_for_sync = Arc::clone(&new_graph);
                let embedding_for_sync = Arc::clone(embedding_engine);
                let vector_for_sync = Arc::clone(vector_index);
                let index_work_for_sync = Arc::clone(&index_work);
                let child_work = runtime_work.begin();
                match tokio::task::spawn_blocking(move || {
                    let _child_work = child_work;
                    crate::vector_sync::sync_full_graph_embeddings_paced(
                        &graph_for_sync,
                        embedding_for_sync.as_ref(),
                        vector_for_sync.as_ref(),
                        &|| index_work_for_sync.snapshot().active_jobs > 0,
                        crate::vector_sync::BACKGROUND_YIELD_POLL,
                    )
                })
                .await
                {
                    Ok(Ok(stats)) => tracing::info!(
                        mode = stats.mode,
                        implementation = stats.implementation,
                        graph_nodes = stats.graph_nodes,
                        nodes_considered = stats.nodes_considered,
                        embedded_nodes = stats.embedded_nodes,
                        failed_nodes = stats.failed_nodes,
                        payload_chars_total = stats.payload_chars_total,
                        payload_chars_avg = stats.payload_chars_avg,
                        payload_chars_max = stats.payload_chars_max,
                        elapsed_ms = stats.elapsed_ms as u64,
                        throughput_nodes_per_sec = stats.throughput_nodes_per_sec(),
                        "Reindex semantic sync complete"
                    ),
                    Ok(Err(err)) => {
                        tracing::warn!("Reindex graph updated but semantic sync failed: {}", err)
                    }
                    Err(err) => tracing::warn!("Reindex semantic sync worker failed: {}", err),
                }
            }

            indexing.store(false, Ordering::Relaxed);
            refresh_running.store(false, Ordering::Release);
            tracing::info!(
                "Reindex complete: {} files indexed, {} errors",
                file_index.len(),
                0
            );
        });

        Ok(json!({
            "status": "started",
            "message": "Re-index started in background"
        }))
    }
}

fn normalized_search_terms(value: &str) -> Vec<String> {
    value
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
        .filter_map(|term| {
            let term = term.trim().to_ascii_lowercase();
            (!term.is_empty()).then_some(term)
        })
        .collect()
}

fn search_node_match(
    pattern_lower: &str,
    pattern_terms: &[String],
    name: &str,
    file: &str,
) -> Option<(u8, &'static str)> {
    let name_lower = name.to_ascii_lowercase();
    let file_lower = file.to_ascii_lowercase();
    if name_lower == pattern_lower {
        return Some((5, "exact_name"));
    }
    if file_lower == pattern_lower || file_lower.ends_with(&format!("/{pattern_lower}")) {
        return Some((5, "exact_file"));
    }
    if name_lower.contains(pattern_lower) {
        return Some((4, "name_substring"));
    }
    if file_lower.contains(pattern_lower) {
        return Some((3, "file_substring"));
    }
    if !pattern_terms.is_empty()
        && pattern_terms
            .iter()
            .all(|term| name_lower.contains(term) || file_lower.contains(term))
    {
        return Some((2, "all_terms"));
    }
    None
}

fn status_snapshot_from_graph(graph: &CodeGraph, include_languages: bool) -> StatusSnapshot {
    let languages = include_languages.then(|| {
        let mut counts = std::collections::HashMap::new();
        for node in graph.all_nodes() {
            *counts.entry(format!("{:?}", node.language)).or_insert(0) += 1;
        }
        counts
    });

    StatusSnapshot {
        stats: graph.stats(),
        languages,
    }
}

fn indexing_workflow_response(tool_name: &str, query: &str, reason: &str) -> Value {
    let overview = if reason == "branch_switch" {
        "The workspace branch changed and no eligible published graph is available yet; check status and retry after refresh completes."
    } else if reason == "workspace_change" {
        "The workspace changed substantially and no eligible published graph is available yet; check status and retry after refresh completes."
    } else {
        "Indexing is in progress and no eligible published graph is available yet; check status and retry after refresh completes."
    };
    json!({
        "query": query,
        "overview": overview,
        "indexing": true,
        "reason": reason,
        "partial": true,
        "partial_reason": "index_unavailable",
        "result_set_state": "not_evaluated",
        "completed_stages": [],
        "last_completed_stage": Value::Null,
        "omitted_stages": ["anchors", "lexical_structural", "graph_expansion", "semantic", "repository_memory", "shared_memory"],
        "freshness": {
            "state": "unavailable",
            "served_snapshot": false,
            "reason": reason,
        },
        "primary_files": [],
        "symbols": [],
        "tests": [],
        "rationale": [
            if reason == "branch_switch" {
                format!("{tool_name} returned a bounded response because the workspace branch changed and the previous graph may point at the wrong branch.")
            } else if reason == "workspace_change" {
                format!("{tool_name} returned a bounded response because the workspace changed substantially and the previous graph may be stale.")
            } else {
                format!("{tool_name} returned a bounded indexing response instead of waiting on the graph lock.")
            }
        ],
        "suggested_expand": {
            "focus": "index_status",
            "reason": if reason == "branch_switch" {
                "Check index_status, then retry once the branch-refresh publish completes."
            } else if reason == "workspace_change" {
                "Check index_status, then retry once the workspace-refresh publish completes."
            } else {
                "Check index_status, then retry the workflow once the graph is ready."
            }
        }
    })
}

fn busy_query_workflow_response(tool_name: &str, query: &str) -> Value {
    json!({
        "query": query,
        "overview": "The bounded query workers are busy; retry shortly. Status and exact structural search remain available.",
        "partial": true,
        "reason": "query_capacity",
        "primary_files": [],
        "symbols": [],
        "tests": [],
        "rationale": [
            format!("{tool_name} returned immediately instead of creating unbounded CPU work or blocking latency-sensitive daemon operations.")
        ],
        "suggested_expand": {
            "focus": "retry",
            "reason": "Retry after an active context query completes."
        }
    })
}

const COMPLETED_RETRIEVAL_STAGES: &[&str] = &[
    "anchors",
    "lexical_structural",
    "graph_expansion",
    "semantic",
    "repository_memory",
    "shared_memory",
];

fn attach_retrieval_completion_metadata(
    value: &mut Value,
    control: Option<request_control::RequestControl>,
) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if object.contains_key("partial") {
        return;
    }
    let deadline_reached = control
        .as_ref()
        .is_some_and(request_control::RequestControl::deadline_reached);
    let has_results = [
        "pivots",
        "ranked_pivots",
        "context",
        "relevant_context",
        "primary_files",
        "pf",
        "key_files",
        "suspects",
        "memory_highlights",
        "memories",
        "mh",
        "mm",
    ]
    .iter()
    .any(|field| {
        object
            .get(*field)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    });
    object.insert("partial".to_string(), Value::Bool(deadline_reached));
    object.insert(
        "result_set_state".to_string(),
        Value::String(
            if has_results {
                "complete"
            } else {
                "complete_no_matches"
            }
            .to_string(),
        ),
    );
    object.insert(
        "completed_stages".to_string(),
        Value::Array(
            COMPLETED_RETRIEVAL_STAGES
                .iter()
                .map(|stage| json!(stage))
                .collect(),
        ),
    );
    object.insert(
        "last_completed_stage".to_string(),
        Value::String("shared_memory".to_string()),
    );
    object.insert("omitted_stages".to_string(), Value::Array(Vec::new()));
    if deadline_reached {
        object.insert(
            "partial_reason".to_string(),
            Value::String("deadline".to_string()),
        );
        object.insert(
            "result_set_state".to_string(),
            Value::String("ranked_so_far".to_string()),
        );
    }
}

/// Q2 opt-in: route the `context` tool through the principled retrieval_v1
/// ranker instead of the heuristic engine. Default OFF. Enabled with
/// `LATTICE_RETRIEVAL_V1_FOR_CONTEXT=1`. See the Q2/R2 design doc for the
/// phased rollout toward making this the default.
fn retrieval_v1_for_context_enabled() -> bool {
    matches!(
        std::env::var("LATTICE_RETRIEVAL_V1_FOR_CONTEXT")
            .ok()
            .as_deref(),
        Some("1") | Some("true")
    )
}

fn attach_query_progress_metadata(value: &mut Value, progress: &QueryProgress) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let completed = progress
        .completed_stages
        .iter()
        .map(|stage| Value::String(stage.as_str().to_string()))
        .collect::<Vec<_>>();
    let last_completed_stage = completed.last().cloned().unwrap_or(Value::Null);
    let omitted_stages = COMPLETED_RETRIEVAL_STAGES
        .iter()
        .filter(|stage| {
            !progress
                .completed_stages
                .iter()
                .any(|completed| completed.as_str() == **stage)
        })
        .map(|stage| Value::String((*stage).to_string()))
        .collect::<Vec<_>>();
    object.insert(
        "partial".to_string(),
        Value::Bool(progress.deadline_reached),
    );
    object.insert(
        "result_set_state".to_string(),
        Value::String(
            if progress.deadline_reached {
                if progress.completed_stages.is_empty() {
                    "not_evaluated"
                } else {
                    "ranked_so_far"
                }
            } else {
                "complete"
            }
            .to_string(),
        ),
    );
    object.insert("completed_stages".to_string(), Value::Array(completed));
    object.insert("last_completed_stage".to_string(), last_completed_stage);
    object.insert("omitted_stages".to_string(), Value::Array(omitted_stages));
    if progress.deadline_reached {
        object.insert(
            "partial_reason".to_string(),
            Value::String("deadline".to_string()),
        );
    }
}

/// Pending files an answer names; the count covers the rest.
const INDEX_PENDING_FILES_SHOWN: usize = 3;

/// What an answer was computed from: the working tree (uncommitted edits
/// included) on a branch at a commit, how long ago the index changed, and
/// saved files not yet indexed.
fn index_freshness_value(
    head_ref: Option<&str>,
    head_oid: Option<&str>,
    freshness: &crate::index_health::IndexFreshness,
) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("source".into(), json!("working tree"));
    if let Some(branch) = head_ref.map(|r| r.strip_prefix("refs/heads/").unwrap_or(r)) {
        object.insert("branch".into(), json!(branch));
    }
    if let Some(oid) = head_oid {
        object.insert(
            "commit".into(),
            json!(oid.chars().take(7).collect::<String>()),
        );
    }
    if let Some(age) = freshness.updated_secs_ago {
        object.insert("updated_s_ago".into(), json!(age));
    }
    object.insert("pending".into(), json!(freshness.pending));
    if !freshness.pending_files.is_empty() {
        object.insert("pending_files".into(), json!(freshness.pending_files));
    }
    Value::Object(object)
}

/// One Markdown line for [`index_freshness_value`].
fn markdown_index_line(index: &Value) -> Option<String> {
    let index = index.as_object()?;
    // Bounded: the default Markdown answer has a 2,000-byte contract.
    let branch = index.get("branch").and_then(Value::as_str).map(|branch| {
        if branch.chars().count() > 24 {
            format!("{}…", branch.chars().take(23).collect::<String>())
        } else {
            branch.to_string()
        }
    });
    let mut line = "- Index: working tree".to_string();
    match (branch, index.get("commit").and_then(Value::as_str)) {
        (Some(branch), Some(commit)) => line.push_str(&format!(" at {branch}@{commit}")),
        (Some(branch), None) => line.push_str(&format!(" at {branch}")),
        (None, Some(commit)) => line.push_str(&format!(" at detached@{commit}")),
        (None, None) => {}
    }
    if let Some(age) = index.get("updated_s_ago").and_then(Value::as_u64) {
        line.push_str(&format!(" ({age} s ago)"));
    }
    let pending = index.get("pending").and_then(Value::as_u64).unwrap_or(0);
    line.push_str(&format!(", {pending} pending"));
    let files: Vec<&str> = index
        .get("pending_files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !files.is_empty() {
        let mut named = files
            .iter()
            .map(|file| format!("`{file}`"))
            .collect::<Vec<_>>()
            .join(", ");
        if pending as usize > files.len() {
            named.push_str(&format!(", +{} more", pending as usize - files.len()));
        }
        line.push_str(&format!("; read directly: {named}"));
    }
    Some(line)
}

fn attach_indexing_freshness(value: &mut Value, snapshot_id: u64) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.insert("indexing".to_string(), Value::Bool(true));
    object.insert(
        "freshness".to_string(),
        json!({
            "state": "refreshing",
            "served_snapshot": true,
            "snapshot_id": snapshot_id,
            "reason": "reindex",
        }),
    );
    object.insert(
        "freshness_banner".to_string(),
        Value::String("Index refresh is in progress; results use the last published snapshot and may be stale.".to_string()),
    );
}

/// A reload after an idle unload takes a few seconds; a first index takes
/// longer (about 20 s on a 2,000-symbol repository). A tool call arriving
/// then waits for it, up to this bound, rather than returning an empty
/// answer. Status, initialize and tools/list never wait.
pub const DEFAULT_BOOTSTRAP_WAIT_SECS: u64 = 30;

/// `LATTICE_BOOTSTRAP_WAIT_SECS`: the same bound the daemon applies to a
/// workspace load in progress.
fn first_graph_wait_from_env() -> std::time::Duration {
    std::env::var("LATTICE_BOOTSTRAP_WAIT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(std::time::Duration::from_secs)
        .unwrap_or(std::time::Duration::from_secs(DEFAULT_BOOTSTRAP_WAIT_SECS))
}

const FIRST_GRAPH_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Tools that read the code graph. Memory tools and status answer without it.
fn tool_reads_graph(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "context" | "prepare_change" | "impact" | "diagnose" | "search"
    )
}

fn workflow_graph_is_empty(graph: &CodeGraph) -> bool {
    graph.stats().node_count == 0
}

fn git_intelligence_view(snapshot: Option<&McpGitIntelligenceSnapshot>) -> GitIntelligenceView<'_> {
    snapshot.map_or_else(GitIntelligenceView::unavailable, |published| {
        GitIntelligenceView::from_snapshot(published.snapshot.as_ref(), published.is_fresh)
    })
}

/// Builds the richest health fact index a request may obtain in process.
///
/// # Published generations first
///
/// Every family the health facts runtime has already published is taken from
/// the in-memory handoff, which costs one `Arc` clone. A family with no active
/// generation — a cold start, or a store whose publication has not completed —
/// falls back to deriving it from the live graph, which is a whole-graph pass
/// and exactly what every request did before the handoff existed. The fallback
/// is per family, so a partial publication degrades to "slower for that one
/// family", never to "unavailable".
///
/// Graph, test-proximity and dead-symbol facts are pure functions of the graph
/// the engine already holds, so the fallback can derive them without touching
/// the filesystem. Git facts come from the git runtime's own snapshot, and only
/// when that snapshot is usable — a stale window must not rank files.
///
/// Complexity facts have no fallback and never will: producing them means
/// re-parsing file contents, and request handling must not do that (see the
/// `git_intelligence` field on `McpHandler`). Until a generation is published
/// they stay absent and are reported through `inputs_missing` on every score,
/// which widens the band rather than letting a file read as simple because
/// nobody measured it. A published generation is the only way they become
/// available at runtime (`docs/architecture/2026-08-13-health-engine.md`).
fn health_fact_index(
    graph: &CodeGraph,
    git: Option<&McpGitIntelligenceSnapshot>,
    published: Option<&PublishedHealthFacts>,
    index_complete: bool,
) -> HealthFactIndex {
    let mut builder = HealthFactIndex::builder();

    builder = match published.and_then(|facts| facts.graph.clone()) {
        Some(snapshot) => builder.with_shared_graph_facts(snapshot),
        None => {
            builder.with_graph_facts(GraphFactProducer::default().produce(graph, index_complete))
        }
    };

    builder = match published.and_then(|facts| facts.test_proximity.clone()) {
        Some(snapshot) => builder.with_shared_test_proximity_facts(snapshot),
        None => builder.with_test_proximity_facts(
            TestProximityFactProducer::default().produce(graph, index_complete),
        ),
    };

    builder = match published.and_then(|facts| facts.dead_symbols.clone()) {
        Some(snapshot) => builder.with_shared_dead_symbol_facts(snapshot),
        None => builder.with_dead_symbol_facts(DeadSymbolFactProducer::default().produce(
            graph,
            &DeadSymbolExclusionInputs::default(),
            index_complete,
        )),
    };

    if let Some(facts) = published.and_then(|facts| facts.complexity.clone()) {
        builder = builder.with_shared_complexity_facts(facts);
    }

    if let Some(snapshot) = git_intelligence_view(git).usable_file_history_snapshot() {
        builder = builder.with_git_intelligence(snapshot.clone());
    }
    builder.build()
}

fn enrich_context_bundle_with_git_intelligence(
    bundle: &mut WorkflowBundle,
    snapshot: Option<&McpGitIntelligenceSnapshot>,
    health: Option<&HealthFactIndex>,
) {
    let view = git_intelligence_view(snapshot);
    let evidence = bundle
        .ranked_pivots
        .iter()
        .filter_map(|pivot| {
            let evidence =
                secondary_ranking_evidence(view, pivot.file.as_deref()?, pivot.symbol.as_deref())?;
            Some(json!({
                "file": pivot.file,
                "symbol": pivot.symbol,
                "evidence": evidence,
            }))
        })
        .collect::<Vec<_>>();
    attach_git_intelligence_presentation(
        &mut bundle.structured_payload,
        json!({
            "generation": snapshot.map(|published| published.generation),
            "metadata": view.metadata(),
            "secondary_ranking_evidence": evidence,
        }),
    );
    // The subsystem this response describes is the files it ranked, so that is
    // the scope health covers. Ordering is untouched: `context` ranks by
    // retrieval relevance and the git contract's tie-break-only rule still
    // governs retrieval ranking.
    let change_set: Vec<String> = bundle
        .ranked_pivots
        .iter()
        .filter_map(|pivot| pivot.file.clone())
        .collect();
    let presentation = change_set_health_presentation(health, change_set);
    attach_health_presentation(&mut bundle.structured_payload, presentation);
}

fn enrich_impact_bundle_with_git_intelligence<I, S>(
    bundle: &mut WorkflowBundle,
    snapshot: Option<&McpGitIntelligenceSnapshot>,
    health: Option<&HealthFactIndex>,
    changed_paths: I,
) where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let view = git_intelligence_view(snapshot);
    let changed: Vec<String> = changed_paths
        .into_iter()
        .map(|path| path.as_ref().to_string())
        .collect();
    order_impact_pivots_within_primary_tiers(health, &mut bundle.ranked_pivots);
    let advisory = missing_cochange_partners(view, &changed);
    attach_git_intelligence_presentation(
        &mut bundle.structured_payload,
        json!({
            "generation": snapshot.map(|published| published.generation),
            "impact_advisory": advisory,
        }),
    );
    attach_impact_health_presentation(&mut bundle.structured_payload, health, &changed);
}

/// Attaches the `impact` health section: the ranked change set with its
/// evidence, plus the changed files measured to have no edge-linked test.
///
/// Spec H4.2. The section covers the diff's own files only; `impact` already
/// ranks everything else and health must not balloon into every path a response
/// happens to mention.
fn attach_impact_health_presentation(
    payload: &mut Value,
    health: Option<&HealthFactIndex>,
    changed_paths: &[String],
) {
    let section = health_section(health, changed_paths, MAX_HEALTH_SECTION_FILES);
    let untested = untested_changes(health, changed_paths);
    let mut presentation = serde_json::to_value(&section).unwrap_or_else(|_| json!({}));
    if let Some(object) = presentation.as_object_mut() {
        object.insert("untested_changes".to_string(), json!(untested));
    }
    attach_health_presentation(payload, presentation);
}

/// The bounded `health` section for `context` and `prepare_change` (spec
/// H4.3), as a payload value.
///
/// `change_set` is the files the response itself proposes to change or
/// describes as the subsystem — never every file the response happens to
/// mention. Capped at [`MAX_HEALTH_SECTION_FILES`]; when facts are unavailable
/// the section is still emitted, carrying its availability metadata, so an
/// agent can tell an unmeasured file from a low-risk one.
fn change_set_health_presentation<I, S>(health: Option<&HealthFactIndex>, change_set: I) -> Value
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let section = health_section(health, change_set, MAX_HEALTH_SECTION_FILES);
    serde_json::to_value(&section).unwrap_or_else(|_| json!({}))
}

/// The change set a `prepare_change` or `context` bundle proposes.
///
/// The primary files are the response's own answer to "what does this task
/// touch", so scoping health to them is what keeps the section from spreading
/// to unrelated files.
fn task_bundle_change_set(bundle: &lattice_core::intelligence::TaskBundle) -> Vec<String> {
    bundle
        .primary_files
        .iter()
        .map(|file| file.file.clone())
        .collect()
}

/// Inserts the `health` section into a structured payload.
///
/// Mirrors `attach_git_intelligence_presentation`: health is a top-level
/// section of the response, never folded into another verb's payload.
fn attach_health_presentation(payload: &mut Value, presentation: Value) {
    if !payload.is_object() {
        let original = std::mem::take(payload);
        *payload = json!({ "result": original });
    }
    if let Some(object) = payload.as_object_mut() {
        object.insert("health".to_string(), presentation);
    }
}

fn enrich_impact_tool_result_with_git_intelligence(
    result: &mut Value,
    snapshot: Option<&McpGitIntelligenceSnapshot>,
    health: Option<&HealthFactIndex>,
    changed_paths: &[String],
) {
    let view = git_intelligence_view(snapshot);
    let advisory = missing_cochange_partners(view, changed_paths);
    let mut payload = unwrap_tool_text_json(result).unwrap_or_else(|| result.clone());
    attach_git_intelligence_presentation(
        &mut payload,
        json!({
            "generation": snapshot.map(|published| published.generation),
            "impact_advisory": advisory,
        }),
    );
    attach_impact_health_presentation(&mut payload, health, changed_paths);
    // The non-blocking edit warning. Same bounds as the hotspot warning it
    // supersedes -- top decile, at most five files, silent whenever the
    // evidence is missing -- but it cites the band and the fact that drove it
    // rather than a commit count a reader cannot act on without the window.
    let warnings = select_health_warnings(health, changed_paths);
    if !warnings.is_empty() {
        if let Some(section) = payload
            .as_object_mut()
            .and_then(|object| object.get_mut("health"))
            .and_then(Value::as_object_mut)
        {
            section.insert("warnings".to_string(), json!(warnings));
        }
    }
    *result = wrap_tool_result(payload);
}

/// Orders impact pivots inside each graph-distance tier by `defect_risk`.
///
/// The tiers themselves are the graph's, and are never crossed: this only
/// permutes pivots that already share a score. Within a tier the health bundle
/// is the ordering key, superseding the hotspot tie-break
/// (`docs/architecture/2026-08-13-git-intelligence.md`, § "Consumer contracts →
/// impact"). History still reaches the primary ordering, but only through a
/// score that carries its own evidence, never as a bare count.
fn order_impact_pivots_within_primary_tiers(
    health: Option<&HealthFactIndex>,
    pivots: &mut Vec<workflow_v2::Pivot>,
) {
    let original = std::mem::take(pivots);
    let mut ordered = Vec::with_capacity(original.len());
    let mut start = 0;
    while start < original.len() {
        let score = original[start].score.to_bits();
        let end = original[start..]
            .iter()
            .position(|pivot| pivot.score.to_bits() != score)
            .map_or(original.len(), |offset| start + offset);
        let mut tier = original[start..end]
            .iter()
            .cloned()
            .map(|pivot| HealthImpactCandidate {
                stable_key: format!(
                    "{}\0{}\0{}",
                    pivot.file.as_deref().unwrap_or_default(),
                    pivot.symbol.as_deref().unwrap_or(&pivot.label),
                    pivot.line.unwrap_or_default()
                ),
                file_path: pivot.file.clone(),
                candidate: pivot,
            })
            .collect::<Vec<_>>();
        order_impact_within_tier_by_defect_risk(health, &mut tier);
        ordered.extend(tier.into_iter().map(|candidate| candidate.candidate));
        start = end;
    }
    *pivots = ordered;
}

/// The files a response's `health` section actually named.
///
/// Only paths the reader was shown count: the section's ranked files, its
/// untested-change entries and its edit warnings. A file the response merely
/// mentioned elsewhere was not health evidence and must not be credited as
/// though it were.
fn health_cited_files_from_tool_result(result: &Value) -> Vec<String> {
    let payload = unwrap_tool_text_json(result).unwrap_or_else(|| result.clone());
    let Some(object) = payload.as_object() else {
        return Vec::new();
    };
    let Some(health) = health_presentation(object).and_then(Value::as_object) else {
        return Vec::new();
    };

    let mut files: Vec<String> = Vec::new();
    let mut push = |value: Option<&Value>| {
        for entry in value.and_then(Value::as_array).unwrap_or(&Vec::new()) {
            if let Some(path) = entry.get("path").and_then(Value::as_str) {
                let path = path.trim();
                if !path.is_empty() && !files.iter().any(|seen| seen == path) {
                    files.push(path.to_string());
                }
            }
        }
    };
    push(object_get(health, &["files", "fs"]));
    push(health.get("untested_changes"));
    push(health.get("warnings"));
    files
}

fn attach_git_intelligence_presentation(payload: &mut Value, presentation: Value) {
    if !payload.is_object() {
        let original = std::mem::take(payload);
        *payload = json!({ "result": original });
    }
    if let Some(object) = payload.as_object_mut() {
        object.insert("git_intelligence".to_string(), presentation);
    }
}

fn apply_lsp_edge_to_graph(
    graph: &mut lattice_core::graph::CodeGraph,
    edge: &Value,
    added: &mut usize,
    skipped: &mut usize,
    skip_reasons: &mut Vec<Value>,
) {
    let from_name = edge["from_name"].as_str().unwrap_or("");
    let from_file = edge["from_file"].as_str().unwrap_or("");
    let to_name = edge["to_name"].as_str().unwrap_or("");
    let to_file = edge["to_file"].as_str().unwrap_or("");
    let kind_str = edge["kind"].as_str().unwrap_or("Calls");

    let edge_kind = match kind_str {
        "Calls" | "C" => lattice_core::graph::model::EdgeKind::Calls,
        "Imports" | "I" => lattice_core::graph::model::EdgeKind::Imports,
        "TypeRef" | "T" => lattice_core::graph::model::EdgeKind::TypeRef,
        "Implements" | "M" => lattice_core::graph::model::EdgeKind::Implements,
        "Extends" | "E" => lattice_core::graph::model::EdgeKind::Extends,
        _ => lattice_core::graph::model::EdgeKind::Calls,
    };

    let from_id = graph
        .all_nodes()
        .iter()
        .find(|n| n.name == from_name && n.file == from_file)
        .map(|n| n.id.clone());
    let to_id = graph
        .all_nodes()
        .iter()
        .find(|n| n.name == to_name && n.file == to_file)
        .map(|n| n.id.clone());

    match (from_id, to_id) {
        (Some(fid), Some(tid)) => {
            graph.add_edge(&fid, &tid, edge_kind);
            *added += 1;
        }
        (None, None) => {
            skip_reasons.push(json!({
                "from": from_name, "to": to_name,
                "reason": format!("both '{}::{}' and '{}::{}' not found in graph", from_file, from_name, to_file, to_name)
            }));
            *skipped += 1;
        }
        (None, Some(_)) => {
            skip_reasons.push(json!({
                "from": from_name, "to": to_name,
                "reason": format!("source '{}::{}' not found in graph", from_file, from_name)
            }));
            *skipped += 1;
        }
        (Some(_), None) => {
            skip_reasons.push(json!({
                "from": from_name, "to": to_name,
                "reason": format!("target '{}::{}' not found in graph", to_file, to_name)
            }));
            *skipped += 1;
        }
    }
}

#[async_trait::async_trait]
impl RequestHandler for McpHandler {
    async fn handle(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, (i32, String)> {
        match method {
            "initialize" => {
                self.remember_client_info(&params).await;
                Ok(Self::protocol_initialize_response())
            }
            "tools/list" => Ok(Self::agent_tools_list_response()),
            "tools/call" => self.handle_agent_tools_call(&params).await,
            "lattice/tools/list_all" => Ok(self.handle_tools_list()),
            "lattice/tool_call" | "lattice/tools/call" => self.handle_tools_call(&params).await,
            "ping" => Ok(json!({})),
            "lattice/status" => {
                let is_indexing = self.is_indexing();
                let snapshot = self.current_status_snapshot(false).await;
                let memory_store = self.memory_store_status().await;
                Ok(json!({
                    "status": if is_indexing { "indexing" } else { "ready" },
                    "version": env!("CARGO_PKG_VERSION"),
                    "workspace": self.workspace_root.to_string_lossy(),
                    "nodes": snapshot.stats.node_count,
                    "edges": snapshot.stats.edge_count,
                    "files": snapshot.stats.file_count,
                    "index_work": self.index_work.snapshot(),
                    "memory_store": memory_store
                }))
            }
            "lattice/reindex" => self.handle_reindex().await,
            "lattice/file_symbols" => self.handle_file_symbols(&params).await,
            "lattice/symbol_info" => self.handle_symbol_info(&params).await,
            "lattice/dependents" => self.handle_dependents(&params).await,
            "lattice/clear_memory" | "lattice/clear" => self.handle_clear_memory().await,
            // MCP notifications — acknowledge silently
            "notifications/initialized"
            | "notifications/cancelled"
            | "notifications/progress"
            | "notifications/roots/list_changed" => Ok(json!({})),
            _ => Err((-32601, format!("Method not found: {}", method))),
        }
    }
}

// ── Helper Functions ──────────────────────────────────────────────────

fn memory_store_status_value(availability: &MemoryStoreAvailability) -> Value {
    match availability {
        MemoryStoreAvailability::Persistent { path } => json!({
            "status": "available",
            "kind": "persistent",
            "path": path,
        }),
        MemoryStoreAvailability::InMemory => json!({
            "status": "available",
            "kind": "in_memory",
        }),
        MemoryStoreAvailability::Unavailable { path, kind, reason } => json!({
            "status": "unavailable",
            "kind": memory_store_failure_kind_label(kind),
            "path": path,
            "reason": reason,
            "recovery": memory_store_recovery_action(kind, path),
        }),
    }
}

fn memory_store_failure_kind_label(kind: &MemoryStoreFailureKind) -> &'static str {
    match kind {
        MemoryStoreFailureKind::Busy => "busy",
        MemoryStoreFailureKind::AccessDenied => "access_denied",
        MemoryStoreFailureKind::Full => "full",
        MemoryStoreFailureKind::UnsupportedSchema => "unsupported_schema",
        MemoryStoreFailureKind::Corrupt => "corrupt",
        MemoryStoreFailureKind::Other => "other",
    }
}

fn memory_store_recovery_action(kind: &MemoryStoreFailureKind, path: &Path) -> String {
    let path = path.display();
    match kind {
        MemoryStoreFailureKind::Busy => format!(
            "Wait for the process holding {path} to finish, then retry; do not delete the database."
        ),
        MemoryStoreFailureKind::AccessDenied => format!(
            "Restore read/write permission for {path} and its parent directory, then retry."
        ),
        MemoryStoreFailureKind::Full => {
            "Free disk space on the volume containing the memory database, then retry.".to_string()
        }
        MemoryStoreFailureKind::UnsupportedSchema => format!(
            "Upgrade Lattice to a version that supports {path}; preserve the database before any migration."
        ),
        MemoryStoreFailureKind::Corrupt => format!(
            "Preserve {path}, restore it from a known-good backup or run the documented recovery procedure, then retry."
        ),
        MemoryStoreFailureKind::Other => format!(
            "Inspect the reported storage error for {path}, correct the filesystem or SQLite condition, then retry."
        ),
    }
}

/// Find a symbol by name with fuzzy matching.
/// Supports:
///   1. Exact match: "TokenBlacklist.is_blacklisted"
///   2. Suffix match: "is_blacklisted" matches "TokenBlacklist.is_blacklisted"
///   3. Unqualified match: "is_blacklisted" matches the method name part
/// Optional file filter narrows results.
fn find_symbol_fuzzy<'a>(
    nodes: &'a [&lattice_core::graph::model::GraphNode],
    name: &str,
    file_filter: Option<&str>,
) -> Option<&'a lattice_core::graph::model::GraphNode> {
    let matches_file =
        |n: &&lattice_core::graph::model::GraphNode| file_filter.map_or(true, |f| n.file == f);

    // 1. Exact match
    if let Some(node) = nodes.iter().find(|n| n.name == name && matches_file(n)) {
        return Some(node);
    }

    // 2. Suffix match: "is_blacklisted" matches "TokenBlacklist.is_blacklisted"
    let dot_suffix = format!(".{}", name);
    if let Some(node) = nodes
        .iter()
        .find(|n| n.name.ends_with(&dot_suffix) && matches_file(n))
    {
        return Some(node);
    }

    // 3. Case-insensitive exact match
    let name_lower = name.to_lowercase();
    if let Some(node) = nodes
        .iter()
        .find(|n| n.name.to_lowercase() == name_lower && matches_file(n))
    {
        return Some(node);
    }

    // 4. Case-insensitive suffix match
    let dot_suffix_lower = format!(".{}", name_lower);
    nodes
        .iter()
        .find(|n| n.name.to_lowercase().ends_with(&dot_suffix_lower) && matches_file(n))
        .copied()
}

fn parse_string_array(args: &Value, key: &str) -> Vec<String> {
    args[key]
        .as_array()
        .map(|values| {
            values
                .iter()
                .filter_map(|value| value.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn clone_object_value(value: &Value) -> Value {
    value
        .as_object()
        .map(|object| Value::Object(object.clone()))
        .unwrap_or_else(|| json!({}))
}

fn set_value(value: &mut Value, key: &str, item: Value) {
    if let Some(object) = value.as_object_mut() {
        object.insert(key.to_string(), item);
    }
}

fn set_string(value: &mut Value, key: &str, item: &str) {
    set_value(value, key, Value::String(item.to_string()));
}

fn remove_key(value: &mut Value, key: &str) {
    if let Some(object) = value.as_object_mut() {
        object.remove(key);
    }
}

fn first_string(args: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| args[*key].as_str().map(ToString::to_string))
}

fn copy_first_string(value: &mut Value, args: &Value, keys: &[&str], destination: &str) {
    if value[destination].as_str().is_some() {
        return;
    }
    if let Some(item) = first_string(args, keys) {
        set_string(value, destination, &item);
    }
}

fn normalize_target_fields(value: &mut Value, args: &Value) {
    match &args["target"] {
        Value::Object(target) => {
            for key in ["name", "file", "diff"] {
                if value[key].is_null() {
                    if let Some(item) = target.get(key).cloned() {
                        set_value(value, key, item);
                    }
                }
            }
            if value["files"].is_null() {
                if let Some(item) = target.get("files").cloned() {
                    set_value(value, "files", item);
                }
            }
            if value["symbols"].is_null() {
                if let Some(item) = target.get("symbols").cloned() {
                    set_value(value, "symbols", item);
                }
            }
        }
        Value::String(target) => {
            if value["name"].is_null() && !target.contains('\n') && !target.contains("diff --git") {
                set_string(value, "name", target);
                if value["symbols"].is_null() {
                    set_value(value, "symbols", json!([target]));
                }
            }
            if value["diff"].is_null() && (target.contains('\n') || target.contains("diff --git")) {
                set_string(value, "diff", target);
            }
        }
        _ => {}
    }
    if !value["file"].is_null() && value["files"].is_null() {
        if let Some(file) = value["file"].as_str() {
            set_value(value, "files", json!([file]));
        }
    }
    if !value["name"].is_null() && value["symbols"].is_null() {
        if let Some(name) = value["name"].as_str() {
            set_value(value, "symbols", json!([name]));
        }
    }
}

fn unwrap_tool_text_json(value: &Value) -> Option<Value> {
    value
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str(text).ok())
}

fn parse_requested_bundle_mode(args: &Value) -> RequestedBundleMode {
    match args["mode"].as_str().unwrap_or("auto") {
        "full" => RequestedBundleMode::Full,
        "compact" => RequestedBundleMode::Compact,
        _ => RequestedBundleMode::Auto,
    }
}

fn parse_workflow_response_options(args: &Value) -> Result<WorkflowResponseOptions, (i32, String)> {
    let budget = match args["budget"].as_str() {
        Some("tiny") => WorkflowBudget::Tiny,
        Some("compact") => WorkflowBudget::Compact,
        Some("full") => WorkflowBudget::Full,
        _ => WorkflowBudget::Auto,
    };
    let wire_format = match args["wire_format"].as_str() {
        Some("dense") => WorkflowWireFormat::Dense,
        Some("standard") => WorkflowWireFormat::Standard,
        _ => WorkflowWireFormat::Auto,
    };
    let render = match args["render"].as_str() {
        Some("json") => WorkflowRenderMode::Json,
        Some("markdown") | None => WorkflowRenderMode::Markdown,
        Some(render) => {
            return Err((
                -32602,
                format!("Invalid render value: {render}. Expected 'markdown' or 'json'."),
            ));
        }
    };
    let max_tokens = args["max_tokens"]
        .as_u64()
        .map(|value| (value as usize).clamp(80, 4000));

    Ok(WorkflowResponseOptions {
        budget,
        max_tokens,
        wire_format,
        render,
    })
}

fn select_task_bundle_mode(
    requested: RequestedBundleMode,
    compact: &TaskBundle,
) -> (BundleMode, String) {
    match requested {
        RequestedBundleMode::Compact => (BundleMode::Compact, "requested compact mode".to_string()),
        RequestedBundleMode::Full => (BundleMode::Full, "requested full mode".to_string()),
        RequestedBundleMode::Auto => {
            if let Some(reason) = task_bundle_widen_reason(compact) {
                (
                    BundleMode::Full,
                    format!("widened automatically because {}", reason),
                )
            } else {
                (
                    BundleMode::Compact,
                    "kept compact because likely edit anchors were already strong".to_string(),
                )
            }
        }
    }
}

fn select_plan_edit_mode(
    requested: RequestedBundleMode,
    compact: &PlanEditBundle,
) -> (BundleMode, String) {
    match requested {
        RequestedBundleMode::Compact => (BundleMode::Compact, "requested compact mode".to_string()),
        RequestedBundleMode::Full => (BundleMode::Full, "requested full mode".to_string()),
        RequestedBundleMode::Auto => {
            if let Some(reason) = plan_edit_widen_reason(compact) {
                (
                    BundleMode::Full,
                    format!("widened automatically because {}", reason),
                )
            } else {
                (
                    BundleMode::Compact,
                    "kept compact because the edit plan already mapped to concrete patch anchors"
                        .to_string(),
                )
            }
        }
    }
}

fn select_trace_scenario_mode(
    requested: RequestedBundleMode,
    compact: &ScenarioTraceBundle,
) -> (BundleMode, String) {
    match requested {
        RequestedBundleMode::Compact => (BundleMode::Compact, "requested compact mode".to_string()),
        RequestedBundleMode::Full => (BundleMode::Full, "requested full mode".to_string()),
        RequestedBundleMode::Auto => {
            if let Some(reason) = trace_scenario_widen_reason(compact) {
                (
                    BundleMode::Full,
                    format!("widened automatically because {}", reason),
                )
            } else {
                (
                    BundleMode::Compact,
                    "kept compact because the scenario trace already had concrete execution anchors"
                        .to_string(),
                )
            }
        }
    }
}

fn select_working_set_mode(
    requested: RequestedBundleMode,
    compact: &WorkingSetContext,
) -> (BundleMode, String) {
    match requested {
        RequestedBundleMode::Compact => (BundleMode::Compact, "requested compact mode".to_string()),
        RequestedBundleMode::Full => (BundleMode::Full, "requested full mode".to_string()),
        RequestedBundleMode::Auto => {
            if let Some(reason) = working_set_widen_reason(compact) {
                (
                    BundleMode::Full,
                    format!("widened automatically because {}", reason),
                )
            } else {
                (
                    BundleMode::Compact,
                    "kept compact because the working set already had enough local context"
                        .to_string(),
                )
            }
        }
    }
}

fn select_subsystem_summary_mode(
    requested: RequestedBundleMode,
    compact: &SubsystemSummary,
) -> (BundleMode, String) {
    match requested {
        RequestedBundleMode::Compact => (BundleMode::Compact, "requested compact mode".to_string()),
        RequestedBundleMode::Full => (BundleMode::Full, "requested full mode".to_string()),
        RequestedBundleMode::Auto => {
            if let Some(reason) = subsystem_summary_widen_reason(compact) {
                (
                    BundleMode::Full,
                    format!("widened automatically because {}", reason),
                )
            } else {
                (
                    BundleMode::Compact,
                    "kept compact because the subsystem map already had enough coverage"
                        .to_string(),
                )
            }
        }
    }
}

fn select_repo_playbook_mode(
    requested: RequestedBundleMode,
    compact: &RepoPlaybook,
) -> (BundleMode, String) {
    match requested {
        RequestedBundleMode::Compact => (BundleMode::Compact, "requested compact mode".to_string()),
        RequestedBundleMode::Full => (BundleMode::Full, "requested full mode".to_string()),
        RequestedBundleMode::Auto => {
            if let Some(reason) = repo_playbook_widen_reason(compact) {
                (
                    BundleMode::Full,
                    format!("widened automatically because {}", reason),
                )
            } else {
                (
                    BundleMode::Compact,
                    "kept compact because architecture and conventions were already well covered"
                        .to_string(),
                )
            }
        }
    }
}

fn select_failure_diagnosis_mode(
    requested: RequestedBundleMode,
    compact: &FailureDiagnosis,
) -> (BundleMode, String) {
    match requested {
        RequestedBundleMode::Compact => (BundleMode::Compact, "requested compact mode".to_string()),
        RequestedBundleMode::Full => (BundleMode::Full, "requested full mode".to_string()),
        RequestedBundleMode::Auto => {
            if let Some(reason) = failure_diagnosis_widen_reason(compact) {
                (
                    BundleMode::Full,
                    format!("widened automatically because {}", reason),
                )
            } else {
                (
                    BundleMode::Compact,
                    "kept compact because likely culprits and next steps were already clear"
                        .to_string(),
                )
            }
        }
    }
}

/// A compact answer naming fewer code files than this widens to full: the
/// implementing file is often just past the compact cut.
const MIN_COMPACT_CODE_FILES: usize = 5;

fn task_bundle_widen_reason(bundle: &TaskBundle) -> Option<&'static str> {
    let high_primary = bundle
        .primary_files
        .iter()
        .filter(|item| item.confidence_band == "high")
        .count();
    let high_symbols = bundle
        .symbols
        .iter()
        .filter(|item| item.confidence_band == "high")
        .count();

    if bundle.primary_files.is_empty() {
        Some("no primary edit files were identified")
    } else if high_primary == 0 && high_symbols == 0 {
        Some("the likely edit area is still low-confidence")
    } else if bundle.tests.is_empty() && bundle.primary_files.len() <= 1 && bundle.symbols.len() < 2
    {
        Some("supporting symbols and tests were still sparse")
    } else if bundle.primary_files.len() + bundle.secondary_files.len() < MIN_COMPACT_CODE_FILES {
        Some("fewer than 5 code files were found")
    } else {
        None
    }
}

fn plan_edit_widen_reason(bundle: &PlanEditBundle) -> Option<&'static str> {
    let high_edit_files = bundle
        .edit_files
        .iter()
        .filter(|item| item.confidence_band == "high")
        .count();
    let high_symbols = bundle
        .symbols
        .iter()
        .filter(|item| item.confidence_band == "high")
        .count();

    if bundle.edit_files.is_empty() {
        Some("no likely edit files were identified")
    } else if high_edit_files == 0 && high_symbols == 0 {
        Some("edit anchors were still low-confidence")
    } else if bundle.candidate_spans.is_empty()
        && bundle.affected_callers.is_empty()
        && bundle.affected_dependencies.is_empty()
    {
        Some("candidate spans and downstream impact were too sparse")
    } else if bundle.tests.is_empty()
        && bundle.relevant_docs.is_empty()
        && bundle.stale_doc_signals.is_empty()
    {
        Some("test and documentation guidance were still sparse")
    } else {
        None
    }
}

fn trace_scenario_widen_reason(bundle: &ScenarioTraceBundle) -> Option<&'static str> {
    let high_entrypoints = bundle
        .likely_entrypoints
        .iter()
        .filter(|item| item.confidence_band == "high")
        .count();
    let high_paths = bundle
        .execution_path
        .iter()
        .filter(|item| item.confidence_band == "high")
        .count();

    if bundle.likely_entrypoints.is_empty() {
        Some("no likely scenario entrypoints were identified")
    } else if high_entrypoints == 0 && high_paths == 0 {
        Some("entrypoint and path confidence were still low")
    } else if bundle.execution_path.is_empty() && bundle.plausible_paths.is_empty() {
        Some("execution path candidates were still sparse")
    } else if bundle.guards.is_empty()
        && bundle.side_effects.is_empty()
        && bundle.failure_branches.is_empty()
    {
        Some("guard, side-effect, and failure signals were still sparse")
    } else if bundle.tests.is_empty() && bundle.relevant_docs.is_empty() {
        Some("tests and docs guidance were still sparse")
    } else {
        None
    }
}

fn working_set_widen_reason(report: &WorkingSetContext) -> Option<&'static str> {
    if report.files.is_empty() {
        Some("the working set did not produce any anchored files")
    } else if report.files.len() == 1
        && report.active_symbols.len() + report.nearby_symbols.len() < 3
        && report.tests.is_empty()
    {
        Some("the working set was still too thin to avoid additional lookups")
    } else {
        None
    }
}

fn subsystem_summary_widen_reason(report: &SubsystemSummary) -> Option<&'static str> {
    if report.key_files.len() < 2 {
        Some("the compact summary surfaced too few key files")
    } else if report.key_symbols.is_empty() && report.tests.is_empty() && report.memories.is_empty()
    {
        Some("the compact summary lacked symbol, test, and memory coverage")
    } else {
        None
    }
}

fn repo_playbook_widen_reason(report: &RepoPlaybook) -> Option<&'static str> {
    if report.key_files.len() < 2 {
        Some("the compact playbook surfaced too few anchor files")
    } else if report.notable_symbols.is_empty() && report.conventions.len() < 2 {
        Some("the compact playbook lacked notable symbols and conventions")
    } else {
        None
    }
}

fn failure_diagnosis_widen_reason(report: &FailureDiagnosis) -> Option<&'static str> {
    let top_suspect_high = report
        .suspects
        .first()
        .map(|item| item.confidence_band == "high")
        .unwrap_or(false);

    if report.suspects.is_empty() {
        Some("the compact diagnosis did not identify concrete suspects")
    } else if !top_suspect_high && report.tests.is_empty() {
        Some("the diagnosis was not yet strong enough to anchor the next move")
    } else if report.likely_causes.is_empty() && report.related_symbols.len() < 2 {
        Some("the diagnosis lacked enough cause or nearby-context detail")
    } else {
        None
    }
}

fn should_try_prepare_change_semantic_fallback(
    capsule: &ContextCapsule,
    entry_files: &[String],
    entry_symbols: &[String],
) -> bool {
    if capsule.pivots.is_empty() {
        return true;
    }

    if capsule.stats.seed_count <= 1 && capsule.context.len() < 3 {
        return true;
    }

    if !entry_files.is_empty()
        && !capsule
            .pivots
            .iter()
            .any(|item| entry_files.iter().any(|file| file == &item.file))
        && !capsule
            .context
            .iter()
            .any(|item| entry_files.iter().any(|file| file == &item.file))
    {
        return true;
    }

    !entry_symbols.is_empty()
        && !capsule.pivots.iter().any(|pivot| {
            entry_symbols
                .iter()
                .any(|symbol| symbol_matches_hint(&pivot.symbol, symbol))
        })
}

fn merge_unique_strings(primary: Vec<String>, secondary: Vec<String>) -> Vec<String> {
    let mut merged = Vec::new();
    for value in primary.into_iter().chain(secondary) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !merged.iter().any(|existing: &String| existing == trimmed) {
            merged.push(trimmed.to_string());
        }
    }
    merged
}

fn extract_workspace_file_references(query: &str, workspace_root: &Path) -> Vec<String> {
    let canonical_root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut files = Vec::new();
    for token in query.split_whitespace() {
        let token = token.trim_matches(|ch: char| {
            matches!(
                ch,
                '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
            )
        });
        let token = token.strip_prefix("file:").unwrap_or(token);
        let token = token.split('#').next().unwrap_or(token);
        if token.is_empty()
            || (!token.contains('/')
                && !token.contains('\\')
                && Path::new(token).extension().is_none())
        {
            continue;
        }
        let candidate = Path::new(token);
        let absolute = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            canonical_root.join(candidate)
        };
        let Ok(canonical) = absolute.canonicalize() else {
            continue;
        };
        if !canonical.is_file() {
            continue;
        }
        let Ok(relative) = canonical.strip_prefix(&canonical_root) else {
            continue;
        };
        let normalized = relative.to_string_lossy().replace('\\', "/");
        if !files.iter().any(|existing| existing == &normalized) {
            files.push(normalized);
        }
        if files.len() == 16 {
            break;
        }
    }
    files
}

fn prepare_change_capsule_quality(
    capsule: &ContextCapsule,
    entry_files: &[String],
    entry_symbols: &[String],
) -> usize {
    let pivot_file_hits = capsule
        .pivots
        .iter()
        .filter(|pivot| entry_files.iter().any(|file| file == &pivot.file))
        .count();
    let pivot_symbol_hits = capsule
        .pivots
        .iter()
        .filter(|pivot| {
            entry_symbols
                .iter()
                .any(|symbol| symbol_matches_hint(&pivot.symbol, symbol))
        })
        .count();

    capsule.pivots.len() * 4
        + capsule.context.len() * 2
        + capsule.stats.seed_count.min(4)
        + pivot_file_hits * 4
        + pivot_symbol_hits * 3
}

fn should_try_subsystem_semantic_fallback(
    report: &SubsystemSummary,
    files: &[String],
    symbols: &[String],
) -> bool {
    report.key_files.len() < 2
        || (report.key_symbols.is_empty() && !files.is_empty())
        || (report.key_symbols.len() < 2 && !symbols.is_empty())
}

fn subsystem_summary_quality(report: &SubsystemSummary) -> usize {
    report.key_files.len() * 4
        + report.key_symbols.len() * 3
        + report.tests.len() * 2
        + report.memories.len()
        + report
            .key_files
            .iter()
            .filter(|item| item.confidence_band == "high")
            .count()
}

fn merge_anchor_files_from_capsule(existing: &[String], capsule: &ContextCapsule) -> Vec<String> {
    let mut files = existing.to_vec();
    files.extend(
        capsule
            .pivots
            .iter()
            .map(|pivot| pivot.file.clone())
            .chain(capsule.context.iter().map(|context| context.file.clone()))
            .filter(|file| is_queryable_workflow_file(file)),
    );
    dedupe_string_values(&mut files);
    files.truncate(4);
    files
}

fn merge_anchor_symbols_from_capsule(existing: &[String], capsule: &ContextCapsule) -> Vec<String> {
    let mut symbols = existing.to_vec();
    symbols.extend(
        capsule
            .pivots
            .iter()
            .map(|pivot| pivot.symbol.clone())
            .chain(capsule.context.iter().map(|context| context.symbol.clone())),
    );
    dedupe_string_values(&mut symbols);
    symbols.truncate(6);
    symbols
}

fn is_queryable_workflow_file(file: &str) -> bool {
    !file.trim().is_empty() && should_index_file(file)
}

fn dedupe_string_values(values: &mut Vec<String>) {
    values.sort();
    values.dedup();
}

fn symbol_matches_hint(candidate: &str, hint: &str) -> bool {
    candidate == hint || candidate.ends_with(&format!(".{}", hint))
}

fn count_outcome_memory_reuse(values: &[Value]) -> usize {
    values
        .iter()
        .filter(|value| {
            value
                .get("refresh_key")
                .and_then(|item| item.as_str())
                .map(|item| item.starts_with("workflow_outcome::"))
                .unwrap_or(false)
        })
        .count()
}

fn approx_value_tokens(value: &Value) -> usize {
    let bytes = serde_json::to_string(value)
        .map(|serialized| serialized.len())
        .unwrap_or_else(|_| value.to_string().len());
    (bytes / 4).max(1)
}

fn derive_session_pruning_profile(report: &SessionMetricsReport) -> SessionPruningProfile {
    SessionPruningProfile {
        prefer_tiny: report.workflow_tool_calls >= 6
            && report.follow_up_avoidance_rate >= 0.6
            && report.compact_to_expand_rate <= 0.35,
        prune_memory_highlights: report.workflow_tool_calls >= 6
            && report.outcome_memory_reuse_count == 0,
        prefer_dense: report.workflow_tool_calls >= 6
            && report.average_payload_tokens_per_tool >= 300,
    }
}

fn select_workflow_budget(
    tool_name: &str,
    value: &Value,
    metadata: &WorkflowRunMetadata,
    response_options: &WorkflowResponseOptions,
    pruning_profile: SessionPruningProfile,
) -> WorkflowBudget {
    let mut budget = match response_options.budget {
        WorkflowBudget::Tiny => WorkflowBudget::Tiny,
        WorkflowBudget::Compact => WorkflowBudget::Compact,
        WorkflowBudget::Full => WorkflowBudget::Full,
        WorkflowBudget::Auto => {
            if metadata.delivery_mode == "full" {
                WorkflowBudget::Full
            } else if tool_name == "prepare_change" {
                // The bundle (code, governing docs, tests, memory) is the
                // point of prepare_change: it is sent at the full budget,
                // fitted to the cap, unless the caller asks for less.
                WorkflowBudget::Full
            } else if workflow_is_high_confidence(tool_name, value) || pruning_profile.prefer_tiny {
                WorkflowBudget::Tiny
            } else {
                WorkflowBudget::Compact
            }
        }
    };

    if let Some(max_tokens) = response_options.max_tokens {
        if max_tokens <= 220 {
            budget = WorkflowBudget::Tiny;
        } else if max_tokens <= 500 && matches!(budget, WorkflowBudget::Full) {
            budget = WorkflowBudget::Compact;
        }
    }

    budget
}

fn select_workflow_wire_format(
    response_options: &WorkflowResponseOptions,
    pruning_profile: SessionPruningProfile,
    budget: WorkflowBudget,
    approx_tokens: usize,
) -> WorkflowWireFormat {
    match response_options.wire_format {
        WorkflowWireFormat::Dense => WorkflowWireFormat::Dense,
        WorkflowWireFormat::Standard => WorkflowWireFormat::Standard,
        WorkflowWireFormat::Auto => {
            if matches!(budget, WorkflowBudget::Tiny)
                && (pruning_profile.prefer_dense || approx_tokens > 260)
            {
                WorkflowWireFormat::Dense
            } else {
                WorkflowWireFormat::Standard
            }
        }
    }
}

fn default_workflow_token_cap(budget: WorkflowBudget) -> usize {
    match budget {
        WorkflowBudget::Tiny => TINY_WORKFLOW_TOKEN_CAP,
        WorkflowBudget::Auto | WorkflowBudget::Compact => COMPACT_WORKFLOW_TOKEN_CAP,
        WorkflowBudget::Full => FULL_WORKFLOW_TOKEN_CAP,
    }
}

fn apply_workflow_budget(
    tool_name: &str,
    value: &mut Value,
    budget: WorkflowBudget,
    pruning_profile: SessionPruningProfile,
    metadata: &mut WorkflowRunMetadata,
) {
    // Bounded before the budget's own pruning runs, so that every
    // size-and-confidence decision below sees the section a reader will
    // actually receive rather than the unbounded one.
    if let Some(object) = value.as_object_mut() {
        prune_health_section(object, health_section_files_for_budget(budget));
    }
    match budget {
        WorkflowBudget::Full => {}
        WorkflowBudget::Compact => {
            metadata.delivery_mode = "compact".to_string();
            apply_compact_workflow_pruning(value, pruning_profile);
        }
        WorkflowBudget::Tiny => {
            metadata.delivery_mode = "tiny".to_string();
            apply_compact_workflow_pruning(value, pruning_profile);
            let used_single_anchor = if workflow_is_high_confidence(tool_name, value) {
                apply_single_anchor_mode(tool_name, value, pruning_profile)
            } else {
                apply_tiny_workflow_pruning(tool_name, value, pruning_profile);
                false
            };
            metadata.single_anchor_used |= used_single_anchor;
        }
        WorkflowBudget::Auto => {}
    }
    synchronize_nested_workflow_memories(value);
}

fn rendered_memory_id(value: &Value) -> Option<&str> {
    let identity = value.get("memory_id").or_else(|| value.get("id"))?;
    identity.as_str().or_else(|| {
        identity
            .as_object()
            .and_then(|identity| identity.get("ulid"))
            .and_then(Value::as_str)
    })
}

fn synchronize_nested_workflow_memories(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let allowed = object
        .get("memory_highlights")
        .or_else(|| object.get("memories"))
        .or_else(|| object.get("mh"))
        .or_else(|| object.get("mm"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(rendered_memory_id)
                .map(str::to_string)
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    let Some(payload) = object
        .get_mut("structured_payload")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for field in ["memory_highlights", "memories", "mh", "mm"] {
        if let Some(items) = payload.get_mut(field).and_then(Value::as_array_mut) {
            items.retain(|item| rendered_memory_id(item).is_some_and(|id| allowed.contains(id)));
        }
    }
}

/// Files the `health` section may cite under each workflow budget.
///
/// Health annotates the answer, so it shrinks ahead of the answer. A tiny
/// budget keeps the section's availability and counts but cites no file: an
/// agent still learns that health was measured and how many files it covered,
/// which is what stops "trimmed" from reading as "clean".
fn health_section_files_for_budget(budget: WorkflowBudget) -> usize {
    match budget {
        WorkflowBudget::Full | WorkflowBudget::Auto => MAX_HEALTH_SECTION_FILES,
        WorkflowBudget::Compact => COMPACT_HEALTH_SECTION_FILES,
        WorkflowBudget::Tiny => 0,
    }
}

fn apply_compact_workflow_pruning(value: &mut Value, pruning_profile: SessionPruningProfile) {
    let Some(object) = value.as_object_mut() else {
        return;
    };

    object.remove("stats");
    object.remove("memories");
    object.remove("playbook_memory");
    truncate_array_field(object, "rationale", 0);
    truncate_array_field(object, "matched_rules", 1);
    truncate_array_field(object, "test_gaps", 1);

    if pruning_profile.prune_memory_highlights {
        truncate_array_field(object, "memory_highlights", 0);
        truncate_array_field(object, "durable_patterns", 0);
        truncate_array_field(object, "memories", 0);
    } else {
        truncate_array_field(object, "memory_highlights", 1);
        truncate_array_field(object, "durable_patterns", 1);
        shorten_memory_entries(object, "memory_highlights", 56);
        shorten_memory_entries(object, "durable_patterns", 56);
    }

    truncate_string_field(object, "overview", 128);
    truncate_array_strings_field(object, "likely_causes", 2, 72);
    truncate_array_strings_field(object, "next_steps", 2, 72);
    truncate_array_strings_field(object, "architecture", 2, 72);
    truncate_array_strings_field(object, "conventions", 2, 72);

    truncate_array_field(object, "pivots", 5);
    truncate_array_field(object, "context", 5);
    strip_array_object_field(object, "pivots", "source");
    shorten_array_object_string_field(object, "pivots", "reason", 96);
    shorten_array_object_string_field(object, "context", "relationship", 96);
}

/// Lifts the `health` section out of a payload, remembering where it was.
///
/// Returned as `(host_is_structured_payload, section)`.
fn detach_health_section(value: &mut Value) -> Option<(bool, Value)> {
    let object = value.as_object_mut()?;
    if let Some(section) = object.remove("health") {
        return Some((false, section));
    }
    let payload = object
        .get_mut("structured_payload")
        .and_then(Value::as_object_mut)?;
    payload.remove("health").map(|section| (true, section))
}

/// Puts a detached `health` section back exactly where it came from.
fn reattach_health_section(value: &mut Value, detached: Option<(bool, Value)>) {
    let Some((nested, section)) = detached else {
        return;
    };
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if nested {
        if let Some(payload) = object
            .get_mut("structured_payload")
            .and_then(Value::as_object_mut)
        {
            payload.insert("health".to_string(), section);
            return;
        }
    }
    object.insert("health".to_string(), section);
}

/// Files the `health` section keeps under the compact budget.
const COMPACT_HEALTH_SECTION_FILES: usize = 3;

/// Bounds the `health` section under a workflow budget.
///
/// Health is evidence *about* the change set, not the change set itself, so it
/// yields first: a smaller budget cites fewer files, and a `file_limit` of zero
/// drops the section entirely rather than letting evidence crowd out the answer
/// it annotates. The section keeps its availability metadata and its
/// `considered`/`truncated` counts either way, so a reader can still tell a
/// budget-trimmed section from an unmeasured one.
///
/// Runs before `densify_workflow_value`, so the long key names are the ones on
/// the wire here.
fn prune_health_section(object: &mut serde_json::Map<String, Value>, file_limit: usize) {
    let mut prune = |host: &mut serde_json::Map<String, Value>| {
        let Some(health) = host.get_mut("health").and_then(Value::as_object_mut) else {
            return;
        };
        if let Some(files) = health.get_mut("files").and_then(Value::as_array_mut) {
            let dropped = files.len().saturating_sub(file_limit);
            if dropped > 0 {
                files.truncate(file_limit);
                let truncated = health.get("truncated").and_then(Value::as_u64).unwrap_or(0);
                health.insert("truncated".to_string(), json!(truncated + dropped as u64));
            }
        }
        truncate_array_field(health, "untested_changes", file_limit);
    };

    prune(object);
    if let Some(payload) = object
        .get_mut("structured_payload")
        .and_then(Value::as_object_mut)
    {
        prune(payload);
    }
}

fn apply_tiny_workflow_pruning(
    tool_name: &str,
    value: &mut Value,
    pruning_profile: SessionPruningProfile,
) {
    let Some(object) = value.as_object_mut() else {
        return;
    };

    truncate_string_field(object, "overview", 88);
    truncate_array_field(
        object,
        "memory_highlights",
        if pruning_profile.prune_memory_highlights {
            0
        } else {
            1
        },
    );
    shorten_memory_entries(object, "memory_highlights", 44);
    object.remove("playbook_memory");

    match tool_name {
        "prepare_change" => {
            truncate_array_field(object, "primary_files", 1);
            truncate_array_field(object, "secondary_files", 0);
            truncate_array_field(object, "symbols", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "risks", 0);
        }
        "plan_edit" => {
            truncate_array_field(object, "edit_files", 1);
            truncate_array_field(object, "supporting_files", 0);
            truncate_array_field(object, "symbols", 1);
            truncate_array_field(object, "candidate_spans", 1);
            truncate_array_field(object, "affected_callers", 1);
            truncate_array_field(object, "affected_dependencies", 0);
            truncate_array_field(object, "relevant_docs", 1);
            truncate_array_strings_field(object, "stale_doc_signals", 1, 72);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "risks", 0);
        }
        "trace_scenario" => {
            truncate_array_field(object, "likely_entrypoints", 1);
            truncate_array_field(object, "plausible_entrypoints", 0);
            truncate_array_field(object, "execution_path", 1);
            truncate_array_field(object, "plausible_paths", 0);
            truncate_array_field(object, "guards", 1);
            truncate_array_field(object, "side_effects", 1);
            truncate_array_field(object, "failure_branches", 1);
            truncate_array_field(object, "relevant_docs", 1);
            truncate_array_field(object, "tests", 1);
        }
        "impact_from_diff" => {
            truncate_array_field(object, "changed_files", 1);
            truncate_array_field(object, "changed_symbols", 1);
            truncate_array_field(object, "affected_symbols", 1);
            truncate_array_field(object, "review_checklist", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "risks", 0);
        }
        "get_working_set_context" => {
            truncate_array_field(object, "files", 1);
            truncate_array_field(object, "active_symbols", 1);
            truncate_array_field(object, "nearby_symbols", 1);
            truncate_array_field(object, "tests", 1);
        }
        "summarize_subsystem" => {
            truncate_array_field(object, "key_files", 1);
            truncate_array_field(object, "key_symbols", 1);
            truncate_array_field(object, "tests", 1);
        }
        "get_repo_playbook" => {
            truncate_array_field(object, "architecture", 1);
            truncate_array_field(object, "conventions", 1);
            truncate_array_field(object, "key_files", 1);
            truncate_array_field(object, "notable_symbols", 1);
            truncate_array_field(object, "durable_patterns", 1);
            shorten_memory_entries(object, "durable_patterns", 44);
        }
        "diagnose_failure" => {
            truncate_array_field(object, "extracted_files", 1);
            truncate_array_field(object, "extracted_symbols", 1);
            truncate_array_field(object, "suspects", 1);
            truncate_array_field(object, "related_symbols", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "likely_causes", 1);
            truncate_array_field(object, "next_steps", 1);
        }
        "get_context_capsule" => {
            truncate_array_field(object, "pivots", 3);
            truncate_array_field(object, "context", 3);
            strip_array_object_field(object, "pivots", "source");
            truncate_array_field(object, "memories", 0);
        }
        _ => {}
    }

    ensure_suggested_expand(tool_name, object);
}

fn apply_single_anchor_mode(
    tool_name: &str,
    value: &mut Value,
    pruning_profile: SessionPruningProfile,
) -> bool {
    apply_tiny_workflow_pruning(tool_name, value, pruning_profile);

    let Some(object) = value.as_object_mut() else {
        return false;
    };

    match tool_name {
        "prepare_change" => {
            truncate_array_field(object, "primary_files", 1);
            truncate_array_field(object, "symbols", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "memory_highlights", 0);
        }
        "plan_edit" => {
            truncate_array_field(object, "edit_files", 1);
            truncate_array_field(object, "candidate_spans", 1);
            truncate_array_field(object, "symbols", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "affected_callers", 0);
            truncate_array_field(object, "affected_dependencies", 0);
            truncate_array_field(object, "relevant_docs", 0);
            truncate_array_strings_field(object, "stale_doc_signals", 0, 72);
            truncate_array_field(object, "memory_highlights", 0);
        }
        "trace_scenario" => {
            truncate_array_field(object, "likely_entrypoints", 1);
            truncate_array_field(object, "execution_path", 1);
            truncate_array_field(object, "guards", 1);
            truncate_array_field(object, "side_effects", 0);
            truncate_array_field(object, "failure_branches", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "plausible_entrypoints", 0);
            truncate_array_field(object, "plausible_paths", 0);
            truncate_array_field(object, "relevant_docs", 0);
            truncate_array_field(object, "memory_highlights", 0);
        }
        "impact_from_diff" => {
            truncate_array_field(object, "changed_files", 1);
            truncate_array_field(object, "changed_symbols", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "review_checklist", 1);
            truncate_array_field(object, "affected_symbols", 0);
        }
        "get_working_set_context" => {
            truncate_array_field(object, "files", 1);
            truncate_array_field(object, "active_symbols", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "nearby_symbols", 0);
            truncate_array_field(object, "memory_highlights", 0);
        }
        "summarize_subsystem" => {
            truncate_array_field(object, "key_files", 1);
            truncate_array_field(object, "key_symbols", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "memories", 0);
        }
        "get_repo_playbook" => {
            truncate_array_field(object, "architecture", 1);
            truncate_array_field(object, "conventions", 1);
            truncate_array_field(object, "key_files", 1);
            truncate_array_field(object, "notable_symbols", 1);
            truncate_array_field(object, "durable_patterns", 0);
        }
        "diagnose_failure" => {
            truncate_array_field(object, "suspects", 1);
            truncate_array_field(object, "tests", 1);
            truncate_array_field(object, "likely_causes", 1);
            truncate_array_field(object, "next_steps", 1);
            truncate_array_field(object, "related_symbols", 0);
            truncate_array_field(object, "memory_highlights", 0);
        }
        "get_context_capsule" => {
            truncate_array_field(object, "pivots", 1);
            truncate_array_field(object, "context", 2);
            strip_array_object_field(object, "pivots", "source");
            truncate_array_field(object, "memories", 0);
        }
        _ => return false,
    }

    ensure_suggested_expand(tool_name, object);
    true
}

fn workflow_is_high_confidence(tool_name: &str, value: &Value) -> bool {
    match tool_name {
        "prepare_change" => {
            first_confidence_band(value, "primary_files") == Some("high")
                || first_confidence_band(value, "symbols") == Some("high")
        }
        "plan_edit" => {
            first_confidence_band(value, "edit_files") == Some("high")
                || first_confidence_band(value, "candidate_spans") == Some("high")
                || array_len(value, "candidate_spans") == 1
        }
        "trace_scenario" => {
            first_confidence_band(value, "likely_entrypoints") == Some("high")
                || first_confidence_band(value, "execution_path") == Some("high")
                || array_len(value, "execution_path") == 1
        }
        "impact_from_diff" => {
            first_confidence_band(value, "tests") == Some("high")
                || array_len(value, "changed_symbols") == 1
                || array_len(value, "changed_files") == 1
        }
        "get_working_set_context" => {
            first_confidence_band(value, "files") == Some("high")
                || first_confidence_band(value, "active_symbols") == Some("high")
        }
        "summarize_subsystem" => {
            first_confidence_band(value, "key_files") == Some("high")
                || first_confidence_band(value, "key_symbols") == Some("high")
        }
        "get_repo_playbook" => {
            first_confidence_band(value, "key_files") == Some("high")
                || first_confidence_band(value, "notable_symbols") == Some("high")
        }
        "diagnose_failure" => first_confidence_band(value, "suspects") == Some("high"),
        _ => false,
    }
}

fn ensure_suggested_expand(tool_name: &str, object: &mut serde_json::Map<String, Value>) {
    if object.contains_key("suggested_expand") {
        return;
    }

    let suggestion = match tool_name {
        "prepare_change" => first_symbol_focus(object, "symbols", "top change anchor")
            .or_else(|| first_file_focus(object, "primary_files", "top file")),
        "plan_edit" => first_symbol_focus(object, "candidate_spans", "top candidate edit span")
            .or_else(|| first_symbol_focus(object, "symbols", "top edit symbol"))
            .or_else(|| first_file_focus(object, "candidate_spans", "top candidate edit span"))
            .or_else(|| first_file_focus(object, "edit_files", "top edit file")),
        "trace_scenario" => first_symbol_focus(
            object,
            "likely_entrypoints",
            "top likely scenario entrypoint",
        )
        .or_else(|| first_trace_path_focus(object, "execution_path", "top execution path segment"))
        .or_else(|| first_symbol_focus(object, "guards", "top guard signal"))
        .or_else(|| first_symbol_focus(object, "failure_branches", "top failure branch"))
        .or_else(|| first_symbol_focus(object, "side_effects", "top side effect signal"))
        .or_else(|| first_file_focus(object, "likely_entrypoints", "top likely scenario file"))
        .or_else(|| first_trace_path_focus(object, "plausible_paths", "top plausible path")),
        "impact_from_diff" => first_symbol_focus(object, "changed_symbols", "changed symbol")
            .or_else(|| first_file_focus(object, "changed_files", "changed file")),
        "get_working_set_context" => first_symbol_focus(object, "active_symbols", "active symbol")
            .or_else(|| first_file_focus(object, "files", "top file")),
        "summarize_subsystem" => first_symbol_focus(object, "key_symbols", "key symbol")
            .or_else(|| first_file_focus(object, "key_files", "key file")),
        "get_repo_playbook" => first_symbol_focus(object, "notable_symbols", "notable symbol")
            .or_else(|| first_file_focus(object, "key_files", "key file")),
        "diagnose_failure" => first_symbol_focus(object, "suspects", "top suspect")
            .or_else(|| first_file_focus(object, "extracted_files", "failure file")),
        _ => None,
    };

    if let Some(suggested_expand) = suggestion {
        object.insert("suggested_expand".to_string(), suggested_expand);
    }
}

fn first_file_focus(
    object: &serde_json::Map<String, Value>,
    key: &str,
    reason: &str,
) -> Option<Value> {
    let first = object.get(key)?.as_array()?.first()?;
    let file = if first.is_string() {
        first.as_str()?.to_string()
    } else {
        first.get("file")?.as_str()?.to_string()
    };

    Some(json!({
        "focus": stable_file_focus_value(&file),
        "reason": reason,
    }))
}

fn first_symbol_focus(
    object: &serde_json::Map<String, Value>,
    key: &str,
    reason: &str,
) -> Option<Value> {
    let first = object.get(key)?.as_array()?.first()?;
    let focus = first
        .get("symbol_handle")
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| item.to_string())
        .or_else(|| {
            first
                .get("symbol")
                .and_then(|item| item.as_str())
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(|item| format!("symbol:{}", item))
        })?;

    Some(json!({
        "focus": focus,
        "reason": reason,
    }))
}

fn first_trace_path_focus(
    object: &serde_json::Map<String, Value>,
    key: &str,
    reason: &str,
) -> Option<Value> {
    let first = object.get(key)?.as_array()?.first()?;
    let focus = first
        .get("to_symbol_handle")
        .or_else(|| first.get("from_symbol_handle"))
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(|item| item.to_string())
        .or_else(|| {
            first
                .get("to_symbol")
                .or_else(|| first.get("from_symbol"))
                .and_then(|item| item.as_str())
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(|item| format!("symbol:{}", item))
        })
        .or_else(|| {
            first
                .get("to_file")
                .or_else(|| first.get("from_file"))
                .and_then(|item| item.as_str())
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(stable_file_focus_value)
        })?;

    Some(json!({
        "focus": focus,
        "reason": reason,
    }))
}

fn stable_file_focus_value(file: &str) -> String {
    let trimmed = file.trim();
    if trimmed.starts_with("file_id:") {
        return trimmed.to_string();
    }
    let normalized = file
        .strip_prefix("file:")
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .unwrap_or(trimmed)
        .trim();
    stable_file_handle(normalized)
}

fn attach_agent_retrieval_guidance(_tool_name: &str, value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let next_action = workflow_next_action(object);
    object.remove("agent_retrieval_contract");
    if let Some(next_action) = next_action {
        object.insert(
            "agent_retrieval_contract".to_string(),
            json!({ "next_action": next_action }),
        );
    }
}

fn workflow_next_action(object: &serde_json::Map<String, Value>) -> Option<String> {
    let existing = object
        .get("agent_retrieval_contract")
        .and_then(Value::as_object)
        .and_then(|contract| contract.get("next_action"))
        .and_then(Value::as_str);
    let suggested_expand = object
        .get("suggested_expand")
        .and_then(Value::as_object)
        .and_then(|suggestion| suggestion.get("focus"))
        .and_then(Value::as_str)
        .map(|focus| format!("Expand `{focus}`."));
    let next_step = object
        .get("next_steps")
        .and_then(Value::as_array)
        .and_then(|steps| steps.first())
        .and_then(Value::as_str);

    existing
        .or(suggested_expand.as_deref())
        .or(next_step)
        .map(str::trim)
        .filter(|action| !action.is_empty())
        .map(|action| truncate_text_value(action, 96))
}

fn attach_workflow_budget_metadata(
    value: &mut Value,
    budget: WorkflowBudget,
    max_tokens: usize,
    truncated: bool,
) {
    let approx_tokens = approx_value_tokens(value);
    if let Some(object) = value.as_object_mut() {
        object.insert("budget".to_string(), json!(budget.as_str()));
        object.insert("budget_max_tokens".to_string(), json!(max_tokens));
        object.insert("approx_tokens".to_string(), json!(approx_tokens));
        object.insert(
            "truncated".to_string(),
            json!(truncated || approx_tokens > max_tokens),
        );
    }
}

fn trim_value_for_token_budget(value: &mut Value, max_tokens: usize) {
    if approx_value_tokens(value) <= max_tokens {
        return;
    }

    let Some(object) = value.as_object_mut() else {
        return;
    };

    object.remove("rationale");
    object.remove("matched_rules");
    object.remove("test_gaps");
    object.remove("playbook_memory");
    truncate_array_field(object, "memory_highlights", 0);
    truncate_array_field(object, "durable_patterns", 0);
    truncate_array_field(object, "secondary_files", 0);
    truncate_array_field(object, "related_symbols", 0);
    truncate_array_field(object, "affected_symbols", 1);
    truncate_array_field(object, "risks", 0);
    truncate_array_field(object, "review_checklist", 1);
    truncate_array_field(object, "tests", 1);
    truncate_array_field(object, "symbols", 1);
    truncate_array_field(object, "suspects", 1);
    truncate_array_field(object, "primary_files", 1);
    truncate_array_field(object, "edit_files", 1);
    truncate_array_field(object, "supporting_files", 0);
    truncate_array_field(object, "candidate_spans", 1);
    truncate_array_field(object, "affected_callers", 0);
    truncate_array_field(object, "affected_dependencies", 0);
    truncate_array_field(object, "likely_entrypoints", 1);
    truncate_array_field(object, "plausible_entrypoints", 0);
    truncate_array_field(object, "execution_path", 1);
    truncate_array_field(object, "plausible_paths", 0);
    truncate_array_field(object, "guards", 1);
    truncate_array_field(object, "side_effects", 0);
    truncate_array_field(object, "failure_branches", 1);
    truncate_array_field(object, "relevant_docs", 0);
    truncate_array_strings_field(object, "stale_doc_signals", 0, 72);
    truncate_array_field(object, "changed_files", 1);
    truncate_array_field(object, "changed_symbols", 1);
    truncate_array_field(object, "pivots", 1);
    truncate_array_field(object, "context", 2);
    strip_array_object_field(object, "pivots", "source");
    truncate_array_field(object, "files", 1);
    truncate_array_field(object, "key_files", 1);
    truncate_array_field(object, "key_symbols", 1);
    truncate_array_field(object, "architecture", 1);
    truncate_array_field(object, "conventions", 1);
    truncate_array_field(object, "next_steps", 1);
    truncate_array_field(object, "likely_causes", 1);
    truncate_string_field(object, "overview", 72);

    // Workflow-v2 wraps the legacy intelligence report with retrieval and
    // audit projections. Those projections are useful at wider budgets, but
    // they must participate in the same hard cap as the legacy top-level
    // fields. Keep one actionable public anchor and leave the complete audit
    // record behind the context handle/event store.
    truncate_array_field(object, "ranked_pivots", 1);
    truncate_array_field(object, "relevant_context", 1);
    truncate_array_field(object, "stable_handles", 1);
    truncate_array_field(object, "verification_commands", 1);
    object.remove("event_episodes");
    object.remove("workflow_record");
    object.remove("render_choice");
    object.remove("completed_stages");
    object.remove("omitted_stages");

    if approx_value_tokens(&Value::Object(object.clone())) > max_tokens {
        // `structured_payload` duplicates the ranked public projection. It is
        // available through the stable context handle and is the first large
        // section to yield when a caller requests a strict response budget.
        object.remove("structured_payload");
    }

    if approx_value_tokens(&Value::Object(object.clone())) > max_tokens {
        object.remove("memory_empty_rationale");
        object.remove("freshness");
        object.remove("last_completed_stage");
        object.remove("suggested_next_expansion");
    }
}

/// Fit an assembled workflow value under its token cap. Returns the budget the
/// answer is delivered under and whether anything was cut.
fn fit_workflow_value_to_cap(
    tool_name: &str,
    value: &mut Value,
    mut budget: WorkflowBudget,
    effective_token_cap: usize,
    pruning_profile: SessionPruningProfile,
    metadata: &mut WorkflowRunMetadata,
) -> (WorkflowBudget, bool) {
    // Fields attached after this fit (workflow and budget metadata, memory
    // delivery receipts) count against the same cap. Fitting to the cap
    // exactly let a borderline answer pass here and then fail the final
    // rendered-text check, where the last-resort trim used to delete every
    // ranked item. Leave room for them.
    let target = effective_token_cap.saturating_sub(workflow_fit_headroom(effective_token_cap));
    if approx_value_tokens(value) <= target {
        return (budget, false);
    }
    let listed_before = ranked_list_totals(value);

    // Health yields before the answer does. It is evidence *about* the
    // response, so an over-cap payload sheds its health citations first and
    // only downgrades the whole delivery mode if that was not enough --
    // otherwise an annotation would decide how much of the answer a caller
    // receives. The section keeps its availability and counts, so a trimmed
    // section still cannot be mistaken for a clean one.
    if let Some(object) = value.as_object_mut() {
        prune_health_section(object, 0);
    }

    // Shrink in order of least information lost: duplicated audit and legacy
    // projections first (all of it stays behind the context handle), then
    // per-item detail, then the ranked lists from the bottom. The ranked lists
    // are never emptied here and the requested budget is kept.
    if shrink_workflow_value(value, target) {
        record_omitted_items(value, listed_before);
        return (budget, true);
    }

    // Even one item per list does not fit: fall back to the tiny shape.
    if !matches!(budget, WorkflowBudget::Tiny) {
        budget = WorkflowBudget::Tiny;
        apply_workflow_budget(tool_name, value, budget, pruning_profile, metadata);
        attach_agent_retrieval_guidance(tool_name, value);
    }
    trim_value_for_token_budget(value, effective_token_cap);
    record_omitted_items(value, listed_before);
    (budget, true)
}

/// Room reserved for fields attached after the fit, scaled to the cap.
fn workflow_fit_headroom(cap: usize) -> usize {
    (cap / 8).min(120)
}

fn object_tokens(object: &serde_json::Map<String, Value>) -> usize {
    serde_json::to_string(object)
        .map(|serialized| serialized.len() / 4)
        .unwrap_or(usize::MAX)
        .max(1)
}

fn array_field_len(object: &serde_json::Map<String, Value>, key: &str) -> usize {
    object
        .get(key)
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// Ranked lists a workflow answer can carry. `context` and `prepare_change`
/// answers use `ranked_pivots` / `relevant_context`; subsystem answers use
/// `key_symbols` / `key_files` / `tests`. Primary lists are the answer and
/// keep their top item; supporting lists yield first.
const PRIMARY_RANKED_LISTS: [&str; 3] = ["ranked_pivots", "key_symbols", "docs"];
const SUPPORTING_RANKED_LISTS: [&str; 3] = ["relevant_context", "key_files", "tests"];
const RANKED_LISTS: [&str; 6] = [
    "ranked_pivots",
    "key_symbols",
    "docs",
    "relevant_context",
    "key_files",
    "tests",
];

/// Lengths of `RANKED_LISTS` as currently delivered.
fn ranked_list_lengths(value: &Value) -> [usize; 6] {
    let mut lengths = [0; 6];
    if let Some(object) = value.as_object() {
        for (length, key) in lengths.iter_mut().zip(RANKED_LISTS) {
            *length = array_field_len(object, key);
        }
    }
    lengths
}

/// Lengths of `RANKED_LISTS` before any budget cut: what is delivered plus
/// what an earlier fit stage already reported omitted. Snapshot this before a
/// fit stage so later stages add to the count instead of overwriting it.
fn ranked_list_totals(value: &Value) -> [usize; 6] {
    let mut totals = ranked_list_lengths(value);
    for (total, key) in totals.iter_mut().zip(RANKED_LISTS) {
        *total += value
            .get("omitted_items")
            .and_then(|items| items.get(key))
            .and_then(Value::as_u64)
            .map_or(0, |count| count as usize);
    }
    totals
}

/// State how many ranked items the budget left out, so an overview such as
/// "Found 6 ranked pivots" is never contradicted silently by what was sent.
fn record_omitted_items(value: &mut Value, before: [usize; 6]) {
    let after = ranked_list_lengths(value);
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let mut omitted = serde_json::Map::new();
    let mut any = false;
    for ((key, before), after) in RANKED_LISTS.into_iter().zip(before).zip(after) {
        if before == 0 {
            continue;
        }
        let count = before.saturating_sub(after);
        any |= count > 0;
        omitted.insert(key.to_string(), json!(count));
    }
    if !any {
        object.remove("omitted_items");
        return;
    }
    omitted.insert(
        "reason".to_string(),
        json!("response budget; expand the context_handle for the rest"),
    );
    object.insert("omitted_items".to_string(), Value::Object(omitted));
}

/// Drop per-item fields an answer can lose before it loses an item: the
/// relevance-detail handles (the context handle still reaches them) and empty
/// inclusion reasons. Item identity, file, symbol and line stay.
fn strip_optional_item_detail(object: &mut serde_json::Map<String, Value>) {
    for key in RANKED_LISTS {
        strip_array_object_field(object, key, "relevance_detail_focus");
        strip_array_object_field(object, key, "relevance_detail_handle");
        if let Some(items) = object.get_mut(key).and_then(Value::as_array_mut) {
            for item in items.iter_mut().filter_map(Value::as_object_mut) {
                if item
                    .get("inclusion_reason")
                    .and_then(Value::as_str)
                    .is_some_and(str::is_empty)
                {
                    item.remove("inclusion_reason");
                }
            }
        }
    }
}

/// The longest list among `keys`, as `(key, length)`.
fn longest_list(
    object: &serde_json::Map<String, Value>,
    keys: &[&'static str],
) -> (&'static str, usize) {
    keys.iter()
        .map(|key| (*key, array_field_len(object, key)))
        .fold(
            ("", 0),
            |best, next| if next.1 > best.1 { next } else { best },
        )
}

/// Shrink a workflow value until it fits `target` tokens, losing the least
/// information first. Returns whether it fits. Never empties the ranked lists.
fn shrink_workflow_value(value: &mut Value, target: usize) -> bool {
    let Some(object) = value.as_object_mut() else {
        return false;
    };
    if object_tokens(object) <= target {
        return true;
    }

    for key in [
        "event_episodes",
        "workflow_record",
        "render_choice",
        "completed_stages",
        "omitted_stages",
    ] {
        object.remove(key);
    }
    if object_tokens(object) <= target {
        return true;
    }
    // `structured_payload` duplicates the ranked public projection and stays
    // available through the stable context handle.
    object.remove("structured_payload");
    if object_tokens(object) <= target {
        return true;
    }

    strip_array_object_field(object, "ranked_pivots", "relevance_breakdown");
    truncate_array_field(object, "verification_commands", 3);
    if object_tokens(object) <= target {
        return true;
    }
    // Risk notes and the generated overview are commentary on the ranked
    // items; they give way before any item does. A risk keeps its message,
    // which names the file.
    strip_array_object_field(object, "risks", "identity");
    truncate_array_field(object, "risks", 3);
    truncate_string_field(object, "overview", 400);
    if object_tokens(object) <= target {
        return true;
    }
    shorten_array_object_string_field(object, "ranked_pivots", "inclusion_reason", 120);
    shorten_array_object_string_field(object, "relevant_context", "inclusion_reason", 120);
    shorten_array_object_string_field(object, "relevant_context", "summary", 120);
    if object_tokens(object) <= target {
        return true;
    }
    strip_optional_item_detail(object);

    // Shorten the ranked lists from the bottom. Supporting lists yield
    // before primary ones. The top primary item (pivot or key symbol) is
    // never removed here; the last supporting item goes before it, because
    // the primary item is the answer and the rest only supports it.
    loop {
        if object_tokens(object) <= target {
            return true;
        }
        let (primary_key, primary_len) = longest_list(object, &PRIMARY_RANKED_LISTS);
        let (support_key, support_len) = longest_list(object, &SUPPORTING_RANKED_LISTS);
        let key = if support_len > 1 && support_len >= primary_len {
            support_key
        } else if primary_len > 1 {
            primary_key
        } else if support_len > 1 || (support_len == 1 && primary_len == 1) {
            support_key
        } else {
            break;
        };
        if let Some(items) = object.get_mut(key).and_then(Value::as_array_mut) {
            items.pop();
        }
        let shown =
            array_field_len(object, "ranked_pivots") + array_field_len(object, "relevant_context");
        truncate_array_field(object, "stable_handles", shown.max(1));
    }
    truncate_array_field(object, "verification_commands", 1);
    object_tokens(object) <= target
}

fn rendered_workflow_text_tokens(
    value: &Value,
    render: WorkflowRenderMode,
    wire_format: WorkflowWireFormat,
) -> usize {
    let projected = if matches!(wire_format, WorkflowWireFormat::Dense) {
        densify_workflow_value(value.clone())
    } else {
        value.clone()
    };
    let wrapped = wrap_workflow_tool_result(projected, render);
    let bytes = wrapped["content"][0]["text"]
        .as_str()
        .map(str::len)
        .unwrap_or(0);
    bytes.div_ceil(4).max(1)
}

/// Final projection trim. With `keep_top_items`, the top ranked pivot and the
/// top context item survive so the answer still names where to look; without
/// it (used only when even that cannot fit, or to make room for a lesson) the
/// ranked lists are removed and `omitted_items` reports them.
fn trim_final_workflow_projection(value: &mut Value, keep_top_items: bool) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.remove("structured_payload");
    object.remove("workflow_record");
    object.remove("event_episodes");
    object.remove("freshness");
    object.remove("memory_empty_rationale");
    object.remove("last_completed_stage");
    object.remove("verification_commands");
    if keep_top_items {
        for key in RANKED_LISTS {
            truncate_array_field(object, key, 1);
        }
        truncate_array_field(object, "stable_handles", 1);
        strip_array_object_field(object, "ranked_pivots", "relevance_breakdown");
        strip_optional_item_detail(object);
    } else {
        for key in RANKED_LISTS {
            object.remove(key);
        }
        object.remove("stable_handles");
    }
    truncate_string_field(object, "overview", 48);
}

/// Last-resort fit, measured on the text the caller receives.
fn fit_rendered_workflow_projection(
    value: &mut Value,
    effective_token_cap: usize,
    render: WorkflowRenderMode,
    wire_format: WorkflowWireFormat,
) {
    let over = |value: &Value| {
        rendered_workflow_text_tokens(value, render, wire_format) > effective_token_cap
    };
    if !over(value) {
        return;
    }
    let listed_before = ranked_list_totals(value);
    let finish = |value: &mut Value| {
        record_omitted_items(value, listed_before);
        set_workflow_truncated(value);
        refresh_workflow_approx_tokens(value, render, wire_format);
    };
    // Shorten before deleting: keep as many top-ranked items as fit. The
    // omission report and truncation flag are attached after shrinking, so
    // leave room for them.
    let reserve = FINAL_FIT_RESERVE_TOKENS.min(effective_token_cap / 4);
    shrink_workflow_value(value, effective_token_cap.saturating_sub(reserve));
    finish(value);
    if !over(value) {
        return;
    }
    trim_final_workflow_projection(value, true);
    finish(value);
    if over(value) {
        if let Some(object) = value.as_object_mut() {
            for key in SUPPORTING_RANKED_LISTS {
                object.remove(key);
            }
        }
        finish(value);
    }
    if over(value) {
        trim_final_workflow_projection(value, false);
        finish(value);
    }
}

/// Governing doc sections returned beside a `prepare_change` code answer.
const PREPARE_CHANGE_DOC_LIMIT: usize = 3;

fn is_markdown_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown") || lower.ends_with(".mdx")
}

/// Whether a change request is about the docs themselves (so Markdown files
/// are edit targets, not reference material).
fn task_targets_docs(task: &str, entry_files: &[String]) -> bool {
    if entry_files.iter().any(|file| is_markdown_path(file)) {
        return true;
    }
    let lower = task.to_ascii_lowercase();
    [".md", "readme", "docs/", "changelog"]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Reorder a bundle's files and symbols by reciprocal rank fusion of its own
/// file order and the text ranking.
/// Files outside one list get only the other list's term.
#[cfg(test)]
fn fuse_bundle_with_text_ranking(
    bundle: &mut lattice_core::intelligence::TaskBundle,
    text_ranked: &[&str],
) {
    fuse_bundle_with_rankings(bundle, &[text_ranked]);
}

/// Reciprocal rank fusion of the bundle's own file order with each ranking
/// in `rankings`; a file outside a ranking gets no term from it.
fn fuse_bundle_with_rankings(
    bundle: &mut lattice_core::intelligence::TaskBundle,
    rankings: &[&[&str]],
) {
    if rankings.iter().all(|ranking| ranking.is_empty()) {
        return;
    }
    let primary_len = bundle.primary_files.len();
    let mut files: Vec<lattice_core::intelligence::FileRecommendation> =
        std::mem::take(&mut bundle.primary_files);
    files.append(&mut bundle.secondary_files);
    let ranks: Vec<HashMap<&str, usize>> = rankings
        .iter()
        .map(|ranking| {
            ranking
                .iter()
                .enumerate()
                .map(|(index, file)| (*file, index + 1))
                .collect()
        })
        .collect();
    let fused: HashMap<String, f64> = files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let mut score = 1.0 / (RRF_K + (index + 1) as f64);
            for rank in &ranks {
                if let Some(rank) = rank.get(file.file.as_str()) {
                    score += 1.0 / (RRF_K + *rank as f64);
                }
            }
            (file.file.clone(), score)
        })
        .collect();
    let score_of = |file: &str| fused.get(file).copied().unwrap_or(0.0);
    // Stable sorts: ties keep the bundle's own order.
    files.sort_by(|a, b| {
        score_of(&b.file)
            .partial_cmp(&score_of(&a.file))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    bundle.secondary_files = files.split_off(primary_len.min(files.len()));
    bundle.primary_files = files;
    bundle.symbols.sort_by(|a, b| {
        score_of(&b.file)
            .partial_cmp(&score_of(&a.file))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

/// Put the files a change request edits ahead of the tests and examples that
/// support them, keeping each group's order and the primary list's length.
fn put_change_targets_first(bundle: &mut lattice_core::intelligence::TaskBundle) {
    use lattice_core::intelligence::is_supporting_code;
    let primary_len = bundle.primary_files.len();
    let mut files = std::mem::take(&mut bundle.primary_files);
    files.append(&mut bundle.secondary_files);
    // Stable: `false` (a change target) sorts before `true`.
    files.sort_by_key(|file| is_supporting_code(&file.file));
    bundle.secondary_files = files.split_off(primary_len.min(files.len()));
    bundle.primary_files = files;
    bundle
        .symbols
        .sort_by_key(|symbol| is_supporting_code(&symbol.file));
}

/// Move exact hits to the front of the bundle's symbols and files, in order,
/// adding any the ranking did not reach. Each carries evidence naming how it
/// matched, so an agent can see why it leads.
fn pin_exact_hits(
    bundle: &mut lattice_core::intelligence::TaskBundle,
    hits: &[lattice_core::intelligence::ExactHit],
) {
    use lattice_core::intelligence::{ExactKind, FileRecommendation, SymbolRecommendation};
    if hits.is_empty() {
        return;
    }
    let mut pinned_symbols = Vec::with_capacity(hits.len());
    let mut pinned_files: Vec<FileRecommendation> = Vec::new();
    for hit in hits {
        let evidence = match hit.kind {
            ExactKind::Name => format!("exact name match `{}`", hit.matched),
            ExactKind::Text => format!("contains the exact text at line {}", hit.line),
            ExactKind::Route => format!(
                "handles or calls route `{}` at line {}",
                hit.matched, hit.line
            ),
            ExactKind::Path => format!("in module `{}`", hit.matched),
        };
        let existing = bundle.symbols.iter().position(|symbol| {
            symbol.file == hit.file && Some(symbol.symbol.as_str()) == hit.symbol.as_deref()
        });
        let mut symbol = match existing {
            Some(index) => bundle.symbols.remove(index),
            None => SymbolRecommendation {
                symbol: hit.symbol.clone().unwrap_or_else(|| hit.file.clone()),
                symbol_handle: None,
                kind: hit.symbol_kind.clone(),
                file: hit.file.clone(),
                line: hit.line,
                role: "exact".to_string(),
                score: 0.0,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
            },
        };
        symbol.line = hit.line;
        symbol.confidence_band = "high".to_string();
        symbol.evidence.retain(|item| !item.starts_with("exact "));
        symbol.evidence.insert(0, evidence.clone());
        pinned_symbols.push(symbol);

        if pinned_files.iter().any(|file| file.file == hit.file) {
            continue;
        }
        let from_primary = bundle
            .primary_files
            .iter()
            .position(|file| file.file == hit.file);
        let from_secondary = bundle
            .secondary_files
            .iter()
            .position(|file| file.file == hit.file);
        let mut file = match (from_primary, from_secondary) {
            (Some(index), _) => bundle.primary_files.remove(index),
            (None, Some(index)) => bundle.secondary_files.remove(index),
            (None, None) => FileRecommendation {
                file: hit.file.clone(),
                score: 0.0,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
                reasons: Vec::new(),
            },
        };
        file.confidence_band = "high".to_string();
        file.reasons.retain(|reason| !reason.starts_with("exact "));
        file.reasons.insert(0, evidence);
        pinned_files.push(file);
    }
    pinned_symbols.append(&mut bundle.symbols);
    bundle.symbols = pinned_symbols;
    pinned_files.append(&mut bundle.primary_files);
    bundle.primary_files = pinned_files;
}

/// Largest indexed file read whole for an exact-text lookup.
const EXACT_SOURCE_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Reads an indexed file's source for exact-text lookups of text that no
/// symbol body holds. Paths are the graph's workspace-relative paths.
fn workspace_source_reader(root: &Path) -> impl Fn(&str) -> Option<String> + '_ {
    move |file: &str| {
        let path = root.join(file);
        let metadata = std::fs::metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > EXACT_SOURCE_MAX_BYTES {
            return None;
        }
        std::fs::read_to_string(path).ok()
    }
}

/// Put exact hits at the front of a context capsule's pivots, at grep's line,
/// replacing the same symbol where the ranking already found it.
fn pin_exact_hits_in_capsule(
    capsule: &mut lattice_core::query::ContextCapsule,
    hits: &[lattice_core::intelligence::ExactHit],
) {
    use lattice_core::intelligence::ExactKind;
    if hits.is_empty() {
        return;
    }
    let top = capsule
        .pivots
        .iter()
        .map(|pivot| pivot.score)
        .fold(1.0_f64, f64::max);
    let mut pinned = Vec::with_capacity(hits.len());
    for (rank, hit) in hits.iter().enumerate() {
        let symbol = hit.symbol.clone().unwrap_or_else(|| hit.file.clone());
        let existing = capsule
            .pivots
            .iter()
            .position(|pivot| pivot.file == hit.file && pivot.symbol == symbol);
        let source = existing
            .map(|index| capsule.pivots.remove(index).source)
            .unwrap_or_default();
        capsule
            .context
            .retain(|node| !(node.file == hit.file && node.symbol == symbol));
        pinned.push(lattice_core::query::PivotNode {
            symbol,
            kind: hit.symbol_kind.clone(),
            file: hit.file.clone(),
            line: hit.line,
            source,
            score: top + 1.0 - rank as f64 * 0.01,
            reason: match hit.kind {
                ExactKind::Name => format!("exact name match `{}`", hit.matched),
                ExactKind::Text => format!("contains the exact text at line {}", hit.line),
                ExactKind::Route => format!(
                    "handles or calls route `{}` at line {}",
                    hit.matched, hit.line
                ),
                ExactKind::Path => format!("in module `{}`", hit.matched),
            },
        });
    }
    pinned.append(&mut capsule.pivots);
    capsule.pivots = pinned;
}

/// Whether to run the search an agent would run next. Only an exact answer
/// is sure: on Eagle, 6 of 29 answers whose top file both rankings agreed on
/// still missed the file.
fn search_fallback_needed(confidence: &Value) -> bool {
    confidence["level"].as_str() != Some("exact")
}

/// The search that ran for an unsure answer, as returned to the agent.
fn search_fallback_value(found: &lattice_core::intelligence::GrepFallback) -> Value {
    json!({
        "ran": found.command,
        "words": found.words,
        "files_searched": found.files_searched,
        "note": "run by Lattice because the answer is not sure; files ranked by how many of the words they contain",
        "results": found.files.iter().map(|hit| json!({
            "file": hit.file,
            "words": hit.words,
            "matches": hit.matches,
            "lines": hit.lines.iter().map(|(line, text)| json!({"line": line, "text": text})).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    })
}

/// Re-derive what describes the answer from its final order: the tests (for
/// the top files, ranked) and the overview (where to start and why). Both
/// were computed for the files before fusion and exact pinning, so they
/// could name a file the answer no longer leads with.
fn describe_final_answer(
    bundle: &mut lattice_core::intelligence::TaskBundle,
    graph: &CodeGraph,
    rules: &[lattice_core::intelligence::ProjectRule],
) {
    let top_files: Vec<String> = bundle
        .symbols
        .iter()
        .map(|symbol| symbol.file.clone())
        .chain(bundle.primary_files.iter().map(|file| file.file.clone()))
        .fold(Vec::new(), |mut files, file| {
            if !files.contains(&file) {
                files.push(file);
            }
            files
        })
        .into_iter()
        .take(3)
        .collect();
    if top_files.is_empty() {
        return;
    }
    let top_symbols: Vec<String> = bundle
        .symbols
        .iter()
        .take(3)
        .map(|symbol| symbol.symbol.clone())
        .collect();
    let limit = bundle.tests.len().max(3);
    let selected = lattice_core::intelligence::find_relevant_tests(
        graph,
        &top_files,
        &top_symbols,
        None,
        rules,
        limit,
    );
    if !selected.tests.is_empty() {
        bundle.tests = selected.tests;
    }

    let start = match bundle.symbols.first() {
        Some(symbol) => {
            // Internal one-word labels ("capsule", "pivot") explain nothing to
            // an agent; the first reason written as a phrase does.
            let why = symbol
                .evidence
                .iter()
                .find(|reason| reason.contains(' '))
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            format!(
                "Start at `{}:{}` `{}`{why}.",
                symbol.file, symbol.line, symbol.symbol
            )
        }
        None => format!("Start at `{}`.", top_files[0]),
    };
    let also: Vec<String> = top_files
        .iter()
        .filter(|file| Some(file.as_str()) != bundle.symbols.first().map(|s| s.file.as_str()))
        .take(2)
        .map(|file| format!("`{file}`"))
        .collect();
    bundle.overview = if also.is_empty() {
        start
    } else {
        format!("{start} Then {}.", also.join(" and "))
    };
}

/// Give every listed symbol a reason. Items the ranking reached without
/// recorded evidence get the factual one: the file-text words they matched, a
/// symbol-name match, or a code-graph relation.
fn fill_missing_evidence(
    bundle: &mut lattice_core::intelligence::TaskBundle,
    text_hits: &[lattice_core::intelligence::FileTextHit],
) {
    for symbol in bundle
        .symbols
        .iter_mut()
        .filter(|symbol| symbol.evidence.is_empty())
    {
        let reason = match text_hits.iter().find(|hit| hit.file == symbol.file) {
            Some(hit) if !hit.matched.is_empty() => format!(
                "file text matches {}",
                hit.matched
                    .iter()
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ if symbol.role == "pivot" => "symbol name matches the request".to_string(),
            _ => "related to the top matches through the code graph".to_string(),
        };
        symbol.evidence.push(reason);
    }
}

/// How sure the answer is, from evidence an agent can check:
/// - `exact`: a named symbol or verbatim text was found and leads;
/// - `strong`: the top file is in the top 3 of both independent rankings
///   (symbol names and file text);
/// - `weak`: there are results but the two rankings disagree on the top;
/// - `none`: no code was found.
///
/// Every level but `exact` carries a grep command for the request's words.
fn answer_confidence(
    bundle: &lattice_core::intelligence::TaskBundle,
    name_ranked: &[String],
    text_hits: &[lattice_core::intelligence::FileTextHit],
    exact: &[lattice_core::intelligence::ExactHit],
    query: &str,
) -> Value {
    use lattice_core::intelligence::ExactKind;
    if let Some(hit) = exact.first() {
        let reason = match hit.kind {
            ExactKind::Name => format!(
                "exact name match `{}` at {}:{}",
                hit.matched, hit.file, hit.line
            ),
            ExactKind::Text => format!("exact text found at {}:{}", hit.file, hit.line),
            ExactKind::Route => {
                format!("route `{}` found at {}:{}", hit.matched, hit.file, hit.line)
            }
            ExactKind::Path => format!("module `{}` is {}", hit.matched, hit.file),
        };
        return json!({"level": "exact", "reason": reason});
    }
    let top = bundle
        .symbols
        .first()
        .map(|symbol| symbol.file.clone())
        .or_else(|| bundle.primary_files.first().map(|file| file.file.clone()));
    let fallback = grep_fallback(text_hits, query);
    let Some(top) = top else {
        return json!({
            "level": "none",
            "reason": "no code matched the request",
            "fallback": fallback,
        });
    };
    let by_names = name_ranked.iter().take(3).any(|file| *file == top);
    let by_text = text_hits.iter().take(3).any(|hit| hit.file == top);
    if by_names && by_text {
        return json!({
            "level": "strong",
            "reason": format!("{top} is in the top 3 by both symbol names and file text"),
        });
    }
    json!({
        "level": "weak",
        "reason": format!(
            "the symbol-name and file-text rankings disagree on the top file ({top} is in the top 3 by {})",
            if by_names { "names only" } else if by_text { "file text only" } else { "neither" }
        ),
        "fallback": fallback,
    })
}

/// A strong answer must also be confirmed by the independent text search:
/// the top file has to be in the search's top 3. Otherwise it is weak.
fn confirm_with_search(
    confidence: &mut Value,
    top: Option<&str>,
    found: &lattice_core::intelligence::GrepFallback,
) {
    if confidence["level"].as_str() != Some("strong") {
        return;
    }
    let Some(top) = top else {
        return;
    };
    let rank = found
        .files
        .iter()
        .position(|hit| hit.file == top)
        .map(|at| at + 1);
    let reason = confidence["reason"].as_str().unwrap_or("").to_string();
    let Some(object) = confidence.as_object_mut() else {
        return;
    };
    match rank {
        Some(rank) if rank <= 3 => {
            object.insert(
                "reason".into(),
                json!(format!("{reason}, and the text search ranks it {rank}")),
            );
        }
        Some(rank) => {
            object.insert("level".into(), json!("weak"));
            object.insert(
                "reason".into(),
                json!(format!("{reason}, but the text search ranks it {rank}")),
            );
        }
        None => {
            object.insert("level".into(), json!("weak"));
            object.insert(
                "reason".into(),
                json!(format!(
                    "{reason}, but it is not in the text search results"
                )),
            );
        }
    }
}

/// A grep command for the request's rarest matched words, for answers that
/// are not sure.
fn grep_fallback(text_hits: &[lattice_core::intelligence::FileTextHit], query: &str) -> String {
    let mut words: Vec<String> = text_hits
        .first()
        .map(|hit| hit.matched.iter().take(3).cloned().collect())
        .unwrap_or_default();
    if words.is_empty() {
        let mut candidates: Vec<&str> = query
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|word| word.len() >= 5)
            .collect();
        candidates.sort_by_key(|word| std::cmp::Reverse(word.len()));
        words = candidates.into_iter().take(3).map(str::to_string).collect();
    }
    let patterns: Vec<String> = words.iter().map(|word| format!("-e '{word}'")).collect();
    format!("rg -n -i {}", patterns.join(" "))
}

/// The usual reciprocal-rank-fusion constant.
const RRF_K: f64 = 60.0;

/// Text-ranked files added to the code query: the first enter as pivots, the
/// next as supporting context. Scores are relative to the top text match, so
/// agreement with the name ranking adds up and a weak text match stays weak.
const TEXT_RANKED_PIVOT_FILES: usize = 2;
const TEXT_RANKED_CONTEXT_FILES: usize = 3;
const TEXT_RANKED_MAX_SCORE: f64 = 1.0;

/// Symbols the embedding search returns for one request.
const SEMANTIC_FUSION_SYMBOLS: usize = 80;
/// Files from the embedding ranking added to the capsule as context.
const SEMANTIC_FUSION_FILES: usize = 8;

/// On unless `LATTICE_SEMANTIC_FUSION` is `0`/`false`/`no`/`off`. Without
/// stored vectors (background vector sync is opt-in) the search returns
/// nothing and the answer is unchanged.
fn semantic_fusion_enabled() -> bool {
    !matches!(
        std::env::var("LATTICE_SEMANTIC_FUSION").ok().as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// Files in order of their nearest symbol to the request embedding, docs left
/// out. The best symbol of each of the first `SEMANTIC_FUSION_FILES` joins the
/// capsule as context, so a file no word matched can still be ranked.
fn add_semantic_ranked_code(
    capsule: &mut lattice_core::query::ContextCapsule,
    graph: &lattice_core::graph::CodeGraph,
    hits: &[lattice_core::storage::VectorSearchResult],
) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for (name, file, byte_offset, similarity) in hits {
        let lower = file.to_ascii_lowercase();
        if lower.ends_with(".md") || lower.ends_with(".mdx") || lower.ends_with(".markdown") {
            continue;
        }
        if files.iter().any(|kept| kept == file) {
            continue;
        }
        files.push(file.clone());
        if files.len() > SEMANTIC_FUSION_FILES {
            continue;
        }
        let id = lattice_core::symbols::SymbolId {
            file: file.clone(),
            name: name.clone(),
            byte_offset: *byte_offset,
        };
        let Some(node) = graph.get_node(&id) else {
            continue;
        };
        capsule.context.push(lattice_core::query::ContextNode {
            symbol: node.name.clone(),
            kind: node.kind.short_code().to_string(),
            file: node.file.clone(),
            line: node.line,
            skeleton: String::new(),
            relationship: format!("embedding similarity {similarity:.2}"),
            score: (*similarity as f64).clamp(0.0, 1.0) * TEXT_RANKED_MAX_SCORE,
        });
    }
    files
}

fn add_text_ranked_code(
    capsule: &mut lattice_core::query::ContextCapsule,
    hits: &[lattice_core::intelligence::FileTextHit],
) {
    let Some(top) = hits
        .first()
        .map(|hit| hit.score)
        .filter(|score| *score > 0.0)
    else {
        return;
    };
    for (rank, hit) in hits.iter().enumerate() {
        let Some(symbol) = hit.best_symbol.clone() else {
            continue;
        };
        let score = TEXT_RANKED_MAX_SCORE * hit.score / top;
        let reason = format!(
            "file text matches {}",
            hit.matched
                .iter()
                .take(4)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
        if rank < TEXT_RANKED_PIVOT_FILES {
            capsule.pivots.push(lattice_core::query::PivotNode {
                symbol,
                kind: hit.best_kind.clone(),
                file: hit.file.clone(),
                line: hit.best_line,
                source: String::new(),
                score,
                reason,
            });
        } else {
            capsule.context.push(lattice_core::query::ContextNode {
                symbol,
                kind: hit.best_kind.clone(),
                file: hit.file.clone(),
                line: hit.best_line,
                skeleton: String::new(),
                relationship: reason,
                score,
            });
        }
    }
}

/// Code symbols named by the top governing doc sections, added to the code
/// query's context at a moderate score (not as anchors): at most
/// `DOC_REFERENCED_CODE_LIMIT`, from the top `DOC_REFERENCED_SECTIONS`
/// sections, no tests and no docs.
const DOC_REFERENCED_SECTIONS: usize = 2;
const DOC_REFERENCED_CODE_LIMIT: usize = 4;
const DOC_REFERENCED_CODE_SCORE: f64 = 0.5;

fn add_doc_referenced_code(
    capsule: &mut lattice_core::query::ContextCapsule,
    report: &lattice_core::intelligence::DocsCapsule,
) {
    let top_sections: Vec<String> = report
        .docs
        .iter()
        .take(DOC_REFERENCED_SECTIONS)
        .map(|doc| format!("{}:{}", doc.file, doc.symbol))
        .collect();
    let referenced = report
        .related_symbols
        .iter()
        .filter(|symbol| {
            symbol
                .mentioned_from
                .iter()
                .any(|source| top_sections.contains(source))
        })
        .filter(|symbol| !is_markdown_path(&symbol.file) && !is_test_path(&symbol.file))
        .take(DOC_REFERENCED_CODE_LIMIT);
    for symbol in referenced {
        let already = capsule
            .pivots
            .iter()
            .any(|pivot| pivot.file == symbol.file && pivot.symbol == symbol.symbol)
            || capsule
                .context
                .iter()
                .any(|node| node.file == symbol.file && node.symbol == symbol.symbol);
        if already {
            continue;
        }
        capsule.context.push(lattice_core::query::ContextNode {
            symbol: symbol.symbol.clone(),
            kind: symbol.kind.clone(),
            file: symbol.file.clone(),
            line: symbol.line,
            skeleton: String::new(),
            relationship: format!(
                "named by governing doc {}",
                symbol.mentioned_from.first().cloned().unwrap_or_default()
            ),
            score: DOC_REFERENCED_CODE_SCORE,
        });
    }
}

fn is_test_path(file: &str) -> bool {
    let lower = file.to_ascii_lowercase();
    lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.contains("/test_")
        || lower.starts_with("test_")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.contains("_test.")
}

/// File-path scoring can still rank a Markdown file as a code target; the
/// docs ranker owns docs in a `prepare_change` answer.
fn remove_markdown_from_bundle(bundle: &mut lattice_core::intelligence::TaskBundle) {
    bundle
        .primary_files
        .retain(|file| !is_markdown_path(&file.file));
    bundle
        .secondary_files
        .retain(|file| !is_markdown_path(&file.file));
    bundle
        .symbols
        .retain(|symbol| !is_markdown_path(&symbol.file));
}

/// Tokens `fit_rendered_workflow_projection` keeps free for the
/// `omitted_items` report and truncation flag it attaches after shrinking.
const FINAL_FIT_RESERVE_TOKENS: usize = 48;

fn set_workflow_truncated(value: &mut Value) {
    if let Some(object) = value.as_object_mut() {
        object.insert("truncated".to_string(), Value::Bool(true));
    }
}

fn refresh_workflow_approx_tokens(
    value: &mut Value,
    render: WorkflowRenderMode,
    wire_format: WorkflowWireFormat,
) {
    for _ in 0..2 {
        let tokens = rendered_workflow_text_tokens(value, render, wire_format);
        if let Some(object) = value.as_object_mut() {
            object.insert("approx_tokens".to_string(), json!(tokens));
        }
    }
}

fn densify_workflow_value(value: Value) -> Value {
    match value {
        Value::Array(items) => {
            Value::Array(items.into_iter().map(densify_workflow_value).collect())
        }
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .map(|(key, value)| (dense_key(&key).to_string(), densify_workflow_value(value)))
                .collect(),
        ),
        other => other,
    }
}

fn dense_key(key: &str) -> &str {
    match key {
        "overview" => "ov",
        "query" => "q",
        "scenario" => "sn",
        "intent" => "i",
        "primary_files" => "pf",
        "secondary_files" => "sf",
        "edit_files" => "efi",
        "supporting_files" => "sfi",
        "likely_entrypoints" => "le",
        "plausible_entrypoints" => "pe",
        "execution_path" => "ep",
        "plausible_paths" => "pp",
        "guards" => "gd",
        "side_effects" => "sx",
        "failure_branches" => "fb",
        "candidate_spans" => "ps",
        "affected_callers" => "ac",
        "affected_dependencies" => "ad",
        "relevant_docs" => "rd",
        "stale_doc_signals" => "sd",
        "files" => "fs",
        "symbols" => "sy",
        "tests" => "ts",
        "test_gaps" => "tg",
        "matched_rules" => "mr",
        "memory_highlights" => "mh",
        "memories" => "mm",
        "risks" => "rk",
        "rationale" => "ra",
        "changed_files" => "cf",
        "changed_symbols" => "cs",
        "affected_symbols" => "af",
        "review_checklist" => "rc",
        "active_symbols" => "as",
        "nearby_symbols" => "ny",
        "key_files" => "kf",
        "key_symbols" => "ks",
        "notable_symbols" => "no",
        "architecture" => "ar",
        "conventions" => "cv",
        "durable_patterns" => "dp",
        "extracted_files" => "ef",
        "extracted_symbols" => "es",
        "suspects" => "su",
        "related_symbols" => "ry",
        "likely_causes" => "lc",
        "next_steps" => "nx",
        "suggested_expand" => "x",
        "context_handle" => "h",
        "context_origin" => "o",
        "delivery_mode" => "dm",
        "wire_format" => "wf",
        "single_anchor_used" => "sa",
        "semantic_fallback_used" => "se",
        "outcome_memory_reuse_count" => "or",
        "health" => "hlth",
        "agent_retrieval_contract" => "arc",
        "next_action" => "na",
        "budget" => "bg",
        "budget_max_tokens" => "bmt",
        "approx_tokens" => "apt",
        "truncated" => "tr",
        "playbook_memory" => "pm",
        "focus" => "fo",
        "reason" => "r",
        "file" => "f",
        "symbol" => "s",
        "score" => "sc",
        "confidence" => "cf",
        "confidence_band" => "cb",
        "assertion_type" => "at",
        "verification_status" => "vs",
        "confidence_reason" => "cr",
        "supersedes_memory_id" => "smi",
        "superseded_by_memory_id" => "sbi",
        "contradicts_memory_ids" => "cms",
        "contradicted_by_memory_ids" => "cbi",
        "freshness_policy" => "fp",
        "freshness_policy_detail" => "fd",
        "provenance" => "pv",
        "evidence" => "ev",
        "source" => "src",
        "reference" => "rf",
        "captured_at" => "cat",
        "detail" => "dt",
        "note" => "nt",
        "reasons" => "rs",
        "kind" => "k",
        "line" => "ln",
        "line_span" => "ls",
        "start_line" => "sl",
        "end_line" => "el",
        "from_symbol" => "frs",
        "from_symbol_handle" => "frh",
        "from_kind" => "frk",
        "from_file" => "frf",
        "from_line" => "frl",
        "to_symbol" => "tos",
        "to_symbol_handle" => "toh",
        "to_kind" => "tok",
        "to_file" => "tof",
        "to_line" => "tol",
        "signal_type" => "sgt",
        "relationship" => "rp",
        "role" => "ro",
        "level" => "lv",
        "message" => "m",
        "matched_files" => "mf",
        "matched_symbols" => "ms",
        "impact_count" => "ic",
        "summary" => "sm",
        "why" => "w",
        "content" => "ct",
        "memory_type" => "mt",
        "scope" => "sp",
        "is_stale" => "st",
        "status" => "stt",
        "added_lines" => "al",
        "removed_lines" => "rl",
        "hunk_count" => "hc",
        "change_kind" => "ck",
        "via" => "v",
        _ => key,
    }
}

fn truncate_array_field(object: &mut serde_json::Map<String, Value>, key: &str, limit: usize) {
    let remove = match object.get_mut(key) {
        Some(Value::Array(items)) => {
            if limit == 0 {
                true
            } else {
                items.truncate(limit);
                items.is_empty()
            }
        }
        _ => false,
    };

    if remove {
        object.remove(key);
    }
}

fn truncate_string_field(object: &mut serde_json::Map<String, Value>, key: &str, limit: usize) {
    if let Some(Value::String(text)) = object.get_mut(key) {
        *text = truncate_text_value(text, limit);
    }
}

fn truncate_array_strings_field(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    limit: usize,
    text_limit: usize,
) {
    let remove = match object.get_mut(key) {
        Some(Value::Array(items)) => {
            for item in items.iter_mut() {
                if let Some(text) = item.as_str() {
                    *item = Value::String(truncate_text_value(text, text_limit));
                }
            }
            if limit == 0 {
                true
            } else {
                items.truncate(limit);
                items.is_empty()
            }
        }
        _ => false,
    };

    if remove {
        object.remove(key);
    }
}

fn strip_array_object_field(object: &mut serde_json::Map<String, Value>, key: &str, field: &str) {
    if let Some(Value::Array(items)) = object.get_mut(key) {
        for item in items {
            if let Some(entry) = item.as_object_mut() {
                entry.remove(field);
            }
        }
    }
}

fn shorten_array_object_string_field(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    field: &str,
    limit: usize,
) {
    if let Some(Value::Array(items)) = object.get_mut(key) {
        for item in items {
            if let Some(entry) = item.as_object_mut() {
                if let Some(text) = entry.get(field).and_then(|value| value.as_str()) {
                    entry.insert(
                        field.to_string(),
                        Value::String(truncate_text_value(text, limit)),
                    );
                }
            }
        }
    }
}

fn shorten_memory_entries(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    text_limit: usize,
) {
    if let Some(Value::Array(items)) = object.get_mut(key) {
        for item in items.iter_mut() {
            if let Some(entry) = item.as_object_mut() {
                if let Some(content) = entry.get("content").and_then(|value| value.as_str()) {
                    entry.insert(
                        "content".to_string(),
                        Value::String(truncate_text_value(content, text_limit)),
                    );
                } else if let Some(content) = entry.get("ct").and_then(|value| value.as_str()) {
                    entry.insert(
                        "ct".to_string(),
                        Value::String(truncate_text_value(content, text_limit)),
                    );
                }
            }
        }
    }
}

fn truncate_text_value(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        value.to_string()
    } else {
        let cutoff = limit.saturating_sub(3);
        let boundary = value
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= cutoff)
            .last()
            .unwrap_or(0);
        format!("{}...", &value[..boundary])
    }
}

fn first_confidence_band<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_array()?
        .first()?
        .get("confidence_band")?
        .as_str()
}

fn array_len(value: &Value, key: &str) -> usize {
    value
        .get(key)
        .and_then(|item| item.as_array())
        .map(|items| items.len())
        .unwrap_or(0)
}

fn attach_workflow_metadata(value: &mut Value, metadata: &WorkflowRunMetadata) {
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "delivery_mode".to_string(),
            json!(metadata.delivery_mode.as_str()),
        );
        if metadata.wire_format != "standard" {
            object.insert(
                "wire_format".to_string(),
                json!(metadata.wire_format.as_str()),
            );
        }
        if metadata.single_anchor_used {
            object.insert("single_anchor_used".to_string(), json!(true));
        }
        if metadata.semantic_fallback_used {
            object.insert("semantic_fallback_used".to_string(), json!(true));
        }
        if metadata.outcome_memory_reuse_count > 0 {
            object.insert(
                "outcome_memory_reuse_count".to_string(),
                json!(metadata.outcome_memory_reuse_count),
            );
        }
    }
}

fn summarize_workflow_outcome_content(
    task: &str,
    status: &str,
    summary: Option<&str>,
    files: &[String],
    symbols: &[String],
    tests: &[String],
) -> String {
    let mut parts = vec![format!("Workflow outcome for '{}': {}.", task, status)];

    if let Some(summary) = summary {
        parts.push(format!("Summary: {}.", summary.trim_end_matches('.')));
    }
    if !files.is_empty() {
        parts.push(format!(
            "Files: {}.",
            files.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        ));
    }
    if !symbols.is_empty() {
        parts.push(format!(
            "Symbols: {}.",
            symbols
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !tests.is_empty() {
        parts.push(format!(
            "Tests: {}.",
            tests.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
        ));
    }

    parts.join(" ")
}

fn combined_workflow_source_query(
    task: &str,
    summary: Option<&str>,
    inherited_query: Option<&str>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(summary) = summary.map(str::trim).filter(|value| !value.is_empty()) {
        parts.push(summary.to_string());
    }
    if let Some(inherited_query) = inherited_query
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        parts.push(inherited_query.to_string());
    }
    if !task.trim().is_empty() {
        parts.push(task.trim().to_string());
    }
    dedupe_string_values(&mut parts);
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn workflow_outcome_identifiers(
    task: &str,
    summary: Option<&str>,
    source_query: Option<&str>,
    files: &[String],
) -> Vec<String> {
    let mut terms = Vec::new();
    for source in std::iter::once(task)
        .chain(summary.into_iter())
        .chain(source_query.into_iter())
        .chain(files.iter().map(String::as_str))
    {
        for term in memory_v2::get_task_memory::structured_query_terms(source, None) {
            if !terms.contains(&term) {
                terms.push(term);
            }
        }
    }
    terms
}

fn memory_to_value(
    memory: &Memory,
    structured_fields: Option<&MemoryStructuredFields>,
    include_session_id: bool,
) -> Value {
    // Memory retrieval paths historically emitted `type`; keep `memory_class`
    // as the canonical alias on every serialized record so retrieval callers
    // can consume one stable typed-memory shape.
    let memory_class = MemoryClass::from_memory_type(&memory.memory_type);
    let mut value = json!({
        "id": memory.id,
        "content": memory.content,
        "type": memory.memory_type.as_str(),
        "memory_class": memory_class.as_str(),
        "scope": memory.scope.as_str(),
        "confidence": memory.confidence,
        "linked_symbols": memory.linked_symbols,
        "linked_files": memory.linked_files,
        "workspace_id": memory.workspace_id,
        "branch": memory.branch,
        "refresh_key": memory.refresh_key,
        "source_query": memory.source_query,
        "created_at": memory.created_at,
        "last_accessed": memory.last_accessed,
        "access_count": memory.access_count,
        "is_stale": memory.is_stale,
        "stale_reason": memory.stale_reason,
    });

    if let Some(object) = value.as_object_mut() {
        if include_session_id {
            object.insert("session_id".to_string(), json!(memory.session_id));
        }

        if let Some(fields) = structured_fields {
            object.insert(
                "memory_class".to_string(),
                json!(fields.memory_class.as_str()),
            );
            object.insert(
                "assertion_type".to_string(),
                json!(fields.assertion_type.as_str()),
            );
            object.insert(
                "verification_status".to_string(),
                json!(fields.verification_status.as_str()),
            );
            object.insert(
                "confidence_reason".to_string(),
                json!(fields.confidence_reason),
            );
            object.insert(
                "supersedes_memory_id".to_string(),
                json!(fields.supersedes_memory_id),
            );
            object.insert(
                "superseded_by_memory_id".to_string(),
                json!(fields.superseded_by_memory_id),
            );
            object.insert(
                "contradicts_memory_ids".to_string(),
                json!(fields.contradicts_memory_ids),
            );
            object.insert(
                "contradicted_by_memory_ids".to_string(),
                json!(fields.contradicted_by_memory_ids),
            );
            object.insert(
                "freshness_policy".to_string(),
                json!(fields.freshness_policy.as_str()),
            );
            object.insert(
                "freshness_policy_detail".to_string(),
                json!(fields.freshness_policy_detail),
            );
            object.insert("provenance".to_string(), json!(fields.provenance));
            object.insert("evidence".to_string(), json!(fields.evidence));
        }
    }

    value
}

fn serialize_memory_value(
    store: &MemoryStore,
    memory: &Memory,
    include_session_id: bool,
) -> Result<Value, (i32, String)> {
    let structured_fields = store.get_structured_fields(&memory.id).map_err(|e| {
        (
            -32603,
            format!("Failed to load structured memory fields: {}", e),
        )
    })?;
    Ok(memory_to_value(
        memory,
        structured_fields.as_ref(),
        include_session_id,
    ))
}

fn serialize_memory_values(
    store: &MemoryStore,
    memories: &[Memory],
    include_session_id: bool,
) -> Result<Vec<Value>, (i32, String)> {
    memories
        .iter()
        .map(|memory| serialize_memory_value(store, memory, include_session_id))
        .collect()
}

fn memory_is_delivery_eligible(memory: &Memory) -> bool {
    !memory.is_stale
        && !matches!(
            memory.verification_status,
            MemoryVerificationStatus::Stale
                | MemoryVerificationStatus::Contradicted
                | MemoryVerificationStatus::Superseded
                | MemoryVerificationStatus::Expired
                | MemoryVerificationStatus::Invalidated
        )
        && memory.refresh_key.as_deref() != Some("repo_playbook")
        && !memory
            .refresh_key
            .as_deref()
            .is_some_and(|key| key.starts_with("subsystem_playbook::"))
}

fn memory_delivery_receipt_value(authority: &str, session_id: &str, projection: &[Value]) -> Value {
    let payload_hash = format!(
        "sha256:{:x}",
        Sha256::digest(serde_json::to_vec(projection).unwrap_or_default())
    );
    let delivery_id = format!(
        "mdel_{:x}",
        Sha256::digest(format!("{session_id}\0{authority}\0{payload_hash}").as_bytes())
    );
    json!({
        "authority": authority,
        "delivery_id": delivery_id,
        "payload_hash": payload_hash,
        "ack_required": true
    })
}

/// Attach the fields that identify a record's owning memory authority. This is
/// deliberately done at the RPC boundary so a shared record is never rendered
/// as if its local SQLite id belonged to the querying repository.
fn annotate_shared_memory_value(
    value: &mut Value,
    qualified_id: &str,
    source_tier: &str,
    cross_repo: bool,
    origin_repository_id: Option<&str>,
    origin_checkout_id: Option<&str>,
    effective_verification_status: &str,
    trust_reason: &str,
) {
    let annotate = |object: &mut serde_json::Map<String, Value>| {
        object.insert("id".to_string(), json!(qualified_id));
        object.insert("memory_id".to_string(), json!(qualified_id));
        object.insert("source_tier".to_string(), json!(source_tier));
        object.insert("cross_repo".to_string(), json!(cross_repo));
        object.insert(
            "origin_repository_id".to_string(),
            json!(origin_repository_id),
        );
        object.insert("origin_checkout_id".to_string(), json!(origin_checkout_id));
        object.insert(
            "effective_verification_status".to_string(),
            json!(effective_verification_status),
        );
        object.insert("trust_reason".to_string(), json!(trust_reason));
        if cross_repo {
            object.insert("verification_status".to_string(), json!("unverified"));
            object.insert("trust_status".to_string(), json!("advisory"));
        }
    };
    if let Some(object) = value.as_object_mut() {
        if object.contains_key("memory_id") {
            object.insert("memory_id".to_string(), json!(qualified_id));
        }
        annotate(object);
        if let Some(memory) = object.get_mut("memory").and_then(Value::as_object_mut) {
            annotate(memory);
        }
    }
}

fn annotate_memory_freshness_values(
    values: &mut [Value],
    memories: &[Memory],
    workspace_root: &Path,
) {
    for (value, memory) in values.iter_mut().zip(memories) {
        let Some(warning) = memory_current_state_warning(memory, workspace_root) else {
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "trust_status".to_string(),
                    json!(memory_trust_status(memory, None)),
                );
                object.insert(
                    "trust_reason".to_string(),
                    json!(memory_trust_reason(memory, None)),
                );
                if let Some(conflict) = memory_workspace_conflict(memory) {
                    object.insert("workspace_conflict".to_string(), conflict);
                }
                if let Some(diagnostic) = memory_workspace_path_diagnostic(memory) {
                    object.insert("workspace_path_diagnostic".to_string(), diagnostic);
                }
            }
            continue;
        };
        if let Some(object) = value.as_object_mut() {
            object.insert("freshness_warning".to_string(), warning);
            object.insert(
                "trust_status".to_string(),
                json!(memory_trust_status(memory, Some("freshness_warning"))),
            );
            object.insert(
                "trust_reason".to_string(),
                json!(memory_trust_reason(memory, Some("freshness_warning"))),
            );
            if let Some(conflict) = memory_workspace_conflict(memory) {
                object.insert("workspace_conflict".to_string(), conflict);
            }
            if let Some(diagnostic) = memory_workspace_path_diagnostic(memory) {
                object.insert("workspace_path_diagnostic".to_string(), diagnostic);
            }
        }
    }
}

fn memory_trust_status(memory: &Memory, warning: Option<&str>) -> &'static str {
    if memory.is_stale
        || matches!(
            memory.verification_status,
            MemoryVerificationStatus::Stale
                | MemoryVerificationStatus::Superseded
                | MemoryVerificationStatus::Contradicted
                | MemoryVerificationStatus::Expired
                | MemoryVerificationStatus::Invalidated
        )
    {
        "stale"
    } else if warning.is_some()
        || matches!(
            memory.verification_status,
            MemoryVerificationStatus::Unverified | MemoryVerificationStatus::InReview
        )
    {
        "advisory"
    } else {
        "trusted"
    }
}

fn memory_trust_reason(memory: &Memory, warning: Option<&str>) -> &'static str {
    if warning.is_some() {
        "freshness_warning"
    } else if memory.is_stale {
        "marked_stale"
    } else {
        match memory.verification_status {
            MemoryVerificationStatus::Verified => "verified",
            MemoryVerificationStatus::InReview => "verification_in_review",
            MemoryVerificationStatus::Unverified => "unverified",
            MemoryVerificationStatus::Stale => "verification_stale",
            MemoryVerificationStatus::Superseded => "superseded",
            MemoryVerificationStatus::Contradicted => "contradicted",
            MemoryVerificationStatus::Expired => "expired",
            MemoryVerificationStatus::Invalidated => "invalidated",
        }
    }
}

fn memory_workspace_conflict(memory: &Memory) -> Option<Value> {
    let workspace = memory.workspace_id.as_deref()?;
    let mut conflicting_paths = Vec::new();
    for path in memory
        .linked_files
        .iter()
        .filter(|file| file.starts_with('/'))
    {
        if !Path::new(path).starts_with(workspace) {
            conflicting_paths.push(path.clone());
        }
    }
    if conflicting_paths.is_empty() {
        return None;
    }
    Some(json!({
        "kind": "linked_absolute_path_outside_memory_workspace",
        "workspace_id": workspace,
        "conflicting_paths": conflicting_paths.into_iter().take(8).collect::<Vec<_>>(),
        "reason": "Memory workspace provenance does not contain one or more linked absolute file paths; consider an auditable repair, supersession, or invalidation proposal."
    }))
}

fn memory_workspace_path_diagnostic(memory: &Memory) -> Option<Value> {
    memory.workspace_id.as_deref()?;
    if memory.linked_files.is_empty()
        || memory.linked_files.iter().any(|file| file.starts_with('/'))
    {
        return None;
    }
    Some(json!({
        "kind": "workspace_unverifiable_from_relative_paths",
        "relative_paths": memory.linked_files.iter().take(8).collect::<Vec<_>>(),
        "reason": "Memory provenance cannot be cross-checked against workspace ownership because linked files are relative paths only."
    }))
}

fn memory_current_state_warning(memory: &Memory, workspace_root: &Path) -> Option<Value> {
    if memory.is_stale
        || matches!(
            memory.verification_status,
            MemoryVerificationStatus::Verified
                | MemoryVerificationStatus::Stale
                | MemoryVerificationStatus::Superseded
                | MemoryVerificationStatus::Contradicted
                | MemoryVerificationStatus::Expired
                | MemoryVerificationStatus::Invalidated
        )
    {
        return None;
    }

    let searchable_text = format!(
        "{} {} {}",
        memory.content,
        memory.source_query.as_deref().unwrap_or_default(),
        memory.refresh_key.as_deref().unwrap_or_default()
    )
    .to_ascii_lowercase();
    let failure_claim = ["blocked", "failure", "failed", "partial", "remain"]
        .iter()
        .any(|term| searchable_text.contains(term));
    if !failure_claim {
        return None;
    }

    let mut paths = Vec::new();
    for file in &memory.linked_files {
        let path = PathBuf::from(file);
        paths.push(if path.is_absolute() {
            path
        } else {
            workspace_root.join(path)
        });
    }
    for path in extract_absolute_paths(&memory.content)
        .into_iter()
        .chain(extract_absolute_paths(
            memory.source_query.as_deref().unwrap_or_default(),
        ))
    {
        if !paths.iter().any(|existing| existing == &path) {
            paths.push(path);
        }
    }

    let changed_paths: Vec<String> = paths
        .into_iter()
        .filter_map(|path| {
            let modified = path.metadata().ok()?.modified().ok()?;
            let modified = modified
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            (modified > memory.created_at).then(|| path.to_string_lossy().to_string())
        })
        .take(8)
        .collect();
    if changed_paths.is_empty() {
        return None;
    }

    Some(json!({
        "kind": "referenced_files_changed_after_memory",
        "reason": "This unverified memory contains failure/blocker language and at least one referenced local file was modified after the memory was recorded; treat it as advisory until verified or superseded.",
        "changed_paths": changed_paths,
    }))
}

fn extract_absolute_paths(text: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|ch: char| {
            matches!(
                ch,
                ',' | ';' | ':' | ')' | '(' | '[' | ']' | '{' | '}' | '"' | '\''
            )
        });
        if !token.starts_with('/') {
            continue;
        }
        let path = PathBuf::from(token);
        if !paths.iter().any(|existing| existing == &path) {
            paths.push(path);
        }
    }
    paths
}

fn memory_verification_status_for_recall(value: &Value) -> &str {
    value
        .get("verification_status")
        .and_then(|item| item.as_str())
        .or_else(|| {
            if value
                .get("is_stale")
                .and_then(|item| item.as_bool())
                .unwrap_or(false)
            {
                Some("stale")
            } else {
                None
            }
        })
        .unwrap_or("unverified")
}

fn memory_assertion_type_for_recall(value: &Value) -> &str {
    value
        .get("assertion_type")
        .and_then(|item| item.as_str())
        .or_else(|| {
            value
                .get("refresh_key")
                .and_then(|item| item.as_str())
                .filter(|key| key.starts_with("workflow_outcome::"))
                .map(|_| "workflow_outcome")
        })
        .or_else(|| {
            value
                .get("type")
                .or_else(|| value.get("memory_type"))
                .and_then(|item| item.as_str())
        })
        .unwrap_or("observation")
}

fn memory_verification_rank(value: &Value) -> i32 {
    match memory_verification_status_for_recall(value) {
        "verified" => 6,
        "in_review" => 5,
        "unverified" => 4,
        "superseded" => 2,
        "contradicted" => 1,
        "stale" => 0,
        _ => 3,
    }
}

fn memory_scope_rank(value: &Value, preferred_branch: Option<&str>) -> i32 {
    match value
        .get("scope")
        .and_then(|item| item.as_str())
        .unwrap_or("session")
    {
        "branch" => {
            if preferred_branch.is_some()
                && value.get("branch").and_then(|item| item.as_str()) == preferred_branch
            {
                4
            } else {
                2
            }
        }
        "repo" => 3,
        "session" => 1,
        _ => 0,
    }
}

fn memory_assertion_rank(value: &Value) -> i32 {
    match memory_assertion_type_for_recall(value) {
        "workflow_outcome" => 4,
        "constraint" => 3,
        "decision" | "pattern" | "anti_pattern" => 2,
        "exploration" => 1,
        _ => 0,
    }
}

fn memory_is_weaker(value: &Value) -> bool {
    matches!(
        memory_verification_status_for_recall(value),
        "stale" | "contradicted" | "superseded"
    ) || value
        .get("superseded_by_memory_id")
        .map(|item| !item.is_null())
        .unwrap_or(false)
        || value
            .get("contradicted_by_memory_ids")
            .and_then(|item| item.as_array())
            .map(|items| !items.is_empty())
            .unwrap_or(false)
        || value
            .get("is_stale")
            .and_then(|item| item.as_bool())
            .unwrap_or(false)
}

fn memory_recall_priority(
    value: &Value,
    preferred_branch: Option<&str>,
) -> (i32, i32, i32, i32, i64, u64, u64) {
    let assertion_type = memory_assertion_type_for_recall(value);
    let is_workflow_outcome = assertion_type == "workflow_outcome"
        || value
            .get("refresh_key")
            .and_then(|item| item.as_str())
            .map(|key| key.starts_with("workflow_outcome::"))
            .unwrap_or(false);
    let confidence = (value
        .get("confidence")
        .and_then(|item| item.as_f64())
        .unwrap_or(0.0)
        * 1000.0)
        .round() as i64;

    (
        memory_verification_rank(value),
        if is_workflow_outcome { 1 } else { 0 },
        if is_workflow_outcome {
            memory_scope_rank(value, preferred_branch)
        } else {
            0
        },
        (memory_assertion_rank(value) * 2)
            + memory_scope_rank(value, preferred_branch)
            + if memory_is_weaker(value) { 0 } else { 1 },
        confidence,
        value
            .get("access_count")
            .and_then(|item| item.as_u64())
            .unwrap_or(0),
        value
            .get("created_at")
            .and_then(|item| item.as_u64())
            .unwrap_or(0),
    )
}

fn sort_memory_values_for_recall(values: &mut [Value], preferred_branch: Option<&str>) {
    values.sort_by(|left, right| {
        memory_recall_priority(right, preferred_branch)
            .cmp(&memory_recall_priority(left, preferred_branch))
    });
}

fn build_memory_query(query: Option<&str>, files: &[String], symbols: &[String]) -> Option<String> {
    let mut terms = Vec::new();

    if let Some(query) = query {
        // Structured remediation identifiers are hard anchors. Put them ahead
        // of generic prose so a bounded query cannot discard a late IU/PX/etc.
        // token merely because the task starts with four ordinary words.
        terms.extend(memory_v2::get_task_memory::structured_query_terms(
            query, None,
        ));
        terms.extend(extract_search_terms(query, 4));
    }

    for symbol in symbols.iter().take(2) {
        terms.extend(extract_search_terms(symbol, 1));
    }

    for file in files.iter().take(2) {
        terms.extend(extract_search_terms(file, 1));
    }

    if terms.is_empty() {
        None
    } else {
        let mut seen = HashSet::new();
        terms.retain(|term| seen.insert(term.clone()));
        Some(terms.join(" "))
    }
}

fn extract_search_terms(value: &str, limit: usize) -> Vec<String> {
    let mut terms = Vec::new();
    for part in value.split(|c: char| !c.is_alphanumeric()) {
        if part.len() < 3 {
            continue;
        }
        let normalized = part.to_lowercase();
        if terms.iter().any(|existing| existing == &normalized) {
            continue;
        }
        terms.push(normalized);
        if terms.len() >= limit {
            break;
        }
    }
    terms
}

fn seed_from_task_bundle(bundle: &TaskBundle) -> ExpandContextSeed {
    let mut files = Vec::new();
    for file in bundle
        .primary_files
        .iter()
        .map(|item| item.file.as_str())
        .chain(bundle.secondary_files.iter().map(|item| item.file.as_str()))
    {
        push_seed_file(&mut files, file);
    }
    normalize_seed_values(&mut files);

    let mut symbols = Vec::new();
    for symbol in &bundle.symbols {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    normalize_seed_values(&mut symbols);

    ExpandContextSeed {
        query: Some(bundle.query.clone()),
        files,
        symbols,
        tests: bundle.tests.iter().map(|item| item.file.clone()).collect(),
        memories: memory_seed_values(&bundle.memories, &bundle.memory_highlights),
    }
}

fn seed_from_plan_edit_bundle(bundle: &PlanEditBundle) -> ExpandContextSeed {
    let mut files = Vec::new();
    for file in bundle
        .edit_files
        .iter()
        .map(|item| item.file.as_str())
        .chain(
            bundle
                .supporting_files
                .iter()
                .map(|item| item.file.as_str()),
        )
        .chain(bundle.candidate_spans.iter().map(|item| item.file.as_str()))
        .chain(
            bundle
                .affected_callers
                .iter()
                .map(|item| item.file.as_str()),
        )
        .chain(
            bundle
                .affected_dependencies
                .iter()
                .map(|item| item.file.as_str()),
        )
    {
        push_seed_file(&mut files, file);
    }
    normalize_seed_values(&mut files);

    let mut symbols = Vec::new();
    for symbol in &bundle.symbols {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    for span in &bundle.candidate_spans {
        push_seed_symbol(
            &mut symbols,
            span.symbol_handle.as_deref(),
            Some(span.symbol.as_str()),
        );
    }
    for impact in &bundle.affected_callers {
        push_seed_symbol(
            &mut symbols,
            impact.symbol_handle.as_deref(),
            Some(impact.symbol.as_str()),
        );
    }
    for impact in &bundle.affected_dependencies {
        push_seed_symbol(
            &mut symbols,
            impact.symbol_handle.as_deref(),
            Some(impact.symbol.as_str()),
        );
    }
    normalize_seed_values(&mut symbols);

    ExpandContextSeed {
        query: Some(bundle.query.clone()),
        files,
        symbols,
        tests: bundle.tests.iter().map(|item| item.file.clone()).collect(),
        memories: memory_seed_values(&bundle.memories, &bundle.memory_highlights),
    }
}

fn seed_from_trace_scenario_bundle(bundle: &ScenarioTraceBundle) -> ExpandContextSeed {
    let mut files = Vec::new();
    for file in bundle
        .likely_entrypoints
        .iter()
        .map(|item| item.file.as_str())
        .chain(
            bundle
                .plausible_entrypoints
                .iter()
                .map(|item| item.file.as_str()),
        )
        .chain(bundle.guards.iter().map(|item| item.file.as_str()))
        .chain(bundle.side_effects.iter().map(|item| item.file.as_str()))
        .chain(
            bundle
                .failure_branches
                .iter()
                .map(|item| item.file.as_str()),
        )
        .chain(bundle.relevant_docs.iter().map(|item| item.file.as_str()))
    {
        push_seed_file(&mut files, file);
    }
    for segment in &bundle.execution_path {
        push_seed_file(&mut files, &segment.from_file);
        push_seed_file(&mut files, &segment.to_file);
    }
    for segment in &bundle.plausible_paths {
        push_seed_file(&mut files, &segment.from_file);
        push_seed_file(&mut files, &segment.to_file);
    }
    normalize_seed_values(&mut files);

    let mut symbols = Vec::new();
    for symbol in bundle
        .likely_entrypoints
        .iter()
        .chain(bundle.plausible_entrypoints.iter())
    {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    for segment in bundle
        .execution_path
        .iter()
        .chain(bundle.plausible_paths.iter())
    {
        push_seed_symbol(
            &mut symbols,
            segment.from_symbol_handle.as_deref(),
            Some(segment.from_symbol.as_str()),
        );
        push_seed_symbol(
            &mut symbols,
            segment.to_symbol_handle.as_deref(),
            Some(segment.to_symbol.as_str()),
        );
    }
    for signal in bundle
        .guards
        .iter()
        .chain(bundle.side_effects.iter())
        .chain(bundle.failure_branches.iter())
    {
        push_seed_symbol(
            &mut symbols,
            signal.symbol_handle.as_deref(),
            Some(signal.symbol.as_str()),
        );
    }
    normalize_seed_values(&mut symbols);

    ExpandContextSeed {
        query: Some(bundle.scenario.clone()),
        files,
        symbols,
        tests: bundle.tests.iter().map(|item| item.file.clone()).collect(),
        memories: Vec::new(),
    }
}

fn seed_from_working_set_context(report: &WorkingSetContext) -> ExpandContextSeed {
    let mut files = Vec::new();
    for file in report.files.iter().map(|item| item.file.as_str()) {
        push_seed_file(&mut files, file);
    }
    normalize_seed_values(&mut files);

    let mut symbols = Vec::new();
    for symbol in &report.active_symbols {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    for symbol in &report.nearby_symbols {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    normalize_seed_values(&mut symbols);

    ExpandContextSeed {
        query: report.query.clone(),
        files,
        symbols,
        tests: report.tests.iter().map(|item| item.file.clone()).collect(),
        memories: memory_seed_values(&report.memories, &report.memory_highlights),
    }
}

fn seed_from_failure_diagnosis(report: &FailureDiagnosis) -> ExpandContextSeed {
    let mut files = Vec::new();
    for file in report
        .extracted_files
        .iter()
        .map(|item| item.as_str())
        .chain(report.suspects.iter().map(|item| item.file.as_str()))
    {
        push_seed_file(&mut files, file);
    }
    normalize_seed_values(&mut files);

    let mut symbols = Vec::new();
    for symbol in &report.extracted_symbols {
        push_seed_symbol(&mut symbols, None, Some(symbol));
    }
    for symbol in &report.suspects {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    for symbol in &report.related_symbols {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    normalize_seed_values(&mut symbols);

    ExpandContextSeed {
        query: Some(report.kind.clone()),
        files,
        symbols,
        tests: report.tests.iter().map(|item| item.file.clone()).collect(),
        memories: report
            .memory_highlights
            .iter()
            .map(|memory| {
                json!({
                    "id": memory.memory_id,
                    "content": memory.content,
                    "type": memory.memory_type,
                    "scope": memory.scope,
                    "is_stale": memory.is_stale
                })
            })
            .collect(),
    }
}

fn seed_from_subsystem_summary(report: &SubsystemSummary) -> ExpandContextSeed {
    let mut files = Vec::new();
    for file in report.key_files.iter().map(|item| item.file.as_str()) {
        push_seed_file(&mut files, file);
    }
    normalize_seed_values(&mut files);

    let mut symbols = Vec::new();
    for symbol in &report.key_symbols {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    normalize_seed_values(&mut symbols);

    ExpandContextSeed {
        query: Some(report.query.clone()),
        files,
        symbols,
        tests: report.tests.iter().map(|item| item.file.clone()).collect(),
        memories: report
            .memories
            .iter()
            .map(|memory| {
                json!({
                    "id": memory.memory_id,
                    "content": memory.content,
                    "type": memory.memory_type,
                    "scope": memory.scope,
                    "is_stale": memory.is_stale
                })
            })
            .collect(),
    }
}

fn seed_from_repo_playbook(report: &RepoPlaybook) -> ExpandContextSeed {
    let mut files = Vec::new();
    for file in report.key_files.iter().map(|item| item.file.as_str()) {
        push_seed_file(&mut files, file);
    }
    normalize_seed_values(&mut files);

    let mut symbols = Vec::new();
    for symbol in &report.notable_symbols {
        push_seed_symbol(
            &mut symbols,
            symbol.symbol_handle.as_deref(),
            Some(symbol.symbol.as_str()),
        );
    }
    normalize_seed_values(&mut symbols);

    ExpandContextSeed {
        query: Some(report.overview.clone()),
        files,
        symbols,
        tests: Vec::new(),
        memories: report
            .durable_patterns
            .iter()
            .map(|memory| {
                json!({
                    "id": memory.memory_id,
                    "content": memory.content,
                    "type": memory.memory_type,
                    "scope": memory.scope,
                    "is_stale": memory.is_stale
                })
            })
            .collect(),
    }
}

fn attach_context_handle(value: &mut Value, handle: &str, origin: &str) {
    if let Some(object) = value.as_object_mut() {
        object.insert("context_handle".to_string(), json!(handle));
        object.insert("context_origin".to_string(), json!(origin));
    }
}

fn push_seed_file(files: &mut Vec<String>, file: &str) {
    let trimmed = file.trim();
    if trimmed.is_empty() {
        return;
    }
    files.push(stable_file_focus_value(trimmed));
    files.push(trimmed.to_string());
}

fn push_seed_symbol(
    symbols: &mut Vec<String>,
    symbol_handle: Option<&str>,
    symbol_name: Option<&str>,
) {
    if let Some(handle) = symbol_handle.map(str::trim).filter(|item| !item.is_empty()) {
        symbols.push(handle.to_string());
    }
    if let Some(name) = symbol_name.map(str::trim).filter(|item| !item.is_empty()) {
        symbols.push(name.to_string());
    }
}

fn normalize_seed_values(values: &mut Vec<String>) {
    values.retain(|item| !item.trim().is_empty());
    values.sort();
    values.dedup();
}

fn extract_wrapped_tool_metrics(
    value: &Value,
) -> (
    usize,
    usize,
    Option<String>,
    Option<String>,
    ToolCallMetadata,
) {
    let texts: Vec<&str> = value["content"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(|inner| inner.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let payload_bytes = texts.iter().map(|text| text.len()).sum();
    let approx_tokens = payload_bytes / 4;
    let parsed = texts
        .iter()
        .find_map(|text| parse_wrapped_tool_payload(text));

    let context_handle = parsed
        .as_ref()
        .and_then(|inner| inner.get("context_handle").or_else(|| inner.get("h")))
        .and_then(|item| item.as_str())
        .map(|item| item.to_string());
    let context_origin = parsed
        .as_ref()
        .and_then(|inner| inner.get("context_origin").or_else(|| inner.get("o")))
        .and_then(|item| item.as_str())
        .map(|item| item.to_string());
    let metadata = ToolCallMetadata {
        delivery_mode: parsed
            .as_ref()
            .and_then(|inner| inner.get("delivery_mode").or_else(|| inner.get("dm")))
            .and_then(|item| item.as_str())
            .map(|item| item.to_string()),
        wire_format: parsed
            .as_ref()
            .and_then(|inner| inner.get("wire_format").or_else(|| inner.get("wf")))
            .and_then(|item| item.as_str())
            .map(|item| item.to_string()),
        single_anchor_used: parsed
            .as_ref()
            .and_then(|inner| inner.get("single_anchor_used").or_else(|| inner.get("sa")))
            .and_then(|item| item.as_bool())
            .unwrap_or(false),
        suggested_expand_focus: parsed
            .as_ref()
            .and_then(|inner| inner.get("suggested_expand").or_else(|| inner.get("x")))
            .and_then(|item| item.get("focus").or_else(|| item.get("fo")))
            .and_then(|item| item.as_str())
            .map(|item| item.to_string()),
        semantic_fallback_used: parsed
            .as_ref()
            .and_then(|inner| {
                inner
                    .get("semantic_fallback_used")
                    .or_else(|| inner.get("se"))
            })
            .and_then(|item| item.as_bool())
            .unwrap_or(false),
        outcome_memory_reuse_count: parsed
            .as_ref()
            .and_then(|inner| {
                inner
                    .get("outcome_memory_reuse_count")
                    .or_else(|| inner.get("or"))
            })
            .and_then(|item| item.as_u64())
            .unwrap_or(0) as usize,
    };

    (
        payload_bytes,
        approx_tokens,
        context_handle,
        context_origin,
        metadata,
    )
}

fn parse_wrapped_tool_payload(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text).ok().or_else(|| {
        text.split_once("\n\nStructured payload:\n")
            .and_then(|(_, payload)| serde_json::from_str::<Value>(payload).ok())
    })
}

fn dedupe_memory_values(values: &mut Vec<Value>) {
    let mut seen = HashSet::new();
    values.retain(|value| {
        let key = value
            .get("id")
            .and_then(|item| item.as_str())
            .map(|item| item.to_string())
            .unwrap_or_else(|| value.to_string());
        seen.insert(key)
    });
}

fn report_memory_highlights(values: &[Value], limit: usize) -> Vec<MemoryHighlight> {
    values
        .iter()
        .filter_map(|value| {
            let content = value.get("content")?.as_str()?;
            Some(MemoryHighlight {
                memory_id: value
                    .get("memory_id")
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)?
                    .to_string(),
                content: truncate_memory_snippet(content, 120),
                memory_type: value
                    .get("type")
                    .or_else(|| value.get("memory_type"))
                    .and_then(|item| item.as_str())
                    .unwrap_or("observation")
                    .to_string(),
                scope: value
                    .get("scope")
                    .and_then(|item| item.as_str())
                    .unwrap_or("session")
                    .to_string(),
                is_stale: value
                    .get("is_stale")
                    .and_then(|item| item.as_bool())
                    .unwrap_or(false),
                assertion_type: value
                    .get("assertion_type")
                    .and_then(|item| item.as_str())
                    .map(|item| item.to_string()),
                verification_status: value
                    .get("verification_status")
                    .and_then(|item| item.as_str())
                    .map(|item| item.to_string()),
                confidence_reason: value
                    .get("confidence_reason")
                    .and_then(|item| item.as_str())
                    .map(|item| item.to_string()),
                freshness_policy: value
                    .get("freshness_policy")
                    .and_then(|item| item.as_str())
                    .map(|item| item.to_string()),
                freshness_policy_detail: value
                    .get("freshness_policy_detail")
                    .and_then(|item| item.as_str())
                    .map(|item| item.to_string()),
            })
        })
        .take(limit.max(1))
        .collect()
}

fn build_failure_overview_value(base: &str, memory: Option<&MemoryHighlight>) -> String {
    if let Some(memory) = memory {
        return format!(
            "{} Consider {}.",
            base.trim_end_matches('.'),
            memory_reference_phrase(memory)
        );
    }
    base.to_string()
}

fn memory_reference_phrase(memory: &MemoryHighlight) -> String {
    format!("prior {} {}", memory.scope, memory.memory_type)
}

fn memory_seed_values(memories: &[Value], highlights: &[MemoryHighlight]) -> Vec<Value> {
    if !memories.is_empty() {
        return memories.to_vec();
    }

    highlights
        .iter()
        .map(|memory| {
            json!({
                "id": memory.memory_id,
                "content": memory.content,
                "type": memory.memory_type,
                "scope": memory.scope,
                "is_stale": memory.is_stale
            })
        })
        .collect()
}

fn cached_memory_reference_from_qualified(
    encoded: &str,
    repository_id: &str,
) -> Option<super::context_cache::CachedMemoryReference> {
    if let Some(rest) = encoded.strip_prefix("organization:") {
        let (organization, memory_id) = rest.split_once(':')?;
        return (!organization.is_empty() && !memory_id.is_empty()).then(|| {
            super::context_cache::CachedMemoryReference {
                authority: format!("organization:{organization}"),
                memory_id: memory_id.to_string(),
            }
        });
    }
    if let Some(rest) = encoded.strip_prefix("repository:") {
        let (repository, memory_id) = rest.rsplit_once(':')?;
        return (!repository.is_empty() && !memory_id.is_empty()).then(|| {
            super::context_cache::CachedMemoryReference {
                authority: format!("repository:{repository}"),
                memory_id: memory_id.to_string(),
            }
        });
    }
    (!encoded.trim().is_empty()).then(|| super::context_cache::CachedMemoryReference {
        authority: format!("repository:{repository_id}"),
        memory_id: encoded.to_string(),
    })
}

fn truncate_memory_snippet(content: &str, limit: usize) -> String {
    let mut output = String::new();
    for ch in content.chars().take(limit) {
        output.push(ch);
    }
    if content.chars().count() > limit {
        output.push_str("...");
    }
    output
}

#[cfg(test)]
mod tests {
    include!("memory_retention_delivery_tests.rs");

    use super::{
        build_failure_overview_value, count_outcome_memory_reuse, extract_wrapped_tool_metrics,
        memory_seed_values, memory_store_status_value, parse_shared_memory_config,
        parse_workflow_response_options, parse_wrapped_tool_payload, report_memory_highlights,
        seed_from_plan_edit_bundle, seed_from_task_bundle, seed_from_trace_scenario_bundle,
        stable_refresh_key, summarize_workflow_outcome_content, workflow_outcome_identifiers,
        wrap_tool_result, wrap_workflow_tool_result, GitIntelligenceSnapshotHandle,
        HealthFactsSnapshotHandle, McpHandler, PublishedHealthFacts, QueryJobError, RequestHandler,
        SharedMemoryRuntime, WorkflowRenderMode, WorkflowRunMetadata, FULL_WORKFLOW_TOKEN_CAP,
    };
    use lattice_core::events::{EventStore, EventWriter};
    use lattice_core::git_intelligence::{CommitSample, GitHistoryMiner, PathChange};
    use lattice_core::graph::CodeGraph;
    use lattice_core::health::graph_facts::GraphFactProducer;
    use lattice_core::indexer::Indexer;
    use lattice_core::intelligence::ExpandContextSeed;
    use lattice_core::intelligence::{
        EditSpanRecommendation, FileRecommendation, PlanEditBundle, ScenarioPathSegment,
        ScenarioSignal, ScenarioTraceBundle, SymbolRecommendation, TaskBundle,
    };
    use lattice_core::memory::model::{
        Memory, MemoryAssertionType, MemoryClass, MemoryEvidence, MemoryFreshnessPolicy,
        MemoryProvenance, MemoryStructuredFields, MemoryVerificationStatus,
    };
    use lattice_core::memory::{
        MemoryScope, MemoryStore, MemoryStoreAvailability, MemoryStoreFailureKind, MemoryType,
    };
    use lattice_core::query::QueryEngine;
    use lattice_core::query::QueryIntent;
    use lattice_core::storage::{GraphStore, StoredGitIntelligenceSnapshot};
    use lattice_core::symbols::SymbolId;
    use lattice_core::symbols::{Language, SymbolKind};
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::{oneshot, Mutex};

    #[test]
    fn public_remember_schema_exposes_conditional_memory_evolution_contract() {
        let tools = McpHandler::agent_tools_list_response();
        let remember = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "remember")
            .expect("remember tool");
        let schema = &remember["inputSchema"];
        assert_eq!(schema["additionalProperties"], false);
        assert!(schema["properties"]["kind"]["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("evolution")));
        let evolution = schema["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .find(|branch| branch["properties"]["kind"]["const"] == "evolution")
            .expect("evolution branch");
        assert_eq!(evolution["required"], json!(["kind", "action"]));
        assert_eq!(evolution["oneOf"][0]["required"], json!(["memory_id"]));
        assert_eq!(evolution["oneOf"][1]["required"], json!(["proposal_id"]));
    }

    #[test]
    fn memory_status_surfaces_unavailable_storage_cause_and_recovery() {
        let value = memory_store_status_value(&MemoryStoreAvailability::Unavailable {
            path: PathBuf::from("/tmp/memories.db"),
            kind: MemoryStoreFailureKind::AccessDenied,
            reason: "permission denied".to_string(),
        });
        assert_eq!(value["status"], "unavailable");
        assert_eq!(value["kind"], "access_denied");
        assert_eq!(value["path"], "/tmp/memories.db");
        assert_eq!(value["reason"], "permission denied");
        assert!(value["recovery"]
            .as_str()
            .unwrap_or_default()
            .contains("permission"));
    }

    #[test]
    fn test_report_memory_highlights_truncates_content() {
        let long_content = "repo-playbook ".repeat(40);
        let highlights = report_memory_highlights(
            &[json!({
                "id": "memory-long",
                "content": long_content,
                "type": "pattern",
                "scope": "repo",
                "is_stale": false
            })],
            3,
        );

        assert_eq!(highlights.len(), 1);
        assert_eq!(highlights[0].memory_id, "memory-long");
        assert!(highlights[0].content.len() <= 123);
        assert!(highlights[0].content.ends_with("..."));
    }

    #[test]
    fn test_build_failure_overview_value_uses_short_memory_reference() {
        let highlights = report_memory_highlights(
            &[json!({
                "id": "memory-overview",
                "content": "durable-note ".repeat(30),
                "type": "pattern",
                "scope": "repo",
                "is_stale": false
            })],
            1,
        );

        let overview = build_failure_overview_value("test diagnosis.", highlights.first());
        assert!(overview.contains("Consider prior repo pattern."));
        assert!(overview.len() < 80);
        assert_eq!(highlights[0].memory_id, "memory-overview");
    }

    #[test]
    fn test_memory_seed_values_falls_back_to_highlights() {
        let seeded = memory_seed_values(
            &[],
            &[super::MemoryHighlight {
                memory_id: "memory-1".to_string(),
                content: "prior repo pattern".to_string(),
                memory_type: "pattern".to_string(),
                scope: "repo".to_string(),
                is_stale: false,
                assertion_type: None,
                verification_status: None,
                confidence_reason: None,
                freshness_policy: None,
                freshness_policy_detail: None,
            }],
        );

        assert_eq!(seeded.len(), 1);
        assert_eq!(seeded[0]["id"], "memory-1");
        assert_eq!(seeded[0]["content"], "prior repo pattern");
    }

    /// Round 3: the text ranker alone found the right file in the top 5 for
    /// 45 of 52 dev prompts, but the bundle found it for 44: text-ranked files
    /// at rank 3-5 entered only as supporting context and name-matched pivots
    /// outranked them. Reciprocal rank fusion of the bundle's file order and
    /// the text order lets agreement between the two signals win.
    #[test]
    fn bundle_files_and_symbols_follow_the_fused_name_and_text_ranking() {
        let file = |name: &str| FileRecommendation {
            file: name.to_string(),
            score: 1.0,
            confidence_band: "medium".to_string(),
            evidence: Vec::new(),
            reasons: Vec::new(),
        };
        let symbol = |name: &str, file: &str| SymbolRecommendation {
            symbol: name.to_string(),
            symbol_handle: None,
            kind: "fn".to_string(),
            file: file.to_string(),
            line: 1,
            role: "pivot".to_string(),
            score: 1.0,
            confidence_band: "medium".to_string(),
            evidence: Vec::new(),
        };
        let mut bundle = TaskBundle {
            query: String::new(),
            intent: QueryIntent::FixBug,
            overview: String::new(),
            suggested_expand: None,
            primary_files: vec![file("a.py"), file("b.py")],
            secondary_files: vec![file("c.py"), file("d.py")],
            symbols: vec![
                symbol("a1", "a.py"),
                symbol("b1", "b.py"),
                symbol("c1", "c.py"),
                symbol("a2", "a.py"),
            ],
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };
        let text = ["c.py", "e.py", "b.py"];

        super::fuse_bundle_with_text_ranking(&mut bundle, &text);

        let files: Vec<&str> = bundle
            .primary_files
            .iter()
            .chain(&bundle.secondary_files)
            .map(|f| f.file.as_str())
            .collect();
        // b: 1/62 + 1/63; c: 1/63 + 1/61; a: 1/61 only; d: 1/64 only.
        assert_eq!(files, vec!["c.py", "b.py", "a.py", "d.py"]);
        assert_eq!(
            bundle.primary_files.len(),
            2,
            "the primary/secondary split keeps its size"
        );
        let symbols: Vec<&str> = bundle.symbols.iter().map(|s| s.symbol.as_str()).collect();
        assert_eq!(
            symbols,
            vec!["c1", "b1", "a1", "a2"],
            "symbols follow their file, stable within it"
        );
    }

    #[test]
    fn test_seed_from_task_bundle_includes_stable_and_legacy_handles() {
        let symbol_handle = SymbolId {
            file: "src/auth.ts".to_string(),
            name: "loginUser".to_string(),
            byte_offset: 41,
        }
        .stable_handle();
        let bundle = TaskBundle {
            query: "Fix login timeout".to_string(),
            intent: QueryIntent::FixBug,
            overview: "Likely edit: auth login".to_string(),
            suggested_expand: None,
            primary_files: vec![FileRecommendation {
                file: "src/auth.ts".to_string(),
                score: 9.1,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
                reasons: vec!["entry file".to_string()],
            }],
            secondary_files: Vec::new(),
            symbols: vec![SymbolRecommendation {
                symbol: "loginUser".to_string(),
                symbol_handle: Some(symbol_handle.clone()),
                kind: "fn".to_string(),
                file: "src/auth.ts".to_string(),
                line: 12,
                role: "pivot".to_string(),
                score: 8.4,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
            }],
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };

        let seed = seed_from_task_bundle(&bundle);
        assert!(
            seed.files.contains(&"src/auth.ts".to_string()),
            "expected legacy file seed for backward compatibility: {:?}",
            seed.files
        );
        assert!(
            seed.files.contains(&"file_id:src/auth.ts".to_string()),
            "expected stable file handle in seed: {:?}",
            seed.files
        );
        assert!(
            seed.symbols.contains(&"loginUser".to_string()),
            "expected legacy symbol seed for backward compatibility: {:?}",
            seed.symbols
        );
        assert!(
            seed.symbols.contains(&symbol_handle),
            "expected stable symbol handle in seed: {:?}",
            seed.symbols
        );
    }

    #[test]
    fn test_seed_from_plan_edit_bundle_includes_stable_and_legacy_handles() {
        let symbol_handle = SymbolId {
            file: "src/auth.ts".to_string(),
            name: "loginUser".to_string(),
            byte_offset: 41,
        }
        .stable_handle();
        let bundle = PlanEditBundle {
            query: "Fix login timeout".to_string(),
            intent: QueryIntent::FixBug,
            overview: "Patch the auth flow and verify callers.".to_string(),
            suggested_expand: None,
            edit_files: vec![FileRecommendation {
                file: "src/auth.ts".to_string(),
                score: 9.1,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
                reasons: vec!["entry file".to_string()],
            }],
            supporting_files: Vec::new(),
            symbols: vec![SymbolRecommendation {
                symbol: "loginUser".to_string(),
                symbol_handle: Some(symbol_handle.clone()),
                kind: "fn".to_string(),
                file: "src/auth.ts".to_string(),
                line: 12,
                role: "pivot".to_string(),
                score: 8.4,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
            }],
            candidate_spans: vec![EditSpanRecommendation {
                file: "src/auth.ts".to_string(),
                symbol: "loginUser".to_string(),
                symbol_handle: Some(symbol_handle.clone()),
                line_span: "12-32".to_string(),
                start_line: 12,
                end_line: 32,
                reason: "Primary auth branch".to_string(),
                confidence_band: "high".to_string(),
            }],
            affected_callers: Vec::new(),
            affected_dependencies: Vec::new(),
            relevant_docs: Vec::new(),
            stale_doc_signals: Vec::new(),
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };

        let seed = seed_from_plan_edit_bundle(&bundle);
        assert!(
            seed.files.contains(&"src/auth.ts".to_string()),
            "expected legacy file seed for backward compatibility: {:?}",
            seed.files
        );
        assert!(
            seed.files.contains(&"file_id:src/auth.ts".to_string()),
            "expected stable file handle in seed: {:?}",
            seed.files
        );
        assert!(
            seed.symbols.contains(&"loginUser".to_string()),
            "expected legacy symbol seed for backward compatibility: {:?}",
            seed.symbols
        );
        assert!(
            seed.symbols.contains(&symbol_handle),
            "expected stable symbol handle in seed: {:?}",
            seed.symbols
        );
    }

    #[test]
    fn test_seed_from_trace_scenario_bundle_includes_stable_and_legacy_handles() {
        let symbol_handle = SymbolId {
            file: "src/auth.ts".to_string(),
            name: "loginUser".to_string(),
            byte_offset: 41,
        }
        .stable_handle();
        let next_symbol_handle = SymbolId {
            file: "src/session.ts".to_string(),
            name: "refreshSession".to_string(),
            byte_offset: 88,
        }
        .stable_handle();
        let bundle = ScenarioTraceBundle {
            scenario: "why does login fail after refresh".to_string(),
            intent: QueryIntent::Explore,
            overview: "Trace login through refresh edge.".to_string(),
            suggested_expand: None,
            likely_entrypoints: vec![SymbolRecommendation {
                symbol: "loginUser".to_string(),
                symbol_handle: Some(symbol_handle.clone()),
                kind: "fn".to_string(),
                file: "src/auth.ts".to_string(),
                line: 12,
                role: "entrypoint".to_string(),
                score: 9.2,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
            }],
            plausible_entrypoints: Vec::new(),
            execution_path: vec![ScenarioPathSegment {
                from_symbol: "loginUser".to_string(),
                from_symbol_handle: Some(symbol_handle.clone()),
                from_kind: "fn".to_string(),
                from_file: "src/auth.ts".to_string(),
                from_line: 12,
                to_symbol: "refreshSession".to_string(),
                to_symbol_handle: Some(next_symbol_handle),
                to_kind: "fn".to_string(),
                to_file: "src/session.ts".to_string(),
                to_line: 44,
                relationship: "calls".to_string(),
                score: 8.8,
                confidence_band: "high".to_string(),
                rationale: vec!["edge".to_string()],
            }],
            plausible_paths: Vec::new(),
            guards: vec![ScenarioSignal {
                signal_type: "guard".to_string(),
                symbol: "loginUser".to_string(),
                symbol_handle: Some(symbol_handle.clone()),
                kind: "fn".to_string(),
                file: "src/auth.ts".to_string(),
                line: 15,
                summary: "validate credentials".to_string(),
                score: 7.2,
                confidence_band: "medium".to_string(),
            }],
            side_effects: Vec::new(),
            failure_branches: Vec::new(),
            relevant_docs: Vec::new(),
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };

        let seed = seed_from_trace_scenario_bundle(&bundle);
        assert!(
            seed.files.contains(&"src/auth.ts".to_string()),
            "expected legacy file seed for backward compatibility: {:?}",
            seed.files
        );
        assert!(
            seed.files.contains(&"file_id:src/auth.ts".to_string()),
            "expected stable file handle in seed: {:?}",
            seed.files
        );
        assert!(
            seed.symbols.contains(&"loginUser".to_string()),
            "expected legacy symbol seed for backward compatibility: {:?}",
            seed.symbols
        );
        assert!(
            seed.symbols.contains(&symbol_handle),
            "expected stable symbol handle in seed: {:?}",
            seed.symbols
        );
    }

    #[test]
    fn test_extract_wrapped_tool_metrics_reads_workflow_metadata() {
        let wrapped = wrap_tool_result(json!({
            "context_handle": "ctx-7",
            "context_origin": "prepare_change",
            "delivery_mode": "compact",
            "mode_reason": "kept compact",
            "semantic_fallback_used": true,
            "outcome_memory_reuse_count": 2,
            "suggested_expand": {
                "focus": "file:src/auth.ts",
                "reason": "top file"
            }
        }));

        let (_, _, handle, origin, metadata) = extract_wrapped_tool_metrics(&wrapped);
        assert_eq!(handle.as_deref(), Some("ctx-7"));
        assert_eq!(origin.as_deref(), Some("prepare_change"));
        assert_eq!(metadata.delivery_mode.as_deref(), Some("compact"));
        assert_eq!(metadata.wire_format, None);
        assert!(!metadata.single_anchor_used);
        assert_eq!(
            metadata.suggested_expand_focus.as_deref(),
            Some("file:src/auth.ts")
        );
        assert!(metadata.semantic_fallback_used);
        assert_eq!(metadata.outcome_memory_reuse_count, 2);
    }

    #[test]
    fn test_extract_wrapped_tool_metrics_reads_dense_workflow_metadata() {
        let wrapped = wrap_tool_result(json!({
            "h": "ctx-8",
            "o": "diagnose_failure",
            "dm": "tiny",
            "wf": "dense",
            "sa": true,
            "se": true,
            "or": 1,
            "x": {
                "fo": "symbol:_verify_org_access",
                "r": "top suspect"
            }
        }));

        let (_, _, handle, origin, metadata) = extract_wrapped_tool_metrics(&wrapped);
        assert_eq!(handle.as_deref(), Some("ctx-8"));
        assert_eq!(origin.as_deref(), Some("diagnose_failure"));
        assert_eq!(metadata.delivery_mode.as_deref(), Some("tiny"));
        assert_eq!(metadata.wire_format.as_deref(), Some("dense"));
        assert!(metadata.single_anchor_used);
        assert_eq!(
            metadata.suggested_expand_focus.as_deref(),
            Some("symbol:_verify_org_access")
        );
        assert!(metadata.semantic_fallback_used);
        assert_eq!(metadata.outcome_memory_reuse_count, 1);
    }

    #[test]
    fn test_wrap_workflow_tool_result_markdown_returns_only_summary() {
        let wrapped = wrap_workflow_tool_result(
            json!({
                "overview": "Likely edit: auth. focus loginUser.",
                "context_handle": "ctx-9",
                "context_origin": "prepare_change",
                "delivery_mode": "compact",
                "primary_files": [
                    { "file": "src/auth.ts" }
                ],
                "symbols": [
                    { "symbol": "loginUser" }
                ],
                "suggested_expand": {
                    "focus": "file:src/auth.ts",
                    "reason": "top file"
                }
            }),
            WorkflowRenderMode::Markdown,
        );

        let text = wrapped["content"][0]["text"]
            .as_str()
            .expect("expected text payload");
        assert!(text.contains("### Summary"));
        assert!(text.contains("- Overview: Likely edit: auth. focus loginUser."));
        assert!(text.contains("- Top file: `src/auth.ts`"));
        assert!(text.contains("- Top symbol: `loginUser`"));
        assert!(!text.contains("### Structured Payload"));
        assert!(!text.contains("```json"));
        assert!(!text.contains("lattice-metrics"));
    }

    #[test]
    fn deadline_partial_markdown_keeps_the_normal_summary_and_one_warning() {
        let wrapped = wrap_workflow_tool_result(
            json!({
                "partial": true,
                "partial_reason": "deadline",
                "last_completed_stage": "graph_expansion",
                "result_set_state": "ranked_so_far",
                "context_handle": "ctx-deadline",
                "overview": "Ranked published snapshot results.",
                "primary_files": [{ "file": "src/auth.rs" }],
            }),
            WorkflowRenderMode::Markdown,
        );
        let text = wrapped["content"][0]["text"]
            .as_str()
            .expect("markdown text");
        let warning = "Partial result: the retrieval deadline was reached after graph_expansion; results below are ranked from completed stages.";
        assert_eq!(text.matches(warning).count(), 1);
        assert!(text.contains("### Summary"));
        assert!(text.contains("Ranked published snapshot results."));
        assert!(!text.contains("timeout"));
    }

    #[test]
    fn test_wrap_workflow_tool_result_summarizes_context_capsule_payload() {
        let wrapped = wrap_workflow_tool_result(
            json!({
                "query": "how does auth login work",
                "intent": "Explore",
                "pivots": [
                    {
                        "file": "src/auth.ts",
                        "symbol": "loginUser",
                        "line": 12,
                        "kind": "fn",
                        "source": "fn loginUser() {}",
                        "score": 9.8,
                        "reason": "keyword"
                    }
                ],
                "context": [
                    {
                        "file": "src/session.ts",
                        "symbol": "validateSession",
                        "line": 44,
                        "kind": "fn",
                        "skeleton": "fn validateSession(...)",
                        "relationship": "dependency",
                        "score": 5.1
                    }
                ],
                "context_handle": "ctx-11",
                "context_origin": "get_context_capsule",
                "suggested_expand": {
                    "focus": "symbol:loginUser",
                    "reason": "Expand the lead pivot to inspect nearby code and relationships."
                }
            }),
            WorkflowRenderMode::Markdown,
        );

        let text = wrapped["content"][0]["text"]
            .as_str()
            .expect("expected text payload");
        assert!(text.contains("### Summary"));
        assert!(text.contains("- Query: how does auth login work"));
        assert!(text.contains("- Top file: `src/auth.ts`"));
        assert!(text.contains("- Top symbol: `loginUser`"));
        assert!(!text.contains("- Suggested expand:"));
        assert!(!text.contains("### Structured Payload"));
    }

    #[test]
    fn test_wrap_workflow_tool_result_prefers_symbol_handle_in_suggested_expand() {
        let symbol_handle = SymbolId {
            file: "src/auth.ts".to_string(),
            name: "loginUser".to_string(),
            byte_offset: 41,
        }
        .stable_handle();
        let mut object = json!({
            "primary_files": [
                { "file": "src/auth.ts" }
            ],
            "symbols": [
                { "symbol": "loginUser", "symbol_handle": symbol_handle }
            ]
        })
        .as_object()
        .expect("expected object")
        .clone();
        super::ensure_suggested_expand("prepare_change", &mut object);

        let wrapped = wrap_tool_result(Value::Object(object));
        let (_, _, _, _, metadata) = extract_wrapped_tool_metrics(&wrapped);
        let expected = SymbolId {
            file: "src/auth.ts".to_string(),
            name: "loginUser".to_string(),
            byte_offset: 41,
        }
        .stable_handle();
        assert_eq!(
            metadata.suggested_expand_focus.as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn test_plan_edit_suggested_expand_prefers_candidate_span_handle() {
        let symbol_handle = SymbolId {
            file: "src/auth.ts".to_string(),
            name: "loginUser".to_string(),
            byte_offset: 41,
        }
        .stable_handle();
        let mut object = json!({
            "edit_files": [
                { "file": "src/auth.ts" }
            ],
            "candidate_spans": [
                { "file": "src/auth.ts", "symbol": "loginUser", "symbol_handle": symbol_handle }
            ]
        })
        .as_object()
        .expect("expected object")
        .clone();
        super::ensure_suggested_expand("plan_edit", &mut object);

        let wrapped = wrap_tool_result(Value::Object(object));
        let (_, _, _, _, metadata) = extract_wrapped_tool_metrics(&wrapped);
        let expected = SymbolId {
            file: "src/auth.ts".to_string(),
            name: "loginUser".to_string(),
            byte_offset: 41,
        }
        .stable_handle();
        assert_eq!(
            metadata.suggested_expand_focus.as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn test_trace_scenario_suggested_expand_uses_execution_path_handle() {
        let symbol_handle = SymbolId {
            file: "src/session.ts".to_string(),
            name: "refreshSession".to_string(),
            byte_offset: 88,
        }
        .stable_handle();
        let mut object = json!({
            "execution_path": [
                {
                    "from_symbol": "loginUser",
                    "from_file": "src/auth.ts",
                    "to_symbol": "refreshSession",
                    "to_symbol_handle": symbol_handle,
                    "to_file": "src/session.ts"
                }
            ]
        })
        .as_object()
        .expect("expected object")
        .clone();
        super::ensure_suggested_expand("trace_scenario", &mut object);

        let wrapped = wrap_tool_result(Value::Object(object));
        let (_, _, _, _, metadata) = extract_wrapped_tool_metrics(&wrapped);
        let expected = SymbolId {
            file: "src/session.ts".to_string(),
            name: "refreshSession".to_string(),
            byte_offset: 88,
        }
        .stable_handle();
        assert_eq!(
            metadata.suggested_expand_focus.as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn test_wrap_workflow_tool_result_uses_stable_file_handle_when_symbol_missing() {
        let mut object = json!({
            "primary_files": [
                { "file": "src/auth.ts" }
            ],
            "symbols": []
        })
        .as_object()
        .expect("expected object")
        .clone();
        super::ensure_suggested_expand("prepare_change", &mut object);

        let wrapped = wrap_tool_result(Value::Object(object));
        let (_, _, _, _, metadata) = extract_wrapped_tool_metrics(&wrapped);
        assert_eq!(
            metadata.suggested_expand_focus.as_deref(),
            Some("file_id:src/auth.ts")
        );
    }

    #[test]
    fn test_wrap_workflow_tool_result_markdown_omits_telemetry_comment() {
        let wrapped = wrap_workflow_tool_result(
            json!({
                "overview": "Likely edit: auth. focus loginUser.",
                "context_handle": "ctx-10",
                "context_origin": "prepare_change",
                "delivery_mode": "compact",
                "primary_files": [
                    { "file": "src/auth.ts" }
                ],
                "symbols": [
                    { "symbol": "loginUser" }
                ],
                "suggested_expand": {
                    "focus": "file:src/auth.ts",
                    "reason": "top file"
                }
            }),
            WorkflowRenderMode::Markdown,
        );

        let text = wrapped["content"][0]["text"]
            .as_str()
            .expect("expected text payload");
        assert!(text.contains("### Summary"));
        assert!(text.contains("- Overview: Likely edit: auth. focus loginUser."));
        assert!(!text.contains("### Structured Payload"));
        assert!(!text.contains("<!-- lattice-metrics: "));
    }

    #[test]
    fn workflow_render_defaults_to_markdown_and_rejects_hybrid() {
        let defaults = parse_workflow_response_options(&json!({}))
            .expect("missing render must select markdown");
        assert_eq!(defaults.render, WorkflowRenderMode::Markdown);

        let error = parse_workflow_response_options(&json!({"render": "hybrid"}))
            .expect_err("hybrid rendering must be rejected");
        assert_eq!(error.0, -32602);
        assert!(error.1.contains("Invalid render value: hybrid"));
    }

    #[test]
    fn workflow_json_render_is_exactly_the_structured_payload() {
        let wrapped = wrap_workflow_tool_result(
            json!({"overview": "structured", "context_handle": "ctx-json"}),
            WorkflowRenderMode::Json,
        );
        let text = wrapped["content"][0]["text"]
            .as_str()
            .expect("JSON render text");
        let payload: Value = serde_json::from_str(text).expect("valid JSON payload");
        assert_eq!(payload["context_handle"].as_str(), Some("ctx-json"));
        assert!(!text.contains("### Summary"));
        assert!(!text.contains("lattice-metrics"));
    }

    #[test]
    fn workflow_memory_result_count_uses_the_canonical_collection() {
        assert_eq!(
            super::workflow_memory_result_count(&json!({
                "memories": [{"id": "raw"}],
                "memory_highlights": [{"id": "shown"}, {"id": "shown-2"}]
            })),
            Some(2)
        );
        assert_eq!(
            super::workflow_memory_result_count(&json!({"memory_highlights": []})),
            Some(0)
        );
        assert_eq!(
            super::workflow_memory_result_count(&json!({"files": []})),
            None
        );
    }

    #[test]
    fn workflow_pruning_never_leaks_suppressed_nested_memories() {
        let mut value = json!({
            "memory_highlights": [
                {"memory_id":"shown", "content":"shown content"},
                {"memory_id":"hidden", "content":"hidden content"}
            ],
            "structured_payload": {
                "memory_highlights": [
                    {"memory_id":"shown", "content":"shown full content"},
                    {"memory_id":"hidden", "content":"hidden full content"}
                ],
                "memories": [
                    {"id":"shown", "content":"shown full content"},
                    {"id":"hidden", "content":"hidden full content"}
                ]
            }
        });
        super::apply_compact_workflow_pruning(&mut value, super::SessionPruningProfile::default());
        super::synchronize_nested_workflow_memories(&mut value);
        assert_eq!(value["memory_highlights"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            value["structured_payload"]["memory_highlights"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        assert_eq!(
            value["structured_payload"]["memories"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        assert!(!value.to_string().contains("hidden"));

        super::apply_compact_workflow_pruning(
            &mut value,
            super::SessionPruningProfile {
                prune_memory_highlights: true,
                ..Default::default()
            },
        );
        super::synchronize_nested_workflow_memories(&mut value);
        assert!(!value.to_string().contains("shown content"));
        assert!(!value.to_string().contains("shown full content"));
    }

    /// A workflow value shaped like a real prepare_change bundle: six ranked
    /// pivots and six context items (each carrying a relevance breakdown), plus
    /// large duplicated audit and legacy projections.
    fn oversized_workflow_value() -> Value {
        let pivot = |i: usize| {
            json!({
                "identity": {"kind": "LegacyHandle", "value": format!("symbol_id:sym_{i}")},
                "kind": "symbol",
                "label": format!("sym_{i}"),
                "file": format!("src/module_{i}.py"),
                "symbol": format!("sym_{i}"),
                "line": i + 1,
                "score": 1.0 - i as f64 / 10.0,
                "inclusion_reason": "matches exact symbol phrase",
                "relevance_breakdown": {
                    "explanation": "x".repeat(240),
                    "ranking_signals": {"exact_identifier_match": 0.9, "graph_proximity_to_anchors": 0.8}
                }
            })
        };
        let context = |i: usize| {
            json!({
                "identity": {"kind": "File", "value": {"repo_relative_path": format!("src/ctx_{i}.py")}},
                "kind": "file",
                "label": format!("src/ctx_{i}.py"),
                "file": format!("src/ctx_{i}.py"),
                "summary": "supporting symbol",
                "inclusion_reason": "supporting symbol"
            })
        };
        json!({
            "overview": "Found 6 ranked pivots and 6 supporting context items.",
            "ranked_pivots": (0..6).map(pivot).collect::<Vec<_>>(),
            "relevant_context": (0..6).map(context).collect::<Vec<_>>(),
            "stable_handles": (0..6).map(|i| format!("file_id:src/module_{i}.py")).collect::<Vec<_>>(),
            "verification_commands": (0..6).map(|i| format!("pytest tests/test_{i}.py")).collect::<Vec<_>>(),
            "event_episodes": [{"summary": "e".repeat(800)}],
            "workflow_record": {"inputs": "w".repeat(1600)},
            "render_choice": {"mode": "full", "reason": "requested"},
            "structured_payload": {"primary_files": [], "notes": "p".repeat(12_000)}
        })
    }

    fn test_run_metadata() -> super::WorkflowRunMetadata {
        super::WorkflowRunMetadata {
            delivery_mode: "full".to_string(),
            wire_format: "standard".to_string(),
            single_anchor_used: false,
            _mode_reason: String::new(),
            semantic_fallback_used: false,
            outcome_memory_reuse_count: 0,
        }
    }

    /// D1 (Eagle evaluation): an over-cap answer was cut to ONE pivot and ONE
    /// context item and re-labelled `tiny`, even when the caller asked for
    /// `budget: full`, because the ranked lists were truncated before the
    /// duplicated audit/legacy projections were dropped. Dropping the
    /// duplicates alone fits here, so the caller must keep the ranked answer
    /// and the budget it asked for.
    #[test]
    fn over_cap_answer_sheds_duplicates_before_cutting_the_ranked_lists() {
        let mut value = oversized_workflow_value();
        let mut metadata = test_run_metadata();
        let (budget, truncated) = super::fit_workflow_value_to_cap(
            "prepare_change",
            &mut value,
            super::WorkflowBudget::Full,
            super::FULL_WORKFLOW_TOKEN_CAP,
            super::SessionPruningProfile::default(),
            &mut metadata,
        );

        assert!(
            truncated,
            "duplicates were removed, so the answer is truncated"
        );
        assert_eq!(
            budget.as_str(),
            "full",
            "an explicit full budget must be honoured"
        );
        assert!(value.get("structured_payload").is_none());
        assert!(value.get("workflow_record").is_none());
        assert_eq!(
            value["ranked_pivots"].as_array().map(Vec::len),
            Some(6),
            "{value}"
        );
        assert_eq!(
            value["relevant_context"].as_array().map(Vec::len),
            Some(6),
            "{value}"
        );
        assert!(super::approx_value_tokens(&value) <= super::FULL_WORKFLOW_TOKEN_CAP);
    }

    /// When even the de-duplicated answer is over cap, the ranked lists are
    /// shortened from the bottom, never emptied, and the shortfall is stated.
    #[test]
    fn over_cap_ranked_lists_are_shortened_from_the_bottom_and_the_shortfall_reported() {
        let mut value = oversized_workflow_value();
        let mut metadata = test_run_metadata();
        let cap = 700;
        let (_, truncated) = super::fit_workflow_value_to_cap(
            "prepare_change",
            &mut value,
            super::WorkflowBudget::Compact,
            cap,
            super::SessionPruningProfile::default(),
            &mut metadata,
        );

        assert!(truncated);
        let pivots = value["ranked_pivots"].as_array().expect("pivots kept");
        assert!(
            pivots.len() >= 2,
            "more than one pivot should fit in 700 tokens: {value}"
        );
        assert_eq!(
            pivots[0]["symbol"], "sym_0",
            "the top-ranked pivot is kept first"
        );
        let shown_pivots = pivots.len() as u64;
        assert_eq!(
            value["omitted_items"]["ranked_pivots"].as_u64(),
            Some(6 - shown_pivots),
            "the overview says 6; the shortfall must be explicit: {value}"
        );
        assert!(super::approx_value_tokens(&value) <= cap);
    }

    /// D2 (Eagle evaluation): when the rendered text was over cap at the last
    /// step, every ranked item was deleted while the overview still said
    /// "Found N ranked pivots". The last-resort fit must keep the top item.
    #[test]
    fn last_resort_fit_keeps_the_top_ranked_item() {
        let mut value = oversized_workflow_value();
        if let Some(object) = value.as_object_mut() {
            object.remove("structured_payload");
            object.remove("workflow_record");
            object.remove("event_episodes");
        }
        super::fit_rendered_workflow_projection(
            &mut value,
            600,
            super::WorkflowRenderMode::Json,
            super::WorkflowWireFormat::Standard,
        );
        let pivots = value["ranked_pivots"].as_array().expect("top pivot kept");
        assert!(!pivots.is_empty());
        assert_eq!(pivots[0]["symbol"], "sym_0");
        assert!(
            super::rendered_workflow_text_tokens(
                &value,
                super::WorkflowRenderMode::Json,
                super::WorkflowWireFormat::Standard
            ) <= 600
        );
        assert!(value["relevant_context"]
            .as_array()
            .is_some_and(|items| !items.is_empty()));
    }

    /// Eagle re-run: at the CLI's 260-token cap the answer came back with no
    /// pivots, although the top pivot alone fits. Shrinking always kept one
    /// supporting-context item, `omitted_items` was attached after the fit and
    /// pushed it back over, and the next fallback deleted every ranked item.
    /// A second fit stage also overwrote the first stage's omitted counts.
    #[test]
    fn tight_cap_keeps_the_top_pivot_over_supporting_context_and_counts_all_omissions() {
        let render = super::WorkflowRenderMode::Json;
        let wire = super::WorkflowWireFormat::Standard;
        let mut value = oversized_workflow_value();
        if let Some(object) = value.as_object_mut() {
            object.remove("structured_payload");
            object.remove("workflow_record");
            object.remove("event_episodes");
        }

        // The smallest useful answer: the top pivot and the omission report.
        let mut top_only = value.clone();
        if let Some(object) = top_only.as_object_mut() {
            let mut pivot = object["ranked_pivots"][0].clone();
            pivot.as_object_mut().unwrap().remove("relevance_breakdown");
            object.insert("ranked_pivots".into(), json!([pivot]));
            object.insert("relevant_context".into(), json!([]));
            object.insert("stable_handles".into(), json!(["file_id:src/module_0.py"]));
            object.insert(
                "verification_commands".into(),
                json!(["pytest tests/test_0.py"]),
            );
            object.remove("render_choice");
            object.insert(
                "omitted_items".into(),
                json!({"ranked_pivots": 5, "relevant_context": 6,
                       "reason": "response budget; expand the context_handle for the rest"}),
            );
            object.insert("truncated".into(), json!(true));
        }
        let cap = super::rendered_workflow_text_tokens(&top_only, render, wire) + 20;

        super::fit_rendered_workflow_projection(&mut value, 600, render, wire);
        super::fit_rendered_workflow_projection(&mut value, cap, render, wire);

        assert!(super::rendered_workflow_text_tokens(&value, render, wire) <= cap);
        let pivots = value["ranked_pivots"]
            .as_array()
            .unwrap_or_else(|| panic!("top pivot must survive a {cap}-token cap: {value}"));
        assert_eq!(pivots.len(), 1, "{value}");
        assert_eq!(pivots[0]["symbol"], "sym_0");
        assert_eq!(value["omitted_items"]["ranked_pivots"], 5, "{value}");
        assert_eq!(value["omitted_items"]["relevant_context"], 6, "{value}");
    }

    /// Eagle re-run: `lattice context --json` (subsystem mode, 260-token cap)
    /// failed with "cannot fit the requested 260-token budget" on every call.
    /// Subsystem answers carry `key_symbols` / `key_files` / `tests`, which no
    /// fit stage shortened, so even the tiny shape stayed near 380 tokens.
    #[test]
    fn subsystem_answer_fits_a_tight_cap_keeping_its_top_key_symbol() {
        let render = super::WorkflowRenderMode::Json;
        let wire = super::WorkflowWireFormat::Standard;
        let symbol = |i: usize| {
            json!({
                "confidence_band": "high",
                "file": format!("server/src/pkg/module_{i}.py"),
                "line": 10 + i,
                "role": "file_reference",
                "summary": "file-local function anchor in module",
                "symbol": format!("sym_{i}"),
                "symbol_handle": format!(
                    "symbol_id:{{\"byte_offset\":{i},\"file\":\"server/src/pkg/module_{i}.py\",\"name\":\"sym_{i}\"}}"
                )
            })
        };
        let file = |i: usize| {
            json!({"confidence_band": "low", "file": format!("server/src/pkg/module_{i}.py"),
                   "summary": "source module for pkg", "why": "shares 2 path token(s) with the query"})
        };
        let test = |i: usize| {
            json!({"confidence": 27.0, "confidence_band": "high", "evidence": ["graph", "direct_symbol"],
                   "file": format!("server/tests/test_{i}.py"),
                   "reasons": ["directly depends on 2 likely source file(s)"]})
        };
        let mut value = json!({
            "agent_retrieval_contract": {"next_action": "Expand `symbol_id:sym_0`"},
            "context_handle": "ctx-test",
            "context_origin": "summarize_subsystem",
            "overview": "Start with `sym_0`.",
            "key_symbols": (0..4).map(symbol).collect::<Vec<_>>(),
            "key_files": (0..4).map(file).collect::<Vec<_>>(),
            "tests": (0..4).map(test).collect::<Vec<_>>(),
            "suggested_expand": {"focus": "symbol_id:sym_0", "reason": "Expand the lead symbol."}
        });
        let mut top_only = value.clone();
        if let Some(object) = top_only.as_object_mut() {
            object.insert("key_symbols".into(), json!([symbol(0)]));
            object.remove("key_files");
            object.remove("tests");
            object.insert(
                "omitted_items".into(),
                json!({"key_symbols": 3, "key_files": 4, "tests": 4,
                       "reason": "response budget; expand the context_handle for the rest"}),
            );
            object.insert("truncated".into(), json!(true));
        }
        let cap = super::rendered_workflow_text_tokens(&top_only, render, wire) + 20;

        super::fit_rendered_workflow_projection(&mut value, cap, render, wire);

        assert!(
            super::rendered_workflow_text_tokens(&value, render, wire) <= cap,
            "must fit {cap}: {value}"
        );
        let symbols = value["key_symbols"]
            .as_array()
            .unwrap_or_else(|| panic!("top key symbol must survive: {value}"));
        assert_eq!(symbols[0]["symbol"], "sym_0", "{value}");
        assert_eq!(value["omitted_items"]["key_symbols"], 3, "{value}");
    }

    /// Eagle re-run, case 5 long: default `prepare_change` (tiny, 260 tokens)
    /// delivered no pivots because one pivot with its per-item relevance
    /// handles was just over the cap. Those handles are optional detail; the
    /// pivot is the answer.
    #[test]
    fn tight_cap_drops_per_item_relevance_detail_before_the_top_pivot() {
        let render = super::WorkflowRenderMode::Json;
        let wire = super::WorkflowWireFormat::Standard;
        let pivot = |i: usize| {
            json!({
                "file": "docs/architecture/identity-store.md",
                "identity": {"kind": "LegacyHandle", "value": format!(
                    "symbol_id:{{\"byte_offset\":{i},\"file\":\"docs/architecture/identity-store.md\",\"name\":\"Identity Store {i}\"}}"
                )},
                "inclusion_reason": "",
                "kind": "symbol",
                "label": format!("Identity Store {i}"),
                "line": 1 + i,
                "relevance_detail_focus": format!("relevance:pivot:{i}"),
                "relevance_detail_handle": format!("ctx-18e8ef2f12ee34c8-{i:03}"),
                "score": 9.5,
                "symbol": format!("Identity Store {i}")
            })
        };
        let mut value = json!({
            "context_handle": "ctx-18e8ef2f12ee34c8-392",
            "context_origin": "prepare_change",
            "overview": "`server/src/mfa_auth_server/auth/identity_resolver.py` is a source module.",
            "ranked_pivots": (0..3).map(pivot).collect::<Vec<_>>(),
            "stable_handles": ["file_id:server/src/mfa_auth_server/auth/identity_resolver.py"],
        });
        let mut top_only = value.clone();
        if let Some(object) = top_only.as_object_mut() {
            let mut lean = pivot(0);
            for key in [
                "relevance_detail_focus",
                "relevance_detail_handle",
                "inclusion_reason",
            ] {
                lean.as_object_mut().unwrap().remove(key);
            }
            object.insert("ranked_pivots".into(), json!([lean]));
            object.insert(
                "omitted_items".into(),
                json!({"ranked_pivots": 2,
                       "reason": "response budget; expand the context_handle for the rest"}),
            );
            object.insert("truncated".into(), json!(true));
        }
        let lean_tokens = super::rendered_workflow_text_tokens(&top_only, render, wire);
        let mut full_top = top_only.clone();
        full_top["ranked_pivots"] = json!([pivot(0)]);
        let full_tokens = super::rendered_workflow_text_tokens(&full_top, render, wire);
        let cap = lean_tokens + 4;
        assert!(full_tokens > cap, "fixture must need the lean pivot");

        super::fit_rendered_workflow_projection(&mut value, cap, render, wire);

        assert!(
            super::rendered_workflow_text_tokens(&value, render, wire) <= cap,
            "{value}"
        );
        let pivots = value["ranked_pivots"]
            .as_array()
            .unwrap_or_else(|| panic!("top pivot must survive a {cap}-token cap: {value}"));
        assert_eq!(pivots[0]["symbol"], "Identity Store 0", "{value}");
        assert!(
            pivots[0]["identity"].is_object(),
            "expansion identity kept: {value}"
        );
    }

    /// Eagle re-run: in an agent session with 6+ workflow calls, every
    /// compact-mode `prepare_change` without a budget collapsed to `tiny`
    /// (260 tokens, one file) because the session profile set `prefer_tiny`.
    /// The bundle is the point of `prepare_change`: without a requested budget
    /// it is delivered at the full budget (fitted to the cap), not trimmed to
    /// a single anchor or to compact. Round 2: compact (850 tokens) left long
    /// prompts with one code file after the governing docs.
    #[test]
    fn session_profile_does_not_collapse_prepare_change_to_tiny() {
        let metadata = super::WorkflowRunMetadata {
            delivery_mode: "compact".to_string(),
            ..test_run_metadata()
        };
        let options =
            super::parse_workflow_response_options(&json!({"render": "json"})).expect("options");
        let profile = super::SessionPruningProfile {
            prefer_tiny: true,
            ..Default::default()
        };
        let value = json!({"ranked_pivots": [], "relevant_context": []});
        let budget =
            |tool: &str| super::select_workflow_budget(tool, &value, &metadata, &options, profile);
        assert!(matches!(
            budget("prepare_change"),
            super::WorkflowBudget::Full
        ));
        // Other tools keep the learned preference.
        assert!(matches!(
            budget("get_context_capsule"),
            super::WorkflowBudget::Tiny
        ));
        // An explicit tiny request is still honoured.
        let tiny =
            super::parse_workflow_response_options(&json!({"budget": "tiny"})).expect("options");
        assert!(matches!(
            super::select_workflow_budget("prepare_change", &value, &metadata, &tiny, profile),
            super::WorkflowBudget::Tiny
        ));
    }

    /// Eagle re-run: a full-budget prepare_change answer spent 768 tokens on
    /// `risks` (one per file, each with a full identity object) and 493 on a
    /// generated `overview`, then cut 7 of 10 ranked pivots to fit. Risk notes
    /// and the overview are commentary on the ranked items; they shrink first.
    #[test]
    fn over_cap_answer_shrinks_risks_and_overview_before_ranked_items() {
        let mut value = oversized_workflow_value();
        let risk = |i: usize| {
            json!({
                "identity": {"kind": "File", "value": {
                    "content_hash": "unknown",
                    "repo_relative_path": format!("src/module_{i}.py"),
                    "workspace_id": "/Users/someone/dev/a-long-workspace-path"
                }},
                "message": format!("src/module_{i}.py has 4 dependents and recent churn"),
                "mitigation": "Review dependents and run the targeted tests before editing.",
                "severity": "warning"
            })
        };
        if let Some(object) = value.as_object_mut() {
            object.insert("risks".into(), json!((0..12).map(risk).collect::<Vec<_>>()));
            object.insert("overview".into(), json!("o".repeat(2000)));
            for key in ["structured_payload", "workflow_record", "event_episodes"] {
                object.remove(key);
            }
        }
        let mut lean = value.clone();
        if let Some(object) = lean.as_object_mut() {
            object.insert("risks".into(), json!((0..3).map(risk).collect::<Vec<_>>()));
            object.insert("overview".into(), json!("o".repeat(400)));
            super::strip_array_object_field(object, "ranked_pivots", "relevance_breakdown");
            super::strip_array_object_field(object, "risks", "identity");
        }
        let cap = super::approx_value_tokens(&lean) + 60;
        assert!(
            super::approx_value_tokens(&value) > cap,
            "fixture must be over the cap"
        );

        assert!(super::shrink_workflow_value(&mut value, cap), "{value}");

        assert_eq!(
            value["ranked_pivots"].as_array().map(Vec::len),
            Some(6),
            "every ranked pivot fits once risks and overview shrink: {value}"
        );
        assert_eq!(value["relevant_context"].as_array().map(Vec::len), Some(6));
        assert!(value["risks"]
            .as_array()
            .is_some_and(|risks| !risks.is_empty()));
    }

    /// Three-repo dev sets: "strong" (both rankings agree on the top file)
    /// was right 37 of 47 times, barely better than "weak" (31 of 45). When
    /// the independent text search also ranked that file in its top 3 it was
    /// right 19 of 20; otherwise 18 of 27. Strong now needs all three.
    /// Every answer says what it was computed from: the working tree on a
    /// branch at a commit, how long ago the index changed, and saved files not
    /// yet indexed, which an agent should read directly.
    #[test]
    fn answers_report_index_freshness() {
        let fresh = crate::index_health::IndexFreshness {
            updated_secs_ago: Some(2),
            pending: 0,
            pending_files: Vec::new(),
        };
        let value =
            super::index_freshness_value(Some("refs/heads/main"), Some("abc1234def5678"), &fresh);
        assert_eq!(
            value,
            json!({"source": "working tree", "branch": "main", "commit": "abc1234", "updated_s_ago": 2, "pending": 0})
        );
        let summary =
            super::build_tool_result_summary(&json!({"overview": "o", "index": value})).unwrap();
        assert!(
            summary.contains("- Index: working tree at main@abc1234 (2 s ago), 0 pending"),
            "{summary}"
        );

        let busy = crate::index_health::IndexFreshness {
            updated_secs_ago: Some(0),
            pending: 4,
            pending_files: vec!["src/a.py".into(), "src/b.py".into(), "src/c.py".into()],
        };
        let value = super::index_freshness_value(None, Some("abc1234def"), &busy);
        assert_eq!(
            value["pending_files"],
            json!(["src/a.py", "src/b.py", "src/c.py"])
        );
        let summary =
            super::build_tool_result_summary(&json!({"overview": "o", "index": value})).unwrap();
        assert!(
            summary.contains("- Index: working tree at detached@abc1234 (0 s ago), 4 pending; read directly: `src/a.py`, `src/b.py`, `src/c.py`, +1 more"),
            "{summary}"
        );

        let none = crate::index_health::IndexFreshness {
            updated_secs_ago: None,
            pending: 0,
            pending_files: Vec::new(),
        };
        let value = super::index_freshness_value(None, None, &none);
        assert_eq!(value, json!({"source": "working tree", "pending": 0}));
    }

    #[test]
    fn strong_needs_the_text_search_to_agree() {
        use lattice_core::intelligence::{GrepFallback, GrepFileHit};
        let found = |files: &[&str]| GrepFallback {
            command: "rg -i -c -e 'x'".to_string(),
            words: vec!["x".to_string()],
            files_searched: 10,
            files: files
                .iter()
                .map(|file| GrepFileHit {
                    file: file.to_string(),
                    words: vec!["x".to_string()],
                    matches: 1,
                    lines: Vec::new(),
                })
                .collect(),
        };
        let strong = || json!({"level": "strong", "reason": "a.py is in the top 3 by both symbol names and file text"});

        let mut agreed = strong();
        super::confirm_with_search(&mut agreed, Some("a.py"), &found(&["b.py", "a.py"]));
        assert_eq!(agreed["level"], "strong", "{agreed}");
        assert!(
            agreed["reason"]
                .as_str()
                .unwrap()
                .contains("text search ranks it 2"),
            "{agreed}"
        );

        let mut disputed = strong();
        super::confirm_with_search(
            &mut disputed,
            Some("a.py"),
            &found(&["b.py", "c.py", "d.py", "a.py"]),
        );
        assert_eq!(disputed["level"], "weak", "{disputed}");
        assert!(
            disputed["reason"]
                .as_str()
                .unwrap()
                .contains("text search ranks it 4"),
            "{disputed}"
        );

        let mut missing = strong();
        super::confirm_with_search(&mut missing, Some("a.py"), &found(&["b.py"]));
        assert_eq!(missing["level"], "weak");
        assert!(
            missing["reason"]
                .as_str()
                .unwrap()
                .contains("not in the text search results"),
            "{missing}"
        );

        // Other levels are left alone.
        for level in ["exact", "weak", "none"] {
            let mut value = json!({"level": level, "reason": "r"});
            super::confirm_with_search(&mut value, Some("a.py"), &found(&["a.py"]));
            assert_eq!(value, json!({"level": level, "reason": "r"}));
        }
    }

    /// Three-repo dev sets with vectors: adding the embedding ranking as a
    /// third list (files it ranks join the capsule, then three-way rank
    /// fusion) raised the right file in the answer's top 5 from 104 to 112 of
    /// 128; on the sealed test sets 63 to 65 of 72.
    #[test]
    fn embedding_ranked_files_join_the_answer_and_the_fusion() {
        let mut builder = lattice_core::graph::builder::GraphBuilder::new();
        for file in [
            "src/audit/siem.py",
            "src/audit/targets.py",
            "src/auth/login.py",
        ] {
            builder.add_file(
                lattice_core::parser::parse_file(file, "def run():\n    return 1\n").unwrap(),
            );
        }
        let graph = builder.build();
        let hit = |file: &str| {
            let node = graph
                .all_nodes()
                .into_iter()
                .find(|node| node.file == file)
                .unwrap();
            (
                node.name.clone(),
                file.to_string(),
                node.id.byte_offset,
                0.8_f32,
            )
        };
        let hits = vec![
            hit("src/audit/siem.py"),
            ("Guide".to_string(), "docs/siem.md".to_string(), 0, 0.9),
            hit("src/audit/siem.py"),
            hit("src/audit/targets.py"),
        ];
        let mut capsule = lattice_core::query::ContextCapsule {
            query: String::new(),
            intent: QueryIntent::FixBug,
            pivots: Vec::new(),
            context: Vec::new(),
            memories: Vec::new(),
            stats: lattice_core::query::CapsuleStats {
                tokens_used: 0,
                tokens_saved: 0,
                nodes_evaluated: 0,
                nodes_included: 0,
                engine_version: String::new(),
                seed_count: 0,
                seed_symbols: Vec::new(),
            },
        };
        let ranked = super::add_semantic_ranked_code(&mut capsule, &graph, &hits);
        assert_eq!(
            ranked,
            ["src/audit/siem.py", "src/audit/targets.py"],
            "docs are left out, files once"
        );
        let added: Vec<&str> = capsule
            .context
            .iter()
            .map(|node| node.file.as_str())
            .collect();
        assert_eq!(added, ["src/audit/siem.py", "src/audit/targets.py"]);

        // A file two rankings support outranks one only the bundle order has.
        let file = |name: &str| FileRecommendation {
            file: name.to_string(),
            score: 1.0,
            confidence_band: "medium".to_string(),
            evidence: Vec::new(),
            reasons: Vec::new(),
        };
        let mut bundle = TaskBundle {
            query: String::new(),
            intent: QueryIntent::FixBug,
            overview: String::new(),
            suggested_expand: None,
            primary_files: vec![file("src/auth/login.py"), file("src/audit/siem.py")],
            secondary_files: Vec::new(),
            symbols: Vec::new(),
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };
        let semantic: Vec<&str> = ranked.iter().map(String::as_str).collect();
        super::fuse_bundle_with_rankings(&mut bundle, &[&[], &semantic]);
        assert_eq!(bundle.primary_files[0].file, "src/audit/siem.py");
    }

    #[test]
    fn answer_confidence_levels_follow_the_evidence() {
        use lattice_core::intelligence::{ExactHit, ExactKind, FileTextHit};
        let file = |name: &str| FileRecommendation {
            file: name.to_string(),
            score: 1.0,
            confidence_band: "medium".to_string(),
            evidence: Vec::new(),
            reasons: Vec::new(),
        };
        let bundle = |files: &[&str]| TaskBundle {
            query: String::new(),
            intent: QueryIntent::FixBug,
            overview: String::new(),
            suggested_expand: None,
            primary_files: files.iter().map(|f| file(f)).collect(),
            secondary_files: Vec::new(),
            symbols: Vec::new(),
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };
        let text = |files: &[&str]| -> Vec<FileTextHit> {
            files
                .iter()
                .map(|f| FileTextHit {
                    file: f.to_string(),
                    score: 1.0,
                    best_symbol: None,
                    best_line: 1,
                    best_kind: String::new(),
                    matched: vec!["readiness".to_string(), "store".to_string()],
                })
                .collect()
        };
        let names = |files: &[&str]| files.iter().map(|f| f.to_string()).collect::<Vec<_>>();

        let exact = [ExactHit {
            file: "a.py".to_string(),
            line: 3,
            symbol: Some("f".to_string()),
            symbol_kind: "fn".to_string(),
            kind: ExactKind::Name,
            matched: "f".to_string(),
        }];
        let level = |value: Value| value["level"].as_str().unwrap_or("").to_string();
        assert_eq!(
            level(super::answer_confidence(
                &bundle(&["a.py"]),
                &[],
                &[],
                &exact,
                "f"
            )),
            "exact"
        );

        // Both rankings put the top file in their top 3.
        let agreed = super::answer_confidence(
            &bundle(&["a.py", "b.py"]),
            &names(&["b.py", "a.py"]),
            &text(&["a.py", "c.py"]),
            &[],
            "make readiness report the store",
        );
        assert_eq!(level(agreed.clone()), "strong", "{agreed}");
        assert!(agreed.get("fallback").is_none());

        // Only one ranking supports the top file.
        let disputed = super::answer_confidence(
            &bundle(&["a.py"]),
            &names(&["x.py", "y.py", "z.py", "a.py"]),
            &text(&["a.py"]),
            &[],
            "make readiness report the store",
        );
        assert_eq!(level(disputed.clone()), "weak", "{disputed}");
        assert_eq!(disputed["fallback"], "rg -n -i -e 'readiness' -e 'store'");

        let nothing =
            super::answer_confidence(&bundle(&[]), &[], &[], &[], "rotate the keys monthly");
        assert_eq!(level(nothing.clone()), "none");
        assert!(nothing["fallback"]
            .as_str()
            .unwrap_or("")
            .starts_with("rg -n -i"));
    }

    /// Eagle: 6 of 29 "strong" answers missed the file (cases 4, h12, h13,
    /// h20, h24 and 6-long) and ran no search; the search would have put it
    /// in the top 5 for four of them. Only an exact answer skips the search.
    #[test]
    fn every_answer_short_of_exact_runs_the_search() {
        for (level, runs) in [
            ("exact", false),
            ("strong", true),
            ("weak", true),
            ("none", true),
        ] {
            assert_eq!(
                super::search_fallback_needed(&json!({"level": level})),
                runs,
                "{level}"
            );
        }
    }

    /// agents-py and sox dev sets: examples (`examples/tools/computer_use.py`),
    /// integration tests and test support files filled the code slots ahead
    /// of the library file the request changes. They stay in the answer,
    /// after the code they support, in the order the ranking gave them.
    #[test]
    fn change_targets_lead_test_and_example_code() {
        let file = |name: &str| FileRecommendation {
            file: name.to_string(),
            score: 1.0,
            confidence_band: "medium".to_string(),
            evidence: Vec::new(),
            reasons: Vec::new(),
        };
        let symbol = |file: &str| lattice_core::intelligence::SymbolRecommendation {
            symbol: "f".to_string(),
            symbol_handle: None,
            kind: "fn".to_string(),
            file: file.to_string(),
            line: 1,
            role: "pivot".to_string(),
            score: 1.0,
            confidence_band: "medium".to_string(),
            evidence: Vec::new(),
        };
        let mut bundle = TaskBundle {
            query: String::new(),
            intent: QueryIntent::FixBug,
            overview: String::new(),
            suggested_expand: None,
            primary_files: vec![
                file("examples/tools/computer_use.py"),
                file("integration_tests/openai/test_sessions.py"),
                file("src/agents/run.py"),
            ],
            secondary_files: vec![file("tests/utils/hitl.py"), file("src/agents/retry.py")],
            symbols: vec![
                symbol("examples/tools/computer_use.py"),
                symbol("src/agents/run.py"),
            ],
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };
        super::put_change_targets_first(&mut bundle);
        let primary: Vec<&str> = bundle
            .primary_files
            .iter()
            .map(|f| f.file.as_str())
            .collect();
        let secondary: Vec<&str> = bundle
            .secondary_files
            .iter()
            .map(|f| f.file.as_str())
            .collect();
        assert_eq!(
            primary,
            [
                "src/agents/run.py",
                "src/agents/retry.py",
                "examples/tools/computer_use.py"
            ]
        );
        assert_eq!(
            secondary,
            [
                "integration_tests/openai/test_sessions.py",
                "tests/utils/hitl.py"
            ]
        );
        assert_eq!(bundle.symbols[0].file, "src/agents/run.py");
    }

    /// Eagle case 5 ("allow unknown users through when the identity store is
    /// down"): the compact answer's only high-confidence files were Markdown,
    /// so it stayed compact and, once Markdown left the code lists, delivered
    /// one test file. Full mode had the implementing file second.
    #[test]
    fn a_compact_answer_with_few_code_files_widens() {
        let file = |name: &str| FileRecommendation {
            file: name.to_string(),
            score: 1.0,
            confidence_band: "high".to_string(),
            evidence: Vec::new(),
            reasons: Vec::new(),
        };
        let symbol = |name: &str, file: &str| lattice_core::intelligence::SymbolRecommendation {
            symbol: name.to_string(),
            symbol_handle: None,
            kind: "fn".to_string(),
            file: file.to_string(),
            line: 1,
            role: "pivot".to_string(),
            score: 1.0,
            confidence_band: "high".to_string(),
            evidence: Vec::new(),
        };
        let bundle = |files: &[&str]| TaskBundle {
            query: String::new(),
            intent: QueryIntent::FixBug,
            overview: String::new(),
            suggested_expand: None,
            primary_files: files.iter().map(|f| file(f)).collect(),
            secondary_files: Vec::new(),
            symbols: files.iter().map(|f| symbol("f", f)).collect(),
            tests: vec![lattice_core::intelligence::TestRecommendation {
                file: "tests/test_a.py".to_string(),
                confidence: 1.0,
                confidence_band: "high".to_string(),
                evidence: Vec::new(),
                reasons: Vec::new(),
            }],
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };
        let few = bundle(&["a.py", "b.py"]);
        assert!(super::task_bundle_widen_reason(&few).is_some());
        let enough = bundle(&["a.py", "b.py", "c.py", "d.py", "e.py"]);
        assert_eq!(super::task_bundle_widen_reason(&enough), None);
    }

    /// A weak answer to a long agent prompt (Eagle h7) rendered 2,175 bytes,
    /// over the 2,000-byte default Markdown contract, once search results
    /// were added; and the overview's reason was the internal label "capsule".
    #[test]
    fn markdown_with_search_results_stays_within_the_default_contract() {
        let long_path = |i: usize| {
            format!("server/src/mfa_auth_server/subsystem_{i}/module_with_a_long_name.py")
        };
        let value = json!({
            "overview": "Start at `x.py:1` `f`.",
            "confidence": {"level": "weak", "reason": "the symbol-name and file-text rankings disagree on the top file (a very long explanation of which ranking supported which file)", "fallback": "rg -i -c -e 'a'"},
            "docs": (0..3).map(|i| json!({"file": format!("docs/functional/document-{i}.md"), "symbol": "1.2 A fairly long governing section heading that names the rule"})).collect::<Vec<_>>(),
            "search_fallback": {
                "ran": format!("rg -i -c {}", (0..20).map(|i| format!("-e 'word{i}'")).collect::<Vec<_>>().join(" ")),
                "files_searched": 158,
                "results": (0..5).map(|i| json!({
                    "file": long_path(i),
                    "words": ["handling", "blocking", "denial", "working", "today"],
                    "lines": [{"line": 71, "text": "consumed_today_minutes: int = 0  # a long line of code with a comment that keeps going on"}],
                })).collect::<Vec<_>>(),
            },
            "ranked_pivots": (0..6).map(|i| json!({"file": long_path(i + 10), "line": 82, "symbol": "IdentityResolver.resolve_identity_for_logon"})).collect::<Vec<_>>(),
            "relevant_context": (0..8).map(|i| json!({"file": long_path(i + 20)})).collect::<Vec<_>>(),
            "verification_commands": ["Run targeted test file server/tests/test_identity_resolver_long_name.py", "Run targeted test file server/tests/test_auth_session.py"],
            "context_handle": "ctx-18e9311a29a7e4e8-835",
            "omitted_items": {"ranked_pivots": 3, "relevant_context": 5},
        });
        let wrapped = super::wrap_workflow_tool_result(value, super::WorkflowRenderMode::Markdown);
        let text = wrapped["content"][0]["text"].as_str().expect("text");
        assert!(text.contains("### Search results"), "{text}");
        assert!(text.contains("### Working set"), "{text}");
        assert!(text.len() <= 2_000, "{} bytes:\n{text}", text.len());
    }

    /// The largest real default answer reached 1,983 bytes once the Index
    /// line was added; the 2,000-byte contract was only checked by tests.
    /// Rendering now enforces it: lines are dropped from the end of the
    /// working set, then the search results, and a note says where the rest is.
    #[test]
    fn the_default_markdown_never_exceeds_two_thousand_bytes() {
        let long_path = |i: usize| {
            format!("server/src/mfa_auth_server/subsystem_{i}/module_with_a_much_longer_descriptive_name.py")
        };
        let value = json!({
            "overview": "o".repeat(400),
            "confidence": {"level": "weak", "reason": "r".repeat(300), "fallback": "rg -i -c -e 'a'"},
            "index": {"source": "working tree", "branch": "feature/a-very-long-branch-name-for-testing", "commit": "abc1234", "updated_s_ago": 3, "pending": 9, "pending_files": [long_path(90), long_path(91), long_path(92)]},
            "docs": (0..3).map(|i| json!({"file": format!("docs/functional/document-{i}.md"), "symbol": "1.2 A fairly long governing section heading that names the rule and keeps going"})).collect::<Vec<_>>(),
            "search_fallback": {
                "ran": format!("rg -i -c {}", (0..30).map(|i| format!("-e 'word{i}'")).collect::<Vec<_>>().join(" ")),
                "files_searched": 158,
                "results": (0..5).map(|i| json!({
                    "file": long_path(i),
                    "words": ["handling", "blocking", "denial", "working", "today"],
                    "lines": [{"line": 71, "text": "x".repeat(200)}],
                })).collect::<Vec<_>>(),
            },
            "ranked_pivots": (0..6).map(|i| json!({"file": long_path(i + 10), "line": 82, "symbol": "IdentityResolver.resolve_identity_for_logon_with_a_long_name"})).collect::<Vec<_>>(),
            "relevant_context": (0..8).map(|i| json!({"file": long_path(i + 20)})).collect::<Vec<_>>(),
            "verification_commands": ["Run targeted test file server/tests/test_identity_resolver_long_name.py", "Run targeted test file server/tests/test_auth_session.py"],
        });
        let wrapped = super::wrap_workflow_tool_result(value, super::WorkflowRenderMode::Markdown);
        let text = wrapped["content"][0]["text"].as_str().expect("text");
        assert!(text.len() <= 2_000, "{} bytes:\n{text}", text.len());
        assert!(
            text.contains("### Summary") && text.contains("- Index:"),
            "{text}"
        );
        assert!(
            text.contains("render: \"json\""),
            "says where the rest is: {text}"
        );
    }

    #[test]
    fn the_overview_reason_is_never_an_internal_label() {
        let mut bundle = TaskBundle {
            query: String::new(),
            intent: QueryIntent::FixBug,
            overview: String::new(),
            suggested_expand: None,
            primary_files: Vec::new(),
            secondary_files: Vec::new(),
            symbols: vec![SymbolRecommendation {
                symbol: "IdentityResolver".to_string(),
                symbol_handle: None,
                kind: "class".to_string(),
                file: "server/auth/identity_resolver.py".to_string(),
                line: 82,
                role: "pivot".to_string(),
                score: 1.0,
                confidence_band: "medium".to_string(),
                evidence: vec![
                    "capsule".to_string(),
                    "file text matches block, user".to_string(),
                ],
            }],
            tests: Vec::new(),
            test_gaps: Vec::new(),
            matched_rules: Vec::new(),
            memories: Vec::new(),
            memory_highlights: Vec::new(),
            risks: Vec::new(),
            rationale: Vec::new(),
            stats: None,
        };
        let graph = lattice_core::graph::CodeGraph::new();
        super::describe_final_answer(&mut bundle, &graph, &[]);
        assert!(
            !bundle.overview.contains("(capsule)"),
            "{}",
            bundle.overview
        );
        assert!(
            bundle.overview.contains("file text matches block, user"),
            "{}",
            bundle.overview
        );
    }

    #[test]
    fn rendered_memory_prefers_authority_qualified_id_and_never_restores_partial_content() {
        let qualified = "organization:org-test:memory-1";
        let value = json!({
            "memory_highlights": [{
                "id": "memory-1",
                "memory_id": qualified,
                "content": "complete lesson"
            }]
        });
        let entries = super::rendered_workflow_memory_entries(&value);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, qualified);

        let mut partial = json!({
            "memory_highlights": [{
                "memory_id": "memory-2",
                "content": "never apply a partial corrective command..."
            }]
        });
        let complete = std::collections::HashMap::new();
        super::restore_complete_workflow_memories(&mut partial, &complete);
        assert!(partial["memory_highlights"].as_array().unwrap().is_empty());

        let mut shortened = json!({
            "memory_highlights": [{
                "memory_id": "memory-3",
                "content": "complete corrective command..."
            }]
        });
        let originals = std::collections::HashMap::from([(
            "memory-3".to_string(),
            json!({"content": "complete corrective command with all required arguments"}),
        )]);
        super::restore_complete_workflow_memories(&mut shortened, &originals);
        assert_eq!(
            shortened["memory_highlights"][0]["content"],
            originals["memory-3"]["content"]
        );
    }

    #[tokio::test]
    async fn mcp_memory_results_record_retrieval_metrics_without_changing_payloads() {
        let (handler, memory_store, workspace_root) = build_memory_test_handler("metrics-session");
        let workspace_id = handler.memory_workspace_id.clone();
        {
            let store = memory_store.lock().await;
            store
                .store(Memory {
                    id: String::new(),
                    session_id: "prior-session".to_string(),
                    content: "Recall metrics prove memory retrieval wiring".to_string(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 0.9,
                    linked_symbols: Vec::new(),
                    linked_files: Vec::new(),
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("retrieval metrics".to_string()),
                    created_at: 1,
                    last_accessed: 1,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Verified,
                })
                .expect("seed recall memory");
        }

        let response = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({
                "name": "recall",
                "arguments": {
                    "mode": "search",
                    "query": "retrieval metrics",
                    "_lattice_client": "codex",
                    "_lattice_channel": "mcp"
                }
            }),
        )
        .await
        .expect("search memory through MCP");
        let payload = parse_wrapped_tool_payload(
            response["content"][0]["text"]
                .as_str()
                .expect("wrapped response text"),
        )
        .expect("search payload");
        assert_eq!(payload["count"].as_u64(), Some(1));

        let metrics = crate::adoption_metrics::AdoptionMetricsStore::new(&workspace_root)
            .read_json()
            .expect("memory metric ledger");
        let retrieval = metrics["days"]
            .as_object()
            .expect("metric days")
            .values()
            .next()
            .expect("current metric day")
            .get("codex")
            .and_then(|client| client.get("mcp"))
            .and_then(|channel| channel.get("memory"))
            .expect("memory metrics");
        assert_eq!(retrieval["memory_retrievals"].as_u64(), Some(1));
        assert_eq!(retrieval["memory_retrieved_items"].as_u64(), Some(1));

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn repository_recall_delivery_requires_exact_ack_and_replays_idempotently() {
        let (handler, memory_store, workspace_root) = build_memory_test_handler("receipt-session");
        let workspace_id = workspace_root.to_string_lossy().to_string();
        {
            let store = memory_store.lock().await;
            store
                .store(Memory {
                    id: "receipt-memory".to_string(),
                    session_id: "prior-session".to_string(),
                    content: "Exact receipt regression memory".to_string(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 0.9,
                    linked_symbols: Vec::new(),
                    linked_files: vec!["src/receipt.rs".to_string()],
                    workspace_id: Some(workspace_id),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("receipt regression".to_string()),
                    created_at: 1,
                    last_accessed: 1,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Verified,
                })
                .expect("seed receipt memory");
        }

        let delivered = handler
            .tool_search_memory(&json!({"query": "receipt regression"}))
            .await
            .expect("repository memory search");
        let payload = parse_wrapped_tool_payload(
            delivered["content"][0]["text"]
                .as_str()
                .expect("wrapped result"),
        )
        .expect("search payload");
        assert_eq!(payload["count"], 1);
        let receipt = payload["memory_deliveries"][0].clone();
        assert_eq!(receipt["ack_required"], true);

        let mut wrong_hash = receipt.clone();
        wrong_hash["payload_hash"] = json!("sha256:not-the-delivered-payload");
        assert!(handler
            .tool_acknowledge_memory_delivery(&wrong_hash)
            .await
            .is_err());

        let first = handler
            .tool_acknowledge_memory_delivery(&receipt)
            .await
            .expect("exact acknowledgement");
        let first = parse_wrapped_tool_payload(
            first["content"][0]["text"]
                .as_str()
                .expect("wrapped acknowledgement"),
        )
        .expect("acknowledgement payload");
        assert_eq!(first["acknowledged_count"], 1);
        assert_eq!(first["replayed"], false);

        let replay = handler
            .tool_acknowledge_memory_delivery(&receipt)
            .await
            .expect("idempotent acknowledgement replay");
        let replay = parse_wrapped_tool_payload(
            replay["content"][0]["text"]
                .as_str()
                .expect("wrapped replay"),
        )
        .expect("replay payload");
        assert_eq!(replay["acknowledged_count"], 0);
        assert_eq!(replay["replayed"], true);

        let store = memory_store.lock().await;
        let recalled = store
            .with_connection(|connection| {
                connection
                    .query_row(
                        "SELECT last_recalled_at FROM memories WHERE id='receipt-memory'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(|error| lattice_core::error::LatticeError::Storage(error.to_string()))
            })
            .expect("read recall renewal");
        assert!(recalled > 0);
        drop(store);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn repository_search_hides_retention_stale_until_explicit_discovery() {
        let (handler, memory_store, workspace_root) = build_memory_test_handler("stale-session");
        let workspace_id = workspace_root.to_string_lossy().to_string();
        {
            let store = memory_store.lock().await;
            store
                .store(Memory {
                    id: "retention-stale-memory".to_string(),
                    session_id: "prior-session".to_string(),
                    content: "Discoverable stale retention lesson".to_string(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 0.9,
                    linked_symbols: Vec::new(),
                    linked_files: Vec::new(),
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: None,
                    created_at: 1,
                    last_accessed: 1,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Verified,
                })
                .expect("seed stale memory");
            store
                .with_connection(|connection| {
                    connection
                        .execute(
                            "UPDATE memories SET retention_stale=1 WHERE id='retention-stale-memory'",
                            [],
                        )
                        .map(|_| ())
                        .map_err(|error| lattice_core::error::LatticeError::Storage(error.to_string()))
                })
                .expect("mark stale");
            store
                .store(Memory {
                    id: "semantic-stale-memory".to_string(),
                    session_id: "prior-session".to_string(),
                    content: "Discoverable stale retention lesson".to_string(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 1.0,
                    linked_symbols: Vec::new(),
                    linked_files: Vec::new(),
                    workspace_id: Some(workspace_id),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: None,
                    created_at: 2,
                    last_accessed: 2,
                    access_count: 0,
                    is_stale: true,
                    stale_reason: Some("source changed".to_string()),
                    verification_status: MemoryVerificationStatus::Stale,
                })
                .expect("seed semantically stale memory");
        }
        let hidden = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"recall", "arguments":{"query": "stale retention lesson"}}),
        )
        .await
        .expect("ordinary search");
        let hidden = parse_wrapped_tool_payload(
            hidden["content"][0]["text"]
                .as_str()
                .expect("wrapped hidden search"),
        )
        .expect("hidden payload");
        assert_eq!(hidden["count"], 0);

        let discovered = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"recall", "arguments":{
                "query": "stale retention lesson",
                "include_retention_stale": true
            }}),
        )
        .await
        .expect("explicit stale discovery");
        let discovered = parse_wrapped_tool_payload(
            discovered["content"][0]["text"]
                .as_str()
                .expect("wrapped stale discovery"),
        )
        .expect("discovery payload");
        assert_eq!(discovered["count"], 1);
        assert_eq!(discovered["memories"][0]["retention_stale"], true);
        assert!(discovered["memories"][0]["id"]
            .as_str()
            .is_some_and(|id| id.ends_with(":retention-stale-memory")));
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn stale_inspection_applies_repository_authority_before_limit() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("stale-scope-session");
        let workspace_id = workspace_root.to_string_lossy().to_string();
        {
            let store = memory_store.lock().await;
            for ordinal in 0..8 {
                let mut memory = Memory {
                    id: format!("foreign-{ordinal}"),
                    session_id: "prior".into(),
                    content: "stale scope".into(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 1.0,
                    linked_symbols: vec![],
                    linked_files: vec![],
                    workspace_id: Some("foreign".into()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: None,
                    created_at: 100 + ordinal,
                    last_accessed: 1,
                    access_count: 0,
                    is_stale: true,
                    stale_reason: Some("old".into()),
                    verification_status: MemoryVerificationStatus::Stale,
                };
                store.store(memory.clone()).unwrap();
                if ordinal == 0 {
                    memory.id = "local-stale".into();
                    memory.workspace_id = Some(workspace_id.clone());
                    memory.created_at = 1;
                    store.store(memory).unwrap();
                }
            }
        }
        let response = handler
            .tool_list_stale_memories(&json!({"query":"stale scope","limit":1}))
            .await
            .unwrap();
        let payload = super::unwrap_tool_text_json(&response).unwrap();
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["memories"][0]["id"], "local-stale");
        assert_eq!(payload["memory_deliveries"][0]["ack_required"], true);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[test]
    fn memory_attribution_helpers_require_exact_repository_ids_and_claim_fields() {
        let memories = super::extract_attributable_memories(
            &json!({
                "memories": [
                    {"id": "repo-memory", "workspace_id": "repo-a", "inclusion_reason": "exact task match"},
                    {"id": "01ARZ3NDEKTSV4RRFFQ69G5FAV", "workspace_id": "repo-a", "inclusion_reason": "canonical ULID"},
                    {"id": "repository:repo-a:9c97d622-1d52-8a9a-ce1d-d1888a6dab10", "workspace_id": "repo-a", "inclusion_reason": "generated durable id"},
                    {"id": "repository:repo-b:foreign-qualified", "workspace_id": "repo-a"},
                    {"id": "organization:org-a:organization-qualified", "workspace_id": "repo-a"},
                    {"id": "shared-memory", "source_tier": "organization"},
                    {"id": "foreign-memory", "workspace_id": "repo-b"}
                ]
            }),
            "repo-a",
            "recall",
        )
        .expect("memory collection");
        assert_eq!(memories.len(), 3);
        assert_eq!(memories[0].memory_id.ulid, "repo-memory");
        assert_eq!(memories[0].inclusion_reason, "exact task match");
        assert_eq!(
            memories[2].memory_id.ulid,
            "9c97d622-1d52-8a9a-ce1d-d1888a6dab10"
        );

        let claim = super::parse_memory_attribution_claim(&json!({
            "memory_attribution": {
                "retrieval_id": "retrieval-1",
                "access_ids": ["access-1"],
                "disposition": "used"
            }
        }))
        .expect("exact claim");
        assert_eq!(claim.retrieval_id, "retrieval-1");
        assert_eq!(claim.access_ids[0].as_str(), "access-1");
        assert_eq!(claim.disposition, super::AccessDisposition::Used);
        assert!(super::parse_memory_attribution_claim(&json!({
            "memory_attribution": {
                "retrieval_id": "retrieval-1",
                "access_ids": [],
                "disposition": "used"
            }
        }))
        .is_none());
        assert!(super::parse_memory_attribution_claim(&json!({
            "memory_attribution": {
                "retrieval_id": "retrieval-1",
                "memory_ids": ["repo-memory"],
                "disposition": "used"
            }
        }))
        .is_none());
        assert!(super::validate_memory_attribution_arguments(
            "search_memory",
            &json!({
                "memory_attribution": {
                    "retrieval_id": "retrieval-1",
                    "access_ids": ["access-1"],
                    "disposition": "used"
                }
            })
        )
        .is_err());
        assert!(super::validate_memory_attribution_arguments(
            "record_workflow_outcome",
            &json!({
                "dry_run": true,
                "memory_attribution": {
                    "retrieval_id": "retrieval-1",
                    "access_ids": ["access-1"],
                    "disposition": "used"
                }
            })
        )
        .is_err());
    }

    #[tokio::test]
    async fn mcp_recall_records_graph_access_and_only_explicit_outcome_resolves_it() {
        let (handler, memory_store, workspace_root) =
            build_attributed_memory_test_handler("attribution-session");
        let remembered = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({
                "name":"remember",
                "arguments":{
                    "kind":"quick","content":"Exact attribution integration memory",
                    "scope":"repo","memory_class":"pattern","confidence":0.95,
                    "linked_files":["src/attribution.rs"],"source_query":"attribution integration"
                }
            }),
        )
        .await
        .expect("public remember succeeds");
        let remembered = super::unwrap_tool_text_json(&remembered).expect("remember payload");
        let memory_id = remembered["memory_id"]
            .as_str()
            .expect("generated memory id")
            .to_string();
        assert_eq!(
            memory_id.len(),
            36,
            "remember uses the durable UUID-like id form"
        );
        let auxiliary = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({
                "name":"remember","arguments":{
                    "kind":"quick","content":"Exact attribution integration auxiliary memory",
                    "scope":"repo","memory_class":"pattern","confidence":0.9,
                    "source_query":"attribution integration"
                }
            }),
        )
        .await
        .expect("second public remember succeeds");
        let auxiliary = super::unwrap_tool_text_json(&auxiliary).expect("second remember payload");
        let auxiliary_id = auxiliary["memory_id"].as_str().unwrap().to_string();

        handler
            .adoption_metrics
            .read_json()
            .expect("initialize repository telemetry");
        let telemetry_path = crate::workspace_identity::WorkspaceIdentity::resolve(&workspace_root)
            .expect("resolve telemetry authority")
            .repository_lattice_dir
            .join("adoption_metrics.sqlite3");
        let telemetry = Connection::open(&telemetry_path).expect("open telemetry failure fixture");
        telemetry
            .execute_batch(
                "CREATE TRIGGER fail_attribution_metric BEFORE INSERT ON adoption_metric_events
                 BEGIN SELECT RAISE(FAIL, 'injected attribution metric failure'); END;",
            )
            .expect("install metric failure");

        let response = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({
                "name": "recall",
                "arguments": {
                    "query": "attribution integration",
                    "_lattice_client": "codex",
                    "_lattice_channel": "mcp"
                }
            }),
        )
        .await
        .expect("memory retrieval succeeds");
        let payload = super::unwrap_tool_text_json(&response).expect("retrieval payload");
        assert_eq!(payload["memory_attribution"]["status"], "recorded");
        assert_eq!(
            payload["memory_attribution"]["accesses"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let retrieval_id = payload["memory_attribution"]["retrieval_id"]
            .as_str()
            .expect("retrieval id")
            .to_string();
        let access_id = payload["memory_attribution"]["accesses"][0]["access_id"]
            .as_str()
            .expect("access id")
            .to_string();
        let failed_metrics = handler
            .adoption_metrics
            .read_json()
            .expect("failed metric leaves telemetry readable");
        assert!(!failed_metrics["days"]
            .as_object()
            .into_iter()
            .flat_map(|days| days.values())
            .filter_map(|day| day.get("codex"))
            .filter_map(|client| client.get("mcp"))
            .filter_map(|channel| channel.get("memory"))
            .any(|memory| memory["memory_retrievals"].as_u64().unwrap_or(0) > 0));
        telemetry
            .execute_batch("DROP TRIGGER fail_attribution_metric;")
            .expect("restore telemetry writes");
        drop(telemetry);
        let recalled_at = memory_store
            .lock()
            .await
            .get_by_id(&memory_id)
            .expect("read recalled memory")
            .expect("recalled memory exists")
            .last_accessed;

        let restarted = attributed_memory_test_handler(
            &workspace_root,
            "repo_attribution_fixture",
            "restarted-attribution-session",
            memory_store.clone(),
            handler
                .memory_attribution
                .as_ref()
                .unwrap()
                .event_writer
                .clone(),
        );
        let event_store = restarted
            .memory_attribution
            .as_ref()
            .unwrap()
            .event_writer
            .store();
        let through = event_store.latest_cursor().unwrap().unwrap().row_id;
        event_store
            .truncate_through(through)
            .expect("compaction removes original retrieval events");

        let before = {
            let store = memory_store.lock().await;
            let mut rows = store.list_memory_accesses(&memory_id).expect("access rows");
            rows.extend(
                store
                    .list_memory_accesses(&auxiliary_id)
                    .expect("auxiliary access rows"),
            );
            rows
        };
        assert_eq!(before.len(), 2);
        assert!(before
            .iter()
            .any(|row| row.access_id == access_id && row.was_used.is_none()));

        let outcome_arguments = json!({
            "kind": "outcome",
            "task": "verify attribution integration",
            "status": "success",
            "summary": "the retrieved memory directly informed the completed work",
            "memory_attribution": {
                "retrieval_id": retrieval_id,
                "access_ids": [access_id],
                "disposition": "used"
            }
        });
        let outcome_response = RequestHandler::handle(
            &restarted,
            "tools/call",
            json!({
                "name": "remember",
                "arguments": outcome_arguments.clone()
            }),
        )
        .await
        .expect("explicit terminal outcome succeeds");
        let outcome_payload =
            super::unwrap_tool_text_json(&outcome_response).expect("outcome payload");
        assert_eq!(outcome_payload["memory_feedback"]["status"], "recorded");
        assert_eq!(outcome_payload["memory_feedback"]["newly_resolved"], true);

        let replay = RequestHandler::handle(
            &restarted,
            "tools/call",
            json!({"name":"remember","arguments":outcome_arguments}),
        )
        .await
        .expect("equal feedback replay succeeds");
        let replay = super::unwrap_tool_text_json(&replay).expect("replay payload");
        assert_eq!(replay["memory_feedback"]["status"], "recorded");
        assert_eq!(replay["memory_feedback"]["newly_resolved"], false);

        let conflict = RequestHandler::handle(
            &restarted,
            "tools/call",
            json!({"name":"remember","arguments":{
                "kind":"outcome","task":"conflicting attribution","status":"success","summary":"conflict",
                "memory_attribution":{"retrieval_id":retrieval_id,"access_ids":[access_id],"disposition":"not_used"}
            }}),
        )
        .await
        .expect("workflow result remains available when feedback conflicts");
        let conflict = super::unwrap_tool_text_json(&conflict).expect("conflict payload");
        assert_eq!(conflict["memory_feedback"]["status"], "error");

        let after = {
            let store = memory_store.lock().await;
            let mut rows = store
                .list_memory_accesses(&memory_id)
                .expect("resolved access rows");
            rows.extend(
                store
                    .list_memory_accesses(&auxiliary_id)
                    .expect("auxiliary resolved rows"),
            );
            rows
        };
        assert_eq!(after.len(), 2);
        assert_eq!(
            after
                .iter()
                .filter(|row| row.was_used == Some(true))
                .count(),
            1
        );
        assert_eq!(
            after
                .iter()
                .filter(|row| row.was_used == Some(false))
                .count(),
            1
        );
        assert!(memory_store
            .lock()
            .await
            .load_attribution_retrieval(&retrieval_id)
            .unwrap()
            .unwrap()
            .terminal_event
            .is_some());
        assert_eq!(
            memory_store
                .lock()
                .await
                .get_by_id(&memory_id)
                .expect("read memory after feedback")
                .expect("memory remains after feedback")
                .last_accessed,
            recalled_at,
            "feedback and outbox replay must not renew retention"
        );

        let metrics = crate::adoption_metrics::AdoptionMetricsStore::new(&workspace_root)
            .read_json()
            .expect("adoption ledger");
        let memory = metrics["days"]
            .as_object()
            .expect("metric days")
            .values()
            .next()
            .expect("current metric day")
            .get("codex")
            .and_then(|client| client.get("mcp"))
            .and_then(|channel| channel.get("memory"))
            .expect("memory metrics");
        assert_eq!(memory["memory_retrievals"].as_u64(), Some(1));
        assert_eq!(memory["memory_used_items"].as_u64(), Some(1));

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn workflow_memory_results_record_empty_recall_misses() {
        let (handler, _, workspace_root) = build_memory_test_handler("workflow-metrics-session");
        let response_options = parse_workflow_response_options(&json!({"render": "json"}))
            .expect("workflow response options");
        let metadata = WorkflowRunMetadata {
            delivery_mode: "compact".to_string(),
            wire_format: "standard".to_string(),
            single_anchor_used: false,
            _mode_reason: "test".to_string(),
            semantic_fallback_used: false,
            outcome_memory_reuse_count: 0,
        };
        handler
            .finalize_workflow_value(
                "prepare_change",
                &json!({"_lattice_client": "codex", "_lattice_channel": "mcp"}),
                json!({"memory_highlights": []}),
                &metadata,
                &response_options,
            )
            .await
            .expect("workflow finalization");

        let metrics = crate::adoption_metrics::AdoptionMetricsStore::new(&workspace_root)
            .read_json()
            .expect("workflow metric ledger");
        let memory = metrics["days"]
            .as_object()
            .expect("metric days")
            .values()
            .next()
            .expect("current metric day")
            .get("codex")
            .and_then(|client| client.get("mcp"))
            .and_then(|channel| channel.get("memory"))
            .expect("memory metrics");
        assert_eq!(memory["memory_retrievals"].as_u64(), Some(1));
        assert_eq!(memory["memory_retrieved_items"].as_u64(), Some(0));

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn workflow_receipt_binds_final_highlight_and_renews_only_after_ack() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("workflow-receipt-session");
        let workspace_id = workspace_root.to_string_lossy().to_string();
        {
            let store = memory_store.lock().await;
            store
                .store(Memory {
                    id: "workflow-memory".into(),
                    session_id: "prior".into(),
                    content: "workflow delivered content".into(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 0.9,
                    linked_symbols: vec![],
                    linked_files: vec![],
                    workspace_id: Some(workspace_id),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: None,
                    created_at: 1,
                    last_accessed: 1,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Verified,
                })
                .expect("seed workflow memory");
        }
        let options = parse_workflow_response_options(&json!({"render":"json"})).unwrap();
        let metadata = WorkflowRunMetadata {
            delivery_mode: "compact".into(),
            wire_format: "standard".into(),
            single_anchor_used: false,
            _mode_reason: "test".into(),
            semantic_fallback_used: false,
            outcome_memory_reuse_count: 0,
        };
        let response = handler.finalize_workflow_value(
            "prepare_change", &json!({}),
            json!({"memory_highlights":[{"memory_id":"workflow-memory","content":"workflow delivered content"}]}),
            &metadata, &options,
        ).await.expect("finalize workflow");
        let payload = super::unwrap_tool_text_json(&response).expect("workflow payload");
        assert_eq!(payload["memory_deliveries"][0]["ack_required"], true);
        let receipt = payload["memory_deliveries"][0].clone();
        handler
            .tool_acknowledge_memory_delivery(&receipt)
            .await
            .expect("ack workflow receipt");
        let store = memory_store.lock().await;
        let recalled = store
            .with_connection(|connection| {
                connection
                    .query_row(
                        "SELECT last_recalled_at FROM memories WHERE id='workflow-memory'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(|error| lattice_core::error::LatticeError::Storage(error.to_string()))
            })
            .unwrap();
        assert!(recalled > 0);
        drop(store);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn workflow_withholds_memory_when_receipt_cannot_be_persisted() {
        let (handler, _, workspace_root) = build_memory_test_handler("workflow-receipt-failure");
        let options = parse_workflow_response_options(&json!({"render":"json"})).unwrap();
        let metadata = WorkflowRunMetadata {
            delivery_mode: "compact".into(),
            wire_format: "standard".into(),
            single_anchor_used: false,
            _mode_reason: "test".into(),
            semantic_fallback_used: false,
            outcome_memory_reuse_count: 0,
        };
        let response = handler.finalize_workflow_value(
            "prepare_change", &json!({}),
            json!({
                "query":"still useful",
                "overview":"must not escape through a memory-derived summary",
                "memory_highlights":[{"memory_id":"missing-memory","content":"must not escape"}],
                "structured_payload": {
                    "overview":"must not escape through nested summary",
                    "memory_highlights":[{"memory_id":"missing-memory","content":"must not escape nested"}],
                    "memories":[{"id":"missing-memory","content":"must not escape full"}]
                }
            }),
            &metadata, &options,
        ).await.expect("lexical workflow degrades");
        let payload = super::unwrap_tool_text_json(&response).expect("workflow payload");
        assert!(payload.get("memory_highlights").is_none());
        assert!(payload["structured_payload"]
            .get("memory_highlights")
            .is_none());
        assert!(payload["structured_payload"].get("memories").is_none());
        assert!(payload.get("overview").is_none());
        assert_eq!(payload["memory_delivery"]["status"], "degraded");
        assert_eq!(payload["query"], "still useful");

        let markdown_options = parse_workflow_response_options(&json!({})).unwrap();
        let markdown = handler
            .finalize_workflow_value(
                "prepare_change",
                &json!({}),
                json!({
                    "query":"still useful",
                    "overview":"must not escape summary",
                    "memory_highlights":[{"memory_id":"missing-memory","content":"must not escape markdown"}]
                }),
                &metadata,
                &markdown_options,
            )
            .await
            .expect("markdown workflow degrades");
        let text = markdown["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("must not escape"));
        assert!(text.contains("memory content withheld"));
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[test]
    fn test_count_outcome_memory_reuse_only_counts_workflow_outcomes() {
        let count = count_outcome_memory_reuse(&[
            json!({"refresh_key": "workflow_outcome::cert-tenant"}),
            json!({"refresh_key": "repo_playbook"}),
            json!({"refresh_key": "workflow_outcome::login-timeout"}),
        ]);
        assert_eq!(count, 2);
    }

    #[test]
    fn test_summarize_workflow_outcome_content_stays_compact() {
        let content = summarize_workflow_outcome_content(
            "fix certificate tenant isolation",
            "success",
            Some("narrowed access checks and updated tests"),
            &[
                "routers/certificates.py".to_string(),
                "models/certificates.py".to_string(),
            ],
            &["_verify_org_access".to_string()],
            &["tests/test_certificate_tenant_isolation.py".to_string()],
        );

        assert!(content.contains("fix certificate tenant isolation"));
        assert!(content.contains("routers/certificates.py"));
        assert!(content.len() < 260);
    }

    #[test]
    fn workflow_outcome_identity_terms_survive_inherited_context() {
        let inherited =
            "Portal remediation /home/pete/cadres/portal/docs/audit/2026-05-17-2248-remediation-run IU-0031 PX-0040";
        let source_query = super::combined_workflow_source_query(
            "governance contract remediation",
            Some("done"),
            Some(inherited),
        )
        .expect("source query");
        let identifiers = workflow_outcome_identifiers(
            "governance contract remediation",
            Some("done"),
            Some(&source_query),
            &[],
        );

        assert_eq!(identifiers, vec!["iu-0031", "px-0040"]);
        let refresh_key =
            stable_refresh_key("governance contract remediation", &[source_query], &[]);
        assert!(refresh_key.contains("iu-0031"));
        assert!(refresh_key.contains("px-0040"));
        assert!(
            !refresh_key.contains("home"),
            "absolute path fragments must not pollute workflow outcome identity"
        );
    }

    #[test]
    fn memory_conflict_and_trust_status_are_machine_readable() {
        let memory = Memory {
            id: "memory-1".to_string(),
            session_id: "session".to_string(),
            content: "PX-0033 remains blocked".to_string(),
            memory_type: MemoryType::Pattern,
            scope: MemoryScope::Repo,
            confidence: 0.7,
            linked_symbols: Vec::new(),
            linked_files: vec!["/home/pete/cadres/portal/src/file.ts".to_string()],
            workspace_id: Some("/home/pete/cadres/rmm".to_string()),
            branch: None,
            scope_organization_id: None,
            refresh_key: None,
            source_query: None,
            created_at: 0,
            last_accessed: 0,
            access_count: 0,
            is_stale: false,
            stale_reason: None,
            verification_status: MemoryVerificationStatus::Unverified,
        };

        assert_eq!(super::memory_trust_status(&memory, None), "advisory");
        assert_eq!(super::memory_trust_reason(&memory, None), "unverified");
        let conflict = super::memory_workspace_conflict(&memory).expect("workspace conflict");
        assert_eq!(
            conflict["kind"].as_str(),
            Some("linked_absolute_path_outside_memory_workspace")
        );

        let mut relative_memory = memory;
        relative_memory.linked_files = vec!["docs/audit/remediation.md".to_string()];
        let diagnostic =
            super::memory_workspace_path_diagnostic(&relative_memory).expect("path diagnostic");
        assert_eq!(
            diagnostic["kind"].as_str(),
            Some("workspace_unverifiable_from_relative_paths")
        );
    }

    fn unique_test_path(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("{prefix}-{nanos}"))
    }

    fn build_memory_test_handler(
        session_id: &str,
    ) -> (McpHandler, Arc<Mutex<MemoryStore>>, PathBuf) {
        let workspace_root = unique_test_path("lattice-mcp-memory");
        std::fs::create_dir_all(&workspace_root).expect("failed to create temp workspace");
        let context_cache_path = workspace_root.join("context_handles.json");
        let memory_store = Arc::new(Mutex::new(
            MemoryStore::open_in_memory().expect("memory store"),
        ));
        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(CodeGraph::new(), None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.to_path_buf()))),
            memory_store.clone(),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.clone(),
            context_cache_path,
            session_id.to_string(),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(false)),
            None,
            Vec::new(),
            Vec::new(),
        );

        (handler, memory_store, workspace_root)
    }

    #[tokio::test]
    async fn linked_checkout_prepare_change_delivers_repo_memory_from_file_anchor() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("linked-consumer-session");
        let repository_id = format!("repo_{}", "a".repeat(64));
        let handler = handler
            .with_trusted_check_authority(repository_id.clone(), "checkout-consumer".to_string());
        {
            let mut engine = handler.engine.lock().await;
            engine.graph_mut().add_node(
                SymbolId {
                    file: "selector.py".to_string(),
                    name: "select".to_string(),
                    byte_offset: 0,
                },
                SymbolKind::Function,
                "select".to_string(),
                "def select(records):".to_string(),
                "def select(records):\n    return records".to_string(),
                "selector.py".to_string(),
                1,
                2,
                true,
                Language::Python,
            );
        }
        let memory_id = {
            let store = memory_store.lock().await;
            let memory_id = store
                .store(Memory {
                    id: "linked-repo-constraint".to_string(),
                    session_id: "producer-session".to_string(),
                    content: "Filter candidates by repository scope before applying the candidate budget; preserve original order.".to_string(),
                    memory_type: MemoryType::Observation,
                    scope: MemoryScope::Repo,
                    confidence: 1.0,
                    linked_symbols: Vec::new(),
                    linked_files: vec!["selector.py".to_string()],
                    workspace_id: Some(repository_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("producer checkout".to_string()),
                    created_at: 1,
                    last_accessed: 1,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store repository memory");
            let mut fields = store
                .get_structured_fields(&memory_id)
                .expect("load structured fields")
                .expect("structured fields exist");
            fields.memory_class = MemoryClass::Constraint;
            store
                .update_structured_fields(&memory_id, &fields)
                .expect("persist constraint class");

            for (id, workspace_id, branch) in [
                ("foreign-memory", format!("repo_{}", "b".repeat(64)), None),
                (
                    "wrong-branch-memory",
                    repository_id.clone(),
                    Some("other-branch".to_string()),
                ),
            ] {
                store
                    .store(Memory {
                        id: id.to_string(),
                        session_id: "producer-session".to_string(),
                        content: "Competing selector.py memory must remain excluded".to_string(),
                        memory_type: MemoryType::Decision,
                        scope: if branch.is_some() {
                            MemoryScope::Branch
                        } else {
                            MemoryScope::Repo
                        },
                        confidence: 1.0,
                        linked_symbols: Vec::new(),
                        linked_files: vec!["selector.py".to_string()],
                        workspace_id: Some(workspace_id),
                        branch,
                        scope_organization_id: None,
                        refresh_key: None,
                        source_query: None,
                        created_at: 2,
                        last_accessed: 2,
                        access_count: 0,
                        is_stale: false,
                        stale_reason: None,
                        verification_status: MemoryVerificationStatus::Verified,
                    })
                    .expect("store excluded memory");
            }
            memory_id
        };

        let recalled = handler
            .load_relevant_memory_values(
                Some("Select scoped records."),
                &["selector.py".to_string()],
                &[],
                5,
            )
            .await
            .expect("load authority-scoped anchor memory");
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0]["id"], memory_id);
        assert_eq!(recalled[0]["memory_class"], "constraint");

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "prepare_change",
                "arguments": {
                    "query": "Select scoped records.",
                    "entry_files": ["selector.py"],
                    "mode": "full",
                    "budget": "full",
                    "max_tokens": 4000,
                    "render": "json",
                    "wire_format": "standard"
                }
            }),
        )
        .await
        .expect("prepare_change succeeds");
        let payload = parse_wrapped_tool_payload(
            response["content"][0]["text"]
                .as_str()
                .expect("wrapped workflow JSON"),
        )
        .expect("parse workflow JSON");
        let highlights = payload["memory_highlights"]
            .as_array()
            .expect("canonical memory highlights");
        assert_eq!(highlights.len(), 1);
        assert_eq!(highlights[0]["memory_id"]["ulid"], memory_id);
        assert_eq!(highlights[0]["memory_id"]["workspace_id"], repository_id);
        assert!(highlights[0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("repository scope")));
        assert_eq!(payload["structured_payload"]["stats"]["memory_count"], 1);
        assert_eq!(
            payload["memory_deliveries"].as_array().map(Vec::len),
            Some(1)
        );

        let dense_response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "prepare_change",
                "arguments": {
                    "query": "Select scoped records.",
                    "entry_files": ["selector.py"],
                    "mode": "full",
                    "render": "json",
                    "budget": "tiny",
                    "max_tokens": 2600
                }
            }),
        )
        .await
        .expect("dense prepare_change succeeds");
        let dense = parse_wrapped_tool_payload(
            dense_response["content"][0]["text"]
                .as_str()
                .expect("wrapped dense workflow JSON"),
        )
        .expect("parse dense workflow JSON");
        assert_eq!(dense["mh"][0]["memory_id"]["ulid"], memory_id);
        assert!(dense["mh"][0]["ct"]
            .as_str()
            .is_some_and(|value| !value.is_empty()));
        assert_eq!(dense["memory_deliveries"].as_array().map(Vec::len), Some(1));
        assert_eq!(dense["result_set_state"], "complete");

        let markdown_response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "prepare_change",
                "arguments": {
                    "query": "Select scoped records.",
                    "entry_files": ["selector.py"]
                }
            }),
        )
        .await
        .expect("default markdown prepare_change succeeds");
        let markdown = markdown_response["content"][0]["text"]
            .as_str()
            .expect("markdown response text");
        assert!(markdown.contains("### Relevant memory"));
        assert!(markdown.contains(
            "Filter candidates by repository scope before applying the candidate budget; preserve original order."
        ));
        assert!(markdown.contains("linked-repo-constraint"));
        assert!(markdown.contains("### Memory delivery receipts"));
        let receipt_json = markdown
            .split("### Memory delivery receipts\n```json\n")
            .nth(1)
            .and_then(|tail| tail.split("\n```").next())
            .expect("markdown receipt JSON");
        let receipts: Value = serde_json::from_str(receipt_json).expect("valid receipt JSON");
        {
            let store = memory_store.lock().await;
            let last_recalled: Option<u64> = store
                .with_connection(|connection| {
                    connection
                        .query_row(
                            "SELECT last_recalled_at FROM memories WHERE id=?1",
                            [&memory_id],
                            |row| row.get(0),
                        )
                        .map_err(|error| {
                            lattice_core::error::LatticeError::Storage(error.to_string())
                        })
                })
                .expect("read pre-ack recall time");
            assert_eq!(
                last_recalled, None,
                "delivery attempt must not renew retention"
            );
        }
        handler
            .tool_acknowledge_memory_delivery(&receipts[0])
            .await
            .expect("acknowledge exact markdown receipt");
        {
            let store = memory_store.lock().await;
            let last_recalled: Option<u64> = store
                .with_connection(|connection| {
                    connection
                        .query_row(
                            "SELECT last_recalled_at FROM memories WHERE id=?1",
                            [&memory_id],
                            |row| row.get(0),
                        )
                        .map_err(|error| {
                            lattice_core::error::LatticeError::Storage(error.to_string())
                        })
                })
                .expect("read acknowledged recall time");
            assert!(last_recalled.is_some());
        }

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn workflow_recall_includes_current_checkout_and_excludes_sibling_checkout() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("checkout-applicability-session");
        let repository_id = format!("repo_{}", "c".repeat(64));
        let handler = handler
            .with_trusted_check_authority(repository_id.clone(), "checkout-current".to_string());
        {
            let store = memory_store.lock().await;
            for (id, checkout) in [
                ("current-checkout-memory", "checkout-current"),
                ("sibling-checkout-memory", "checkout-sibling"),
            ] {
                store
                    .store(Memory {
                        id: id.to_string(),
                        session_id: "producer".to_string(),
                        content: format!("checkout applicability {id}"),
                        memory_type: MemoryType::Observation,
                        scope: MemoryScope::Repo,
                        confidence: 1.0,
                        linked_symbols: Vec::new(),
                        linked_files: vec!["checkout-anchor.rs".to_string()],
                        workspace_id: Some(repository_id.clone()),
                        branch: None,
                        scope_organization_id: None,
                        refresh_key: None,
                        source_query: None,
                        created_at: 1,
                        last_accessed: 1,
                        access_count: 0,
                        is_stale: false,
                        stale_reason: None,
                        verification_status: MemoryVerificationStatus::Unverified,
                    })
                    .expect("store checkout-scoped memory");
                store
                    .with_connection(|connection| {
                        connection
                            .execute(
                                "UPDATE memories SET applicable_checkout_id=?1 WHERE id=?2",
                                rusqlite::params![checkout, id],
                            )
                            .map_err(|error| {
                                lattice_core::error::LatticeError::Storage(error.to_string())
                            })?;
                        Ok(())
                    })
                    .expect("bind checkout applicability");
            }
        }

        let recalled = handler
            .load_relevant_memory_values(None, &["checkout-anchor.rs".to_string()], &[], 5)
            .await
            .expect("recall current checkout memory");
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0]["id"], "current-checkout-memory");

        let response = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({
                "name": "recall",
                "arguments": {
                    "query": "checkout applicability",
                    "focus_files": ["checkout-anchor.rs"]
                }
            }),
        )
        .await
        .expect("public recall succeeds");
        let payload = parse_wrapped_tool_payload(
            response["content"][0]["text"]
                .as_str()
                .expect("wrapped public recall"),
        )
        .expect("public recall payload");
        assert_eq!(payload["count"], 1);
        assert!(payload["memories"][0]["id"]
            .as_str()
            .is_some_and(|id| id.ends_with(":current-checkout-memory")));
        assert_eq!(payload["diagnostics"]["bounded"], true);
        assert_eq!(payload["diagnostics"]["scope_before_limit"], true);

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn task_recall_without_meaningful_context_does_not_list_recent_memory() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("task-without-context");
        let workspace_id = workspace_root.to_string_lossy().to_string();
        memory_store
            .lock()
            .await
            .store(Memory {
                id: "unrelated-recent-memory".to_string(),
                session_id: "prior".to_string(),
                content: "bounded task lesson for a restored statement".to_string(),
                memory_type: MemoryType::Pattern,
                scope: MemoryScope::Repo,
                confidence: 1.0,
                linked_symbols: Vec::new(),
                linked_files: Vec::new(),
                workspace_id: Some(workspace_id),
                branch: None,
                scope_organization_id: None,
                refresh_key: None,
                source_query: None,
                created_at: 10,
                last_accessed: 10,
                access_count: 0,
                is_stale: false,
                stale_reason: None,
                verification_status: MemoryVerificationStatus::Verified,
            })
            .expect("seed unrelated memory");
        for _ in 0..2 {
            let response = RequestHandler::handle(
                &handler,
                "tools/call",
                json!({"name":"recall", "arguments":{"mode":"task", "task_id":"opaque-task"}}),
            )
            .await
            .expect("task recall succeeds");
            let payload = parse_wrapped_tool_payload(
                response["content"][0]["text"]
                    .as_str()
                    .expect("task payload"),
            )
            .expect("parse task payload");
            assert_eq!(payload["memories"].as_array().map(Vec::len), Some(0));
        }
        let punctuation = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({
                "name":"recall",
                "arguments":{
                    "mode":"task",
                    "task_id":"opaque-task",
                    "task_statement":"... !!! ---"
                }
            }),
        )
        .await
        .expect("punctuation-only task recall succeeds");
        let punctuation = parse_wrapped_tool_payload(
            punctuation["content"][0]["text"]
                .as_str()
                .expect("task payload"),
        )
        .expect("parse task payload");
        assert_eq!(
            punctuation["memories"].as_array().map(Vec::len),
            Some(0),
            "an unusable query must not fall back to recent scoped memories"
        );
        for arguments in [
            json!({"mode":"task", "task_id":"opaque-task", "task_statement":"bounded task lesson"}),
            json!({"mode":"task", "task_id":"opaque-task"}),
        ] {
            let response = RequestHandler::handle(
                &handler,
                "tools/call",
                json!({"name":"recall", "arguments": arguments}),
            )
            .await
            .expect("contextual task recall succeeds");
            let payload = parse_wrapped_tool_payload(
                response["content"][0]["text"]
                    .as_str()
                    .expect("task payload"),
            )
            .expect("parse task payload");
            assert_eq!(payload["memories"].as_array().map(Vec::len), Some(1));
        }
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    fn build_attributed_memory_test_handler(
        session_id: &str,
    ) -> (McpHandler, Arc<Mutex<MemoryStore>>, PathBuf) {
        let workspace_root = unique_test_path("lattice-mcp-attributed-memory");
        std::fs::create_dir_all(workspace_root.join(".lattice"))
            .expect("failed to create temp workspace");
        // Production event and memory authority is the stable repository id,
        // not the checkout path (linked worktrees intentionally differ here).
        let workspace_id = "repo_attribution_fixture".to_string();
        let event_store = Arc::new(
            EventStore::open(&workspace_root.join(".lattice/events.db"))
                .expect("event store opens"),
        );
        let event_writer = Arc::new(EventWriter::new(event_store, workspace_id.clone(), 4096));
        let memory_store = Arc::new(Mutex::new(
            MemoryStore::open_in_memory().expect("memory store"),
        ));
        let handler = attributed_memory_test_handler(
            &workspace_root,
            &workspace_id,
            session_id,
            memory_store.clone(),
            event_writer,
        );
        (handler, memory_store, workspace_root)
    }

    fn attributed_memory_test_handler(
        workspace_root: &std::path::Path,
        workspace_id: &str,
        session_id: &str,
        memory_store: Arc<Mutex<MemoryStore>>,
        event_writer: Arc<EventWriter>,
    ) -> McpHandler {
        McpHandler::new_with_shared_repo_state(
            Arc::new(Mutex::new(QueryEngine::new(CodeGraph::new(), None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.to_path_buf()))),
            memory_store.clone(),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.to_path_buf(),
            workspace_id.to_string(),
            workspace_root.join("memories.db"),
            workspace_root.join("context_handles.json"),
            session_id.to_string(),
            None,
            vec![workspace_root.to_path_buf()],
            Arc::new(AtomicBool::new(false)),
            Some(event_writer),
            Vec::new(),
            Vec::new(),
            Arc::new(Mutex::new(super::RepoStateTracker::new(workspace_root))),
            super::IndexWorkCoordinator::from_env(),
            Arc::new(crate::watcher_health::WatcherHealth::default()),
            Arc::new(super::IndexHealth::default()),
        )
    }

    #[tokio::test]
    async fn empty_or_stale_filtered_public_recall_skips_attribution_without_error() {
        let (mut handler, memory_store, workspace_root) =
            build_attributed_memory_test_handler("empty-attribution-session");
        let counts = |store: &MemoryStore| {
            store.with_connection(|connection| {
                let retrievals = connection
                    .query_row(
                        "SELECT COUNT(*) FROM memory_attribution_retrievals",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))?;
                let accesses = connection
                    .query_row("SELECT COUNT(*) FROM memory_accesses", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))?;
                Ok((retrievals, accesses))
            })
        };

        for query in [
            "no matching attributable lesson",
            "still no matching lesson",
        ] {
            let response = RequestHandler::handle(
                &handler,
                "tools/call",
                json!({"name":"recall","arguments":{"query":query}}),
            )
            .await
            .expect("empty public recall remains successful");
            let payload = super::unwrap_tool_text_json(&response).expect("empty recall payload");
            assert_eq!(payload["memories"].as_array().map(Vec::len), Some(0));
            assert!(payload.get("memory_attribution").is_none(), "{payload}");
            assert!(!payload
                .to_string()
                .contains("attribution retrieval must contain"));
        }

        let remembered = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"remember","arguments":{
                "kind":"quick","content":"stale attribution fixture lesson","scope":"repo",
                "memory_class":"pattern","confidence":0.9,"source_query":"stale attribution fixture"
            }}),
        )
        .await
        .expect("save stale fixture memory");
        let remembered = super::unwrap_tool_text_json(&remembered).expect("remember payload");
        let memory_id = remembered["memory_id"]
            .as_str()
            .expect("memory id")
            .to_string();
        memory_store
            .lock()
            .await
            .with_connection(|connection| {
                connection
                    .execute(
                        "UPDATE memories SET retention_stale=1 WHERE id=?1",
                        [&memory_id],
                    )
                    .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))?;
                Ok(())
            })
            .expect("mark retention stale fixture");
        let stale = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"recall","arguments":{"query":"stale attribution fixture"}}),
        )
        .await
        .expect("stale-filtered public recall remains successful");
        let stale = super::unwrap_tool_text_json(&stale).expect("stale recall payload");
        assert_eq!(stale["memories"].as_array().map(Vec::len), Some(0));
        assert!(stale.get("memory_attribution").is_none(), "{stale}");

        handler.memory_attribution = None;
        handler.memory_attribution_error =
            Some("injected unavailable attribution runtime".to_string());
        let unavailable = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"recall","arguments":{"query":"no matching attributable lesson"}}),
        )
        .await
        .expect("empty recall is independent of unavailable attribution runtime");
        let unavailable = super::unwrap_tool_text_json(&unavailable).expect("unavailable payload");
        assert!(
            unavailable.get("memory_attribution").is_none(),
            "{unavailable}"
        );
        assert!(!unavailable
            .to_string()
            .contains("injected unavailable attribution runtime"));
        let store = memory_store.lock().await;
        assert_eq!(counts(&store).expect("attribution row counts"), (0, 0));
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[test]
    fn shared_memory_config_accepts_only_absolute_store_paths() {
        let config = parse_shared_memory_config(
            "[memory]\norganization_id = \"cadres\"\nshared_store_path = \"/var/tmp/cadres-memories.db\"\n",
        )
        .expect("valid shared memory config");
        assert_eq!(config.organization_id.as_deref(), Some("cadres"));
        assert_eq!(
            config.shared_store_path.as_deref(),
            Some(std::path::Path::new("/var/tmp/cadres-memories.db"))
        );
        assert!(
            parse_shared_memory_config("[memory]\nshared_store_path = \"relative.db\"\n")
                .unwrap_err()
                .contains("absolute")
        );
    }

    #[tokio::test]
    async fn organization_memory_routes_to_shared_store_and_is_advisory_cross_repo() {
        let shared_store = Arc::new(Mutex::new(
            MemoryStore::open_in_memory().expect("shared memory store"),
        ));
        let (mut handler_a, repository_a, workspace_a) = build_memory_test_handler("shared-a");
        handler_a.shared_memory = Some(SharedMemoryRuntime {
            store: shared_store.clone(),
            organization_id: "cadres".to_string(),
        });
        handler_a.memory_workspace_id = "repo-a".to_string();
        let save = handler_a
            .tool_save_memory_v2(&json!({
                "content": "All Cadres services use a shared deployment policy.",
                "memory_class": "constraint",
                "scope": "organization",
                "confidence": 0.9,
                "confidence_reason": "operator policy",
                "freshness_policy": "manual_review"
            }))
            .await
            .expect("organization memory saves");
        let save_payload: Value = serde_json::from_str(
            save["content"][0]["text"]
                .as_str()
                .expect("wrapped save response"),
        )
        .expect("save JSON");
        assert!(save_payload["memory_id"]
            .as_str()
            .expect("qualified id")
            .starts_with("organization:cadres:"));
        assert!(repository_a
            .lock()
            .await
            .query_unscoped_admin(None, 10)
            .expect("repository query")
            .is_empty());

        let (mut handler_b, _, workspace_b) = build_memory_test_handler("shared-b");
        handler_b.shared_memory = Some(SharedMemoryRuntime {
            store: shared_store,
            organization_id: "cadres".to_string(),
        });
        handler_b.memory_workspace_id = "repo-b".to_string();
        let search = handler_b
            .tool_search_memory(&json!({"query": "shared deployment", "limit": 10}))
            .await
            .expect("merged organization recall");
        let search_payload: Value = serde_json::from_str(
            search["content"][0]["text"]
                .as_str()
                .expect("wrapped search response"),
        )
        .expect("search JSON");
        let memory = &search_payload["memories"][0];
        assert_eq!(memory["source_tier"], "organization");
        assert_eq!(memory["cross_repo"], true);
        assert_eq!(memory["effective_verification_status"], "unverified");
        assert_eq!(memory["trust_status"], "advisory");
        let receipt = search_payload["memory_deliveries"][0].clone();
        assert_eq!(receipt["authority"], "organization:cadres");
        let first = handler_b
            .tool_acknowledge_memory_delivery(&receipt)
            .await
            .expect("cross-repository acknowledgement");
        let first = super::unwrap_tool_text_json(&first).expect("ack payload");
        assert_eq!(first["acknowledged_count"], 1);
        let replay = handler_b
            .tool_acknowledge_memory_delivery(&receipt)
            .await
            .expect("cross-repository acknowledgement replay");
        let replay = super::unwrap_tool_text_json(&replay).expect("replay payload");
        assert_eq!(replay["acknowledged_count"], 0);
        assert_eq!(replay["replayed"], true);

        let _ = std::fs::remove_dir_all(workspace_a);
        let _ = std::fs::remove_dir_all(workspace_b);
    }

    #[tokio::test]
    async fn organization_context_expansion_revalidates_authority_and_binds_exact_delivery() {
        let shared_store = Arc::new(Mutex::new(
            MemoryStore::open_in_memory().expect("shared memory store"),
        ));
        let (mut handler, _, workspace_root) = build_memory_test_handler("shared-expand");
        handler.shared_memory = Some(SharedMemoryRuntime {
            store: shared_store.clone(),
            organization_id: "cadres".to_string(),
        });
        handler.memory_workspace_id = "repo-consumer".to_string();
        let content = "Preserve the configured organization expansion invariant exactly.";
        let saved = handler
            .tool_save_memory_v2(&json!({
                "content": content,
                "memory_class": "constraint",
                "scope": "organization",
                "confidence": 0.9,
                "confidence_reason": "organization expansion fixture",
                "freshness_policy": "manual_review"
            }))
            .await
            .expect("organization memory saves");
        let saved = super::unwrap_tool_text_json(&saved).expect("save payload");
        let qualified_id = saved["memory_id"].as_str().expect("qualified id");

        let prepared = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"prepare_change","arguments":{
                "task":"preserve the configured organization expansion invariant",
                "render":"json","budget":"full","max_tokens":4000
            }}),
        )
        .await
        .expect("prepare with organization memory");
        let prepared = super::unwrap_tool_text_json(&prepared).expect("prepare payload");
        assert!(prepared.to_string().contains(qualified_id), "{prepared}");
        let handle = prepared["context_handle"].as_str().expect("context handle");
        let cached = handler
            .context_cache
            .lock()
            .await
            .peek(handle)
            .expect("cached handle");
        assert!(
            cached.memory_references.iter().flatten().any(|reference| {
                reference.authority == "organization:cadres"
                    && qualified_id.ends_with(&reference.memory_id)
            }),
            "{cached:?}"
        );
        let focus = format!("memory:{qualified_id}");
        let expanded = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"context","arguments":{
                "mode":"expand","handle":handle,"focus":focus,"max_tokens":4000
            }}),
        )
        .await
        .expect("configured organization expansion");
        let expanded = super::unwrap_tool_text_json(&expanded).expect("expand payload");
        assert_eq!(expanded["focus"], focus);
        assert_eq!(expanded["memories"][0]["content"], content);
        assert_eq!(expanded["memories"][0]["memory_id"], qualified_id);
        let receipt = &expanded["memory_deliveries"][0];
        assert_eq!(receipt["authority"], "organization:cadres");
        let acknowledged = handler
            .tool_acknowledge_memory_delivery(receipt)
            .await
            .expect("organization expansion acknowledgement");
        assert_eq!(
            super::unwrap_tool_text_json(&acknowledged).unwrap()["acknowledged_count"],
            1
        );

        let second = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"prepare_change","arguments":{
                "task":"preserve the configured organization expansion invariant",
                "render":"json","budget":"full","max_tokens":4000
            }}),
        )
        .await
        .expect("second organization handle");
        let second = super::unwrap_tool_text_json(&second).expect("second prepare payload");
        let second_handle = second["context_handle"].as_str().expect("second handle");
        let attempts_before = shared_store
            .lock()
            .await
            .with_connection(|connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM memory_deliveries", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))
            })
            .unwrap();
        handler.shared_memory.as_mut().unwrap().organization_id = "foreign".to_string();
        let error = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"context","arguments":{
                "mode":"expand","handle":second_handle,"focus":focus,"max_tokens":4000
            }}),
        )
        .await
        .expect_err("foreign organization authority rejects cached reference");
        assert_eq!(error.0, -32001);
        assert!(!error.1.contains(content), "{error:?}");
        let attempts_after = shared_store
            .lock()
            .await
            .with_connection(|connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM memory_deliveries", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))
            })
            .unwrap();
        assert_eq!(attempts_after, attempts_before);

        handler.shared_memory.as_mut().unwrap().organization_id = "cadres".to_string();
        let local_id = qualified_id
            .rsplit(':')
            .next()
            .expect("local organization id");
        shared_store
            .lock()
            .await
            .mark_memory_superseded(local_id, "replacement-organization-memory")
            .expect("mark organization memory superseded");
        let lifecycle_error = RequestHandler::handle(
            &handler,
            "tools/call",
            json!({"name":"context","arguments":{
                "mode":"expand","handle":second_handle,"focus":focus,"max_tokens":4000
            }}),
        )
        .await
        .expect_err("superseded organization memory rejects cached reference");
        assert_eq!(lifecycle_error.0, -32001);
        assert!(!lifecycle_error.1.contains(content), "{lifecycle_error:?}");
        let attempts_after_lifecycle = shared_store
            .lock()
            .await
            .with_connection(|connection| {
                connection
                    .query_row("SELECT COUNT(*) FROM memory_deliveries", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(|error| lattice_core::LatticeError::Storage(error.to_string()))
            })
            .unwrap();
        assert_eq!(attempts_after_lifecycle, attempts_before);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn status_remains_available_while_query_worker_is_blocked() {
        let (handler, _, workspace_root) = build_memory_test_handler("query-status-isolation");
        let handler = Arc::new(handler);
        let snapshot = handler
            .query_engine_snapshot_for_workflow()
            .await
            .expect("query snapshot");
        let (started_tx, started_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let worker_handler = Arc::clone(&handler);
        let worker = tokio::spawn(async move {
            worker_handler
                .run_query_job(move || {
                    started_tx.send(()).expect("signal query start");
                    release_rx.blocking_recv().expect("release query");
                    snapshot.graph().stats()
                })
                .await
        });

        started_rx.await.expect("query worker started");
        assert_eq!(
            handler.query_admission.active_jobs(),
            1,
            "the blocking query worker must retain the core admission permit"
        );
        tokio::time::timeout(
            Duration::from_millis(250),
            handler.tool_agent_status(&json!({})),
        )
        .await
        .expect("status must not wait for query worker")
        .expect("status response");
        release_tx.send(()).expect("release query worker");
        worker.await.expect("worker join").expect("query job");
        assert_eq!(handler.query_admission.active_jobs(), 0);
        std::fs::remove_dir_all(workspace_root).expect("remove temp workspace");
    }

    /// Occupy every query worker; returns the release senders and workers.
    async fn occupy_query_workers(
        handler: &Arc<McpHandler>,
    ) -> (
        Vec<oneshot::Sender<()>>,
        Vec<tokio::task::JoinHandle<Result<(), QueryJobError>>>,
    ) {
        let mut releases = Vec::new();
        let mut workers = Vec::new();
        for _ in 0..super::MAX_CONCURRENT_QUERY_JOBS {
            let (started_tx, started_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            let worker_handler = Arc::clone(handler);
            workers.push(tokio::spawn(async move {
                worker_handler
                    .run_query_job(move || {
                        started_tx.send(()).expect("signal query start");
                        release_rx.blocking_recv().expect("release query");
                    })
                    .await
            }));
            started_rx.await.expect("query worker started");
            releases.push(release_tx);
        }
        (releases, workers)
    }

    /// Eagle evaluation: with 6 agents calling prepare_change at once, 12 of
    /// 18 calls were refused in about 40 ms with "query workers are busy;
    /// retry shortly", although each answer takes under a second. Excess work
    /// now waits, bounded, for the next free worker.
    #[tokio::test]
    async fn excess_query_work_waits_for_a_free_worker() {
        let (handler, _, workspace_root) = build_memory_test_handler("query-queue");
        let handler = Arc::new(handler);
        let (mut releases, workers) = occupy_query_workers(&handler).await;

        let waiting = {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move { handler.run_query_job(|| 7).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !waiting.is_finished(),
            "the extra job waits rather than failing"
        );
        releases
            .pop()
            .expect("one release")
            .send(())
            .expect("free one worker");
        assert_eq!(waiting.await.expect("join"), Ok(7));

        for release in releases {
            release.send(()).expect("release query worker");
        }
        for worker in workers {
            worker.await.expect("worker join").expect("query job");
        }
        std::fs::remove_dir_all(workspace_root).expect("remove temp workspace");
    }

    #[tokio::test]
    async fn excess_query_work_is_refused_after_the_admission_wait() {
        let (handler, _, workspace_root) = build_memory_test_handler("query-queue-bounded");
        let handler = Arc::new(handler.with_query_admission_wait(Duration::from_millis(150)));
        let (releases, workers) = occupy_query_workers(&handler).await;

        let started = std::time::Instant::now();
        assert_eq!(handler.run_query_job(|| ()).await, Err(QueryJobError::Busy));
        assert!(started.elapsed() >= Duration::from_millis(150));

        for release in releases {
            release.send(()).expect("release query worker");
        }
        for worker in workers {
            worker.await.expect("worker join").expect("query job");
        }
        std::fs::remove_dir_all(workspace_root).expect("remove temp workspace");
    }

    #[tokio::test]
    async fn query_capacity_response_is_truthful_and_machine_readable() {
        let (handler, _, workspace_root) = build_memory_test_handler("query-capacity-response");
        let response = handler
            .query_job_error_response(
                "prepare_change",
                "change auth",
                WorkflowRenderMode::Json,
                QueryJobError::Busy,
            )
            .expect("bounded capacity response");
        let text = response["content"][0]["text"]
            .as_str()
            .expect("wrapped tool text");
        let payload = parse_wrapped_tool_payload(text).expect("structured payload");

        assert_eq!(payload["partial"], true);
        assert_eq!(payload["reason"], "query_capacity");
        assert_eq!(payload["primary_files"], json!([]));
        std::fs::remove_dir_all(workspace_root).expect("remove temp workspace");
    }

    #[tokio::test]
    async fn expired_context_request_keeps_handle_and_budget_metadata() {
        let (handler, _, workspace_root) = build_memory_test_handler("deadline-context-response");
        let response = crate::rpc::request_control::scope(
            crate::rpc::request_control::RequestControl::with_budget(Duration::ZERO),
            handler.tool_agent_context(&json!({
                "query": "how does login work",
                "render": "json"
            })),
        )
        .await
        .expect("deadline partial response");
        let text = response["content"][0]["text"]
            .as_str()
            .expect("wrapped text");
        let payload = parse_wrapped_tool_payload(text).expect("structured deadline partial");
        assert_eq!(payload["partial"], true);
        assert_eq!(payload["partial_reason"], "deadline");
        assert_eq!(payload["result_set_state"], "not_evaluated");
        assert!(payload["completed_stages"]
            .as_array()
            .is_some_and(Vec::is_empty));
        assert!(payload["context_handle"]
            .as_str()
            .is_some_and(|handle| !handle.is_empty()));
        assert!(payload["budget"].is_string());
        assert!(payload["budget_max_tokens"].as_u64().is_some());
        std::fs::remove_dir_all(workspace_root).expect("remove temp workspace");
    }

    #[test]
    fn extract_workspace_file_references_finds_root_and_nested_files_only() {
        let workspace_root = unique_test_path("lattice-explicit-file-references");
        std::fs::create_dir_all(workspace_root.join("docs")).expect("create docs");
        std::fs::write(workspace_root.join("AGENTS.md"), "# Instructions\n").expect("write agents");
        std::fs::write(workspace_root.join("docs/manual.md"), "# Manual\n").expect("write manual");

        let files = super::extract_workspace_file_references(
            "Update AGENTS.md and `docs/manual.md`; ignore missing.md and /etc/hosts",
            &workspace_root,
        );

        assert_eq!(files, vec!["AGENTS.md", "docs/manual.md"]);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[test]
    fn structural_search_matches_root_files_and_punctuated_doc_headings() {
        let file_match = super::search_node_match(
            "agents.md",
            &super::normalized_search_terms("AGENTS.md"),
            "Cadres Meridian — Codex Instructions",
            "AGENTS.md",
        );
        let heading_match = super::search_node_match(
            "product north star frictionless deterministic it",
            &super::normalized_search_terms("Product North Star Frictionless Deterministic IT"),
            "Product North Star: Frictionless, Deterministic IT",
            "AGENTS.md",
        );

        assert_eq!(file_match, Some((5, "exact_file")));
        assert_eq!(heading_match, Some((2, "all_terms")));
    }

    #[tokio::test]
    async fn test_index_status_uses_live_indexer_snapshot_while_indexing() {
        let (handler, _memory_store, workspace_root) =
            build_memory_test_handler("session-index-status-live-indexer");

        {
            let mut indexer = handler.indexer.lock().await;
            indexer
                .index_file_content(
                    "src/status.ts",
                    r#"
export function greet(name: string): string {
    return `hello ${name}`;
}
"#,
                )
                .expect("index test file");
        }
        handler.indexing.store(true, Ordering::Relaxed);

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "index_status",
                "arguments": {}
            }),
        )
        .await
        .expect("index_status tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped index_status response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");

        assert_eq!(payload["status"].as_str(), Some("indexing"));
        assert_eq!(payload["semantic_retrieval"]["status"], "initializing");
        assert!(payload["semantic_retrieval"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("lexical retrieval remains available"));
        assert_eq!(payload["files"].as_u64(), Some(1));
        assert!(payload["nodes"].as_u64().unwrap_or_default() >= 1);
        assert!(payload["edges"].as_u64().is_some());
        assert_eq!(payload["warm_load_skipped"].as_bool(), Some(false));
        assert!(payload["warm_load_skip_reason"].is_null());
        assert_eq!(payload["persisted_files"].as_u64(), Some(0));
        assert_eq!(payload["graph_storage_state"], "healthy");
        assert_eq!(payload["index_work"]["state"], "idle");
        assert_eq!(payload["index_work"]["capacity"], 1);
        assert!(payload["limit"].as_u64().unwrap_or_default() > 0);
        assert_eq!(
            payload["env_var"].as_str(),
            Some("LATTICE_MAX_WARM_GRAPH_FILES")
        );
        assert!(payload["persisted_bytes"].is_null());
        assert!(payload["byte_limit"].as_u64().unwrap_or_default() > 0);
        assert_eq!(
            payload["byte_env_var"].as_str(),
            Some("LATTICE_MAX_WARM_GRAPH_BYTES")
        );
        assert_eq!(payload["effective_files"].as_u64(), Some(0));
        assert_eq!(payload["watch_degraded"].as_bool(), Some(false));
        assert_eq!(
            payload["languages"]["TypeScript"].as_u64(),
            Some(1),
            "expected language counts to come from live indexer snapshot: {payload:?}"
        );

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn index_status_stays_responsive_while_graph_store_is_publishing() {
        let (handler, _memory_store, workspace_root) =
            build_memory_test_handler("index-status-store-busy");
        let _store_guard = handler.graph_store.lock().await;

        let response = tokio::time::timeout(
            Duration::from_millis(100),
            handler.tool_index_status(&json!({})),
        )
        .await
        .expect("status must not wait for graph persistence")
        .expect("status response");
        let payload = parse_wrapped_tool_payload(
            response["content"][0]["text"]
                .as_str()
                .expect("wrapped status text"),
        )
        .expect("status payload");

        assert_eq!(payload["graph_storage_state"], "busy");
        assert_eq!(payload["warm_load_skipped"], false);
        assert_eq!(
            payload["graph_storage_diagnostic"],
            "graph store is publishing an index snapshot"
        );
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn repeated_reindex_request_coalesces_while_refresh_is_running() {
        let (handler, _memory_store, workspace_root) =
            build_memory_test_handler("reindex-coalescing");

        let first = handler
            .handle_reindex()
            .await
            .expect("first reindex request");
        let second = handler
            .handle_reindex()
            .await
            .expect("repeated reindex request");

        assert_eq!(first["status"], "started");
        assert_eq!(second["status"], "already_running");
        tokio::time::timeout(Duration::from_secs(2), async {
            while handler.refresh_running.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background reindex should finish");
        assert!(!handler.indexing.load(Ordering::Acquire));
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_index_status_reports_degraded_watcher_health() {
        let (handler, _memory_store, workspace_root) =
            build_memory_test_handler("session-index-status-watch-degraded");
        handler
            .watcher_health
            .mark_degraded("forced watch setup failure", 30);
        handler.watcher_health.mark_poll();

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "index_status",
                "arguments": {}
            }),
        )
        .await
        .expect("index_status tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped index_status response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");

        assert_eq!(payload["watch_degraded"].as_bool(), Some(true));
        assert_eq!(
            payload["watch_degraded_reason"].as_str(),
            Some("forced watch setup failure")
        );
        assert_eq!(payload["watch_poll_interval_secs"].as_u64(), Some(30));
        assert!(payload["watch_last_poll_epoch_secs"].as_u64().is_some());
        assert!(payload["repository_id"].as_str().is_some());
        assert!(payload["checkout_id"].as_str().is_some());
        assert_eq!(payload["parsed_file_cache"]["hits"].as_u64(), Some(0));
        assert_eq!(payload["parsed_file_cache"]["invalid"].as_u64(), Some(0));

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn index_status_surfaces_bounded_partial_index_failures() {
        let (handler, _memory_store, workspace_root) =
            build_memory_test_handler("session-index-status-partial");
        handler
            .index_health
            .replace_from_report(&lattice_core::indexer::BatchIndexReport {
                requested_count: 12,
                indexed_count: 0,
                is_partial: true,
                indexed_files: Vec::new(),
                removed_files: Vec::new(),
                failures: (0..12)
                    .map(|index| lattice_core::indexer::IndexFailure {
                        file: format!("src/{:02}.rs", 11 - index),
                        kind: lattice_core::indexer::IndexFailureKind::ParseError,
                        message: "invalid source".to_string(),
                    })
                    .collect(),
            });

        let response = handler
            .tool_index_status(&json!({}))
            .await
            .expect("index status response");
        let payload = parse_wrapped_tool_payload(
            response["content"][0]["text"]
                .as_str()
                .expect("wrapped status text"),
        )
        .expect("status payload");

        assert_eq!(payload["is_partial"], true);
        assert_eq!(payload["parse_failures"], 12);
        let failed_files = payload["failed_files"]
            .as_array()
            .expect("failed files array");
        assert_eq!(failed_files.len(), 10);
        assert_eq!(failed_files[0], "src/00.rs");
        assert_eq!(failed_files[9], "src/09.rs");

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_file_symbols_returns_extension_compatible_fields() {
        use lattice_core::graph::builder::GraphBuilder;
        use lattice_core::parser::parse_file;

        let (handler, _memory_store, workspace_root) =
            build_memory_test_handler("session-file-symbols-contract");

        let source = r#"export function greet(name: string): string {
    return `hello ${name}`;
}"#;
        let caller = r#"import { greet } from "./status";

export function sendGreeting(): string {
    return greet("team");
}"#;

        let mut builder = GraphBuilder::new();
        builder.add_file(parse_file("src/status.ts", source).expect("parse source"));
        builder.add_file(parse_file("src/caller.ts", caller).expect("parse caller"));

        {
            let mut engine = handler.engine.lock().await;
            engine.update_graph(builder.build());
        }

        let payload = RequestHandler::handle(
            &handler,
            "lattice/file_symbols",
            json!({
                "file": "src/status.ts"
            }),
        )
        .await
        .expect("file_symbols should succeed");

        let symbols = payload["symbols"]
            .as_array()
            .expect("expected symbols array");
        let greet = symbols
            .iter()
            .find(|value| value["name"].as_str() == Some("greet"))
            .expect("expected greet symbol");

        assert_eq!(greet["line"].as_u64(), Some(1));
        assert_eq!(greet["character"].as_u64(), Some(0));
        assert_eq!(greet["kind"].as_str(), Some("fn"));
        assert_eq!(greet["dependentCount"].as_u64(), Some(1));
        assert_eq!(greet["dependentFileCount"].as_u64(), Some(1));
        assert_eq!(greet["fileCount"].as_u64(), Some(1));

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_augment_memory_values_with_outcomes_prefers_verified_workflow_outcome() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("session-memory-preference");
        let workspace_id = workspace_root.to_string_lossy().to_string();

        let observation_id = {
            let store = memory_store.lock().await;
            store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-memory-preference".to_string(),
                    content: "Observed a login timeout while replaying refresh flow".to_string(),
                    memory_type: MemoryType::Observation,
                    scope: MemoryScope::Session,
                    confidence: 0.41,
                    linked_symbols: vec!["loginUser".to_string()],
                    linked_files: vec!["src/auth.ts".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("login timeout".to_string()),
                    created_at: 10,
                    last_accessed: 10,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store observation")
        };

        let refresh_key = format!(
            "workflow_outcome::{}",
            stable_refresh_key("login timeout", &[], &[])
        );
        {
            let store = memory_store.lock().await;
            let outcome_id = store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-prior".to_string(),
                    content: "Workflow outcome: login timeout fix validated in code and tests"
                        .to_string(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 0.96,
                    linked_symbols: vec!["loginUser".to_string()],
                    linked_files: vec!["src/auth.ts".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: Some(refresh_key),
                    source_query: Some("verified from code and tests".to_string()),
                    created_at: 20,
                    last_accessed: 20,
                    access_count: 2,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store outcome");
            let mut fields = store
                .get_structured_fields(&outcome_id)
                .expect("load outcome structured fields")
                .unwrap_or_default();
            fields.assertion_type = MemoryAssertionType::WorkflowOutcome;
            fields.verification_status = MemoryVerificationStatus::Verified;
            fields.confidence_reason = Some("Validated by the daemon workflow".to_string());
            store
                .update_structured_fields(&outcome_id, &fields)
                .expect("update outcome structured fields");
        }

        let observation_value = {
            let store = memory_store.lock().await;
            let current = store
                .get_session_memories("session-memory-preference", 5)
                .expect("load current session memories");
            let observation = current
                .iter()
                .find(|memory| memory.id == observation_id)
                .expect("expected stored observation");
            super::serialize_memory_value(&store, observation, true).expect("serialize observation")
        };

        let values = handler
            .augment_memory_values_with_outcomes(
                "login timeout",
                &[],
                &[],
                vec![observation_value],
                2,
            )
            .await
            .expect("augment memory values");

        assert_eq!(values.len(), 2);
        assert_eq!(
            values[0]
                .get("verification_status")
                .and_then(|value| value.as_str()),
            Some("verified")
        );
        assert_eq!(
            values[0]
                .get("assertion_type")
                .and_then(|value| value.as_str()),
            Some("workflow_outcome")
        );
        assert_eq!(
            values[1].get("id").and_then(|value| value.as_str()),
            Some(observation_id.as_str())
        );

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_load_durable_memory_values_prefers_verified_workflow_outcome() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("session-durable-memory");
        let workspace_id = workspace_root.to_string_lossy().to_string();

        let observation_id = {
            let store = memory_store.lock().await;
            store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-observation".to_string(),
                    content: "Repo note about login timeout mitigation".to_string(),
                    memory_type: MemoryType::Observation,
                    scope: MemoryScope::Repo,
                    confidence: 0.92,
                    linked_symbols: vec!["loginUser".to_string()],
                    linked_files: vec!["src/auth.ts".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("login timeout".to_string()),
                    created_at: 11,
                    last_accessed: 11,
                    access_count: 1,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store durable observation")
        };

        {
            let store = memory_store.lock().await;
            let outcome_id = store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-outcome".to_string(),
                    content: "Workflow outcome: login timeout fix verified in repo".to_string(),
                    memory_type: MemoryType::Pattern,
                    scope: MemoryScope::Repo,
                    confidence: 0.89,
                    linked_symbols: vec!["loginUser".to_string()],
                    linked_files: vec!["src/auth.ts".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: Some("workflow_outcome::login-timeout".to_string()),
                    source_query: Some("verified from code and tests".to_string()),
                    created_at: 12,
                    last_accessed: 12,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store durable outcome");
            let mut fields = store
                .get_structured_fields(&outcome_id)
                .expect("load durable outcome structured fields")
                .unwrap_or_default();
            fields.assertion_type = MemoryAssertionType::WorkflowOutcome;
            fields.verification_status = MemoryVerificationStatus::Verified;
            store
                .update_structured_fields(&outcome_id, &fields)
                .expect("update durable outcome structured fields");
        }

        let values = handler
            .load_durable_memory_values(2)
            .await
            .expect("load durable memories");

        assert_eq!(values.len(), 2);
        assert_eq!(
            values[0]
                .get("assertion_type")
                .and_then(|value| value.as_str()),
            Some("workflow_outcome")
        );
        assert_eq!(
            values[1].get("id").and_then(|value| value.as_str()),
            Some(observation_id.as_str())
        );

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_search_memory_surfaces_structured_weaker_metadata() {
        let (handler, memory_store, workspace_root) =
            build_memory_test_handler("session-memory-surface");
        let workspace_id = workspace_root.to_string_lossy().to_string();

        let (base_id, superseding_id, contradictor_id, stale_id) = {
            let store = memory_store.lock().await;

            let base_id = store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-base".to_string(),
                    content: "Org isolation contract memory for daemon recall".to_string(),
                    memory_type: MemoryType::Observation,
                    scope: MemoryScope::Repo,
                    confidence: 0.78,
                    linked_symbols: vec!["OrgIsolation".to_string()],
                    linked_files: vec!["src/isolation.rs".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("org isolation".to_string()),
                    created_at: 30,
                    last_accessed: 30,
                    access_count: 1,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store base memory");

            let superseding_id = store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-superseding".to_string(),
                    content: "Org isolation contract was replaced by stricter repo guard"
                        .to_string(),
                    memory_type: MemoryType::Decision,
                    scope: MemoryScope::Repo,
                    confidence: 0.93,
                    linked_symbols: vec!["OrgIsolation".to_string()],
                    linked_files: vec!["src/isolation.rs".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("org isolation verified".to_string()),
                    created_at: 31,
                    last_accessed: 31,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store superseding memory");

            let contradictor_id = store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-contradictor".to_string(),
                    content: "Org isolation fallback path contradicts the older contract"
                        .to_string(),
                    memory_type: MemoryType::Decision,
                    scope: MemoryScope::Repo,
                    confidence: 0.87,
                    linked_symbols: vec!["OrgIsolation".to_string()],
                    linked_files: vec!["src/isolation.rs".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("org isolation verified".to_string()),
                    created_at: 32,
                    last_accessed: 32,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store contradictor memory");

            let stale_id = store
                .store(Memory {
                    id: String::new(),
                    session_id: "session-stale".to_string(),
                    content: "Org isolation stale memory after contract change".to_string(),
                    memory_type: MemoryType::Observation,
                    scope: MemoryScope::Repo,
                    confidence: 0.65,
                    linked_symbols: vec!["OrgIsolation".to_string()],
                    linked_files: vec!["src/isolation.rs".to_string()],
                    workspace_id: Some(workspace_id.clone()),
                    branch: None,
                    scope_organization_id: None,
                    refresh_key: None,
                    source_query: Some("org isolation".to_string()),
                    created_at: 33,
                    last_accessed: 33,
                    access_count: 0,
                    is_stale: false,
                    stale_reason: None,
                    verification_status: MemoryVerificationStatus::Unverified,
                })
                .expect("store stale memory");

            let mut fields = store
                .get_structured_fields(&base_id)
                .expect("load base structured fields")
                .unwrap_or_else(MemoryStructuredFields::default);
            fields.confidence_reason =
                Some("Older observation retained for audit context".to_string());
            fields.freshness_policy = MemoryFreshnessPolicy::ManualReview;
            fields.freshness_policy_detail =
                Some("Re-review after org isolation contract edits".to_string());
            fields.provenance = vec![MemoryProvenance {
                source: "test".to_string(),
                reference: Some("search_memory".to_string()),
                captured_at: Some(40),
                note: Some("targeted daemon regression".to_string()),
            }];
            fields.evidence = vec![MemoryEvidence {
                kind: "file".to_string(),
                reference: Some("src/isolation.rs".to_string()),
                detail: Some("org isolation branch".to_string()),
                captured_at: Some(40),
                span: None,
                evidence_content_hash: None,
            }];
            store
                .update_structured_fields(&base_id, &fields)
                .expect("update base structured fields");

            store
                .mark_memory_superseded(&base_id, &superseding_id)
                .expect("mark superseded");
            store
                .mark_memory_contradicted(&base_id, &contradictor_id)
                .expect("mark contradicted");
            store
                .mark_stale_by_symbol("OrgIsolation", "contract changed")
                .expect("mark stale");

            (base_id, superseding_id, contradictor_id, stale_id)
        };

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "search_memory",
                "arguments": {
                    "query": "org isolation",
                    "limit": 10
                }
            }),
        )
        .await
        .expect("search_memory tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped search_memory response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");
        let memories = payload["memories"]
            .as_array()
            .expect("expected memories array");

        assert!(memories.iter().all(|memory| memory
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|id| !id.ends_with(&format!(":{base_id}"))
                && !id.ends_with(&format!(":{stale_id}")))));
        handler
            .tool_verify_explain_memory(&json!({
                "memory_id": base_id,
                "mode": "verify",
                "render_mode": "diagnostic"
            }))
            .await
            .expect("explicit inspection accepts contradicted memory");
        let store = memory_store.lock().await;
        let base_memory = store
            .get_by_id(&base_id)
            .expect("load contradicted memory")
            .expect("contradicted memory remains stored for inspection");
        let base = super::serialize_memory_value(&store, &base_memory, true)
            .expect("serialize explicitly inspected memory");
        assert_eq!(
            base.get("verification_status")
                .and_then(|value| value.as_str()),
            Some("contradicted")
        );
        assert_eq!(
            base.get("superseded_by_memory_id")
                .and_then(|value| value.as_str()),
            Some(superseding_id.as_str())
        );
        assert!(base
            .get("contradicted_by_memory_ids")
            .and_then(|value| value.as_array())
            .is_some_and(|ids| ids
                .iter()
                .any(|id| id.as_str() == Some(contradictor_id.as_str()))));
        assert_eq!(
            base.get("freshness_policy")
                .and_then(|value| value.as_str()),
            Some("manual_review")
        );
        assert_eq!(
            base.get("freshness_policy_detail")
                .and_then(|value| value.as_str()),
            Some("Re-review after org isolation contract edits")
        );
        assert_eq!(
            base.get("confidence_reason")
                .and_then(|value| value.as_str()),
            Some("Older observation retained for audit context")
        );
        assert!(base
            .get("provenance")
            .and_then(|value| value.as_array())
            .is_some_and(|items| !items.is_empty()));
        assert!(base
            .get("evidence")
            .and_then(|value| value.as_array())
            .is_some_and(|items| !items.is_empty()));
        assert_eq!(
            base.get("type").and_then(|value| value.as_str()),
            Some("observation")
        );
        assert_eq!(
            base.get("scope").and_then(|value| value.as_str()),
            Some("repo")
        );
        assert_eq!(
            base.get("is_stale").and_then(|value| value.as_bool()),
            Some(false)
        );

        let stale_memory = store
            .get_by_id(&stale_id)
            .expect("load stale memory")
            .expect("stale memory remains stored for inspection");
        let stale = super::serialize_memory_value(&store, &stale_memory, true)
            .expect("serialize explicitly inspected stale memory");
        assert_eq!(
            stale
                .get("verification_status")
                .and_then(|value| value.as_str()),
            Some("stale")
        );
        assert_eq!(
            stale.get("stale_reason").and_then(|value| value.as_str()),
            Some("contract changed")
        );
        drop(store);

        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_plan_edit_tool_path_returns_context_handle_and_origin() {
        let mut graph = CodeGraph::new();
        graph.add_node(
            SymbolId {
                file: "src/auth.ts".to_string(),
                name: "loginUser".to_string(),
                byte_offset: 41,
            },
            SymbolKind::Function,
            "loginUser".to_string(),
            "function loginUser(credentials) {}".to_string(),
            "function loginUser(credentials) {\n  return authenticate(credentials);\n}".to_string(),
            "src/auth.ts".to_string(),
            12,
            30,
            true,
            Language::TypeScript,
        );

        let workspace_root = unique_test_path("lattice-mcp-plan-edit");
        std::fs::create_dir_all(&workspace_root).expect("failed to create temp workspace");
        let context_cache_path = workspace_root.join("context_handles.json");

        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(graph, None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.clone()))),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.clone(),
            context_cache_path.clone(),
            "session-test-plan-edit".to_string(),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(false)),
            None,
            Vec::new(),
            Vec::new(),
        );

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "plan_edit",
                "arguments": {
                    "query": "fix loginUser timeout",
                    "mode": "compact",
                    "render": "json"
                }
            }),
        )
        .await
        .expect("plan_edit tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped plan_edit response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");
        let origin = payload
            .get("context_origin")
            .or_else(|| payload.get("o"))
            .and_then(|value| value.as_str());
        assert_eq!(origin, Some("plan_edit"));
        let delivery_mode = payload
            .get("delivery_mode")
            .or_else(|| payload.get("dm"))
            .and_then(|value| value.as_str());
        assert!(
            matches!(delivery_mode, Some("compact" | "tiny")),
            "expected compact/tiny delivery mode for plan_edit payload, got {delivery_mode:?} in {payload:?}"
        );
        assert!(
            payload
                .get("context_handle")
                .or_else(|| payload.get("h"))
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.is_empty()),
            "expected non-empty context_handle in plan_edit payload: {payload:?}"
        );
        if let Some(contract) = payload
            .get("agent_retrieval_contract")
            .or_else(|| payload.get("arc"))
        {
            assert_eq!(contract.as_object().map(|fields| fields.len()), Some(1));
            assert!(contract
                .get("next_action")
                .or_else(|| contract.get("na"))
                .and_then(Value::as_str)
                .is_some_and(|action| !action.is_empty() && action.len() <= 96));
        }
        // A compact request stays bounded. It used to be forced to `tiny`
        // whenever duplicated projections were shed (Eagle evaluation D1);
        // now it keeps `compact` when the de-duplicated answer fits. Either
        // way the reported budget must match the delivery mode.
        let budget = payload
            .get("budget")
            .or_else(|| payload.get("bg"))
            .and_then(|value| value.as_str());
        assert!(
            matches!(budget, Some("compact" | "tiny")),
            "expected a bounded budget, got {budget:?}"
        );
        assert_eq!(budget, delivery_mode, "budget and delivery mode must agree");
        assert!(payload
            .get("budget_max_tokens")
            .or_else(|| payload.get("bmt"))
            .and_then(|value| value.as_u64())
            .is_some());

        let _ = std::fs::remove_file(context_cache_path);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_context_capsule_tool_path_is_bounded_and_strips_source() {
        let mut graph = CodeGraph::new();
        graph.add_node(
            SymbolId {
                file: "src/auth.ts".to_string(),
                name: "loginUser".to_string(),
                byte_offset: 41,
            },
            SymbolKind::Function,
            "loginUser".to_string(),
            "function loginUser(credentials) {}".to_string(),
            "function loginUser(credentials) {\n  const secret = credentials.password;\n  return authenticate(secret);\n}".repeat(20),
            "src/auth.ts".to_string(),
            12,
            30,
            true,
            Language::TypeScript,
        );

        let workspace_root = unique_test_path("lattice-mcp-context-capsule");
        std::fs::create_dir_all(&workspace_root).expect("failed to create temp workspace");
        let context_cache_path = workspace_root.join("context_handles.json");
        let git_intelligence = GitIntelligenceSnapshotHandle::default();
        let mut stored_git_intelligence = git_presentation_snapshot();
        stored_git_intelligence.repository_id = workspace_root.to_string_lossy().to_string();
        git_intelligence
            .publish(stored_git_intelligence, true)
            .expect("publish Git-intelligence handoff");

        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(graph, None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.clone()))),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.clone(),
            context_cache_path.clone(),
            "session-test-context-capsule".to_string(),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(false)),
            None,
            Vec::new(),
            Vec::new(),
        )
        .with_git_intelligence_snapshot_handle(git_intelligence);

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "get_context_capsule",
                "arguments": {
                    "query": "how does loginUser authenticate credentials",
                    "render": "json",
                    "wire_format": "standard",
                    "budget": "full"
                }
            }),
        )
        .await
        .expect("get_context_capsule tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped get_context_capsule response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");
        assert_eq!(
            payload["context_origin"].as_str(),
            Some("get_context_capsule")
        );
        if let Some(contract) = payload.get("agent_retrieval_contract") {
            assert_eq!(contract.as_object().map(|fields| fields.len()), Some(1));
            assert!(contract["next_action"]
                .as_str()
                .is_some_and(|action| !action.is_empty() && action.len() <= 96));
        }
        let pivots_array = payload["pivots"]
            .as_array()
            .or_else(|| payload["ranked_pivots"].as_array());
        assert!(
            pivots_array
                .is_some_and(|items| items.len() <= 3
                    && items.iter().all(|item| item.get("source").is_none())),
            "expected bounded pivots without full source: {payload:?}"
        );
        assert!(
            payload["budget_max_tokens"]
                .as_u64()
                .is_some_and(|tokens| tokens <= FULL_WORKFLOW_TOKEN_CAP as u64),
            "expected workflow token cap metadata: {payload:?}"
        );
        assert!(
            payload
                .get("context_handle")
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.is_empty()),
            "expected context handle: {payload:?}"
        );
        assert_eq!(
            payload["structured_payload"]["git_intelligence"]["metadata"]["availability"],
            "available",
            "expected context presentation to consume the injected runtime snapshot: {payload:?}"
        );

        let _ = std::fs::remove_file(context_cache_path);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_prepare_change_reports_indexing_when_no_warm_graph_is_available() {
        let workspace_root = unique_test_path("lattice-mcp-prepare-change-indexing-empty-graph");
        std::fs::create_dir_all(&workspace_root).expect("failed to create temp workspace");
        let context_cache_path = workspace_root.join("context_handles.json");

        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(CodeGraph::new(), None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.clone()))),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.clone(),
            context_cache_path.clone(),
            "session-test-prepare-change-indexing".to_string(),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(true)),
            None,
            Vec::new(),
            Vec::new(),
        );

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "prepare_change",
                "arguments": {
                    "query": "fix product agent drift",
                    "render": "json"
                }
            }),
        )
        .await
        .expect("prepare_change tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped prepare_change response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");
        assert_eq!(payload["indexing"].as_bool(), Some(true));
        assert_eq!(payload["partial"].as_bool(), Some(true));
        assert_eq!(payload["partial_reason"], "index_unavailable");
        assert_eq!(payload["result_set_state"], "not_evaluated");
        assert_eq!(payload["freshness"]["served_snapshot"], false);
        assert_eq!(
            payload["primary_files"].as_array().map(Vec::len),
            Some(0),
            "indexing response should stay bounded and avoid misleading empty rankings"
        );
        assert!(
            payload["overview"]
                .as_str()
                .is_some_and(|overview| overview.contains("no eligible published graph")),
            "expected explicit indexing overview: {payload:?}"
        );
        assert!(
            !text.contains("use rg"),
            "B3 must not advertise rg fallback: {text}"
        );

        let _ = std::fs::remove_file(context_cache_path);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_prepare_change_uses_published_snapshot_while_indexing() {
        let workspace_root = unique_test_path("lattice-mcp-prepare-change-live-indexer-graph");
        std::fs::create_dir_all(&workspace_root).expect("failed to create temp workspace");
        let context_cache_path = workspace_root.join("context_handles.json");

        let mut indexer = Indexer::new(workspace_root.clone());
        indexer
            .index_file_content(
                "backend/core/agent_version_drift.py",
                r#"
def detect_agent_version_drift(agent, rollout):
    return agent.version != rollout.target_version
"#,
            )
            .expect("index test file");
        let published_graph = indexer.graph().clone();

        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(published_graph, None))),
            Arc::new(Mutex::new(indexer)),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.clone(),
            context_cache_path.clone(),
            "session-test-prepare-change-live-indexer".to_string(),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(true)),
            None,
            Vec::new(),
            Vec::new(),
        );

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "prepare_change",
                "arguments": {
                    "query": "fix agent version drift",
                    "render": "json"
                }
            }),
        )
        .await
        .expect("prepare_change tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped prepare_change response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");
        assert_eq!(payload["indexing"].as_bool(), Some(true));
        assert_eq!(payload["freshness"]["state"], "refreshing");
        assert_eq!(payload["freshness"]["served_snapshot"], true);
        assert_eq!(
            payload["freshness_banner"],
            "Index refresh is in progress; results use the last published snapshot and may be stale."
        );
        let primary_files = payload["primary_files"]
            .as_array()
            .or_else(|| payload["structured_payload"]["primary_files"].as_array());
        assert!(
            primary_files.is_some_and(|files| files
                .iter()
                .any(|file| file["file"].as_str() == Some("backend/core/agent_version_drift.py"))),
            "expected promoted live graph to produce a working set: {payload:?}"
        );
        let context_handle = payload
            .get("context_handle")
            .or_else(|| payload.get("h"))
            .and_then(|value| value.as_str());
        assert!(
            context_handle.is_some_and(|handle| !handle.is_empty()),
            "expected context handle from promoted live graph response: {payload:?}"
        );

        let _ = std::fs::remove_file(context_cache_path);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_trace_scenario_tool_path_returns_context_handle_and_origin() {
        let mut graph = CodeGraph::new();
        graph.add_node(
            SymbolId {
                file: "src/auth.ts".to_string(),
                name: "loginUser".to_string(),
                byte_offset: 41,
            },
            SymbolKind::Function,
            "loginUser".to_string(),
            "function loginUser(credentials) {}".to_string(),
            "function loginUser(credentials) {\n  return authenticate(credentials);\n}".to_string(),
            "src/auth.ts".to_string(),
            12,
            30,
            true,
            Language::TypeScript,
        );

        let workspace_root = unique_test_path("lattice-mcp-trace-scenario");
        std::fs::create_dir_all(&workspace_root).expect("failed to create temp workspace");
        let context_cache_path = workspace_root.join("context_handles.json");

        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(graph, None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.clone()))),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.clone(),
            context_cache_path.clone(),
            "session-test-trace-scenario".to_string(),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(false)),
            None,
            Vec::new(),
            Vec::new(),
        );

        let response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "trace_scenario",
                "arguments": {
                    "scenario": "why does loginUser fail after refresh",
                    "mode": "compact",
                    "render": "json"
                }
            }),
        )
        .await
        .expect("trace_scenario tools/call should succeed");

        let text = response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped trace_scenario response text");
        let payload = parse_wrapped_tool_payload(text).expect("expected parseable wrapped payload");
        let origin = payload
            .get("context_origin")
            .or_else(|| payload.get("o"))
            .and_then(|value| value.as_str());
        assert_eq!(origin, Some("trace_scenario"));
        let delivery_mode = payload
            .get("delivery_mode")
            .or_else(|| payload.get("dm"))
            .and_then(|value| value.as_str());
        assert!(
            matches!(delivery_mode, Some("compact" | "tiny")),
            "expected compact/tiny delivery mode for trace_scenario payload, got {delivery_mode:?} in {payload:?}"
        );
        assert!(
            payload
                .get("context_handle")
                .or_else(|| payload.get("h"))
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.is_empty()),
            "expected non-empty context_handle in trace_scenario payload: {payload:?}"
        );

        let _ = std::fs::remove_file(context_cache_path);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    #[tokio::test]
    async fn test_expand_context_tool_path_supports_stable_and_legacy_focus() {
        let mut graph = CodeGraph::new();
        let cert_symbol_id = SymbolId {
            file: "routers/certificates.py".to_string(),
            name: "_verify_org_access".to_string(),
            byte_offset: 66,
        };
        graph.add_node(
            cert_symbol_id.clone(),
            SymbolKind::Function,
            "_verify_org_access".to_string(),
            "def _verify_org_access(org_id):".to_string(),
            "def _verify_org_access(org_id):\n    raise HTTPException(status_code=403)".to_string(),
            "routers/certificates.py".to_string(),
            66,
            72,
            false,
            Language::Python,
        );
        graph.add_node(
            SymbolId {
                file: "routers/compliance_mgmt/_shared.py".to_string(),
                name: "_verify_org_access".to_string(),
                byte_offset: 14,
            },
            SymbolKind::Function,
            "_verify_org_access".to_string(),
            "def _verify_org_access(perms, org_id):".to_string(),
            "def _verify_org_access(perms, org_id):\n    return perms.validate(org_id)".to_string(),
            "routers/compliance_mgmt/_shared.py".to_string(),
            14,
            19,
            false,
            Language::Python,
        );

        let workspace_root = unique_test_path("lattice-mcp-expand-context");
        std::fs::create_dir_all(&workspace_root).expect("failed to create temp workspace");
        let context_cache_path = workspace_root.join("context_handles.json");

        let handler = McpHandler::new(
            Arc::new(Mutex::new(QueryEngine::new(graph, None))),
            Arc::new(Mutex::new(Indexer::new(workspace_root.clone()))),
            Arc::new(Mutex::new(
                MemoryStore::open_in_memory().expect("memory store"),
            )),
            Arc::new(Mutex::new(
                GraphStore::open_in_memory().expect("graph store"),
            )),
            Arc::new(OnceLock::new()),
            None,
            workspace_root.clone(),
            context_cache_path.clone(),
            "session-test-expand-stable".to_string(),
            None,
            vec![workspace_root.clone()],
            Arc::new(AtomicBool::new(false)),
            None,
            Vec::new(),
            Vec::new(),
        );

        let stable_focus = cert_symbol_id.stable_handle();
        let seed = ExpandContextSeed {
            query: Some("Fix certificate access checks".to_string()),
            files: vec![
                "file_id:routers/certificates.py".to_string(),
                "routers/certificates.py".to_string(),
                "file_id:routers/compliance_mgmt/_shared.py".to_string(),
                "routers/compliance_mgmt/_shared.py".to_string(),
            ],
            symbols: vec![stable_focus.clone(), "_verify_org_access".to_string()],
            tests: Vec::new(),
            memories: Vec::new(),
        };

        let handle = handler.store_context_handle("prepare_change", seed).await;

        let stable_response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "expand_context",
                "arguments": {
                    "handle": handle.legacy_handle,
                    "focus": stable_focus
                }
            }),
        )
        .await
        .expect("stable focus expand_context call should succeed");
        let stable_text = stable_response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped stable response text");
        let stable_payload =
            parse_wrapped_tool_payload(stable_text).expect("expected parseable wrapped payload");
        assert_eq!(
            stable_payload["context_origin"].as_str(),
            Some("prepare_change")
        );
        assert_eq!(stable_payload["focus_type"].as_str(), Some("symbol"));
        let stable_first = stable_payload["symbols"]
            .as_array()
            .and_then(|items| items.first())
            .expect("expected expanded symbol context for stable focus");
        assert_eq!(stable_first["symbol"].as_str(), Some("_verify_org_access"));
        assert_eq!(
            stable_first["file"].as_str(),
            Some("routers/certificates.py")
        );

        let legacy_response = RequestHandler::handle(
            &handler,
            "lattice/tool_call",
            json!({
                "name": "expand_context",
                "arguments": {
                    "handle": stable_payload["context_handle"].as_str().expect("context handle"),
                    "focus": "symbol:_verify_org_access"
                }
            }),
        )
        .await
        .expect("legacy focus expand_context call should succeed");
        let legacy_text = legacy_response["content"][0]["text"]
            .as_str()
            .expect("expected wrapped legacy response text");
        let legacy_payload =
            parse_wrapped_tool_payload(legacy_text).expect("expected parseable wrapped payload");
        assert_eq!(
            legacy_payload["context_origin"].as_str(),
            Some("prepare_change")
        );
        assert_eq!(legacy_payload["focus_type"].as_str(), Some("symbol"));
        let legacy_first = legacy_payload["symbols"]
            .as_array()
            .and_then(|items| items.first())
            .expect("expected expanded symbol context for legacy focus");
        assert_eq!(legacy_first["symbol"].as_str(), Some("_verify_org_access"));
        let legacy_file = legacy_first["file"]
            .as_str()
            .expect("legacy symbol should include file");
        assert!(
            legacy_file == "routers/certificates.py"
                || legacy_file == "routers/compliance_mgmt/_shared.py",
            "legacy focus should resolve to one of duplicate symbol files, got {legacy_file}"
        );

        let _ = std::fs::remove_file(context_cache_path);
        let _ = std::fs::remove_dir_all(workspace_root);
    }

    fn git_presentation_snapshot() -> StoredGitIntelligenceSnapshot {
        let commit = |id: &str, paths: &[(&str, &[&str])]| CommitSample {
            id: id.to_string(),
            author: Some("fixture@example.invalid".to_string()),
            subject: "change fixture".to_string(),
            changes: paths
                .iter()
                .map(|(path, symbols)| PathChange {
                    path: (*path).to_string(),
                    symbols: symbols.iter().map(|symbol| (*symbol).to_string()).collect(),
                    ..PathChange::default()
                })
                .collect(),
        };
        let snapshot = GitHistoryMiner::new(4).mine(vec![
            commit(
                "head",
                &[("src/hot.rs", &["hot::run"]), ("src/partner.rs", &[])],
            ),
            commit(
                "two",
                &[("src/hot.rs", &["hot::run"]), ("src/partner.rs", &[])],
            ),
            commit(
                "three",
                &[("src/hot.rs", &["hot::run"]), ("src/partner.rs", &[])],
            ),
            commit("four", &[("src/cold.rs", &["cold::run"])]),
        ]);
        StoredGitIntelligenceSnapshot {
            repository_id: "fixture-repository".to_string(),
            generation: 7,
            head_commit_id: Some("head".to_string()),
            refreshed_at: 1,
            snapshot,
        }
    }

    fn git_presentation_bundle() -> super::WorkflowBundle {
        use super::workflow_v2::{
            Pivot, RenderChoice, StableIdentity, WorkflowBundle, WorkflowRecord,
        };
        let pivot = |label: &str, file: &str, symbol: &str| Pivot {
            identity: StableIdentity::LegacyHandle(format!("symbol:{symbol}")),
            kind: "symbol".to_string(),
            label: label.to_string(),
            file: Some(file.to_string()),
            symbol: Some(symbol.to_string()),
            line: Some(1),
            score: 1.0,
            inclusion_reason: "primary graph rank".to_string(),
            relevance_summary: None,
            relevance_breakdown: None,
            relevance_detail_handle: None,
            relevance_detail_focus: None,
        };
        WorkflowBundle {
            overview: "fixture".to_string(),
            ranked_pivots: vec![
                pivot("cold", "src/cold.rs", "cold::run"),
                pivot("hot", "src/hot.rs", "hot::run"),
            ],
            relevant_context: Vec::new(),
            memory_highlights: Vec::new(),
            memory_empty_rationale: None,
            event_episodes: Vec::new(),
            suggested_next_expansion: None,
            stable_handles: Vec::new(),
            risks: Vec::new(),
            render_choice: RenderChoice {
                mode: "compact".to_string(),
                reason: "fixture".to_string(),
            },
            verification_commands: Vec::new(),
            workflow_record: WorkflowRecord {
                tool: "fixture".to_string(),
                input: "fixture".to_string(),
                resolved_anchors: Vec::new(),
                selected_candidates: Vec::new(),
                excluded_high_scoring_candidates: Vec::new(),
                working_memory_summary: String::new(),
            },
            structured_payload: json!({}),
        }
    }

    /// A graph in which `src/hot.rs` is central and cyclic and `src/cold.rs` is
    /// a leaf, so `defect_risk` separates the two pivots of
    /// `git_presentation_bundle` on graph evidence alone.
    fn health_presentation_index() -> lattice_core::health::scoring::HealthFactIndex {
        use lattice_core::graph::model::EdgeKind;
        use lattice_core::symbols::{Language, SymbolId, SymbolKind};

        let id = |file: &str, name: &str| SymbolId {
            file: file.to_string(),
            name: name.to_string(),
            byte_offset: 0,
        };
        let mut graph = CodeGraph::new();
        let hot = id("src/hot.rs", "hot::run");
        let cold = id("src/cold.rs", "cold::run");
        let partner = id("src/partner.rs", "partner::run");
        let caller = id("src/caller.rs", "caller::run");
        for symbol in [&hot, &cold, &partner, &caller] {
            graph.add_node(
                symbol.clone(),
                SymbolKind::Function,
                symbol.name.clone(),
                format!("fn {}()", symbol.name),
                "",
                symbol.file.clone(),
                1,
                5,
                true,
                Language::Rust,
            );
        }
        // Everything depends on `hot`, and `hot` sits in a cycle with
        // `partner`; `cold` depends on nothing and nothing depends on it.
        graph.add_edge(&partner, &hot, EdgeKind::Calls);
        graph.add_edge(&hot, &partner, EdgeKind::Calls);
        graph.add_edge(&caller, &hot, EdgeKind::Calls);
        graph.add_edge(&cold, &hot, EdgeKind::Calls);
        super::health_fact_index(&graph, None, None, true)
    }

    /// A graph holding exactly one file, used to prove which source the read
    /// path drew a family from.
    fn single_file_graph(path: &str) -> CodeGraph {
        use lattice_core::symbols::{Language, SymbolId, SymbolKind};

        let mut graph = CodeGraph::new();
        let symbol = SymbolId {
            file: path.to_string(),
            name: "only::run".to_string(),
            byte_offset: 0,
        };
        graph.add_node(
            symbol.clone(),
            SymbolKind::Function,
            symbol.name.clone(),
            format!("fn {}()", symbol.name),
            "",
            symbol.file.clone(),
            1,
            5,
            true,
            Language::Rust,
        );
        graph
    }

    /// Once a generation is published, the read path must serve it rather than
    /// deriving the family from the live graph.
    ///
    /// Proved structurally rather than by instrumentation: the published
    /// snapshot describes a file the graph does not contain, and the graph
    /// contains a file the snapshot does not. A live recomputation can only
    /// ever report the graph's file, so observing the published file — and only
    /// the published file — is proof the whole-graph pass did not run.
    #[test]
    fn published_graph_facts_are_preferred_over_live_recomputation() {
        use lattice_core::health::dead_symbol_facts::{
            DeadSymbolExclusionInputs, DeadSymbolFactProducer,
        };
        use lattice_core::health::test_proximity_facts::TestProximityFactProducer;

        let graph = single_file_graph("src/from_graph.rs");
        let stored = single_file_graph("src/from_store.rs");

        // Every family that has a live fallback is published, so any appearance
        // of the live graph's file would have to come from a fallback that
        // should not have run.
        let published = PublishedHealthFacts {
            graph: Some(Arc::new(
                GraphFactProducer::default().produce(&stored, true),
            )),
            test_proximity: Some(Arc::new(
                TestProximityFactProducer::default().produce(&stored, true),
            )),
            dead_symbols: Some(Arc::new(DeadSymbolFactProducer::default().produce(
                &stored,
                &DeadSymbolExclusionInputs::default(),
                true,
            ))),
            ..Default::default()
        };

        let index = super::health_fact_index(&graph, None, Some(&published), true);
        let paths: Vec<&str> = index.paths().collect();

        assert!(
            paths.contains(&"src/from_store.rs"),
            "the published generation must reach the index, got {paths:?}"
        );
        assert!(
            !paths.contains(&"src/from_graph.rs"),
            "published generations must suppress every whole-graph pass, got {paths:?}"
        );
    }

    /// Complexity facts have no live fallback at all, so a published
    /// generation is the only way they ever become available to a request.
    #[test]
    fn published_complexity_facts_become_available_to_a_request() {
        use lattice_core::health::complexity_facts::compute_file_complexity_facts;
        use lattice_core::health::scoring::{FactAvailability, FactKind};

        let graph = single_file_graph("src/only.rs");

        let cold = super::health_fact_index(&graph, None, None, true);
        assert!(
            cold.facts("src/only.rs")
                .and_then(|facts| facts.get(FactKind::MaxCyclomaticComplexity))
                .is_none(),
            "without a published generation complexity must stay absent, never zero"
        );

        let mut complexity = BTreeMap::new();
        complexity.insert(
            "src/only.rs".to_string(),
            compute_file_complexity_facts(
                "src/only.rs",
                "fn only_run(flag: bool) -> u8 { if flag { 1 } else { 2 } }\n",
            ),
        );
        let published = PublishedHealthFacts {
            complexity: Some(Arc::new(complexity)),
            ..Default::default()
        };

        let warm = super::health_fact_index(&graph, None, Some(&published), true);
        let fact = warm
            .facts("src/only.rs")
            .and_then(|facts| facts.get(FactKind::MaxCyclomaticComplexity))
            .expect("published complexity must reach the index");
        assert_ne!(
            fact.availability,
            FactAvailability::Unavailable,
            "a published complexity fact must not report as unavailable"
        );
    }

    /// A cold start, and a partially-published one, must still answer.
    ///
    /// The fallback is per family: publishing only complexity must leave the
    /// three graph-derived families deriving from the live graph, so the index
    /// still covers the graph's files rather than losing them.
    #[test]
    fn cold_start_falls_back_to_live_recomputation_per_family() {
        use lattice_core::health::scoring::FactAvailability;

        let graph = single_file_graph("src/only.rs");

        let cold = super::health_fact_index(&graph, None, None, true);
        assert!(
            cold.paths().any(|path| path == "src/only.rs"),
            "with no published generation the live graph must still be scored"
        );
        assert_ne!(
            cold.availability(),
            FactAvailability::Unavailable,
            "a cold start must degrade honestly, not vanish"
        );

        // An empty handoff is treated as no handoff at all, so a repository
        // whose runtime has not published yet cannot lose its graph families.
        let handle = HealthFactsSnapshotHandle::default();
        handle
            .publish("repo", PublishedHealthFacts::default())
            .expect("publish empty");
        assert!(
            handle.read("repo").expect("read").is_none(),
            "a handoff holding no family at all must read as absent"
        );

        let partial = PublishedHealthFacts {
            complexity: Some(Arc::new(BTreeMap::new())),
            ..Default::default()
        };
        let mixed = super::health_fact_index(&graph, None, Some(&partial), true);
        assert!(
            mixed.paths().any(|path| path == "src/only.rs"),
            "an unpublished family must still fall back to the live graph"
        );
    }

    /// The handoff is per repository, exactly as the Git-intelligence one is.
    #[test]
    fn health_facts_handoff_is_repository_scoped() {
        let handle = HealthFactsSnapshotHandle::default();
        let published = PublishedHealthFacts {
            graph: Some(Arc::new(
                GraphFactProducer::default().produce(&single_file_graph("src/a.rs"), true),
            )),
            ..Default::default()
        };
        handle.publish("repo-a", published).expect("publish");

        assert!(handle.read("repo-a").expect("read a").is_some());
        assert!(
            handle.read("repo-b").expect("read b").is_none(),
            "one repository must not observe another's generation"
        );
    }

    #[test]
    fn git_intelligence_handoff_is_repository_scoped_and_explicitly_stale() {
        let handle = GitIntelligenceSnapshotHandle::default();
        let stored = git_presentation_snapshot();
        handle
            .publish(stored.clone(), true)
            .expect("publish handoff");

        let published = handle
            .read("fixture-repository")
            .expect("read handoff")
            .expect("published snapshot");
        assert_eq!(published.generation, 7);
        assert!(published.is_fresh);
        assert!(handle
            .read("other-repository")
            .expect("other read")
            .is_none());

        handle
            .mark_stale("fixture-repository")
            .expect("mark handoff stale");
        assert!(
            !handle
                .read("fixture-repository")
                .expect("read stale handoff")
                .expect("stale snapshot")
                .is_fresh
        );
    }

    #[test]
    fn context_presentation_uses_core_secondary_evidence_without_changing_primary_order() {
        let stored = git_presentation_snapshot();
        let published = super::McpGitIntelligenceSnapshot {
            generation: stored.generation,
            snapshot: Arc::new(stored.snapshot),
            is_fresh: true,
        };
        let mut bundle = git_presentation_bundle();

        super::enrich_context_bundle_with_git_intelligence(&mut bundle, Some(&published), None);

        assert_eq!(bundle.ranked_pivots[0].label, "cold");
        assert_eq!(bundle.ranked_pivots[1].label, "hot");
        let git = &bundle.structured_payload["git_intelligence"];
        assert_eq!(git["metadata"]["availability"], "available");
        assert_eq!(git["generation"], 7);
        assert_eq!(
            git["secondary_ranking_evidence"]
                .as_array()
                .expect("ranking evidence")
                .len(),
            2
        );
        let rendered = serde_json::to_value(&bundle).expect("serialize context bundle");
        let summary = super::build_tool_result_summary(&rendered).expect("context summary");
        assert!(summary.contains("Git history: available across 4 commit(s)"));
    }

    #[test]
    fn impact_presentation_orders_only_within_primary_tier_and_surfaces_cochange_advisory() {
        let stored = git_presentation_snapshot();
        let published = super::McpGitIntelligenceSnapshot {
            generation: stored.generation,
            snapshot: Arc::new(stored.snapshot),
            is_fresh: true,
        };
        let health = health_presentation_index();
        let mut bundle = git_presentation_bundle();

        super::enrich_impact_bundle_with_git_intelligence(
            &mut bundle,
            Some(&published),
            Some(&health),
            ["src/hot.rs"],
        );

        // Both pivots share a graph score, so the tier is ordered by the
        // `defect_risk` bundle. `cold` sorts first by stable key, so this can
        // only pass because health evidence moved it.
        assert_eq!(bundle.ranked_pivots[0].label, "hot");
        assert_eq!(bundle.ranked_pivots[1].label, "cold");
        let advisory = &bundle.structured_payload["git_intelligence"]["impact_advisory"];
        assert_eq!(advisory["metadata"]["availability"], "available");
        assert_eq!(
            advisory["missing_cochange_partners"][0]["partner_path"],
            "src/partner.rs"
        );
    }

    #[test]
    fn impact_health_section_ranks_the_changed_files_with_readable_evidence() {
        let health = health_presentation_index();
        let mut bundle = git_presentation_bundle();

        super::enrich_impact_bundle_with_git_intelligence(
            &mut bundle,
            None,
            Some(&health),
            ["src/cold.rs", "src/hot.rs"],
        );

        let section = &bundle.structured_payload["health"];
        assert_eq!(section["considered"], 2);
        let files = section["files"].as_array().expect("health files");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "src/hot.rs");

        let risk = &files[0]["defect_risk"];
        assert_eq!(risk["axis"], "defect_risk");
        let facts = risk["facts"].as_array().expect("cited facts");
        assert!(!facts.is_empty(), "a score must ship its evidence");
        assert!(facts.len() <= 3);
        // Every ranked entry is explainable from its printed facts alone.
        let summary = risk["summary"].as_str().expect("summary");
        assert!(summary.starts_with("defect risk "));
        for fact in facts {
            let description = fact["description"].as_str().expect("fact description");
            assert!(
                summary.contains(description),
                "{summary} missing {description}"
            );
        }
        // Graph-only facts here, so the score names the families it lacked.
        assert_eq!(risk["exact"], false);
        assert!(risk["inputs_missing"]
            .as_array()
            .expect("missing inputs")
            .iter()
            .any(|kind| kind == "bug_fix_commits"));
    }

    #[test]
    fn impact_health_section_reports_untested_changed_files() {
        let health = health_presentation_index();
        let mut bundle = git_presentation_bundle();

        super::enrich_impact_bundle_with_git_intelligence(
            &mut bundle,
            None,
            Some(&health),
            ["src/hot.rs"],
        );

        // The fixture graph contains no test files, so the changed production
        // file is measured as having no edge-linked test.
        let untested = bundle.structured_payload["health"]["untested_changes"]
            .as_array()
            .expect("untested entries");
        assert_eq!(untested.len(), 1);
        assert_eq!(untested[0]["path"], "src/hot.rs");
        assert_eq!(untested[0]["linked_test_count"], 0);
    }

    /// The whole `impact` path on a real unified diff: parse the diff against a
    /// graph, build the workflow bundle, enrich it, and render the markdown an
    /// agent actually reads.
    ///
    /// Spec H4 acceptance: "`impact` on a diff in this repo shows risk-ordered
    /// files with readable evidence", and success criterion 2 — "every ranked
    /// entry is explainable from its printed facts alone".
    #[test]
    fn impact_on_a_unified_diff_ranks_by_risk_and_prints_the_evidence_end_to_end() {
        use lattice_core::graph::model::EdgeKind;
        use lattice_core::intelligence::{impact_from_diff, BundleMode};
        use lattice_core::symbols::{Language, SymbolId, SymbolKind};

        // A graph in the shape this repository has: a central orchestrator many
        // files call and which sits in a cycle, and an isolated helper.
        let id = |file: &str, name: &str| SymbolId {
            file: file.to_string(),
            name: name.to_string(),
            byte_offset: 0,
        };
        let mut graph = CodeGraph::new();
        let orchestrator = id("daemon/src/orchestrator.rs", "run");
        let partner = id("daemon/src/partner.rs", "partner");
        let helper = id("daemon/src/helper.rs", "helper");
        let caller_one = id("daemon/src/one.rs", "one");
        let caller_two = id("daemon/src/two.rs", "two");
        for symbol in [&orchestrator, &partner, &helper, &caller_one, &caller_two] {
            graph.add_node(
                symbol.clone(),
                SymbolKind::Function,
                symbol.name.clone(),
                format!("fn {}()", symbol.name),
                "",
                symbol.file.clone(),
                1,
                40,
                true,
                Language::Rust,
            );
        }
        graph.add_edge(&caller_one, &orchestrator, EdgeKind::Calls);
        graph.add_edge(&caller_two, &orchestrator, EdgeKind::Calls);
        graph.add_edge(&partner, &orchestrator, EdgeKind::Calls);
        graph.add_edge(&orchestrator, &partner, EdgeKind::Calls);

        // A real unified diff touching both changed files.
        let diff = "\
diff --git a/daemon/src/helper.rs b/daemon/src/helper.rs
--- a/daemon/src/helper.rs
+++ b/daemon/src/helper.rs
@@ -1,4 +1,5 @@
 fn helper() {
-    old();
+    new();
+    extra();
 }
diff --git a/daemon/src/orchestrator.rs b/daemon/src/orchestrator.rs
--- a/daemon/src/orchestrator.rs
+++ b/daemon/src/orchestrator.rs
@@ -1,4 +1,5 @@
 fn run() {
-    step();
+    step_one();
+    step_two();
 }
";

        let health = super::health_fact_index(&graph, None, None, true);
        let report = impact_from_diff(
            &graph,
            diff,
            &[],
            &[],
            &[],
            BundleMode::Full,
            2,
            Some(&health),
        );
        assert_eq!(report.changed_files.len(), 2, "{:?}", report.changed_files);

        let request = super::workflow_v2::WorkflowRequest {
            input: diff.to_string(),
            entry_files: Vec::new(),
            entry_symbols: Vec::new(),
            render_mode: "full".to_string(),
        };
        let mut bundle = super::workflow_v2::impact_from_diff::build_bundle(
            &graph,
            "fixture-workspace",
            &request,
            &report,
            super::WorkflowRenderChoice::Full,
        );
        let changed: Vec<&str> = report
            .changed_files
            .iter()
            .map(|changed| changed.file.as_str())
            .collect();
        super::enrich_impact_bundle_with_git_intelligence(
            &mut bundle,
            None,
            Some(&health),
            changed,
        );

        // The riskier changed file leads the health section on graph evidence,
        // even though `helper.rs` sorts first alphabetically.
        let files = bundle.structured_payload["health"]["files"]
            .as_array()
            .expect("health files");
        assert_eq!(files[0]["path"], "daemon/src/orchestrator.rs");
        assert!(
            files[0]["defect_risk"]["score_per_mille"]
                .as_u64()
                .expect("score")
                > files
                    .iter()
                    .find(|file| file["path"] == "daemon/src/helper.rs")
                    .expect("helper is scored")["defect_risk"]["score_per_mille"]
                    .as_u64()
                    .expect("score")
        );

        // What an agent reads: every ranked entry explainable from its own text.
        let rendered = serde_json::to_value(&bundle).expect("serialize bundle");
        let wrapped =
            super::wrap_workflow_tool_result(rendered, super::WorkflowRenderMode::Markdown);
        let text = wrapped["content"][0]["text"]
            .as_str()
            .expect("markdown render");

        assert!(
            text.contains("- Health: `daemon/src/orchestrator.rs` — defect risk "),
            "{text}"
        );
        assert!(text.contains("fan-in 3"), "{text}");
        assert!(text.contains("2-file dependency cycle"), "{text}");
        assert!(
            text.contains("- Untested change: no edge-linked tests for"),
            "{text}"
        );
        // The orchestrator's line names its band before its evidence.
        let health_line = text
            .lines()
            .find(|line| line.contains("`daemon/src/orchestrator.rs`"))
            .expect("orchestrator health line");
        let band_position = health_line.find("defect risk ").expect("band");
        let fact_position = health_line.find("fan-in 3").expect("fact");
        assert!(band_position < fact_position, "{health_line}");
    }

    /// A structured payload carrying a `health` section, as `impact` builds it.
    fn health_rendered_payload() -> Value {
        let health = health_presentation_index();
        let mut bundle = git_presentation_bundle();
        super::enrich_impact_bundle_with_git_intelligence(
            &mut bundle,
            None,
            Some(&health),
            ["src/cold.rs", "src/hot.rs"],
        );
        bundle.structured_payload
    }

    #[test]
    fn markdown_render_states_the_health_band_and_its_evidence_once_per_file() {
        let payload = health_rendered_payload();
        let summary = super::build_tool_result_summary(&payload).expect("impact summary");

        assert!(
            summary.contains("- Health: `src/hot.rs` — defect risk "),
            "{summary}"
        );
        // A band and a per-mille score, never a bare number on its own.
        assert!(summary.contains("/1000)"), "{summary}");
        // The evidence a reader needs travels with the band.
        assert!(
            summary.contains("fan-in") || summary.contains("fan-out"),
            "{summary}"
        );
        assert!(
            summary.contains(
                "- Untested change: no edge-linked tests for `src/cold.rs`, `src/hot.rs`."
            ),
            "{summary}"
        );
        assert_eq!(
            summary.matches("- Health: `src/hot.rs`").count(),
            1,
            "each file is summarised once: {summary}"
        );
    }

    #[test]
    fn markdown_render_states_absence_rather_than_going_silent() {
        let mut bundle = git_presentation_bundle();
        super::enrich_impact_bundle_with_git_intelligence(&mut bundle, None, None, ["src/hot.rs"]);
        let summary =
            super::build_tool_result_summary(&bundle.structured_payload).expect("impact summary");

        assert!(
            summary.contains("- Health: no health facts have been produced for this workspace."),
            "an agent must be able to tell 'nothing measured' from 'no risk': {summary}"
        );
        assert!(!summary.contains("- Untested change:"), "{summary}");
    }

    #[test]
    fn markdown_render_of_a_payload_without_a_health_section_stays_unchanged() {
        let summary = super::build_tool_result_summary(&json!({ "overview": "plain" }))
            .expect("plain summary");
        assert!(!summary.contains("- Health:"), "{summary}");
        assert!(!summary.contains("- Untested change:"), "{summary}");
    }

    #[test]
    fn the_health_section_renders_identically_under_the_dense_wire_format() {
        let payload = health_rendered_payload();
        let standard = super::build_tool_result_summary(&payload).expect("standard summary");
        let dense = super::densify_workflow_value(payload);
        let densified = super::build_tool_result_summary(&dense).expect("dense summary");

        let health_lines = |summary: &str| {
            summary
                .lines()
                .filter(|line| line.starts_with("- Health:") || line.starts_with("- Untested"))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(health_lines(&standard), health_lines(&densified));
        assert!(!health_lines(&densified).is_empty());
    }

    #[test]
    fn json_render_carries_the_health_section_verbatim_and_prints_no_summary() {
        let payload = health_rendered_payload();
        let wrapped =
            super::wrap_workflow_tool_result(payload.clone(), super::WorkflowRenderMode::Json);
        let text = wrapped["content"][0]["text"].as_str().expect("JSON text");
        let parsed: Value = serde_json::from_str(text).expect("valid JSON payload");

        assert_eq!(parsed["health"], payload["health"]);
        assert_eq!(parsed["health"]["files"][0]["path"], "src/hot.rs");
        assert!(!parsed["health"]["files"][0]["defect_risk"]["facts"]
            .as_array()
            .expect("facts")
            .is_empty());
        assert!(!text.contains("### Summary"));
        assert!(!text.contains("lattice-metrics"));
    }

    #[test]
    fn markdown_render_of_the_health_section_carries_no_structured_payload_or_telemetry() {
        let wrapped = super::wrap_workflow_tool_result(
            health_rendered_payload(),
            super::WorkflowRenderMode::Markdown,
        );
        let text = wrapped["content"][0]["text"]
            .as_str()
            .expect("Markdown text");

        assert!(text.contains("### Summary"));
        assert!(text.contains("- Health: `src/hot.rs`"));
        assert!(!text.contains("### Structured Payload"));
        assert!(!text.contains("```json"));
        assert!(!text.contains("lattice-metrics"));
    }

    #[test]
    fn context_health_section_covers_the_ranked_subsystem_and_nothing_else() {
        let health = health_presentation_index();
        let mut bundle = git_presentation_bundle();

        super::enrich_context_bundle_with_git_intelligence(&mut bundle, None, Some(&health));

        // The bundle ranks `src/cold.rs` and `src/hot.rs`; `src/partner.rs` and
        // `src/caller.rs` are in the index but not in this response, so they
        // must not appear.
        let section = &bundle.structured_payload["health"];
        assert_eq!(section["considered"], 2);
        let paths: Vec<&str> = section["files"]
            .as_array()
            .expect("health files")
            .iter()
            .map(|file| file["path"].as_str().expect("path"))
            .collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"src/hot.rs"));
        assert!(paths.contains(&"src/cold.rs"));
        assert!(!paths.contains(&"src/partner.rs"), "{paths:?}");
        assert!(!paths.contains(&"src/caller.rs"), "{paths:?}");
    }

    #[test]
    fn context_health_section_does_not_reorder_retrieval_ranking() {
        let health = health_presentation_index();
        let mut bundle = git_presentation_bundle();
        let before: Vec<String> = bundle
            .ranked_pivots
            .iter()
            .map(|pivot| pivot.label.clone())
            .collect();

        super::enrich_context_bundle_with_git_intelligence(&mut bundle, None, Some(&health));

        let after: Vec<String> = bundle
            .ranked_pivots
            .iter()
            .map(|pivot| pivot.label.clone())
            .collect();
        assert_eq!(
            before, after,
            "the git contract's tie-break-only rule still governs retrieval ranking"
        );
    }

    #[test]
    fn the_health_section_is_bounded_by_the_workflow_budget() {
        let health = health_presentation_index();
        let section = super::change_set_health_presentation(
            Some(&health),
            [
                "src/hot.rs",
                "src/cold.rs",
                "src/partner.rs",
                "src/caller.rs",
            ],
        );
        let mut value = json!({ "health": section });
        let full = value["health"]["files"].as_array().expect("files").len();
        assert!(full >= 4, "the fixture must exercise the cap: {full}");

        let object = value.as_object_mut().expect("payload object");
        super::prune_health_section(object, super::COMPACT_HEALTH_SECTION_FILES);
        assert_eq!(
            value["health"]["files"].as_array().expect("files").len(),
            super::COMPACT_HEALTH_SECTION_FILES
        );
        // What was dropped is counted, so a trimmed section cannot read as a
        // clean one.
        assert_eq!(
            value["health"]["truncated"]
                .as_u64()
                .expect("truncated count"),
            (full - super::COMPACT_HEALTH_SECTION_FILES) as u64
        );

        let object = value.as_object_mut().expect("payload object");
        super::prune_health_section(object, 0);
        assert!(value["health"]["files"]
            .as_array()
            .expect("files")
            .is_empty());
        assert_eq!(value["health"]["considered"], 4);
        assert_eq!(value["health"]["availability"], "available");
        assert_eq!(value["health"]["truncated"].as_u64(), Some(4));
    }

    #[test]
    fn the_health_section_is_lifted_out_of_the_budget_decision_and_put_back() {
        for nested in [false, true] {
            let mut value = if nested {
                json!({ "structured_payload": { "health": { "considered": 3 }, "other": 1 } })
            } else {
                json!({ "health": { "considered": 3 }, "other": 1 })
            };

            let detached = super::detach_health_section(&mut value);
            assert!(detached.is_some(), "nested={nested}");
            assert!(
                serde_json::to_string(&value)
                    .expect("serialize")
                    .find("considered")
                    .is_none(),
                "the budget decision must not see health: {value}"
            );

            super::reattach_health_section(&mut value, detached);
            let restored = if nested {
                &value["structured_payload"]["health"]
            } else {
                &value["health"]
            };
            assert_eq!(restored["considered"], 3, "nested={nested}");
        }
    }

    #[test]
    fn rendered_health_text_states_facts_and_never_predicts() {
        // The daemon-side mirror of `lattice_core::health_consumers`'s guard:
        // the backtest is correlational, so no rendered response may claim a
        // specific future failure (spec design decision 6).
        const PREDICTIVE_VOCABULARY: &[&str] = &[
            "likely defect",
            "likely bug",
            "likely to fail",
            "will fail",
            "will break",
            "will regress",
            "expected to fail",
            "predict",
            "prediction",
            "predictive",
            "forecast",
            "probability of",
            "risk of failure",
            "bug-prone",
            "defect-prone",
            "is buggy",
            "unsafe to change",
        ];

        let mut corpus = Vec::new();
        corpus.push(
            super::build_tool_result_summary(&health_rendered_payload()).expect("scored summary"),
        );
        let mut bare = git_presentation_bundle();
        super::enrich_impact_bundle_with_git_intelligence(&mut bare, None, None, ["src/hot.rs"]);
        corpus.push(
            super::build_tool_result_summary(&bare.structured_payload).expect("bare summary"),
        );
        corpus.push(
            serde_json::to_string(&health_rendered_payload()["health"]).expect("serialize section"),
        );

        for text in corpus {
            let lowered = text.to_lowercase();
            for phrase in PREDICTIVE_VOCABULARY {
                assert!(
                    !lowered.contains(phrase),
                    "rendered health text uses predictive language {phrase:?}: {text}"
                );
            }
        }
    }

    #[test]
    fn impact_without_health_facts_states_its_absence_and_invents_no_order() {
        let mut bundle = git_presentation_bundle();

        super::enrich_impact_bundle_with_git_intelligence(&mut bundle, None, None, ["src/hot.rs"]);

        // Ordering falls back to the caller's stable key, so the original
        // order survives untouched.
        assert_eq!(bundle.ranked_pivots[0].label, "cold");
        let section = &bundle.structured_payload["health"];
        assert_eq!(section["availability"], "unavailable");
        assert_eq!(
            section["unavailable_reason"],
            "no health facts have been produced for this workspace"
        );
        assert!(section["files"].as_array().expect("files").is_empty());
        assert!(section["untested_changes"]
            .as_array()
            .expect("untested")
            .is_empty());
    }

    /// A population with a real spread of ranks, so the decile cutoff means
    /// something. `f00` depends on every other file and is the riskiest.
    fn health_warning_index() -> lattice_core::health::scoring::HealthFactIndex {
        use lattice_core::graph::model::EdgeKind;
        use lattice_core::symbols::{Language, SymbolId, SymbolKind};

        const FILES: usize = 15;
        let mut graph = CodeGraph::new();
        let ids: Vec<SymbolId> = (0..FILES)
            .map(|index| SymbolId {
                file: format!("src/f{index:02}.rs"),
                name: format!("f{index:02}"),
                byte_offset: 0,
            })
            .collect();
        for id in &ids {
            graph.add_node(
                id.clone(),
                SymbolKind::Function,
                id.name.clone(),
                format!("fn {}()", id.name),
                "",
                id.file.clone(),
                1,
                5,
                true,
                Language::Rust,
            );
        }
        for target in 0..FILES {
            for source in 0..target {
                graph.add_edge(&ids[source], &ids[target], EdgeKind::Calls);
            }
        }
        super::health_fact_index(&graph, None, None, true)
    }

    /// Spec H4.6: the PostToolUse warning cites the `defect_risk` band and its
    /// top fact rather than a raw hotspot count.
    #[test]
    fn edit_warning_cites_the_defect_risk_band_and_its_top_fact() {
        let health = health_warning_index();
        let mut result = super::wrap_tool_result(json!({ "file": "src/f00.rs" }));

        super::enrich_impact_tool_result_with_git_intelligence(
            &mut result,
            None,
            Some(&health),
            &["src/f00.rs".to_string()],
        );

        let payload = super::unwrap_tool_text_json(&result).expect("file-impact payload");
        let warnings = payload["health"]["warnings"]
            .as_array()
            .expect("health warnings");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["path"], "src/f00.rs");
        assert!(warnings[0]["band"]
            .as_str()
            .is_some_and(|band| !band.is_empty()));
        assert!(warnings[0]["top_fact"]
            .as_str()
            .is_some_and(|fact| fact.contains("fan-out") || fact.contains("fan-in")));

        let summary = super::build_tool_result_summary(&payload).expect("impact summary");
        assert!(
            summary.contains("- Health warning: `src/f00.rs` is in this repository's riskiest decile — defect risk "),
            "{summary}"
        );
        assert!(summary.contains("/1000)"), "{summary}");
        // The old count-based marker is gone, not merely supplemented.
        assert!(!summary.contains("Hotspot warning:"), "{summary}");
        assert!(
            payload["git_intelligence"]
                .get("hotspot_warnings")
                .is_none(),
            "{payload:?}"
        );
    }

    /// The warning keeps its predecessor's silence rules exactly.
    #[test]
    fn edit_warning_stays_silent_without_evidence_and_outside_the_top_decile() {
        let health = health_warning_index();
        let cases: Vec<(
            &str,
            Option<&lattice_core::health::scoring::HealthFactIndex>,
            &str,
        )> = vec![
            ("no facts at all", None, "src/f00.rs"),
            ("outside the top decile", Some(&health), "src/f14.rs"),
            ("path never indexed", Some(&health), "src/not-indexed.rs"),
        ];

        for (case, index, path) in cases {
            let mut result = super::wrap_tool_result(json!({ "file": path }));
            super::enrich_impact_tool_result_with_git_intelligence(
                &mut result,
                None,
                index,
                &[path.to_string()],
            );

            let payload = super::unwrap_tool_text_json(&result).expect("file-impact payload");
            assert!(
                payload["health"].get("warnings").is_none(),
                "{case} must emit no warning: {payload:?}"
            );
            let summary = super::build_tool_result_summary(&payload).expect("impact summary");
            assert!(
                !summary.contains("- Health warning:"),
                "{case} must emit no warning marker: {summary}"
            );
        }
    }

    /// A warning is a bounded advisory, never a blocker: the enricher always
    /// returns a well-formed result and never fails.
    #[test]
    fn edit_warning_is_bounded_and_never_fails_the_tool_result() {
        let health = health_warning_index();
        let paths: Vec<String> = (0..15).map(|index| format!("src/f{index:02}.rs")).collect();
        let mut result = super::wrap_tool_result(json!({ "files": paths }));

        super::enrich_impact_tool_result_with_git_intelligence(
            &mut result,
            None,
            Some(&health),
            &paths,
        );

        let payload = super::unwrap_tool_text_json(&result).expect("file-impact payload");
        let warnings = payload["health"]["warnings"]
            .as_array()
            .expect("health warnings");
        assert!(
            warnings.len() <= lattice_core::health_consumers::MAX_HEALTH_WARNINGS,
            "{warnings:?}"
        );
        assert!(super::build_tool_result_summary(&payload).is_some());
    }

    #[test]
    fn git_summary_uses_delivered_history_family() {
        let metadata = json!({"availability": "degraded", "file_history_availability": "available",
            "co_change_availability": "degraded", "window_commits": 500,
            "co_change_width_exclusions": 4});
        let payload = json!({"git_intelligence": {"metadata": metadata.clone(),
            "secondary_ranking_evidence": [{"file_path": "src/hot.rs"}]}});
        let summary = super::git_intelligence_summary(payload.as_object().unwrap()).unwrap();
        assert!(summary.contains("available across 500 commit(s)"));
        assert!(summary.contains("1 ranked pivot evidence"));
        assert!(summary.contains("Other history families are degraded"));
        assert!(!summary.contains("signals suppressed"));
        let impact = json!({"git_intelligence": {"impact_advisory": {
            "metadata": metadata, "missing_cochange_partners": []}}});
        assert_eq!(
            super::git_intelligence_summary(impact.as_object().unwrap()).unwrap(),
            "degraded; signals suppressed."
        );
    }

    #[test]
    fn unavailable_and_stale_history_are_explicit_and_never_affect_results() {
        let mut unavailable = git_presentation_bundle();
        super::enrich_context_bundle_with_git_intelligence(&mut unavailable, None, None);
        let unavailable_git = &unavailable.structured_payload["git_intelligence"];
        assert_eq!(unavailable_git["metadata"]["availability"], "unavailable");
        assert!(unavailable_git["secondary_ranking_evidence"]
            .as_array()
            .expect("unavailable evidence")
            .is_empty());

        let stored = git_presentation_snapshot();
        let stale = super::McpGitIntelligenceSnapshot {
            generation: stored.generation,
            snapshot: Arc::new(stored.snapshot),
            is_fresh: false,
        };
        let mut impact = git_presentation_bundle();
        super::enrich_impact_bundle_with_git_intelligence(
            &mut impact,
            Some(&stale),
            None,
            ["src/hot.rs"],
        );
        assert_eq!(impact.ranked_pivots[0].label, "cold");
        let advisory = &impact.structured_payload["git_intelligence"]["impact_advisory"];
        assert_eq!(advisory["metadata"]["availability"], "stale");
        assert!(advisory["missing_cochange_partners"]
            .as_array()
            .expect("stale advisory")
            .is_empty());
        let rendered = serde_json::to_value(&impact).expect("serialize impact bundle");
        let summary = super::build_tool_result_summary(&rendered).expect("impact summary");
        assert!(summary.contains("Git history: stale; signals suppressed."));
    }
}

fn stable_refresh_key(query: &str, files: &[String], symbols: &[String]) -> String {
    let mut terms = memory_v2::get_task_memory::structured_query_terms(query, None);
    let query_without_paths = remove_absolute_paths(query);
    let mut generic_terms = extract_search_terms(&query_without_paths, 4);
    terms.append(&mut generic_terms);
    for file in files {
        terms.extend(memory_v2::get_task_memory::structured_query_terms(
            file, None,
        ));
    }
    for file in files.iter().take(2) {
        if let Some(term) = file_identity_term(file) {
            terms.push(term);
        }
    }
    for symbol in symbols.iter().take(2) {
        terms.extend(extract_search_terms(symbol, 1));
    }
    terms.sort();
    terms.dedup();
    if terms.is_empty() {
        "general".to_string()
    } else {
        terms.join("-")
    }
}

fn remove_absolute_paths(value: &str) -> String {
    value
        .split_whitespace()
        .filter(|token| {
            let trimmed = token.trim_matches(|ch: char| {
                matches!(
                    ch,
                    ',' | ';' | ':' | ')' | '(' | '[' | ']' | '{' | '}' | '"' | '\''
                )
            });
            !trimmed.starts_with('/')
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn file_identity_term(file: &str) -> Option<String> {
    let path = PathBuf::from(file);
    path.file_stem()
        .or_else(|| path.file_name())
        .and_then(|value| value.to_str())
        .and_then(|value| extract_search_terms(value, 1).into_iter().next())
}

fn current_git_branch(workspace_root: &std::path::Path) -> Option<String> {
    resolve_repo_state(workspace_root)
        .and_then(|snapshot| snapshot.head_ref)
        .and_then(|head_ref| {
            head_ref
                .strip_prefix("refs/heads/")
                .map(ToString::to_string)
        })
}

fn detect_project_rules(
    graph: &lattice_core::graph::model::CodeGraph,
) -> Vec<lattice_core::intelligence::ProjectRule> {
    let mut files: Vec<String> = graph
        .all_nodes()
        .into_iter()
        .map(|node| node.file.clone())
        .collect();
    files.sort();
    files.dedup();
    RulesDetector::new().detect_rules(&files)
}

fn persist_session_consolidation_proposals(
    workspace_id: &str,
    checkout_id: &str,
    branch: &str,
    store: &mut MemoryStore,
    slices: &[Vec<lattice_core::events::EventEnvelope>],
    mode: memory_v2::consolidate_session::ConsolidationMode,
) -> Result<Vec<memory_v2::consolidate_session::ConsolidationProposalItem>, (i32, String)> {
    let mut items = Vec::new();
    for slice in slices {
        if slice.is_empty() {
            continue;
        }
        let template = EpisodeTemplate::from_task_slice(slice)
            .map_err(|error| (-32603, format!("Failed to build episode template: {error}")))?;
        let proposal = memory_v2::consolidate_session::build_episode_proposal(
            workspace_id,
            store,
            &template,
            mode,
        )
        .map_err(|error| (-32603, error))?;
        let existing = store
            .with_connection(|conn| {
                lattice_core::consolidation::ConsolidationProposal::load_record(
                    conn,
                    &proposal.proposal_id,
                )
            })
            .map_err(|error| (-32603, format!("Failed to query proposal: {error}")))?;
        if existing.is_none() {
            let authority = lattice_core::consolidation::EvolutionAuthority {
                repository_id: workspace_id,
                checkout_id,
                branch,
            };
            lattice_core::consolidation::persist_pending_proposal(
                store,
                &authority,
                &format!("session_consolidation:{}", template.task_id.value),
                mode.job_mode(),
                &proposal,
            )
            .map_err(|error| (-32603, format!("Failed to persist proposal: {error}")))?;
        }
        let record = store
            .with_connection(|conn| {
                lattice_core::consolidation::ConsolidationProposal::load_record(
                    conn,
                    &proposal.proposal_id,
                )
                .map_err(Into::into)
                .and_then(|value| {
                    value.ok_or_else(|| {
                        lattice_core::LatticeError::Storage(format!(
                            "Proposal `{}` was not persisted for review",
                            proposal.proposal_id
                        ))
                    })
                })
            })
            .map_err(|error| (-32603, format!("Failed to reload proposal record: {error}")))?;
        items.push(consolidation_report_item(
            &record,
            &template.summary_text,
            &template.task_id.value,
        ));
    }
    Ok(items)
}

fn consolidation_report_item(
    record: &lattice_core::consolidation::ConsolidationProposalRecord,
    summary: &str,
    task_id: &str,
) -> memory_v2::consolidate_session::ConsolidationProposalItem {
    let proposed_state = record.proposed_state.clone();
    let prior_state = record.prior_state.clone();
    let evidence = record.evidence.clone();
    let proposed_memory = extract_review_memory_state(&proposed_state);
    let prior_memory = extract_review_memory_state(&prior_state);
    memory_v2::consolidate_session::ConsolidationProposalItem {
        proposal_id: record.proposal_id.clone(),
        job_id: record.job_id.clone(),
        proposal_kind: record.proposal_kind.as_str().to_string(),
        task_id: task_id.to_string(),
        category: "episode_summary".to_string(),
        summary: summary.to_string(),
        target_memory_id: record.target_memory_id.clone(),
        enqueued_at: record.enqueued_at,
        decision: record.decision.as_str().to_string(),
        proposed_class: string_field(&proposed_memory, "memory_class"),
        current_scope: string_field(&prior_memory, "scope"),
        target_scope: string_field(&proposed_memory, "scope"),
        confidence: number_field(&proposed_memory, "confidence"),
        evidence_count: evidence_count(&evidence),
        prior_state,
        proposed_state,
        evidence,
        provenance: record
            .provenance
            .as_ref()
            .map(|value| serde_json::to_value(value).unwrap_or(Value::Null)),
    }
}

fn extract_review_memory_state(value: &Value) -> Value {
    value
        .get("memory")
        .cloned()
        .unwrap_or_else(|| value.clone())
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn number_field(value: &Value, key: &str) -> Option<f64> {
    value.get(key).and_then(Value::as_f64)
}

fn evidence_count(value: &Value) -> usize {
    match value {
        Value::Array(entries) => entries.len(),
        Value::Object(entries) => entries
            .values()
            .map(|entry| match entry {
                Value::Array(values) => values.len(),
                Value::Null => 0,
                _ => 1,
            })
            .sum(),
        _ => 0,
    }
}

fn emit_consolidation_proposal_events(
    capture: &EventCapture,
    workspace_id: &str,
    proposals: &[memory_v2::consolidate_session::ConsolidationProposalItem],
) -> Result<(), (i32, String)> {
    for item in proposals {
        let memory_id = MemoryId {
            workspace_id: workspace_id.to_string(),
            ulid: format!("proposed-{}", item.task_id),
        };
        capture
            .record_memory_consolidation_proposed(
                &[],
                memory_id,
                &[],
                &item.summary,
                &item.proposal_id,
                None,
                None,
            )
            .map_err(|error| {
                (
                    -32603,
                    format!("Failed to capture consolidation event: {error}"),
                )
            })?;
    }
    Ok(())
}

fn build_consolidation_report(
    args: memory_v2::consolidate_session::ConsolidateSessionArgs,
    mode: memory_v2::consolidate_session::ConsolidationMode,
    render_mode: memory_v2::consolidate_session::ConsolidationRenderMode,
    proposals: Vec<memory_v2::consolidate_session::ConsolidationProposalItem>,
) -> memory_v2::consolidate_session::ConsolidationReport {
    let episode_ids: Vec<String> = proposals
        .iter()
        .map(|item| item.proposal_id.clone())
        .collect();
    let mut notes = Vec::new();
    if !matches!(
        render_mode,
        memory_v2::consolidate_session::ConsolidationRenderMode::Diagnostic
    ) {
        notes.push(
            "LLM-driven procedure, failure-pattern, supersession, and duplicate proposals were not generated by this bounded manual trigger."
                .to_string(),
        );
    }
    memory_v2::consolidate_session::ConsolidationReport {
        session_id: args.session_id,
        mode,
        render_mode,
        budget_ms: args.budget_ms,
        proposals,
        categories: vec![
            memory_v2::consolidate_session::ConsolidationCategoryReport {
                category: "episode_summary".to_string(),
                proposal_ids: episode_ids,
                note: None,
            },
            memory_v2::consolidate_session::ConsolidationCategoryReport {
                category: "procedure".to_string(),
                proposal_ids: Vec::new(),
                note: Some("No reusable multi-trace procedure candidate was produced by this bounded trigger.".to_string()),
            },
            memory_v2::consolidate_session::ConsolidationCategoryReport {
                category: "failure_pattern".to_string(),
                proposal_ids: Vec::new(),
                note: Some("No failure-pattern cluster was produced by this bounded trigger.".to_string()),
            },
            memory_v2::consolidate_session::ConsolidationCategoryReport {
                category: "supersession_candidate".to_string(),
                proposal_ids: Vec::new(),
                note: Some("No supersession candidate was produced by this bounded trigger.".to_string()),
            },
            memory_v2::consolidate_session::ConsolidationCategoryReport {
                category: "duplicate_detection".to_string(),
                proposal_ids: Vec::new(),
                note: Some("No duplicate-detection proposal was produced by this bounded trigger.".to_string()),
            },
        ],
        incomplete: true,
        notes,
    }
}

fn build_metric_snapshot_notes(signals: &[lattice_core::metrics::MetricValue]) -> Vec<String> {
    let mut notes = Vec::new();
    if signals
        .iter()
        .any(|signal| signal.source == lattice_core::metrics::MetricSource::SessionMetrics)
    {
        notes.push(
            "Some signals used the explicit SessionMetrics fallback because the canonical collector returned an honest null for this session scope."
                .to_string(),
        );
    }
    if signals.iter().any(|signal| signal.value.is_none()) {
        notes.push(
            "Signals with null values lacked enough bounded evidence; reasons are reported per signal and were not fabricated."
                .to_string(),
        );
    }
    if signals.iter().any(|signal| signal.incomplete) {
        notes.push(
            "At least one signal was computed from a truncated bounded evidence slice; inspect the per-signal `incomplete` flag."
                .to_string(),
        );
    }
    if notes.is_empty() {
        notes.push(
            "All requested signals were served by the canonical Phase 9 collector.".to_string(),
        );
    }
    notes
}

fn build_event_trace_query(
    args: &memory_v2::get_event_trace::GetEventTraceArgs,
    workspace_id: &str,
    branch: Option<&str>,
    limit: usize,
) -> EventQuery {
    let mut query = match (
        args.task_id.as_ref(),
        args.session_id.as_ref(),
        args.workspace_id.as_ref(),
    ) {
        (Some(task_id), None, None) => EventQuery::new()
            .task(task_id.clone())
            .workspace(workspace_id.to_string()),
        (None, Some(session_id), None) => EventQuery::new()
            .session(session_id.clone())
            .workspace(workspace_id.to_string()),
        (None, None, Some(_)) => EventQuery::new()
            .workspace(workspace_id.to_string())
            .branch(branch.unwrap_or("main").to_string()),
        _ => EventQuery::new()
            .workspace(workspace_id.to_string())
            .branch(branch.unwrap_or("main").to_string()),
    }
    .order(QueryOrder::OldestFirst)
    .limit(limit);
    if !args.kinds.is_empty() {
        query = query.kinds(&args.kinds);
    }
    if let Some(since) = args.since {
        query = query.after(since);
    }
    if let Some(until) = args.until {
        query = query.before(until);
    }
    query
}

fn build_event_trace_page(
    args: memory_v2::get_event_trace::GetEventTraceArgs,
    render_mode: memory_v2::get_event_trace::EventTraceRenderMode,
    events: Vec<lattice_core::events::EventEnvelope>,
    next_cursor_row_id: Option<i64>,
    limit: usize,
) -> memory_v2::get_event_trace::EventTracePage {
    let next_cursor = if events.len() == limit {
        next_cursor_row_id.map(memory_v2::get_event_trace::encode_cursor)
    } else {
        None
    };
    memory_v2::get_event_trace::EventTracePage {
        scope: memory_v2::get_event_trace::EventTraceScope {
            kind: event_trace_scope_kind(&args).to_string(),
            value: args
                .task_id
                .or(args.session_id)
                .or(args.workspace_id)
                .unwrap_or_default(),
        },
        render_mode,
        cursor: args.cursor,
        next_cursor,
        events: events
            .iter()
            .map(|event| memory_v2::get_event_trace::build_entry(event, render_mode))
            .collect(),
    }
}

fn event_trace_scope_kind(args: &memory_v2::get_event_trace::GetEventTraceArgs) -> &'static str {
    if args.task_id.is_some() {
        "task"
    } else if args.session_id.is_some() {
        "session"
    } else {
        "workspace"
    }
}

/// Wrap a tool result in the MCP content format.
fn wrap_tool_result(value: Value) -> Value {
    let text = serde_json::to_string(&value).unwrap_or_else(|_| value.to_string());
    wrap_text_result(text)
}

fn wrap_workflow_tool_result(value: Value, render: WorkflowRenderMode) -> Value {
    let serialized = serde_json::to_string(&value).unwrap_or_else(|_| value.to_string());
    let summary = build_tool_result_summary(&value)
        .unwrap_or_else(|| "- Structured workflow result ready.".to_string());

    match render {
        WorkflowRenderMode::Json => wrap_text_result(serialized),
        WorkflowRenderMode::Markdown => {
            let partial_warning = if value["partial"].as_bool() == Some(true)
                && value["partial_reason"].as_str() == Some("deadline")
            {
                let stage = value["last_completed_stage"]
                    .as_str()
                    .unwrap_or("no completed stage");
                format!(
                    "Partial result: the retrieval deadline was reached after {stage}; results below are ranked from completed stages.\n\n"
                )
            } else {
                String::new()
            };
            let freshness_banner = value["freshness_banner"]
                .as_str()
                .map(|banner| format!("{banner}\n\n"))
                .unwrap_or_default();
            let delivery_receipts = value
                .get("memory_deliveries")
                .filter(|receipts| receipts.as_array().is_some_and(|items| !items.is_empty()))
                .map(|receipts| {
                    format!(
                        "\n\n### Memory delivery receipts\n```json\n{}\n```",
                        serde_json::to_string(receipts).unwrap_or_else(|_| "[]".to_string())
                    )
                })
                .unwrap_or_default();
            let memory_section = markdown_memory_section(&value)
                .map(|section| format!("\n\n{section}"))
                .or_else(|| {
                    value
                        .get("memory_expansion_available")
                        .and_then(Value::as_str)
                        .map(|message| format!("\n\n### Relevant memory\n{message}"))
                })
                .unwrap_or_default();
            let delivery_degradation = value
                .get("memory_delivery")
                .map(|status| {
                    format!(
                        "\n\n### Memory delivery\n{}",
                        serde_json::to_string(status).unwrap_or_else(|_| status.to_string())
                    )
                })
                .unwrap_or_default();
            let working_set = markdown_working_set_section(&value)
                .map(|section| format!("\n\n{section}"))
                .unwrap_or_default();
            let search_results = markdown_search_fallback_section(&value)
                .map(|section| format!("\n\n{section}"))
                .unwrap_or_default();
            let core = fit_markdown_core(
                &format!("{partial_warning}{freshness_banner}### Summary\n{summary}"),
                &search_results,
                &working_set,
                MARKDOWN_DEFAULT_BYTES,
            );
            wrap_text_result(format!(
                "{core}{memory_section}{delivery_receipts}{delivery_degradation}"
            ))
        }
    }
}

/// The default Markdown answer's size contract, memory receipts aside.
const MARKDOWN_DEFAULT_BYTES: usize = 2_000;
const MARKDOWN_TRIMMED_NOTE: &str =
    "\n- (Trimmed to the default size; `render: \"json\"` returns the full answer.)";

/// Join the summary, search results and working set within `budget` bytes.
/// Lines go from the end of the working set first, then the search results,
/// then the summary (its Confidence and Index lines last), and a note says
/// where the full answer is. Headings with no lines left go too.
fn fit_markdown_core(summary: &str, search: &str, working: &str, budget: usize) -> String {
    let joined = format!("{summary}{search}{working}");
    if joined.len() <= budget {
        return joined;
    }
    let lines = |text: &str| text.split('\n').map(str::to_string).collect::<Vec<_>>();
    let mut sections = [lines(summary), lines(search), lines(working)];
    let render = |sections: &[Vec<String>; 3]| {
        let mut out = sections[0].join("\n");
        for section in &sections[1..] {
            let has_items = section
                .iter()
                .any(|line| !line.is_empty() && !line.starts_with("###"));
            if has_items {
                out.push_str(&section.join("\n"));
            }
        }
        out.push_str(MARKDOWN_TRIMMED_NOTE);
        out
    };
    let essential = |line: &str| {
        line.starts_with("### ")
            || line.starts_with("- Confidence:")
            || line.starts_with("- Index:")
    };
    for index in [2, 1, 0] {
        while render(&sections).len() > budget {
            let Some(at) = sections[index].iter().rposition(|line| {
                !line.is_empty() && !(index == 0 && essential(line)) && !line.starts_with("###")
            }) else {
                break;
            };
            sections[index].remove(at);
        }
    }
    let mut out = render(&sections);
    if out.len() > budget {
        let mut cut = budget.saturating_sub(MARKDOWN_TRIMMED_NOTE.len());
        while !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str(MARKDOWN_TRIMMED_NOTE);
    }
    out
}

/// Overview length in the default Markdown render; the working set below it
/// carries the specifics.
const MARKDOWN_OVERVIEW_CHARS: usize = 240;
/// Ranked code locations and files listed in the default Markdown render.
const MARKDOWN_WORKING_SET_PIVOTS: usize = 6;
const MARKDOWN_WORKING_SET_FILES: usize = 8;
const MARKDOWN_VERIFICATION_COMMANDS: usize = 2;

/// Files listed in the Markdown "Search results" section.
const MARKDOWN_SEARCH_FILES: usize = 3;
const MARKDOWN_SEARCH_WORDS: usize = 3;
/// With search results shown, the working set lists fewer items, so the
/// default render stays within its 2,000-byte contract.
const MARKDOWN_WORKING_SET_PIVOTS_WITH_SEARCH: usize = 4;
const MARKDOWN_WORKING_SET_FILES_WITH_SEARCH: usize = 6;

/// The search Lattice ran for an unsure answer: the command, how much it
/// searched, and one matching line per file.
fn markdown_search_fallback_section(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    let fallback = object_get(object, &["search_fallback"])?.as_object()?;
    let ran = fallback.get("ran").and_then(Value::as_str)?;
    let searched = fallback
        .get("files_searched")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let results: Vec<&serde_json::Map<String, Value>> = fallback
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .take(MARKDOWN_SEARCH_FILES)
        .collect();
    let mut lines = vec![format!(
        "Ran `{}` over {searched} indexed files because the answer is not sure.",
        truncate_text_value(ran, 80)
    )];
    if results.is_empty() {
        lines.push("- No file contains any of the searched words.".to_string());
    }
    for result in results {
        let file = result.get("file").and_then(Value::as_str).unwrap_or("");
        let words = result
            .get("words")
            .and_then(Value::as_array)
            .map(|words| {
                words
                    .iter()
                    .filter_map(Value::as_str)
                    .take(MARKDOWN_SEARCH_WORDS)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let first_line = result
            .get("lines")
            .and_then(Value::as_array)
            .and_then(|lines| lines.first())
            .and_then(Value::as_object);
        match first_line {
            Some(line) => lines.push(format!(
                "- `{file}:{}` ({words}) {}",
                line.get("line").and_then(Value::as_u64).unwrap_or(0),
                truncate_text_value(line.get("text").and_then(Value::as_str).unwrap_or(""), 50)
            )),
            None => lines.push(format!("- `{file}` ({words})")),
        }
    }
    Some(format!("### Search results\n{}", lines.join("\n")))
}

/// The working set in the default Markdown render: the ranked code locations
/// (`file:line` and symbol), further relevant files, how to verify, and the
/// handle for expanding the rest. Without it an agent using the default render
/// saw only the overview and had to call again with `render: json`.
fn markdown_working_set_section(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    let with_search = object_get(object, &["search_fallback"]).is_some();
    let (max_pivots, max_files) = if with_search {
        (
            MARKDOWN_WORKING_SET_PIVOTS_WITH_SEARCH,
            MARKDOWN_WORKING_SET_FILES_WITH_SEARCH,
        )
    } else {
        (MARKDOWN_WORKING_SET_PIVOTS, MARKDOWN_WORKING_SET_FILES)
    };
    let text = |item: &serde_json::Map<String, Value>, keys: &[&str]| {
        object_get(item, keys)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let mut lines = Vec::new();
    let mut files_listed: Vec<String> = Vec::new();
    for pivot in object_get(object, &["ranked_pivots"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .take(max_pivots)
    {
        let Some(file) = text(pivot, &["file", "f"]) else {
            continue;
        };
        let location = match object_get(pivot, &["line", "ln"]).and_then(Value::as_u64) {
            Some(line) => format!("{file}:{line}"),
            None => file.clone(),
        };
        let line = match text(pivot, &["symbol", "s", "label"]) {
            Some(symbol) => format!("- `{location}` `{}`", truncate_text_value(&symbol, 60)),
            None => format!("- `{location}`"),
        };
        lines.push(line);
        if !files_listed.contains(&file) {
            files_listed.push(file);
        }
    }
    for item in object_get(object, &["relevant_context"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        if files_listed.len() >= max_files {
            break;
        }
        let Some(file) = text(item, &["file", "f"]) else {
            continue;
        };
        if files_listed.contains(&file) {
            continue;
        }
        lines.push(format!("- `{file}`"));
        files_listed.push(file);
    }
    if lines.is_empty() {
        return None;
    }
    for command in object_get(object, &["verification_commands"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .take(if with_search {
            1
        } else {
            MARKDOWN_VERIFICATION_COMMANDS
        })
    {
        lines.push(format!("- Verify: {}", truncate_text_value(command, 100)));
    }
    if let Some(handle) = object_get(object, &["context_handle", "h"]).and_then(Value::as_str) {
        let omitted: u64 = object_get(object, &["omitted_items"])
            .and_then(Value::as_object)
            .map(|items| items.values().filter_map(Value::as_u64).sum())
            .unwrap_or(0);
        lines.push(if omitted > 0 {
            format!("- Expand: `{handle}` ({omitted} more items)")
        } else {
            format!("- Expand: `{handle}`")
        });
    }
    Some(format!("### Working set\n{}", lines.join("\n")))
}

fn wrap_text_result(text: String) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": text
        }]
    })
}

/// Workflow bundles expose one canonical memory collection. We record an
/// empty collection too: a recall miss is operationally distinct from a tool
/// that did not attempt memory retrieval.
fn workflow_memory_result_count(value: &Value) -> Option<usize> {
    let object = value.as_object()?;
    object
        .get("memory_highlights")
        .or_else(|| object.get("memories"))
        .and_then(Value::as_array)
        .map(Vec::len)
}

fn bounded_recall_diagnostics(query: &str, values: &[Value]) -> Value {
    let exact_terms = memory_v2::get_task_memory::structured_query_terms(query, None);
    let mut exact_term_counts: HashMap<String, usize> =
        exact_terms.iter().map(|term| (term.clone(), 0)).collect();
    let mut matches = Vec::with_capacity(values.len());
    for value in values {
        let text = value
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let matched_terms = memory_v2::get_task_memory::matching_query_terms(text, query);
        let matched_exact_terms = matched_terms
            .iter()
            .filter(|term| memory_v2::get_task_memory::is_structured_remediation_token(term))
            .cloned()
            .collect::<Vec<_>>();
        for term in &matched_exact_terms {
            if let Some(count) = exact_term_counts.get_mut(term) {
                *count += 1;
            }
        }
        matches.push(json!({
            "memory_id": value.get("memory_id").or_else(|| value.get("id")),
            "matched_terms": matched_terms,
            "matched_exact_terms": matched_exact_terms,
            "verification_status": value.get("verification_status"),
            "retention_stale": value.get("retention_stale").and_then(Value::as_bool).unwrap_or(false),
        }));
    }
    let matched_exact_terms = exact_terms
        .iter()
        .filter(|term| exact_term_counts.get(*term).copied().unwrap_or(0) > 0)
        .cloned()
        .collect::<Vec<_>>();
    let unmatched_exact_terms = exact_terms
        .iter()
        .filter(|term| exact_term_counts.get(*term).copied().unwrap_or(0) == 0)
        .cloned()
        .collect::<Vec<_>>();
    let exact_term_status = if exact_terms.is_empty() {
        "not_requested"
    } else if unmatched_exact_terms.is_empty() {
        "matched"
    } else if matched_exact_terms.is_empty() {
        "not_observed_in_bounded_results"
    } else {
        "partially_matched"
    };
    json!({
        "bounded": true,
        "scope_before_limit": true,
        "exact_term_rerank": true,
        "query_exact_terms": exact_terms,
        "matched_exact_terms": matched_exact_terms,
        "unmatched_exact_terms": unmatched_exact_terms,
        "durable_exact_term_counts": exact_term_counts,
        "exact_term_counts_complete": false,
        "exact_term_status": exact_term_status,
        "matches": matches,
    })
}

fn memory_matches_exact_terms(
    store: &MemoryStore,
    memory: &Memory,
    exact_terms: &[String],
) -> Result<bool, (i32, String)> {
    if exact_terms.is_empty() {
        return Ok(true);
    }
    let fields = store
        .get_structured_fields(&memory.id)
        .map_err(|error| (-32603, format!("Failed to load memory fields: {error}")))?
        .unwrap_or_default();
    let text = memory_v2::get_task_memory::durable_memory_search_text(memory, &fields)
        .to_ascii_lowercase();
    Ok(exact_terms.iter().any(|term| text.contains(term)))
}

fn rendered_workflow_memory_entries(value: &Value) -> Vec<(String, Value)> {
    fn visit(value: &Value, entries: &mut Vec<(String, Value)>) {
        match value {
            Value::Object(object) => {
                for (key, child) in object {
                    if matches!(key.as_str(), "memory_highlights" | "memories" | "mh" | "mm") {
                        if let Some(items) = child.as_array() {
                            for item in items {
                                let Some(identity) =
                                    item.get("memory_id").or_else(|| item.get("id"))
                                else {
                                    continue;
                                };
                                let id = identity.as_str().or_else(|| {
                                    identity
                                        .as_object()
                                        .and_then(|identity| identity.get("ulid"))
                                        .and_then(Value::as_str)
                                });
                                let content = item
                                    .get("content")
                                    .or_else(|| item.get("ct"))
                                    .and_then(Value::as_str);
                                if let (Some(id), Some(content)) = (id, content) {
                                    entries.push((
                                        id.to_string(),
                                        json!({"id": id, "content": content}),
                                    ));
                                }
                            }
                        }
                    } else {
                        visit(child, entries);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    visit(item, entries);
                }
            }
            _ => {}
        }
    }

    let mut entries = Vec::new();
    visit(value, &mut entries);
    entries
}

fn restore_complete_workflow_memories(value: &mut Value, complete: &HashMap<String, Value>) {
    match value {
        Value::Object(object) => {
            for key in ["memory_highlights", "memories", "mh", "mm"] {
                if let Some(items) = object.get_mut(key).and_then(Value::as_array_mut) {
                    items.retain_mut(|item| {
                        let Some(id) = rendered_memory_id(item) else {
                            return false;
                        };
                        let Some(canonical) = complete.get(id).and_then(Value::as_object) else {
                            return false;
                        };
                        let Some(item) = item.as_object_mut() else {
                            return false;
                        };
                        let identity = item.get("id").cloned();
                        let memory_identity = item.get("memory_id").cloned();
                        let query_fields = [
                            "relevance_score",
                            "score",
                            "ranking_signals",
                            "matched_terms",
                            "relevance_detail_handle",
                            "relevance_detail_focus",
                            "expansion_handle",
                            "expansion_target",
                        ]
                        .into_iter()
                        .filter_map(|field| {
                            item.get(field)
                                .cloned()
                                .map(|value| (field.to_string(), value))
                        })
                        .collect::<Vec<_>>();
                        item.clear();
                        for (field, value) in canonical {
                            if !matches!(field.as_str(), "id" | "memory_id") {
                                item.insert(field.clone(), value.clone());
                            }
                        }
                        if let Some(identity) = identity {
                            item.insert("id".into(), identity);
                        }
                        if let Some(identity) = memory_identity {
                            item.insert("memory_id".into(), identity);
                        }
                        item.extend(query_fields);
                        true
                    });
                }
            }
            for child in object.values_mut() {
                restore_complete_workflow_memories(child, complete);
            }
        }
        Value::Array(items) => {
            for item in items {
                restore_complete_workflow_memories(item, complete);
            }
        }
        _ => {}
    }
}

fn prepare_markdown_memory_projection(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if let Some(payload) = object.get_mut("structured_payload") {
        remove_rendered_workflow_memory(payload);
    }
    for field in ["memory_highlights", "memories", "mh", "mm"] {
        if let Some(items) = object.get_mut(field).and_then(Value::as_array_mut) {
            items.truncate(1);
            break;
        }
    }
}

fn markdown_memory_section(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    let entry = ["memory_highlights", "memories", "mh", "mm"]
        .into_iter()
        .find_map(|field| object.get(field).and_then(Value::as_array)?.first())?;
    let content = entry.get("content").or_else(|| entry.get("ct"))?.as_str()?;
    let id = rendered_memory_id(entry)?;
    let trust = entry
        .get("trust_status")
        .or_else(|| entry.get("verification_status"))
        .or_else(|| entry.get("vs"))
        .and_then(Value::as_str)
        .unwrap_or("advisory");
    Some(format!(
        "### Relevant memory\n- {content}\n- Memory: `{id}` ({trust})"
    ))
}

fn remove_rendered_workflow_memory(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for key in ["memory_highlights", "memories", "mh", "mm"] {
                object.remove(key);
            }
            for child in object.values_mut() {
                remove_rendered_workflow_memory(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove_rendered_workflow_memory(item);
            }
        }
        _ => {}
    }
}

fn remove_memory_derived_workflow_summaries(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for key in ["overview", "ov", "rationale", "ra"] {
                object.remove(key);
            }
            for child in object.values_mut() {
                remove_memory_derived_workflow_summaries(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove_memory_derived_workflow_summaries(item);
            }
        }
        _ => {}
    }
}

#[derive(Debug)]
struct MemoryAttributionClaim {
    retrieval_id: String,
    disposition: AccessDisposition,
    access_ids: Vec<MemoryAccessId>,
}

fn tool_attempts_memory_retrieval(tool_name: &str, arguments: &Value) -> bool {
    match tool_name {
        "search_memory" | "get_task_memory" => true,
        "recall" => matches!(
            arguments["mode"]
                .as_str()
                .unwrap_or(AGENT_RECALL_MODE_DEFAULT),
            "search" | "task"
        ),
        _ => false,
    }
}

fn extract_attributable_memories(
    payload: &Value,
    workspace_id: &str,
    tool_name: &str,
) -> Option<Vec<RetrievedMemory>> {
    let values = payload
        .get("memory_highlights")
        .or_else(|| payload.get("memories"))?
        .as_array()?;
    let mut memories = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        if value.get("source_tier").and_then(Value::as_str) == Some("organization")
            || value.get("memory_tier").and_then(Value::as_str) == Some("organization")
        {
            continue;
        }
        let wire_id = value
            .get("id")
            .or_else(|| value.get("memory_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())?;
        let repository_prefix = format!("repository:{workspace_id}:");
        let id = if let Some(local_id) = wire_id.strip_prefix(&repository_prefix) {
            if local_id.is_empty() {
                continue;
            }
            local_id
        } else if wire_id.starts_with("repository:") || wire_id.starts_with("organization:") {
            continue;
        } else {
            wire_id
        };
        let item_workspace = value
            .get("workspace_id")
            .or_else(|| value.get("workspace"))
            .and_then(Value::as_str)
            .unwrap_or(workspace_id);
        if item_workspace != workspace_id || !seen.insert(id.to_string()) {
            continue;
        }
        let inclusion_reason = value
            .get("inclusion_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                format!("{tool_name} selected this repository memory for the requested retrieval")
            });
        memories.push(RetrievedMemory {
            memory_id: MemoryId {
                workspace_id: workspace_id.to_string(),
                ulid: id.to_string(),
            },
            inclusion_reason,
        });
    }
    Some(memories)
}

fn attach_memory_attribution_diagnostic(payload: &mut Value, error: &str) {
    if let Some(object) = payload.as_object_mut() {
        object.insert(
            "memory_attribution".to_string(),
            json!({
                "status": "unavailable",
                "error": truncate_text_value(error, 240),
            }),
        );
    }
}

fn replace_wrapped_tool_payload(response: &mut Value, payload: &Value) {
    let Some(text) = response
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .and_then(|items| items.first_mut())
        .and_then(|item| item.get_mut("text"))
    else {
        return;
    };
    *text = Value::String(serde_json::to_string(payload).unwrap_or_else(|_| payload.to_string()));
}

fn result_contains_recorded_memory_attribution(result: &Result<Value, (i32, String)>) -> bool {
    result
        .as_ref()
        .ok()
        .and_then(unwrap_tool_text_json)
        .and_then(|payload| payload.get("memory_attribution").cloned())
        .and_then(|attribution| attribution.get("status").cloned())
        .and_then(|status| status.as_str().map(ToString::to_string))
        .as_deref()
        == Some("recorded")
}

fn result_summary_for_attribution(result: &Result<Value, (i32, String)>) -> String {
    match result {
        Ok(_) => "memory retrieval completed".to_string(),
        Err((_, message)) => truncate_text_value(message, 240),
    }
}

fn parse_memory_attribution_claim(arguments: &Value) -> Option<MemoryAttributionClaim> {
    let value = arguments.get("memory_attribution")?.as_object()?;
    let retrieval_id = value.get("retrieval_id")?.as_str()?.trim().to_string();
    if retrieval_id.is_empty() {
        return None;
    }
    let disposition = match value.get("disposition")?.as_str()? {
        "used" => AccessDisposition::Used,
        "not_used" => AccessDisposition::NotUsed,
        _ => return None,
    };
    let access_ids = value
        .get("access_ids")?
        .as_array()?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| MemoryAccessId(value.to_string()))
        })
        .collect::<Option<Vec<_>>>()?;
    if access_ids.is_empty() {
        return None;
    }
    Some(MemoryAttributionClaim {
        retrieval_id,
        disposition,
        access_ids,
    })
}

fn validate_memory_attribution_arguments(
    tool_name: &str,
    arguments: &Value,
) -> Result<(), (i32, String)> {
    if arguments.get("memory_attribution").is_none() {
        return Ok(());
    }
    let terminal_tool = tool_name == "record_workflow_outcome"
        || (tool_name == "remember" && arguments["kind"].as_str() == Some("outcome"));
    if !terminal_tool || arguments["dry_run"].as_bool().unwrap_or(false) {
        return Err((
            -32602,
            "memory_attribution is accepted only on a non-dry-run workflow outcome".to_string(),
        ));
    }
    if parse_memory_attribution_claim(arguments).is_none() {
        return Err((
            -32602,
            "memory_attribution requires a non-empty retrieval_id, at least one exact access_id, and disposition 'used' or 'not_used'"
                .to_string(),
        ));
    }
    Ok(())
}

fn object_get<'a>(object: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| object.get(*key))
}

fn build_tool_result_summary(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    let mut lines = Vec::new();
    let overview = object_get(object, &["overview", "ov"])
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|item| !item.is_empty());

    if overview.is_none() {
        if let Some(scenario) = object_get(object, &["scenario", "sn"])
            .and_then(|item| item.as_str())
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            lines.push(format!("- Scenario: {}", truncate_text_value(scenario, 96)));
        } else if let Some(query) = object_get(object, &["query", "q"])
            .and_then(|item| item.as_str())
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            lines.push(format!("- Query: {}", truncate_text_value(query, 96)));
        }
    }

    if let Some(overview) = overview {
        lines.push(format!(
            "- Overview: {}",
            truncate_text_value(overview, MARKDOWN_OVERVIEW_CHARS)
        ));
    }

    // How far to trust the answer, and what to grep for when it is not sure.
    if let Some(confidence) = object_get(object, &["confidence", "cf"]).and_then(Value::as_object) {
        if let Some(level) = object_get(confidence, &["level", "lv"]).and_then(Value::as_str) {
            let reason = object_get(confidence, &["reason", "r"])
                .and_then(Value::as_str)
                .map(|reason| format!(" — {}", truncate_text_value(reason, 140)))
                .unwrap_or_default();
            lines.push(format!("- Confidence: {level}{reason}"));
        }
        let search_ran = object_get(object, &["search_fallback"]).is_some();
        if let Some(fallback) = confidence.get("fallback").and_then(Value::as_str) {
            if !search_ran {
                lines.push(format!(
                    "- If unsure: `{}`",
                    truncate_text_value(fallback, 120)
                ));
            }
        }
    }

    if let Some(line) = object_get(object, &["index"]).and_then(markdown_index_line) {
        lines.push(line);
    }
    if let Some(file) = first_result_file(object) {
        lines.push(format!("- Top file: `{}`", file));
    }

    if let Some(symbol) = first_result_symbol(object) {
        lines.push(format!("- Top symbol: `{}`", symbol));
    }

    // Governing doc sections returned beside the code (`prepare_change`).
    for doc in object_get(object, &["docs"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .take(3)
    {
        let file = object_get(doc, &["file", "f"]).and_then(Value::as_str);
        let section = object_get(doc, &["symbol", "s", "label"]).and_then(Value::as_str);
        if let (Some(file), Some(section)) = (file, section) {
            lines.push(format!(
                "- Governing doc: `{}` § {}",
                file,
                truncate_text_value(section, 80)
            ));
        }
    }

    if let Some(git_summary) = git_intelligence_summary(object) {
        lines.push(format!("- Git history: {git_summary}"));
    }

    lines.extend(health_summary_lines(object));

    if let Some(contract) =
        object_get(object, &["agent_retrieval_contract", "arc"]).and_then(|item| item.as_object())
    {
        if let Some(next_action) = object_get(contract, &["next_action", "na"])
            .and_then(|item| item.as_str())
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            lines.push(format!(
                "- Next action: {}",
                truncate_text_value(next_action, 96)
            ));
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

fn git_intelligence_summary(object: &serde_json::Map<String, Value>) -> Option<String> {
    let git = git_intelligence_presentation(object)?;
    let metadata = git.get("metadata").or_else(|| {
        git.get("impact_advisory")
            .and_then(|advisory| advisory.get("metadata"))
    })?;
    let family = if git.get("secondary_ranking_evidence").is_some() {
        "file_history_availability"
    } else {
        "co_change_availability"
    };
    let availability = metadata
        .get(family)
        .or_else(|| metadata.get("availability"))?
        .as_str()?;
    if availability != "available" {
        return Some(format!("{availability}; signals suppressed."));
    }

    let window = metadata
        .get("window_commits")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let evidence_count = git
        .get("secondary_ranking_evidence")
        .and_then(Value::as_array)
        .map(Vec::len);
    let partner_count = git
        .get("impact_advisory")
        .and_then(|advisory| advisory.get("missing_cochange_partners"))
        .and_then(Value::as_array)
        .map(Vec::len);
    let detail = match (evidence_count, partner_count) {
        (Some(count), _) => format!("{count} ranked pivot evidence item(s)"),
        (_, Some(count)) => format!("{count} missing co-change partner(s)"),
        _ => "no applicable presentation evidence".to_string(),
    };
    let qualification = if metadata.get("availability").and_then(Value::as_str) == Some("degraded")
    {
        " Other history families are degraded."
    } else {
        ""
    };
    Some(format!(
        "available across {window} commit(s); {detail}.{qualification}"
    ))
}

/// Markdown lines for the `health` section, bounded to what a reader can act
/// on: the ranked files with their evidence, then the untested changed files.
///
/// Each line restates the score's own summary, which already names the band,
/// the score and the heaviest facts, so the markdown render never reduces a
/// score to a bare number
/// (`docs/architecture/2026-08-13-health-engine.md`, § "Component boundary").
/// An unavailable section renders one honest line rather than silence, so an
/// agent can tell "no risk found" from "nothing was measured".
fn health_summary_lines(object: &serde_json::Map<String, Value>) -> Vec<String> {
    /// Files named in the markdown summary. The structured payload carries the
    /// rest; a summary that lists ten files stops being a summary.
    const MAX_SUMMARY_FILES: usize = 3;
    /// Untested changed files named in the markdown summary.
    const MAX_SUMMARY_UNTESTED: usize = 3;

    let Some(health) = health_presentation(object).and_then(Value::as_object) else {
        return Vec::new();
    };

    let mut lines = Vec::new();
    // Read through `object_get`: the dense wire format rewrites `files` and
    // `truncated`, and the summary must render identically under both formats.
    let files = object_get(health, &["files", "fs"]).and_then(Value::as_array);
    match files {
        Some(files) if !files.is_empty() => {
            for file in files.iter().take(MAX_SUMMARY_FILES) {
                let Some(path) = file.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let Some(summary) = file
                    .get("defect_risk")
                    .and_then(Value::as_object)
                    .and_then(|risk| object_get(risk, &["summary", "sm"]))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                lines.push(format!("- Health: `{path}` — {summary}"));
            }
            let hidden = files.len().saturating_sub(MAX_SUMMARY_FILES)
                + object_get(health, &["truncated", "tr"])
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
            if hidden > 0 {
                lines.push(format!("- Health: {hidden} further file(s) not shown."));
            }
        }
        _ => {
            if let Some(reason) = health.get("unavailable_reason").and_then(Value::as_str) {
                lines.push(format!("- Health: {reason}."));
            }
        }
    }

    // The PostToolUse edit warning, first: it is the line the reader is meant
    // to act on. Bounds are enforced at selection, so this only renders.
    if let Some(warnings) = health.get("warnings").and_then(Value::as_array) {
        for warning in warnings {
            let (Some(path), Some(band), Some(top_fact)) = (
                warning.get("path").and_then(Value::as_str),
                warning.get("band").and_then(Value::as_str),
                warning.get("top_fact").and_then(Value::as_str),
            ) else {
                continue;
            };
            let Some(score) = warning.get("score_per_mille").and_then(Value::as_u64) else {
                continue;
            };
            lines.push(format!(
                "- Health warning: `{path}` is in this repository's riskiest decile — defect risk {band} ({score}/1000), {top_fact}."
            ));
        }
    }

    if let Some(untested) = health.get("untested_changes").and_then(Value::as_array) {
        let paths: Vec<&str> = untested
            .iter()
            .filter_map(|entry| entry.get("path").and_then(Value::as_str))
            .take(MAX_SUMMARY_UNTESTED)
            .collect();
        if !paths.is_empty() {
            let extra = untested.len().saturating_sub(paths.len());
            let suffix = if extra > 0 {
                format!(" (+{extra} more)")
            } else {
                String::new()
            };
            lines.push(format!(
                "- Untested change: no edge-linked tests for {}{suffix}.",
                paths
                    .iter()
                    .map(|path| format!("`{path}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }

    lines
}

fn health_presentation<'a>(object: &'a serde_json::Map<String, Value>) -> Option<&'a Value> {
    object_get(object, &["health", "hlth"]).or_else(|| {
        object
            .get("structured_payload")
            .and_then(Value::as_object)
            .and_then(|payload| object_get(payload, &["health", "hlth"]))
    })
}

fn git_intelligence_presentation<'a>(
    object: &'a serde_json::Map<String, Value>,
) -> Option<&'a Value> {
    object.get("git_intelligence").or_else(|| {
        object
            .get("structured_payload")
            .and_then(Value::as_object)
            .and_then(|payload| payload.get("git_intelligence"))
    })
}

fn first_result_file(object: &serde_json::Map<String, Value>) -> Option<String> {
    [
        "pivots",
        "context",
        "primary_files",
        "pf",
        "edit_files",
        "efi",
        "supporting_files",
        "sfi",
        "likely_entrypoints",
        "le",
        "plausible_entrypoints",
        "pe",
        "execution_path",
        "ep",
        "plausible_paths",
        "pp",
        "guards",
        "gd",
        "side_effects",
        "sx",
        "failure_branches",
        "fb",
        "candidate_spans",
        "ps",
        "affected_callers",
        "ac",
        "affected_dependencies",
        "ad",
        "relevant_docs",
        "rd",
        "changed_files",
        "cf",
        "files",
        "fs",
        "key_files",
        "kf",
        "tests",
        "ts",
        "extracted_files",
        "ef",
        "changed_symbols",
        "cs",
    ]
    .iter()
    .find_map(|key| {
        object
            .get(*key)
            .and_then(|item| item.as_array())
            .and_then(|items| items.first())
            .and_then(first_item_file)
    })
}

fn first_result_symbol(object: &serde_json::Map<String, Value>) -> Option<String> {
    [
        "pivots",
        "context",
        "symbols",
        "sy",
        "likely_entrypoints",
        "le",
        "plausible_entrypoints",
        "pe",
        "execution_path",
        "ep",
        "plausible_paths",
        "pp",
        "guards",
        "gd",
        "side_effects",
        "sx",
        "failure_branches",
        "fb",
        "candidate_spans",
        "ps",
        "affected_callers",
        "ac",
        "affected_dependencies",
        "ad",
        "active_symbols",
        "as",
        "key_symbols",
        "ks",
        "suspects",
        "su",
        "related_symbols",
        "ry",
        "changed_symbols",
        "cs",
        "notable_symbols",
        "no",
    ]
    .iter()
    .find_map(|key| {
        object
            .get(*key)
            .and_then(|item| item.as_array())
            .and_then(|items| items.first())
            .and_then(first_item_symbol)
    })
}

fn first_item_file(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    value
        .get("file")
        .or_else(|| value.get("from_file"))
        .or_else(|| value.get("to_file"))
        .or_else(|| value.get("frf"))
        .or_else(|| value.get("tof"))
        .or_else(|| value.get("f"))
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToString::to_string)
}

fn first_item_symbol(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    value
        .get("symbol")
        .or_else(|| value.get("from_symbol"))
        .or_else(|| value.get("to_symbol"))
        .or_else(|| value.get("frs"))
        .or_else(|| value.get("tos"))
        .or_else(|| value.get("s"))
        .and_then(|item| item.as_str())
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToString::to_string)
}

#[cfg(test)]
#[path = "mcp_schema_tests/workflow_memory_canonical.rs"]
mod workflow_memory_canonical;
