use super::{
    bundle_from_task, emit_standard_events, Pivot, WorkflowBundle, WorkflowEventSink,
    WorkflowRequest,
};
use lattice_core::intelligence::TaskBundle;
use lattice_core::query::ContextCapsule;
use serde::Serialize;

/// Compose the redesigned `prepare_change` bundle from ranked graph context,
/// memory evidence, event episodes, working-memory metadata, and verification
/// commands.
pub fn run(
    workspace_id: &str,
    request: &WorkflowRequest,
    task: &TaskBundle,
    capsule: &ContextCapsule,
    sink: &mut dyn WorkflowEventSink,
) -> WorkflowBundle {
    emit_standard_events(sink, "prepare_change");
    bundle_from_task(workspace_id, request, task, capsule)
}

/// The `prepare_change` answer: the code bundle plus the governing doc
/// sections, ranked by the docs ranker and kept apart from the code pivots so
/// an agent reads them as "how it must work" next to "where it is".
#[derive(Debug, Clone, Serialize)]
pub struct PrepareChangeAnswer {
    #[serde(flatten)]
    pub bundle: WorkflowBundle,
    /// Governing doc sections (architecture, functional spec, manual), best first.
    pub docs: Vec<Pivot>,
    /// How sure the answer is and why; a grep fallback when it is not.
    pub confidence: serde_json::Value,
    /// The search Lattice ran because the answer is not sure, and its result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search_fallback: Option<serde_json::Value>,
}
