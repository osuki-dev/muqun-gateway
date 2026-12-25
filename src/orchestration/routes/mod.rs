//! The orchestration HTTP routes, split by concern: reading and presenting a
//! run here; the run's write path and background loop (`write`); its task
//! tree (`tasks_view`); starting a run (`start`); approve, rework and cancel
//! (`control`); pause, resume and the items' commands (`commands`); and
//! requirements and the session switch (`intake`).
mod bots;
mod commands;
mod control;
mod intake;
mod pools;
mod start;
mod tasks_view;
mod write;

// The orchestration items the moved bodies name as `super::…`.
use super::{attention, changed, router, settings, ReviewFinding};
use crate::orchestration::Phase;

// Paths other orchestration modules use (`routes::…`).
pub(super) use super::candidates::{fallback_preference_rank, is_self_machine};
pub(super) use control::observe;
pub(super) use tasks_view::is_active_subtask;
pub(super) use tasks_view::latest_assistant_text;
pub(crate) use write::spawn_reconciler;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use super::{store, Run, Start};
use crate::tasks::{
    domain::{TaskBinding, TaskId, TaskState},
    service::TaskView,
};
use crate::{api_error, require_device, ApiResult, AppState};
use control::{approve, cancel, rework};
use start::start;
use tasks_view::{extract_subtasks_view, load_orchestration_tasks};
use write::refreshed;

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    bots::mount(router)
        .route("/api/orchestrations", get(list).post(start))
        .route(
            "/api/orchestrations/settings",
            get(read_settings).put(write_settings),
        )
        .route("/api/orchestrations/{id}", get(read))
        .route(
            "/api/orchestrations/{id}/pools",
            get(pools::read).put(pools::write),
        )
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
    // Never waits on a run: what the tree moved is recorded by the
    // background loop.
    let runs = store::list(&state.db).await.map_err(internal)?;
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
            let _ = super::kernel::store::expedite_delayed_picks(&state.db, None).await;
            state.orchestration_kernel.wake();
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
    // The kernel's own bookkeeping stays inside: clients read the run's
    // items, hold, gates and requirements from the view's own keys.
    if let Some(state) = value.get_mut("state").and_then(Value::as_object_mut) {
        for key in [
            "attention",
            "items",
            "hold",
            "gates",
            "requirements",
            "outbox",
            "lead_task_id",
            "lead_lost",
        ] {
            state.remove(key);
        }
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

/// The run as it stands, presented.
async fn view(state: &AppState, id: &str) -> ApiResult<Json<Value>> {
    let run = store::read(&state.db, id.to_owned())
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    let (run, tasks) = refreshed(state, run).await?;
    let mut view = present(state, &run, &tasks).await;
    if !run.state.items.is_empty() {
        lead_files(state, &run, &mut view).await;
    }
    Ok(Json(view))
}

/// [`render`] with what the view adds from step 2 on (capability
/// `agent_orchestration_items_v1`): why the run is held, its items with
/// their attempts and results, its gates and the person's requirements.
/// Only what a client shows: the kernel's own bookkeeping stays inside.
pub(super) async fn present(state: &AppState, run: &Run, tasks: &[TaskView]) -> Value {
    use super::kernel::types::Hold;
    let mut view = render(run, tasks);
    let hold = match &run.state.hold {
        Hold::None => json!({ "kind": "none" }),
        Hold::Paused {
            mode,
            at_ms,
            settled,
            ..
        } => json!({ "kind": "paused", "mode": mode, "at_ms": at_ms, "settled": settled }),
        Hold::WaitingQuota { until_ms, .. } => {
            json!({ "kind": "waiting_quota", "until_ms": until_ms })
        }
    };
    let mut items = Vec::with_capacity(run.state.items.len());
    let mut steps = Vec::new();
    let mut reviews = 0u8;
    for item in &run.state.items {
        let id = TaskId(item.task_id.clone());
        let attempts = state.tasks.attempts_shown(&id).await.unwrap_or_default();
        steps.extend(steps_of(state, run, item, &attempts, &mut reviews).await);
        items.push(present_item(state, item, tasks, &attempts).await);
    }
    // A run the kernel drives shows its steps as its items and attempts
    // stand; a run of before keeps the steps it stored.
    if !run.state.items.is_empty() {
        // A Lead the start gave to another agent before any attempt is told
        // only by the step the start stored.
        steps.extend(
            run.state
                .steps
                .iter()
                .filter(|step| step.kind == "failover")
                .cloned(),
        );
        steps.sort_by_key(|step| step.time_ms);
        let steps = json!(steps);
        view["steps"] = steps.clone();
        if let Some(stored) = view.pointer_mut("/run/state") {
            stored["steps"] = steps;
        }
        let lead = run.task_id.as_deref();
        if let Some(summary) = tasks
            .iter()
            .find(|task| Some(task.task_id.as_str()) == lead)
            .and_then(|task| task.summary.clone())
        {
            view["deliverables"]["coder_summary"] = json!(summary);
        }
    }
    let gates = &run.state.gates;
    let parts = json!({
        "hold": hold,
        "items": items,
        "gates": {
            "verification": gates.verification,
            "runs": gates.runs,
            "review": gates.review,
            "reviewer": gates.reviewer,
            "verdict": gates.verdict,
        },
        "requirements": run.state.requirements.iter().map(|requirement| json!({
            "text": requirement.text,
            "at_ms": requirement.at_ms,
            "delivered": requirement.delivered,
        })).collect::<Vec<_>>(),
    });
    if let (Some(view), Value::Object(parts)) = (view.as_object_mut(), parts) {
        view.extend(parts);
    }
    view
}

/// One item as a client sees it: its task's state, and each attempt with
/// the session it ran in. A part that cannot be read is left out.
async fn present_item(
    state: &AppState,
    item: &super::kernel::types::Item,
    tasks: &[TaskView],
    attempts: &[crate::tasks::attempts::AttemptRow],
) -> Value {
    let id = TaskId(item.task_id.clone());
    let owned_fallback = match tasks.iter().find(|task| task.task_id == item.task_id) {
        Some(_) => None,
        None => state.tasks.own_view(&id).await.ok(),
    };
    let task_view = tasks
        .iter()
        .find(|task| task.task_id == item.task_id)
        .or(owned_fallback.as_ref());
    let task_state = task_view.map(|task| task.state);
    let machine = item
        .agent
        .as_ref()
        .and_then(|a| a.machine.clone())
        .or_else(|| match task_view.map(|t| &t.binding) {
            Some(TaskBinding::Peer { peer_name, .. }) => Some(peer_name.clone()),
            _ => None,
        });
    let agent = match (&item.agent, task_view.map(|t| &t.binding)) {
        (
            None,
            Some(TaskBinding::Peer {
                agent_id: Some(agent_id),
                model,
                peer_name,
                ..
            }),
        ) => Some(crate::orchestration::ReviewerSpec {
            agent: agent_id.clone(),
            model: model
                .clone()
                .or_else(|| task_view.and_then(|t| t.model.clone())),
            variant: task_view.and_then(|t| t.variant.clone()),
            machine: Some(peer_name.clone()),
        }),
        (other, _) => other.clone(),
    };
    let asid = attempts
        .iter()
        .rev()
        .find(|row| row.ended_ms.is_none())
        .or(attempts.last())
        .and_then(|row| row.asid.clone());
    json!({
        "task_id": item.task_id,
        "role": item.role,
        "title": item.title,
        "state": task_state,
        "status": item.status,
        "asid": asid,
        "agent": agent,
        "machine": machine,
        "progress": task_view.and_then(|t| t.progress.clone()),
        "progress_updated_ms": task_view.and_then(|t| t.progress_updated_ms),
        "summary": task_view.and_then(|t| t.summary.clone()),
        "attempt": item.attempt,
        "attempts": attempts.iter().map(|row| json!({
            "n": row.n,
            "agent": row.agent,
            "model": row.model,
            "asid": row.asid,
            "started_ms": row.started_ms,
            "ended_ms": row.ended_ms,
            "end_reason": row.end_reason,
        })).collect::<Vec<_>>(),
        "spec": item.spec,
        "result": state.tasks.result_of(&id).await.ok().flatten(),
        "worktree": item.worktree,
        "merge": item.merge,
        "changes": null,
    })
}

/// How a step reads `status`, in the words clients know.
fn status_word(status: &super::kernel::types::ItemStatus) -> &'static str {
    use super::kernel::types::ItemStatus;
    match status {
        ItemStatus::Held | ItemStatus::Running | ItemStatus::Between => "running",
        ItemStatus::Settled { state } => match state.as_str() {
            "failed" => "failed",
            "cancelled" => "cancelled",
            "waiting" => "warning",
            _ => "done",
        },
        ItemStatus::Failed { .. } => "failed",
        ItemStatus::Skipped => "cancelled",
    }
}

/// The steps `item` stands for: one `coding` step per attempt of the Lead,
/// with a `failover` step where another agent took over, and one `review`
/// step per review (`reviews` counts them). A Bot's work is a sub-task.
async fn steps_of(
    state: &AppState,
    run: &Run,
    item: &super::kernel::types::Item,
    attempts: &[crate::tasks::attempts::AttemptRow],
    reviews: &mut u8,
) -> Vec<super::PipelineStep> {
    use super::kernel::types::Role;
    use super::PipelineStep;
    let round = run.state.round;
    match item.role {
        Role::Lead => {
            let mut steps = Vec::new();
            for (at, row) in attempts.iter().enumerate() {
                let status = match row.end_reason.as_deref() {
                    _ if row.ended_ms.is_none() => status_word(&item.status),
                    Some("completed") => "done",
                    Some("interrupted") => "cancelled",
                    _ => "failed",
                };
                if let Some(next) = attempts.get(at + 1) {
                    steps.push(PipelineStep {
                        kind: "failover".into(),
                        round,
                        title: format!("Taken over by {}", next.agent),
                        detail: row.end_reason.clone().unwrap_or_default(),
                        status: "done".into(),
                        asid: next.asid.clone(),
                        task_id: Some(item.task_id.clone()),
                        time_ms: next.started_ms,
                    });
                }
                steps.push(PipelineStep {
                    kind: "coding".into(),
                    round,
                    title: format!("Coding #{round} · {}", row.agent),
                    detail: String::new(),
                    status: status.into(),
                    asid: row.asid.clone(),
                    task_id: Some(item.task_id.clone()),
                    time_ms: row.started_ms,
                });
            }
            steps
        }
        Role::Review => {
            *reviews = reviews.saturating_add(1);
            let id = TaskId(item.task_id.clone());
            let detail = state
                .tasks
                .result_of(&id)
                .await
                .ok()
                .flatten()
                .and_then(|result| result.review)
                .map(|verdict| verdict.summary)
                .unwrap_or_default();
            let row = attempts.last();
            let agent = item.agent.as_ref().map(|spec| spec.agent.as_str());
            vec![PipelineStep {
                kind: "review".into(),
                round: *reviews,
                title: format!("Review #{} · {}", reviews, agent.unwrap_or("reviewer")),
                detail,
                status: status_word(&item.status).into(),
                asid: row.and_then(|row| row.asid.clone()),
                task_id: Some(item.task_id.clone()),
                time_ms: row.map_or(0, |row| row.started_ms),
            }]
        }
        _ => Vec::new(),
    }
}

/// The files the Lead's sessions changed during its attempts, read from
/// their timelines (each read bounded), into `view`'s deliverables.
async fn lead_files(state: &AppState, run: &Run, view: &mut Value) {
    let Some(lead) = run.task_id.clone() else {
        return;
    };
    let attempts = state
        .tasks
        .attempts(&TaskId(lead))
        .await
        .unwrap_or_default();
    let mut files = Vec::new();
    for row in attempts.iter().rev().take(MAX_LEAD_READS) {
        let Some(asid) = row.asid.as_deref() else {
            continue;
        };
        let Some(manager) = state.agent_runtime.manager_for_agent(&row.agent).await else {
            continue;
        };
        let id = crate::agents::domain::AgentSessionId(asid.to_owned());
        let snapshot = manager.sessions().get_snapshot(&id);
        let Ok(Ok(snapshot)) = tokio::time::timeout(LEAD_READ, snapshot).await else {
            continue;
        };
        let parts = snapshot
            .timeline
            .iter()
            .filter(|item| item.updated_ms >= row.started_ms)
            .map(|item| &item.part);
        let (found, _) = super::extract_timeline_evidence(parts);
        super::merge_changed_files(&run.request.cwd, &mut files, found);
    }
    if files.is_empty() {
        return;
    }
    let additions: usize = files.iter().map(|file| file.additions).sum();
    let deletions: usize = files.iter().map(|file| file.deletions).sum();
    let deliverables = &mut view["deliverables"];
    deliverables["files"] = json!(files);
    deliverables["total_additions"] = json!(additions);
    deliverables["total_deletions"] = json!(deletions);
}

/// How many of the Lead's sessions the single view reads, newest first.
const MAX_LEAD_READS: usize = 4;
/// How long the single view waits for one of them.
const LEAD_READ: std::time::Duration = std::time::Duration::from_secs(2);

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
    } else if run.state.mao_phase == Phase::Cancelled {
        "cancelled"
    } else if matches!(run.state.mao_phase, Phase::ChangesRequested | Phase::Failed) {
        "needs_attention"
    } else if tasks.is_empty() {
        "unavailable"
    } else if tasks.len() == tasks_view::TASKS_SHOWN {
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
    let truncated = tasks.len() == tasks_view::TASKS_SHOWN;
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
