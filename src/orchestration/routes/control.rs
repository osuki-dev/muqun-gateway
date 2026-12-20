use crate::orchestration::Phase;
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::commands::{body, client_ref, command, RefBody};
use super::tasks_view::{load_orchestration_tasks, run_tasks_to_stop};
use super::{internal, present, run_not_found};
use crate::orchestration::kernel::{
    self, decide,
    types::{Input, ItemStatus, Role},
    KernelError,
};
use crate::orchestration::{store, Run};
use crate::tasks::domain::{PrincipalKind, TaskBinding, TaskId, TaskPrincipal};
use crate::{require_device, ApiResult, AppState};

#[derive(Deserialize, Default)]
pub(super) struct ReworkBody {
    #[serde(default)]
    feedback: Option<String>,
    #[serde(default)]
    selected_findings: Option<Vec<usize>>,
    #[serde(default)]
    client_ref: Option<String>,
}

pub(super) fn format_findings_for_rework(findings: &[super::ReviewFinding]) -> String {
    if findings.is_empty() {
        return String::new();
    }
    let items = findings
        .iter()
        .take(16)
        .map(|f| {
            format!(
                "- [{}] {} | {}",
                f.severity.to_ascii_uppercase(),
                f.location,
                f.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("\n\nStructured findings to fix:\n{items}")
}

/// `POST /api/orchestrations/{id}/approve`: through the kernel.
pub(super) async fn approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let request: RefBody = body(&bytes)?;
    let client_ref = client_ref(request.client_ref)?;
    let run = store::read(&state.db, id.clone())
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    // Nothing here can stop a Lead's turn on another computer: approving
    // would leave it editing a finished run's workspace. Answered early
    // here; the kernel judges it again under the run's lock.
    let leads_elsewhere = leads_elsewhere(&state, &run).await;
    let working_elsewhere =
        run.state.items.iter().any(|item| {
            item.status == ItemStatus::Running && leads_elsewhere.contains(&item.task_id)
        });
    if working_elsewhere {
        let view = observe(&state, &run).await;
        return Err((
            StatusCode::CONFLICT,
            Json(json!({
                "code": decide::LEAD_ELSEWHERE,
                "error": {
                    "code": decide::LEAD_ELSEWHERE,
                    "message": "The Lead is still working on another computer. Stop the run, or wait for the Lead to finish and approve then",
                },
                "run": view,
            })),
        ));
    }
    command(&state, &id, Input::Approve { leads_elsewhere }, client_ref).await
}

/// The Lead tasks of `run` on another computer: bound to one, or pinned to
/// a computer that is not this one (`"self"`, this computer's id or its
/// label name this one).
async fn leads_elsewhere(state: &AppState, run: &Run) -> Vec<String> {
    let mut elsewhere = Vec::new();
    for item in &run.state.items {
        if item.role != Role::Lead {
            continue;
        }
        let machine = item
            .agent
            .as_ref()
            .and_then(|agent| agent.machine.as_deref());
        let bound_there = matches!(
            state.tasks.task(&TaskId(item.task_id.clone())).await,
            Ok(Some(task)) if matches!(task.binding, TaskBinding::Peer { .. })
        );
        if bound_there || !crate::orchestration::candidates::is_self_machine(state, machine) {
            elsewhere.push(item.task_id.clone());
        }
    }
    elsewhere
}

/// `POST /api/orchestrations/{id}/rework`: through the kernel, which sends
/// the feedback (and the findings chosen) to the Lead.
pub(super) async fn rework(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let body: ReworkBody = body(&bytes)?;
    let client_ref = client_ref(body.client_ref)?;
    let run = store::read(&state.db, id.clone())
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    // A pick, even of none, replaces the review's own list; the whole list
    // is sent only when every finding picked is gone (the list changed).
    let (chosen, picked): (Vec<super::ReviewFinding>, bool) = match body.selected_findings {
        Some(indices) => {
            let asked = !indices.is_empty();
            let chosen: Vec<_> = indices
                .into_iter()
                .filter_map(|i| run.state.findings.get(i).cloned())
                .collect();
            let picked = !asked || !chosen.is_empty();
            (chosen, picked)
        }
        None => (Vec::new(), false),
    };
    let mut feedback = body.feedback.unwrap_or_default();
    feedback.push_str(&format_findings_for_rework(&chosen));
    let feedback = Some(feedback.trim().to_owned()).filter(|f| !f.is_empty());
    command(
        &state,
        &id,
        Input::Rework {
            feedback,
            chosen: picked,
        },
        client_ref,
    )
    .await
}

/// How long `cancel` waits for its state change before answering 202.
#[cfg(not(test))]
const CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
const CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// How long `stop_run_tasks` waits for the run's tasks before stopping only
/// the tasks the run record names.
const STOP_TREE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Stop the run's root, reviewer and advisor tasks, every task a step
/// recorded, and every unsettled task filed under the run. Tasks that cannot
/// be read in time leave the named ones. Stopping a task that has already
/// settled, or is unknown, is a no-op.
async fn stop_run_tasks(state: &AppState, by: &TaskPrincipal, run: &Run) {
    let mut ids: Vec<String> = [
        run.task_id.as_ref(),
        run.state.reviewer_task_id.as_ref(),
        run.state.advisor_task_id.as_ref(),
    ]
    .into_iter()
    .flatten()
    .chain(
        run.state
            .steps
            .iter()
            .filter_map(|step| step.task_id.as_ref()),
    )
    .cloned()
    .collect();
    match tokio::time::timeout(STOP_TREE_WAIT, run_tasks_to_stop(state, run)).await {
        Ok(Ok(found)) => ids.extend(found),
        Ok(Err(error)) => {
            tracing::warn!(run = %run.id, %error, "run tasks unreadable; stopping the named tasks")
        }
        Err(_) => {
            tracing::warn!(run = %run.id, "run tasks read timed out; stopping the named tasks")
        }
    }
    // The Lead first, alone: once it reads Cancelled, no Bot's end is told
    // to it as a new turn.
    if let Some(lead) = run.task_id.clone() {
        ids.retain(|id| *id != lead);
        let _ = state.tasks.cancel(state, by, &TaskId(lead)).await;
    }
    ids.sort();
    ids.dedup();
    // Several at once, as the close does: a hung agent holds up only its own.
    use futures::stream::{self, StreamExt};
    stream::iter(ids)
        .map(|id| async move { state.tasks.cancel(state, by, &TaskId(id)).await })
        .buffer_unordered(STOP_CONCURRENCY)
        .for_each(|_| async {})
        .await;
}

/// How many of a run's tasks the route's own stop cancels at once.
const STOP_CONCURRENCY: usize = 8;

/// The run as stored, with its task tree, without the lock and without a pass.
pub(in crate::orchestration) async fn observe(state: &AppState, run: &Run) -> Value {
    let tasks = match run.task_id.as_deref() {
        Some(root) => load_orchestration_tasks(state, run, root)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    present(state, run, &tasks).await
}

/// Cancel stays the way out of a run that is stuck: it stops the run's tasks
/// first, without the run's lock, which releases a pass waiting on an agent.
/// Then it queues the state change and waits for it for a bounded time; past
/// that it answers 202 with the run as stored, and the change still lands.
pub(super) async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let caller = require_device(&state, &headers)?;
    let request: RefBody = body(&bytes)?;
    let client_ref = client_ref(request.client_ref)?;
    let seen = store::read(&state.db, id.clone())
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    let principal = TaskPrincipal {
        kind: PrincipalKind::Device,
        id: caller,
    };
    // A run that has finished stays as it ended: a cancel from an older
    // screen changes nothing and stops nothing. A failed one may still have
    // work open, and is stopped.
    if super::attention::finished(&seen) && seen.state.mao_phase != Phase::Failed {
        return Ok((StatusCode::OK, Json(observe(&state, &seen).await)));
    }
    stop_run_tasks(&state, &principal, &seen).await;
    // The kernel stops the run, and its `CancelTasks` stops every task
    // filed under it, read when it runs (what started since).
    let submitted = tokio::time::timeout(
        CANCEL_WAIT,
        kernel::submit(&state, &id, Input::Cancel, client_ref),
    )
    .await;
    match submitted {
        Ok(Ok(run)) => Ok((StatusCode::OK, Json(observe(&state, &run).await))),
        Ok(Err(KernelError::NotFound)) => Err(run_not_found()),
        Ok(Err(KernelError::Store(error))) => Err(internal(error)),
        // Refused: it finished meanwhile (an approval landing first
        // stands); or not taken in time: it still lands.
        Ok(Err(KernelError::Refused(_))) => {
            let run = read(&state, &id).await?;
            Ok((StatusCode::OK, Json(observe(&state, &run).await)))
        }
        Ok(Err(KernelError::Unavailable)) | Err(_) => {
            let run = read(&state, &id).await?;
            Ok((StatusCode::ACCEPTED, Json(observe(&state, &run).await)))
        }
    }
}

async fn read(state: &AppState, id: &str) -> ApiResult<Run> {
    store::read(&state.db, id.to_owned())
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)
}
