// ABOUTME: JSON API route handlers for pipeline submission, status, cancellation, and events.
// ABOUTME: Provides the /api/* endpoints consumed by HTMX and external clients.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use smasher_attractor::dot::parser;
use smasher_attractor::events::PipelineEvent;
use smasher_attractor::graph;
use smasher_attractor::lint::LintRunner;
use smasher_attractor::rendering::{
    CachedRenderer, GraphRenderer, NodeExecutionStatus, RenderFormat, StatusGraphvizRenderer,
};
use smasher_attractor::state::{Checkpoint, RunStatus};
use smasher_attractor::transforms;

use crate::error::WebError;
use crate::sse;
use crate::state::{AppState, RunSummary};

// Test-only imports
#[cfg(test)]
use chrono::Utc;
#[cfg(test)]
use smasher_attractor::events::{PipelineEventEmitter, PipelineEventLog};
#[cfg(test)]
use smasher_attractor::http_interviewer::HttpInterviewer;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
#[cfg(test)]
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Request / Response types
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SubmitRequest {
    pub dot_source: String,
    #[serde(default)]
    pub variables: HashMap<String, String>,
    pub model: Option<String>,
    /// Provider for the run-wide `model`; the server default when omitted.
    pub provider: Option<String>,
    /// Per-node model/provider overrides, keyed by node id. Each node defaults
    /// to the pipeline-wide `model`/the server's default provider unless listed here.
    #[serde(default)]
    pub node_overrides: HashMap<String, transforms::NodeOverride>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SubmitResponse {
    pub run_id: String,
    pub status: String,
    pub run_working_dir: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ListRunsResponse {
    pub runs: Vec<RunSummary>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CancelResponse {
    pub success: bool,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteRunsRequest {
    pub run_ids: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteRunsResponse {
    pub deleted: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TokenResponse {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResumeResponse {
    pub run_id: String,
    pub status: String,
    pub resumed_from_node: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CandidateResponse {
    pub candidate_id: String,
    pub screenshot_url: String,
    pub bundle_url: Option<String>,
    pub manifest: serde_json::Value,
    pub scorecard: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CandidatesResponse {
    pub candidates: Vec<CandidateResponse>,
}

#[derive(Debug, Serialize)]
pub struct WorkflowsResponse {
    pub workflows: Vec<crate::workflows::WorkflowSummary>,
    pub available_target_dirs: Vec<String>,
}

/// A single recorded gallery-gate decision, JSON-shaped from
/// `crate::decision_history::GalleryDecision`.
#[derive(Debug, Serialize, Deserialize)]
pub struct DecisionResponse {
    pub node_id: String,
    pub selected: Vec<String>,
    pub decision: String,
    pub comments: HashMap<String, String>,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ListDecisionsResponse {
    pub decisions: Vec<DecisionResponse>,
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/runs", post(submit_pipeline).get(list_runs))
        .route("/api/runs/delete", post(delete_runs))
        .route("/api/runs/{id}", get(get_run))
        .route("/api/runs/{id}/events", get(events_stream))
        .route("/api/runs/{id}/cancel", post(cancel_run))
        .route("/api/runs/{id}/resume", post(resume_run))
        .route("/api/runs/{id}/tokens", get(get_tokens))
        .route("/api/runs/{id}/graph", get(render_graph))
        .route("/api/runs/{id}/steps", get(run_steps))
        .route("/api/runs/{id}/candidates", get(list_candidates))
        .route("/api/runs/{id}/decisions", get(list_decisions))
        .route("/api/graph/nodes", post(list_graph_nodes))
        .route("/api/workflows", get(list_workflows))
        .route("/api/workflows/{id}/run", post(run_workflow))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".into(),
    })
}

#[derive(Debug, Deserialize)]
struct GraphNodesRequest {
    dot_source: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphNodeSummary {
    id: String,
    node_type: String,
    label: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GraphNodesResponse {
    nodes: Vec<GraphNodeSummary>,
}

/// Parses and resolves `dot_source` and returns its nodes (id, type, label) so the
/// dashboard can render a per-node model/provider override row for each one before
/// a run is submitted. Does not lint or execute the graph — a pipeline with lint
/// errors still returns its node list here so the override UI stays usable while
/// the DOT is being edited.
async fn list_graph_nodes(
    Json(req): Json<GraphNodesRequest>,
) -> Result<Json<GraphNodesResponse>, WebError> {
    let dot_graph = parser::parse(&req.dot_source)?;
    let resolved = graph::resolve(&dot_graph)?;

    let nodes = resolved
        .nodes
        .iter()
        .map(|node| GraphNodeSummary {
            id: node.id.clone(),
            node_type: smasher_attractor::stylesheet::node_type_name(&node.node_type).to_string(),
            label: node.label.clone(),
        })
        .collect();

    Ok(Json(GraphNodesResponse { nodes }))
}

/// The model and provider a run uses. Without a `provider` the server defaults apply
/// (and a bare `model` is taken as-is). With one, the pair must belong together; a
/// provider with no `model` gets its default, or is rejected if it has none (Ollama).
fn resolve_run_model(
    state: &AppState,
    model: Option<String>,
    provider: Option<String>,
) -> Result<(String, Option<String>), WebError> {
    let defaults = state.llm_defaults();
    let Some(provider_name) = provider else {
        return Ok((model.unwrap_or(defaults.model), defaults.provider));
    };
    let provider: smasher_llm::types::Provider = provider_name
        .parse()
        .map_err(|e: String| WebError::BadRequest(e))?;
    let model = match model {
        Some(model) => model,
        None => smasher_llm::types::catalog::default_model_for(provider)
            .map(str::to_string)
            .ok_or_else(|| {
                WebError::BadRequest(format!("provider {provider} needs an explicit model"))
            })?,
    };
    smasher_llm::types::catalog::validate_pair(provider, &model).map_err(WebError::BadRequest)?;
    Ok((model, Some(provider.to_string())))
}

/// Shared by `submit_pipeline` (raw pasted DOT, `workflow_id: None`) and
/// `run_workflow` (an on-disk workflow's own `.dot`, `workflow_id: Some(id)`)
/// -- parse/resolve/lint/launch/record is identical either way, only where
/// `dot_source` came from and whether the run is associated with a workflow
/// differ.
async fn launch_and_record(
    state: &AppState,
    dot_source: String,
    variables: HashMap<String, String>,
    model: Option<String>,
    provider: Option<String>,
    node_overrides: HashMap<String, transforms::NodeOverride>,
    workflow_id: Option<String>,
) -> Result<Json<SubmitResponse>, WebError> {
    // Parse and resolve the graph.
    let dot_graph = parser::parse(&dot_source)?;
    let mut resolved = graph::resolve(&dot_graph)?;

    let mut variables = variables;
    let (model, provider) = resolve_run_model(state, model, provider)?;
    variables.insert("model".into(), model.clone());

    transforms::apply_node_overrides(&mut resolved, &node_overrides);
    transforms::apply_transforms(&mut resolved, &variables, None);

    // Lint the resolved graph and reject pipelines with errors.
    let lint_report = LintRunner::with_builtins().run(&resolved);
    if lint_report.has_errors() {
        let msgs: Vec<String> = lint_report
            .errors()
            .iter()
            .map(|d| d.message.clone())
            .collect();
        return Err(WebError::BadRequest(format!(
            "Pipeline lint errors: {}",
            msgs.join("; ")
        )));
    }

    let record = crate::run_launch::launch_pipeline(
        state,
        crate::run_launch::LaunchConfig {
            graph: resolved,
            dot_source,
            variables,
            model,
            provider,
            resume_info: None,
            workflow_id,
            use_checkpointing: true,
        },
    )
    .await?;

    let run_id = record.id.clone();
    let run_working_dir = record.run_working_dir.clone().unwrap_or_default();

    {
        let mut runs = state.runs.write().await;
        runs.insert(run_id.clone(), record);
    }

    // Return the run working directory as a relative path from the project working dir.
    let relative_working_dir = std::path::Path::new(&run_working_dir)
        .strip_prefix(&state.data_dir)
        .map(|p| p.display().to_string())
        .unwrap_or(run_working_dir);

    Ok(Json(SubmitResponse {
        run_id,
        status: "Running".into(),
        run_working_dir: Some(relative_working_dir),
    }))
}

async fn submit_pipeline(
    State(state): State<AppState>,
    Json(req): Json<SubmitRequest>,
) -> Result<Json<SubmitResponse>, WebError> {
    launch_and_record(
        &state,
        req.dot_source,
        req.variables,
        req.model,
        req.provider,
        req.node_overrides,
        None,
    )
    .await
}

#[derive(Debug, Default, Deserialize)]
pub struct RunWorkflowRequest {
    #[serde(default)]
    pub variables: HashMap<String, String>,
    pub model: Option<String>,
    /// Provider for the run-wide `model`; the server default when omitted.
    pub provider: Option<String>,
    #[serde(default)]
    pub node_overrides: HashMap<String, transforms::NodeOverride>,
}

/// Launches a run of a workflow's current on-disk `.dot` file, read fresh
/// (not a client-supplied copy -- the SPA has no reason to hold a stale/
/// editable copy of a workflow just to run it, unlike the paste-a-DOT-file
/// `/api/runs` form). Mirrors `routes::pages::workflow_run`'s HTMX
/// equivalent, minus its HX-Redirect-to-workflow-detail-page behavior --
/// the SPA has no workflow detail page, only a run detail page, so this
/// returns the same `SubmitResponse` shape `POST /api/runs` does and lets
/// the caller navigate to `/runs/{run_id}` itself.
async fn run_workflow(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RunWorkflowRequest>,
) -> Result<Json<SubmitResponse>, WebError> {
    let workflow = crate::workflows::resolve_workflow(&state.workflow_dirs, &id)
        .ok_or_else(|| WebError::NotFound(format!("workflow {id}")))?;
    let dot_source = std::fs::read_to_string(&workflow.path)?;

    launch_and_record(
        &state,
        dot_source,
        req.variables,
        req.model,
        req.provider,
        req.node_overrides,
        Some(id),
    )
    .await
}

async fn list_runs(State(state): State<AppState>) -> Json<ListRunsResponse> {
    let runs = state.runs.read().await;
    let mut summaries: Vec<RunSummary> = runs.values().map(|r| r.to_summary()).collect();
    summaries.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    Json(ListRunsResponse { runs: summaries })
}

async fn get_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<RunSummary>, WebError> {
    let runs = state.runs.read().await;
    let record = runs
        .get(&id)
        .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;
    Ok(Json(record.to_summary()))
}

async fn events_stream(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<
    axum::response::sse::Sse<
        impl futures::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    WebError,
> {
    let runs = state.runs.read().await;
    let record = runs
        .get(&id)
        .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;

    // The history so far and a subscription to everything after it, taken together
    // under the emitter's lock: each event is in exactly one of the two.
    let (history, mut rx) = record.emitter.subscribe_with_history();

    // Build a stream that yields historical events first, then continues with live events.
    let stream = async_stream::stream! {
        // Yield all historical events first
        for event in history {
            let sse_event = sse::to_sse_event(&event);
            yield Ok(sse_event);
        }

        // Then switch to draining the live broadcast subscription.
        // Terminate on PipelineCompleted or PipelineAborted (or channel close).
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let is_terminal = matches!(
                        event,
                        PipelineEvent::PipelineCompleted { .. }
                        | PipelineEvent::PipelineAborted { .. }
                    );

                    let sse_event = sse::to_sse_event(&event);
                    yield Ok(sse_event);

                    if is_terminal {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(missed = n, "SSE subscriber lagged behind");
                    // Continue receiving — we just missed some events.
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    break;
                }
            }
        }
    };

    Ok(axum::response::sse::Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default()))
}

async fn cancel_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CancelResponse>, WebError> {
    let runs = state.runs.read().await;
    let record = runs
        .get(&id)
        .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;

    if record.status != RunStatus::Running {
        return Ok(Json(CancelResponse {
            success: false,
            status: format!("{:?}", record.status),
        }));
    }

    record.cancellation.cancel();
    drop(runs);

    // The run's own task records how it stopped once the engine notices the
    // cancel, a few milliseconds later. Answer only then, so this reply and any
    // read after it agree, instead of a read still seeing `Running`.
    let deadline = tokio::time::Instant::now() + CANCEL_SETTLE_TIMEOUT;
    loop {
        let status = state.runs.read().await.get(&id).map(|r| r.status.clone());
        match status {
            Some(RunStatus::Running) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(CANCEL_SETTLE_POLL).await;
            }
            // Still running at the deadline: the cancel stands, and the status says
            // so truthfully; the run aborts when the engine next checks.
            Some(status) => {
                return Ok(Json(CancelResponse {
                    success: true,
                    status: format!("{status:?}"),
                }));
            }
            None => return Err(WebError::NotFound(format!("run {id}"))),
        }
    }
}

/// Permanently deletes finished runs: each run's `{data_dir}/artifacts/<id>/`
/// tree and its in-memory record. The whole batch is checked first (every id
/// a safe path component, known, and not running), so a refused request
/// deletes nothing.
async fn delete_runs(
    State(state): State<AppState>,
    Json(req): Json<DeleteRunsRequest>,
) -> Result<Json<DeleteRunsResponse>, WebError> {
    if req.run_ids.is_empty() {
        return Err(WebError::BadRequest(
            "run_ids must name at least one run".into(),
        ));
    }
    // A rehydrated record's id comes from its manifest, so never trust it as
    // a path component; "." would name the artifacts dir itself.
    if let Some(bad) = req
        .run_ids
        .iter()
        .find(|id| !crate::candidates::valid_id(id) || id.as_str() == ".")
    {
        return Err(WebError::BadRequest(format!("invalid run id: {bad:?}")));
    }

    // Held across the checks and the removal so no run starts or resumes
    // under an id between being checked and being deleted.
    let mut runs = state.runs.write().await;
    for id in &req.run_ids {
        let record = runs
            .get(id)
            .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;
        if record.status == RunStatus::Running {
            return Err(WebError::Conflict(format!(
                "run {id} is still running; cancel it before deleting"
            )));
        }
    }

    let artifacts_dir = std::path::Path::new(&state.data_dir).join("artifacts");
    let mut deleted = Vec::with_capacity(req.run_ids.len());
    for id in req.run_ids {
        if deleted.contains(&id) {
            continue;
        }
        let run_dir = artifacts_dir.join(&id);
        let removed = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(run_dir))
            .await
            .map_err(|e| WebError::Internal(format!("delete task failed: {e}")))?;
        match removed {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(WebError::Internal(format!(
                    "failed to delete run {id} (deleted so far: {deleted:?}): {e}"
                )));
            }
        }
        runs.remove(&id);
        deleted.push(id);
    }

    Ok(Json(DeleteRunsResponse { deleted }))
}

/// How long a cancel waits for the run to record that it stopped.
const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_SETTLE_POLL: Duration = Duration::from_millis(5);

async fn resume_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ResumeResponse>, WebError> {
    // Look up the existing run record to get its checkpoint and graph.
    let (dot_source, graph, variables, checkpoint_json, workflow_id) = {
        let runs = state.runs.read().await;
        let record = runs
            .get(&id)
            .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;

        // Only completed or failed runs can be resumed.
        match record.status {
            RunStatus::Completed | RunStatus::Failed | RunStatus::Aborted => {}
            _ => {
                return Err(WebError::BadRequest(format!(
                    "run {id} is still {:?} and cannot be resumed",
                    record.status
                )));
            }
        }

        // Read the checkpoint from disk using the run's working directory.
        let run_dir = record
            .run_working_dir
            .as_ref()
            .ok_or_else(|| WebError::Internal("run has no working directory".into()))?;

        let cp_path = std::path::Path::new(run_dir)
            .join("checkpoints")
            .join("checkpoint.json");

        let cp_json = std::fs::read_to_string(&cp_path).map_err(|e| {
            WebError::Internal(format!(
                "cannot read checkpoint at {}: {e}",
                cp_path.display()
            ))
        })?;

        (
            record.dot_source.clone(),
            record.graph.clone(),
            record.variables.clone(),
            cp_json,
            record.workflow_id.clone(),
        )
    };

    let checkpoint = Checkpoint::from_json(&checkpoint_json)
        .map_err(|e| WebError::Internal(format!("invalid checkpoint: {e}")))?;

    let resumed_from_node = checkpoint.current_node.clone();

    let defaults = state.llm_defaults();
    let model = variables.get("model").cloned().unwrap_or(defaults.model);
    let provider = defaults.provider;

    let record = crate::run_launch::launch_pipeline(
        &state,
        crate::run_launch::LaunchConfig {
            graph,
            dot_source,
            variables,
            model,
            provider,
            resume_info: Some(crate::run_launch::ResumeInfo {
                checkpoint,
                checkpoint_dir: std::path::PathBuf::new(),
            }),
            workflow_id,
            use_checkpointing: true,
        },
    )
    .await?;

    let run_id = record.id.clone();

    {
        let mut runs = state.runs.write().await;
        runs.insert(run_id.clone(), record);
    }

    Ok(Json(ResumeResponse {
        run_id,
        status: "Running".into(),
        resumed_from_node,
    }))
}

async fn get_tokens(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<TokenResponse>, WebError> {
    let runs = state.runs.read().await;
    let record = runs
        .get(&id)
        .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;
    Ok(Json(TokenResponse {
        input_tokens: record.input_tokens.load(Ordering::Relaxed),
        output_tokens: record.output_tokens.load(Ordering::Relaxed),
    }))
}

async fn render_graph(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<axum::response::Response, WebError> {
    use axum::response::IntoResponse;

    // Copy what the render needs and release the `runs` lock before awaiting
    // Graphviz. Holding a read lock across the `dot` subprocess let a queued
    // writer (a run starting or finishing) block every other handler behind
    // it on tokio's write-preferring RwLock, which stalled question answers
    // (#34).
    let (graph, events) = {
        let runs = state.runs.read().await;
        let record = runs
            .get(&id)
            .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;
        (record.graph.clone(), record.event_log.events())
    };

    // Build node status map from event log.
    let mut statuses: HashMap<String, NodeExecutionStatus> = HashMap::new();

    for event in &events {
        match event {
            PipelineEvent::NodeStarted { node_id, .. } => {
                statuses.insert(node_id.clone(), NodeExecutionStatus::Running);
            }
            PipelineEvent::NodeCompleted { node_id, .. } => {
                statuses.insert(node_id.clone(), NodeExecutionStatus::Done);
            }
            PipelineEvent::NodeFailed { node_id, .. } => {
                statuses.insert(node_id.clone(), NodeExecutionStatus::Failed);
            }
            _ => {}
        }
    }

    let renderer = StatusGraphvizRenderer::new(statuses);
    let cached = CachedRenderer::new(renderer);
    let output = cached
        .render(&graph, RenderFormat::Svg)
        .await
        .map_err(|e| WebError::Internal(format!("graph render failed: {e}")))?;

    Ok((
        [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
        output.content,
    )
        .into_response())
}

#[derive(Debug, Serialize)]
struct StepNode {
    id: String,
    node_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[derive(Debug, Serialize)]
struct StepEdge {
    from: String,
    to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<i32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    loop_restart: bool,
}

#[derive(Debug, Serialize)]
struct StepsResponse {
    nodes: Vec<StepNode>,
    edges: Vec<StepEdge>,
}

/// The run's graph as nodes and edges in the editor-graph shape. Live and
/// rehydrated runs both carry their resolved graph on the record (rehydration
/// rebuilds it from `graph.dot`), so one code path serves both.
async fn run_steps(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<StepsResponse>, WebError> {
    let runs = state.runs.read().await;
    let record = runs
        .get(&id)
        .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;

    let nodes = record
        .graph
        .nodes
        .iter()
        .map(|node| StepNode {
            id: node.id.clone(),
            node_type: crate::routes::editor_api::node_type_to_str(&node.node_type).to_string(),
            label: node.label.clone(),
        })
        .collect();
    let edges = record
        .graph
        .edges
        .iter()
        .map(|edge| StepEdge {
            from: edge.from.clone(),
            to: edge.to.clone(),
            label: edge.label.clone(),
            priority: edge.priority,
            loop_restart: edge.loop_restart,
        })
        .collect();

    Ok(Json(StepsResponse { nodes, edges }))
}

async fn list_candidates(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CandidatesResponse>, WebError> {
    // Verify the run exists.
    {
        let runs = state.runs.read().await;
        if !runs.contains_key(&id) {
            return Err(WebError::NotFound(format!("run {id}")));
        }
    }

    // Scan for candidates using the existing candidates module.
    let artifacts_base = std::path::Path::new(&state.data_dir).join("artifacts");
    let summaries = crate::candidates::scan_candidates(&artifacts_base, &id);

    let candidates = summaries
        .into_iter()
        .map(|summary| {
            let scorecard =
                crate::candidates::read_scorecard(&artifacts_base, &id, &summary.candidate_id);
            CandidateResponse {
                candidate_id: summary.candidate_id,
                screenshot_url: summary.screenshot_url,
                bundle_url: summary.bundle_url,
                manifest: serde_json::to_value(&summary.manifest)
                    .unwrap_or(serde_json::Value::Null),
                scorecard: serde_json::to_value(&scorecard).unwrap_or(serde_json::Value::Null),
            }
        })
        .collect();

    Ok(Json(CandidatesResponse { candidates }))
}

async fn list_decisions(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ListDecisionsResponse>, WebError> {
    let runs = state.runs.read().await;
    let record = runs
        .get(&id)
        .ok_or_else(|| WebError::NotFound(format!("run {id}")))?;

    let events = record.event_log.events();
    let decisions = crate::decision_history::gallery_decisions(&events, &record.graph)
        .into_iter()
        .map(|d| DecisionResponse {
            node_id: d.node_id,
            selected: d.selected,
            decision: d.decision,
            comments: d.comments,
            timestamp: d.timestamp,
        })
        .collect();

    Ok(Json(ListDecisionsResponse { decisions }))
}

async fn list_workflows(State(state): State<AppState>) -> Json<WorkflowsResponse> {
    let workflows = crate::workflows::scan_workflows(&state.workflow_dirs);
    Json(WorkflowsResponse {
        workflows,
        available_target_dirs: state.workflow_dirs.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_state() -> AppState {
        let client = smasher_llm::client::Client::from_env();
        AppState::new(client, "test-model".into(), None, "/tmp".into(), vec![])
    }

    #[tokio::test]
    async fn health_returns_ok() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .uri("/api/health")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn list_runs_empty() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .uri("/api/runs")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: ListRunsResponse = serde_json::from_slice(&body).unwrap();
        assert!(parsed.runs.is_empty());
    }

    #[tokio::test]
    async fn get_run_not_found() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .uri("/api/runs/nonexistent")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cancel_run_not_found() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs/nonexistent/cancel")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn events_stream_not_found() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .uri("/api/runs/nonexistent/events")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn graph_not_found() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .uri("/api/runs/nonexistent/graph")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn submit_invalid_dot_returns_error() {
        let app = router().with_state(test_state());
        let body = serde_json::json!({
            "dot_source": "not a valid dot graph",
            "variables": {}
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn submit_valid_dot_creates_run() {
        let tmp = tempfile::tempdir().unwrap();
        let client = smasher_llm::client::Client::from_env();
        let state = AppState::new(
            client,
            "test-model".into(),
            None,
            tmp.path().display().to_string(),
            vec![],
        );
        let app = router().with_state(state.clone());
        let body = serde_json::json!({
            "dot_source": "digraph { start [shape=circle]; a [shape=box]; end [shape=doublecircle]; start -> a -> end }",
            "variables": {}
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: SubmitResponse = serde_json::from_slice(&body).unwrap();
        assert!(!parsed.run_id.is_empty());
        assert_eq!(parsed.status, "Running");

        // Verify per-run working directory is returned and contains the run ID.
        assert!(parsed.run_working_dir.is_some());
        let dir = parsed.run_working_dir.unwrap();
        assert!(dir.contains(&parsed.run_id));

        // Verify the run exists in state.
        let runs = state.runs.read().await;
        assert!(runs.contains_key(&parsed.run_id));
    }

    #[tokio::test]
    async fn run_workflow_launches_a_real_run_from_the_on_disk_dot_file() {
        let workflow_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            workflow_dir.path().join("hello.dot"),
            "digraph { start [shape=circle]; a [shape=box]; end [shape=doublecircle]; start -> a -> end }",
        )
        .unwrap();
        let id = crate::workflows::scan_workflows(&[workflow_dir.path().display().to_string()])
            .into_iter()
            .next()
            .unwrap()
            .id;

        let data_dir = tempfile::tempdir().unwrap();
        let client = smasher_llm::client::Client::from_env();
        let state = AppState::new(
            client,
            "test-model".into(),
            None,
            data_dir.path().display().to_string(),
            vec![workflow_dir.path().display().to_string()],
        );
        let app = router().with_state(state.clone());

        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/workflows/{id}/run"))
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: SubmitResponse = serde_json::from_slice(&body).unwrap();
        assert!(!parsed.run_id.is_empty());
        assert_eq!(parsed.status, "Running");

        // The run is associated with the workflow it was launched from --
        // this is the whole point of this endpoint over POST /api/runs.
        let runs = state.runs.read().await;
        let record = runs.get(&parsed.run_id).unwrap();
        assert_eq!(record.workflow_id, Some(id));
    }

    #[tokio::test]
    async fn run_workflow_unknown_id_returns_404() {
        let state = test_state();
        let app = router().with_state(state);

        let req = Request::builder()
            .method("POST")
            .uri("/api/workflows/no-such-id/run")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn submit_with_node_overrides_stamps_model_onto_the_named_node() {
        let tmp = tempfile::tempdir().unwrap();
        let client = smasher_llm::client::Client::from_env();
        let state = AppState::new(
            client,
            "test-model".into(),
            None,
            tmp.path().display().to_string(),
            vec![],
        );
        let app = router().with_state(state.clone());
        let body = serde_json::json!({
            "dot_source": "digraph { start [shape=circle]; a [shape=box]; end [shape=doublecircle]; start -> a -> end }",
            "variables": {},
            "node_overrides": {
                "a": {"model": "claude-opus-4", "provider": "anthropic"}
            }
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: SubmitResponse = serde_json::from_slice(&body).unwrap();

        let runs = state.runs.read().await;
        let record = runs.get(&parsed.run_id).unwrap();
        let node_a = record
            .graph
            .nodes
            .iter()
            .find(|n| n.id == "a")
            .expect("node 'a' should exist in the resolved graph");
        assert_eq!(
            node_a.attrs.get("model"),
            Some(&smasher_attractor::graph::NodeAttrValue::String(
                "claude-opus-4".to_string()
            ))
        );
        assert_eq!(
            node_a.attrs.get("provider"),
            Some(&smasher_attractor::graph::NodeAttrValue::String(
                "anthropic".to_string()
            ))
        );

        // Untouched nodes stay untouched.
        let start_node = record.graph.nodes.iter().find(|n| n.id == "start").unwrap();
        assert_eq!(start_node.attrs.get("model"), None);
    }

    #[tokio::test]
    async fn list_graph_nodes_returns_id_type_and_label_for_each_node() {
        let app = router().with_state(test_state());
        let body = serde_json::json!({
            "dot_source": "digraph { start [shape=circle]; a [label=\"Do a thing\"]; end [shape=doublecircle]; start -> a -> end }"
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/graph/nodes")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: GraphNodesResponse = serde_json::from_slice(&body).unwrap();

        assert_eq!(parsed.nodes.len(), 3);
        let node_a = parsed.nodes.iter().find(|n| n.id == "a").unwrap();
        assert_eq!(node_a.label.as_deref(), Some("Do a thing"));
    }

    #[tokio::test]
    async fn list_graph_nodes_rejects_invalid_dot() {
        let app = router().with_state(test_state());
        let body = serde_json::json!({ "dot_source": "not a valid dot graph" });
        let req = Request::builder()
            .method("POST")
            .uri("/api/graph/nodes")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Insert a RunRecord directly into state for handler testing.
    async fn insert_test_record(
        state: &AppState,
        id: &str,
        status: RunStatus,
    ) -> CancellationToken {
        let dot_graph = parser::parse("digraph { a -> b }").unwrap();
        let resolved = graph::resolve(&dot_graph).unwrap();
        let token = CancellationToken::new();
        let record = crate::state::RunRecord {
            id: id.into(),
            dot_source: "digraph { a -> b }".into(),
            graph: resolved,
            status,
            started_at: Utc::now(),
            completed_at: None,
            emitter: Arc::new(PipelineEventEmitter::default()),
            event_log: Arc::new(PipelineEventLog::new()),
            cancellation: token.clone(),
            interviewer: HttpInterviewer::new(),
            variables: HashMap::new(),
            error: None,
            input_tokens: Arc::new(AtomicU64::new(0)),
            output_tokens: Arc::new(AtomicU64::new(0)),
            run_working_dir: Some("/srv/project/artifacts/test-run-1".into()),
            workflow_id: None,
        };
        state.runs.write().await.insert(id.into(), record);
        token
    }

    // Backlog #45: a step that started just before the page connected could be in neither the
    // replayed history (not yet logged) nor the live tail (sent before subscribing), so the
    // Activity tab never showed it. Uses the same emitter and history a launched run gets.
    #[tokio::test]
    async fn events_stream_includes_an_event_emitted_just_before_connecting() {
        use smasher_attractor::events::PipelineEvent;
        use smasher_attractor::state::Outcome;

        let state = test_state();
        let _token = insert_test_record(&state, "run-gap", RunStatus::Running).await;
        let (emitter, event_log) = crate::run_launch::run_events();
        {
            let mut runs = state.runs.write().await;
            let record = runs.get_mut("run-gap").unwrap();
            record.emitter = Arc::clone(&emitter);
            record.event_log = event_log;
        }

        emitter.emit(PipelineEvent::NodeStarted {
            node_id: "nap".into(),
            node_type: "tool".into(),
            timestamp: Utc::now(),
        });
        let req = Request::builder()
            .uri("/api/runs/run-gap/events")
            .body(Body::empty())
            .unwrap();
        let resp = router().with_state(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        emitter.emit(PipelineEvent::PipelineCompleted {
            outcome: Outcome::success(),
            total_nodes: 1,
            duration_ms: 0,
            timestamp: Utc::now(),
        });

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("event: pipeline_completed"), "{body}");
        assert!(
            body.contains("event: node_started"),
            "the step that started before connecting is missing:\n{body}"
        );
    }

    async fn get_steps(app: Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        )
    }

    #[tokio::test]
    async fn run_steps_lists_nodes_and_edges_of_a_live_run() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-steps-1", RunStatus::Running).await;
        let dot = r#"digraph {
  start [shape=Mdiamond];
  work [label="Do the work"];
  exit [shape=Msquare];
  start -> work;
  work -> work [label="again", priority=2, loop_restart=true];
  work -> exit;
}"#;
        state
            .runs
            .write()
            .await
            .get_mut("run-steps-1")
            .unwrap()
            .graph = graph::resolve(&parser::parse(dot).unwrap()).unwrap();
        let (status, json) =
            get_steps(router().with_state(state), "/api/runs/run-steps-1/steps").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json["nodes"],
            serde_json::json!([
                {"id": "start", "node_type": "Start"},
                {"id": "work", "node_type": "Codergen", "label": "Do the work"},
                {"id": "exit", "node_type": "Exit"},
            ])
        );
        assert_eq!(
            json["edges"],
            serde_json::json!([
                {"from": "start", "to": "work"},
                {"from": "work", "to": "work", "label": "again", "priority": 2, "loop_restart": true},
                {"from": "work", "to": "exit"},
            ])
        );
    }

    #[tokio::test]
    async fn run_steps_for_an_unknown_run_is_not_found() {
        let (status, _) =
            get_steps(router().with_state(test_state()), "/api/runs/nope/steps").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn run_steps_works_for_a_run_rehydrated_from_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let state = AppState::new(
            smasher_llm::client::Client::from_env(),
            "test-model".into(),
            None,
            tmp.path().display().to_string(),
            vec![],
        );
        let mut run_directory = smasher_attractor::run_dir::RunDirectory::create(
            &tmp.path().join("artifacts"),
            "run-old",
            "g",
            "digraph { a -> b [label=\"go\"] }",
        )
        .expect("run directory");
        run_directory
            .persist_run_metadata(None, Some("Completed".into()), 0, 0, None)
            .unwrap();
        std::fs::write(
            tmp.path().join("artifacts/run-old/graph.dot"),
            "digraph { a -> b [label=\"go\"] }",
        )
        .unwrap();
        let rehydrated = crate::rehydrate::rehydrate_runs(&tmp.path().display().to_string()).await;
        state.runs.write().await.extend(rehydrated);

        let (status, json) = get_steps(router().with_state(state), "/api/runs/run-old/steps").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["nodes"].as_array().unwrap().len(), 2);
        assert_eq!(json["edges"][0]["label"], "go");
    }

    #[tokio::test]
    async fn cancel_running_run_returns_success() {
        let state = test_state();
        let token = insert_test_record(&state, "run-cancel-1", RunStatus::Running).await;
        // Stand in for the run's task, which records Aborted once the engine sees the cancel.
        let runs = state.runs.clone();
        tokio::spawn(async move {
            token.cancelled().await;
            if let Some(record) = runs.write().await.get_mut("run-cancel-1") {
                record.status = RunStatus::Aborted;
            }
        });
        let app = router().with_state(state);
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs/run-cancel-1/cancel")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: CancelResponse = serde_json::from_slice(&body).unwrap();
        assert!(parsed.success);
        assert_eq!(parsed.status, "Aborted");
    }

    #[tokio::test]
    async fn cancel_completed_run_returns_failure() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-done-1", RunStatus::Completed).await;
        let app = router().with_state(state);
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs/run-done-1/cancel")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: CancelResponse = serde_json::from_slice(&body).unwrap();
        assert!(!parsed.success);
        assert_eq!(parsed.status, "Completed");
    }

    #[tokio::test]
    async fn get_run_returns_relative_working_dir() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-dir-1", RunStatus::Running).await;
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/runs/run-dir-1")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: RunSummary = serde_json::from_slice(&body).unwrap();
        // run_working_dir should be relative, not the absolute path we stored.
        assert_eq!(parsed.run_working_dir, Some("artifacts/test-run-1".into()));
    }

    #[tokio::test]
    async fn get_run_lists_gallery_gates() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-gallery-1", RunStatus::Running).await;
        let gallery_dot = r#"digraph {
  start [shape=Mdiamond];
  zeta [shape=hexagon, gallery="true"];
  pick [shape=hexagon, gallery="true"];
  ask [shape=hexagon];
  exit [shape=Msquare];
  start -> zeta -> pick -> ask -> exit;
}"#;
        state
            .runs
            .write()
            .await
            .get_mut("run-gallery-1")
            .unwrap()
            .graph = graph::resolve(&parser::parse(gallery_dot).unwrap()).unwrap();
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/runs/run-gallery-1")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["gallery_gates"], serde_json::json!(["pick", "zeta"]));
    }

    #[tokio::test]
    async fn get_run_without_gallery_gates_returns_an_empty_list() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-plain-1", RunStatus::Running).await;
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/runs/run-plain-1")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["gallery_gates"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn submit_lint_errors_return_bad_request() {
        let app = router().with_state(test_state());
        // A graph with no start node triggers a lint error.
        let body = serde_json::json!({
            "dot_source": "digraph { a [shape=box]; b [shape=doublecircle]; a -> b }",
            "variables": {}
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn submit_tool_node_without_tool_or_tool_command_is_rejected() {
        let app = router().with_state(test_state());
        // E004: the label must not stand in for a tool name.
        let body = serde_json::json!({
            "dot_source": "digraph { s [shape=Mdiamond]; t [shape=parallelogram, label=\"system_lint\"]; e [shape=Msquare]; s -> t -> e }",
            "variables": {}
        });
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains("Tool node 't' needs a tool or tool_command attribute"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn get_tokens_for_existing_run() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-tok-1", RunStatus::Running).await;
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/runs/run-tok-1/tokens")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: TokenResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.input_tokens, 0);
        assert_eq!(parsed.output_tokens, 0);
    }

    #[tokio::test]
    async fn list_candidates_not_found() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .uri("/api/runs/nonexistent/candidates")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_candidates_empty_for_run_without_artifacts() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-no-cand", RunStatus::Running).await;
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/runs/run-no-cand/candidates")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: CandidatesResponse = serde_json::from_slice(&body).unwrap();
        assert!(parsed.candidates.is_empty());
    }

    #[tokio::test]
    async fn list_decisions_not_found() {
        let app = router().with_state(test_state());
        let req = Request::builder()
            .uri("/api/runs/nonexistent/decisions")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_decisions_empty_for_run_with_no_gate_decisions() {
        let state = test_state();
        let _token = insert_test_record(&state, "run-no-decisions", RunStatus::Running).await;
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/runs/run-no-decisions/decisions")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: ListDecisionsResponse = serde_json::from_slice(&body).unwrap();
        assert!(parsed.decisions.is_empty());
    }

    #[tokio::test]
    async fn list_decisions_returns_recorded_gallery_decisions_oldest_first() {
        use smasher_attractor::state::Outcome;

        let dot_graph = parser::parse(
            r#"digraph {
                Start [shape=Mdiamond];
                Gate1 [shape=hexagon, label="Pick", gallery="true"];
                NextA [shape=box];
                NextB [shape=box];
                Start -> Gate1;
                Gate1 -> NextA [label="proceed"];
                Gate1 -> NextB [label="iterate"];
            }"#,
        )
        .unwrap();
        let resolved = graph::resolve(&dot_graph).unwrap();

        let state = test_state();
        let event_log = Arc::new(PipelineEventLog::new());
        let first_ts = Utc::now();
        let second_ts = first_ts + chrono::Duration::seconds(5);
        event_log.push(smasher_attractor::events::PipelineEvent::NodeCompleted {
            node_id: "Gate1".into(),
            outcome: Outcome::success_with(
                serde_json::json!({"selected": ["candidate-a"], "decision": "proceed", "comments": {"candidate-b": "needs contrast"}}),
            )
            .with_preferred_label("proceed"),
            duration_ms: 0,
            timestamp: first_ts,
        });
        event_log.push(smasher_attractor::events::PipelineEvent::NodeCompleted {
            node_id: "Gate1".into(),
            outcome: Outcome::success_with(
                serde_json::json!({"selected": [], "decision": "iterate"}),
            )
            .with_preferred_label("iterate"),
            duration_ms: 0,
            timestamp: second_ts,
        });

        let record = crate::state::RunRecord {
            id: "run-with-decisions".into(),
            dot_source: String::new(),
            graph: resolved,
            status: RunStatus::Completed,
            started_at: first_ts,
            completed_at: Some(second_ts),
            emitter: Arc::new(PipelineEventEmitter::default()),
            event_log,
            cancellation: CancellationToken::new(),
            interviewer: HttpInterviewer::new(),
            variables: HashMap::new(),
            error: None,
            input_tokens: Arc::new(AtomicU64::new(0)),
            output_tokens: Arc::new(AtomicU64::new(0)),
            run_working_dir: None,
            workflow_id: None,
        };
        state
            .runs
            .write()
            .await
            .insert("run-with-decisions".into(), record);

        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/runs/run-with-decisions/decisions")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let parsed: ListDecisionsResponse = serde_json::from_slice(&body).unwrap();

        assert_eq!(parsed.decisions.len(), 2);
        assert_eq!(parsed.decisions[0].decision, "proceed");
        assert_eq!(
            parsed.decisions[0].selected,
            vec!["candidate-a".to_string()]
        );
        assert_eq!(
            parsed.decisions[0].comments.get("candidate-b"),
            Some(&"needs contrast".to_string())
        );
        assert_eq!(parsed.decisions[1].decision, "iterate");
        assert!(parsed.decisions[1].selected.is_empty());
    }

    #[tokio::test]
    async fn list_workflows_returns_empty() {
        let state = test_state();
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/workflows")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        // The empty test_state() has no workflow_dirs, so the response should include empty arrays
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        assert_eq!(body_str, r#"{"workflows":[],"available_target_dirs":[]}"#);
    }

    #[tokio::test]
    async fn list_workflows_includes_available_target_dirs() {
        let client = smasher_llm::client::Client::from_env();
        let state = AppState::new(
            client,
            "test-model".into(),
            None,
            "/tmp".into(),
            vec!["/workflows".into(), "/examples".into()],
        );
        let app = router().with_state(state);
        let req = Request::builder()
            .uri("/api/workflows")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body_str = String::from_utf8(body.to_vec()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body_str).unwrap();

        assert_eq!(
            parsed.get("available_target_dirs").unwrap(),
            &serde_json::json!(["/workflows", "/examples"])
        );
    }

    /// A state whose `data_dir` is `dir`, plus a finished or running record
    /// for each `(id, status)` with a populated `{dir}/artifacts/<id>/` tree.
    async fn delete_fixture(dir: &std::path::Path, runs: &[(&str, RunStatus)]) -> AppState {
        let client = smasher_llm::client::Client::from_env();
        let state = AppState::new(
            client,
            "test-model".into(),
            None,
            dir.display().to_string(),
            vec![],
        );
        for (id, status) in runs {
            let root = dir.join("artifacts").join(id);
            std::fs::create_dir_all(root.join("events")).unwrap();
            std::fs::write(root.join("events").join("events.jsonl"), "{}\n").unwrap();
            insert_test_record(&state, id, status.clone()).await;
        }
        state
    }

    async fn post_delete(
        state: AppState,
        ids: serde_json::Value,
    ) -> (StatusCode, serde_json::Value) {
        let app = router().with_state(state);
        let req = Request::builder()
            .method("POST")
            .uri("/api/runs/delete")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&serde_json::json!({ "run_ids": ids })).unwrap(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn delete_runs_removes_each_record_and_its_artifacts_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let state = delete_fixture(
            tmp.path(),
            &[
                ("run-del-a", RunStatus::Completed),
                ("run-del-b", RunStatus::Failed),
                ("run-keep", RunStatus::Aborted),
            ],
        )
        .await;

        let (status, body) =
            post_delete(state.clone(), serde_json::json!(["run-del-a", "run-del-b"])).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["deleted"],
            serde_json::json!(["run-del-a", "run-del-b"])
        );
        assert!(!tmp.path().join("artifacts/run-del-a").exists());
        assert!(!tmp.path().join("artifacts/run-del-b").exists());
        assert!(tmp.path().join("artifacts/run-keep").exists());
        let runs = state.runs.read().await;
        assert!(!runs.contains_key("run-del-a"));
        assert!(!runs.contains_key("run-del-b"));
        assert!(runs.contains_key("run-keep"));
    }

    #[tokio::test]
    async fn delete_runs_refuses_a_running_run_and_deletes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = delete_fixture(
            tmp.path(),
            &[
                ("run-done", RunStatus::Completed),
                ("run-live", RunStatus::Running),
            ],
        )
        .await;

        let (status, body) =
            post_delete(state.clone(), serde_json::json!(["run-done", "run-live"])).await;

        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            body["error"].as_str().unwrap().contains("run-live"),
            "error should name the running run: {body}"
        );
        assert!(tmp.path().join("artifacts/run-done").exists());
        assert!(tmp.path().join("artifacts/run-live").exists());
        let runs = state.runs.read().await;
        assert!(runs.contains_key("run-done"));
        assert!(runs.contains_key("run-live"));
    }

    #[tokio::test]
    async fn delete_runs_unknown_id_returns_404_and_deletes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = delete_fixture(tmp.path(), &[("run-real", RunStatus::Completed)]).await;

        let (status, _) =
            post_delete(state.clone(), serde_json::json!(["run-real", "run-ghost"])).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(tmp.path().join("artifacts/run-real").exists());
        assert!(state.runs.read().await.contains_key("run-real"));
    }

    #[tokio::test]
    async fn delete_runs_rejects_an_empty_list() {
        let tmp = tempfile::tempdir().unwrap();
        let state = delete_fixture(tmp.path(), &[]).await;

        let (status, _) = post_delete(state, serde_json::json!([])).await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn delete_runs_rejects_ids_that_escape_the_artifacts_dir() {
        // A rehydrated record's id comes from its manifest on disk, so even a
        // known id can't be trusted as a path component.
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        let state = delete_fixture(tmp.path(), &[("run-ok", RunStatus::Completed)]).await;
        for id in ["../victim", ".", "..", "a/b", "a\\b", ""] {
            insert_test_record(&state, id, RunStatus::Completed).await;
        }

        for id in ["../victim", ".", "..", "a/b", "a\\b", ""] {
            let (status, _) = post_delete(state.clone(), serde_json::json!([id])).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "id {id:?} should be refused"
            );
        }

        assert!(victim.exists());
        assert!(tmp.path().join("artifacts/run-ok").exists());
        assert!(state.runs.read().await.contains_key("../victim"));
    }

    #[tokio::test]
    async fn delete_runs_removes_a_record_whose_artifacts_tree_is_already_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let state = delete_fixture(tmp.path(), &[("run-orphan", RunStatus::Failed)]).await;
        std::fs::remove_dir_all(tmp.path().join("artifacts/run-orphan")).unwrap();

        let (status, body) = post_delete(state.clone(), serde_json::json!(["run-orphan"])).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], serde_json::json!(["run-orphan"]));
        assert!(!state.runs.read().await.contains_key("run-orphan"));
    }
}
