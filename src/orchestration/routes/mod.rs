//! The orchestration HTTP routes, split by concern: reading and presenting a
//! run here; the run's write path and background loop (`write`); its task
//! tree (`tasks_view`); the pipeline pass (`pipeline`); starting a run
//! (`start`); the audit, review and advisor routes (`legacy`); approve,
//! rework and cancel (`control`); and the routes still to come (`commands`,
//! `intake`).
mod bots;
mod commands;
mod control;
mod intake;
mod legacy;
mod pipeline;
mod start;
mod tasks_view;
mod write;

// The orchestration items the moved bodies name as `super::…`.
use super::{
    attention, capture_branch_base_commits, changed, collect_local_repos_diff_since,
    diff_fingerprint, discover_git_repos, extract_timeline_evidence, format_agent_pool_instruction,
    merge_changed_files, normalize_changed_path, parse_findings, router, settings, ReviewFinding,
};

// Paths other orchestration modules use (`routes::…`).
pub(super) use super::candidates::{fallback_preference_rank, is_self_machine};
pub(super) use control::observe;
pub(super) use tasks_view::is_active_subtask;
pub(super) use tasks_view::latest_assistant_text;
#[cfg(test)]
pub(super) use write::is_marked_skipped;
pub(crate) use write::spawn_reconciler;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use futures::future::FutureExt;
use serde_json::{json, Value};

use super::{store, Run, Start};
use crate::agents::domain::AgentSessionId;
use crate::tasks::{
    domain::{now_ms, TaskBinding, TaskState},
    service::TaskView,
};
use crate::{api_error, require_device, ApiResult, AppState};
use control::{approve, cancel, rework};
use legacy::{ask_advisor, start_audit, trigger_review};
use start::start;
use tasks_view::{extract_subtasks_view, load_orchestration_tasks};
use write::{reconcile, reconcile_active_runs, write_run};

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    bots::mount(router)
        .route("/api/orchestrations", get(list).post(start))
        .route("/api/orchestrations/audit", post(start_audit))
        .route(
            "/api/orchestrations/settings",
            get(read_settings).put(write_settings),
        )
        .route("/api/orchestrations/{id}", get(read))
        .route("/api/orchestrations/{id}/review", post(trigger_review))
        .route("/api/orchestrations/{id}/advisor", post(ask_advisor))
        .route("/api/orchestrations/{id}/approve", post(approve))
        .route("/api/orchestrations/{id}/rework", post(rework))
        .route("/api/orchestrations/{id}/cancel", post(cancel))
        .route("/api/orchestrations/{id}/pause", post(commands::pause))
        .route("/api/orchestrations/{id}/resume", post(commands::resume))
        .route(
            "/api/orchestrations/{id}/items/{task_id}/retry",
            post(commands::retry_item),
        )
        .route(
            "/api/orchestrations/{id}/items/{task_id}/skip",
            post(commands::skip_item),
        )
        .route(
            "/api/orchestrations/{id}/requirement",
            post(intake::requirement),
        )
        .route(
            "/api/orchestrations/sessions/{asid}",
            get(intake::read_session_switch).put(intake::write_session_switch),
        )
}

pub(super) fn internal(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    tracing::warn!(%error, "orchestration request failed");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "orchestration_failed",
        "Could not read or persist orchestration",
    )
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let mut runs = store::list(&state.db).await.map_err(internal)?;
    reconcile_active_runs(&state, &mut runs).await;
    let mut items = Vec::with_capacity(runs.len());
    for run in &runs {
        let tasks = match run.task_id.as_deref() {
            Some(root) if super::attention::reads_tasks(run) => {
                load_orchestration_tasks(&state, run, root)
                    .await
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        let mut item = client_run(run);
        item["attention"] = json!(super::attention::attention(run, &tasks));
        items.push(item);
    }
    Ok(Json(json!({"runs": items})))
}

async fn read_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<super::settings::Settings>> {
    require_device(&state, &headers)?;
    Ok(Json(
        super::settings::read(&state.db).await.map_err(internal)?,
    ))
}

/// Validated before anything is stored: a refused body leaves the settings
/// and their revision as they were. A change is announced on the
/// orchestration subscription.
async fn write_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<super::settings::Patch>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<(StatusCode, Json<super::settings::Settings>)> {
    use super::settings::Written;
    let caller = require_device(&state, &headers)?;
    let patch = match body {
        Ok(Json(patch)) if patch.valid() => patch,
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Pools hold at most 12 entries, each with an agent and only agent, model, variant and machine",
            ))
        }
    };
    match super::settings::write(&state.db, patch, &caller)
        .await
        .map_err(internal)?
    {
        Written::Changed(settings) => {
            let _ = state
                .orchestration_events
                .send(super::events::OrchestrationEvent::Settings(
                    settings.clone(),
                ));
            Ok((StatusCode::OK, Json(settings)))
        }
        Written::Unchanged(settings) => Ok((StatusCode::OK, Json(settings))),
        Written::Conflict(settings) => Ok((StatusCode::CONFLICT, Json(settings))),
    }
}

/// A run as clients see it: without the copy of `attention` its state keeps
/// to notice changes, which the live top-level `attention` replaces.
fn client_run(run: &Run) -> Value {
    let mut value = json!(run);
    if let Some(state) = value.get_mut("state").and_then(Value::as_object_mut) {
        state.remove("attention");
    }
    value
}

fn run_not_found() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::NOT_FOUND,
        "orchestration_not_found",
        "Orchestration not found",
    )
}

async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    view(&state, &id).await
}

pub(super) fn agent_asid(binding: &TaskBinding) -> Option<(String, String)> {
    match binding {
        TaskBinding::AgentSession { agent_id, asid } => Some((agent_id.clone(), asid.clone())),
        _ => None,
    }
}

async fn link_child_session(
    state: &AppState,
    parent_asid: Option<&str>,
    child_agent: &str,
    child_asid: Option<&str>,
    task_id: Option<&str>,
) {
    let (Some(p_asid), Some(c_asid)) = (
        parent_asid.map(str::trim).filter(|s| !s.is_empty()),
        child_asid.map(str::trim).filter(|s| !s.is_empty()),
    ) else {
        return;
    };
    if p_asid == c_asid {
        return;
    }
    let _ = store::record_session_parent(
        &state.db,
        c_asid.to_string(),
        p_asid.to_string(),
        task_id.map(str::to_string),
        now_ms(),
    )
    .await;
    if let Some(mgr) = state.agent_runtime.manager_for_agent(child_agent).await {
        let _ = mgr
            .mirror()
            .merge_session_fields(
                &AgentSessionId(c_asid.to_string()),
                crate::agents::adapters::memory_mirror::SessionPatch {
                    parent_id: Some(p_asid.to_string()),
                    ..Default::default()
                },
            )
            .await;
    }
}

/// Run one reconcile pass on the run, then present it.
async fn view(state: &AppState, id: &str) -> ApiResult<Json<Value>> {
    let body_state = state.clone();
    let (run, tasks) = write_run(
        state,
        id,
        "reconcile",
        Box::new(move |run: &mut Run| async move { reconcile(&body_state, run).await }.boxed()),
    )
    .await?;
    Ok(Json(render(&run, &tasks?)))
}

/// The run as clients see it, from `tasks` as observed. No locking and no
/// reconciling. The task tree is evidence of execution, never an automatic
/// quality verdict unless the configured Reviewer explicitly approved the
/// changes.
fn render(run: &Run, tasks: &[TaskView]) -> Value {
    let attention = super::attention::attention(run, tasks);
    let eff_coder = run.effective_coder();
    let eff_reviewer = run.effective_reviewer();
    let candidates = run
        .state
        .route_decision
        .as_ref()
        .map(|d| d.candidates.clone())
        .unwrap_or_default();
    let Some(root) = run.task_id.as_deref() else {
        return json!({
            "run": client_run(run),
            "rev": run.rev,
            "attention": attention,
            "phase": "dispatch_unconfirmed",
            "mao_phase": run.state.mao_phase,
            "round": run.state.round,
            "max_review_rounds": run.state.max_rounds,
            "auto_failover": run.auto_failover_enabled(),
            "auto_review": run.auto_review_enabled(),
            "failover_count": run.state.failover_count,
            "skip_review": run.state.skip_review,
            "shepherd_pool": run.request.shepherd_pool,
            "agent_pool": run.request.agent_pool,
            "route_decision": run.state.route_decision,
            "candidate_statuses": candidates,
            "worker_statuses": run.state.worker_statuses,
            "exhausted_candidates": run.state.exhausted_candidates,
            "coder": {
                "agent": eff_coder.agent,
                "model": eff_coder.model,
                "variant": eff_coder.variant,
                "machine": eff_coder.machine,
                "asid": run.state.coder_asid,
            },
            "reviewer": eff_reviewer.as_ref().map(|r| json!({
                "agent": r.agent,
                "model": r.model,
                "variant": r.variant,
                "machine": r.machine,
                "asid": run.state.reviewer_asid,
            })),
            "advisor": {
                "agent": run.state.advisor_agent,
                "asid": run.state.advisor_asid,
                "task_id": run.state.advisor_task_id,
                "summary": run.state.advisor_summary,
                "running": run.state.advisor_task_id.is_some(),
            },
            "subtasks": [],
            "deliverables": {
                "files": run.state.files,
                "total_additions": 0,
                "total_deletions": 0,
                "coder_summary": run.state.coder_summary,
                "review_summary": run.state.review_summary,
                "verdict": run.state.verdict,
                "findings": run.state.findings,
            },
            "quality_gates": run.state.quality_gates(),
            "steps": run.state.steps,
            "tasks": [],
            "accepted": false
        });
    };
    let subtasks = extract_subtasks_view(tasks, root, &run.task_ref());

    let phase = if run.state.accepted {
        "completed"
    } else if run.state.mao_phase == "cancelled" {
        "cancelled"
    } else if matches!(run.state.mao_phase.as_str(), "changes_requested" | "failed") {
        "needs_attention"
    } else if tasks.is_empty() {
        "unavailable"
    } else if tasks.len() == 1000 {
        "incomplete_observation"
    } else if tasks.iter().any(|t| {
        matches!(
            t.state,
            TaskState::Queued | TaskState::Dispatching | TaskState::Working
        )
    }) {
        "working"
    } else if tasks.iter().any(|t| t.state == TaskState::Waiting) {
        "waiting"
    } else if tasks
        .iter()
        .any(|t| matches!(t.state, TaskState::Failed | TaskState::Cancelled))
    {
        "needs_attention"
    } else {
        "awaiting_review"
    };
    let truncated = tasks.len() == 1000;
    let total_additions: usize = run.state.files.iter().map(|f| f.additions).sum();
    let total_deletions: usize = run.state.files.iter().map(|f| f.deletions).sum();

    json!({
        "run": client_run(run),
        "rev": run.rev,
        "attention": attention,
        "phase": phase,
        "mao_phase": run.state.mao_phase,
        "round": run.state.round,
        "max_review_rounds": run.state.max_rounds,
        "auto_failover": run.auto_failover_enabled(),
        "auto_review": run.auto_review_enabled(),
        "failover_count": run.state.failover_count,
        "skip_review": run.state.skip_review,
        "shepherd_pool": run.request.shepherd_pool,
        "agent_pool": run.request.agent_pool,
        "route_decision": run.state.route_decision,
        "candidate_statuses": candidates,
        "worker_statuses": run.state.worker_statuses,
        "exhausted_candidates": run.state.exhausted_candidates,
        "coder": {
            "agent": eff_coder.agent,
            "model": eff_coder.model,
            "variant": eff_coder.variant,
            "machine": eff_coder.machine,
            "asid": run.state.coder_asid,
        },
        "reviewer": eff_reviewer.as_ref().map(|r| json!({
            "agent": r.agent,
            "model": r.model,
            "variant": r.variant,
            "machine": r.machine,
            "asid": run.state.reviewer_asid,
        })),
        "advisor": {
            "agent": run.state.advisor_agent,
            "asid": run.state.advisor_asid,
            "task_id": run.state.advisor_task_id,
            "summary": run.state.advisor_summary,
            "running": run.state.advisor_task_id.is_some(),
        },
        "subtasks": subtasks,
        "deliverables": {
            "files": run.state.files,
            "total_additions": total_additions,
            "total_deletions": total_deletions,
            "coder_summary": run.state.coder_summary,
            "review_summary": run.state.review_summary,
            "verdict": run.state.verdict,
            "findings": run.state.findings,
        },
        "quality_gates": run.state.quality_gates(),
        "steps": run.state.steps,
        "tasks": tasks,
        "truncated": truncated,
        "accepted": run.state.accepted,
    })
}

async fn repeated(state: &AppState, run: Run, request: Start) -> ApiResult<Json<Value>> {
    if run.request != request {
        return Err(api_error(
            StatusCode::CONFLICT,
            "client_ref_conflict",
            "client_ref already belongs to a different request",
        ));
    }
    view(state, &run.id).await
}
