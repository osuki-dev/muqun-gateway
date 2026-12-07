use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use futures::future::FutureExt;
use serde::Deserialize;
use serde_json::Value;

use super::tasks_view::{load_orchestration_tasks, run_tasks_to_stop};
use super::write::{spawn_write, write_run};
use super::{agent_asid, internal, render, run_not_found, view};
use crate::orchestration::{concise_excerpt, store, PipelineStep, Run};
use crate::tasks::{
    domain::{
        now_ms, ForwardingContext, PrincipalKind, Requested, TaskId, TaskOrigin, TaskPrincipal,
    },
    service::{DelegateRequest, Delivery},
};
use crate::{require_device, ApiResult, AppState};

#[derive(Deserialize, Default)]
pub(super) struct ReworkBody {
    #[serde(default)]
    feedback: Option<String>,
    #[serde(default)]
    selected_findings: Option<Vec<usize>>,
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

pub(super) async fn approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let (run, _) = write_run(
        &state,
        &id,
        "approved",
        Box::new(move |run: &mut Run| {
            async move {
                run.state.accepted = true;
                run.state.mao_phase = "approved".into();
                run.state.verdict = Some("approved".into());
                run.state.steps.push(PipelineStep {
                    kind: "verdict".into(),
                    round: run.state.round,
                    title: "Accepted manually".into(),
                    detail: "Approved via control API".into(),
                    status: "completed".into(),
                    asid: None,
                    task_id: None,
                    time_ms: now_ms(),
                });
                Ok(())
            }
            .boxed()
        }),
    )
    .await?;
    view(&state, &run.id).await
}

pub(super) async fn rework(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Option<ReworkBody>>>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let body_state = state.clone();
    let (run, _) = write_run(
        &state,
        &id,
        "rework_started",
        Box::new(move |run: &mut Run| {
            async move {
                let state = body_state;
        let next_round = run.state.round.saturating_add(1);
        if next_round > run.state.max_rounds {
            run.state.max_rounds = next_round;
        }
        run.state.round = next_round;
        run.state.mao_phase = "coding".into();
        run.state.accepted = false;

        let rework_body = body.and_then(|Json(b)| b).unwrap_or_default();
        let feedback = rework_body
            .feedback
            .or_else(|| run.state.review_summary.clone())
            .unwrap_or_else(|| "Continue improving based on review findings.".into());
        let chosen_findings: Vec<super::ReviewFinding> = match rework_body.selected_findings {
            Some(indices) => indices
                .into_iter()
                .filter_map(|i| run.state.findings.get(i).cloned())
                .collect(),
            None => run.state.findings.clone(),
        };
        let issues_block = format_findings_for_rework(&chosen_findings);
        let rework_goal = format!(
            "[Shepherd Manual Rework · Round {next_round}/{}]\n\nGoal:\n{}\n\nFeedback:\n{feedback}{issues_block}",
            run.state.max_rounds, run.request.goal
        );
        let by = Requested {
            forwarding: ForwardingContext::Unknown,
            by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: owner,
            },
            origin: TaskOrigin::Device,
            parent: run.task_id.clone().map(TaskId),
            name: None,
            server_id: None,
        };
        let active_coder = run.effective_coder();
        let make_rework_req = |suffix: &str| DelegateRequest {
            goal: rework_goal.clone(),
            cwd: Some(run.request.cwd.clone()),
            agent_id: Some(active_coder.agent.clone()),
            model: active_coder.model.clone(),
            variant: active_coder.variant.clone(),
            client_ref: Some(format!("{}:rework:{next_round}{suffix}", run.task_ref())),
            label: Some(format!("Rework #{next_round}")),
            delivery: Some(Delivery::Session),
            computer_ids: run.request.computer_ids.clone(),
            mode: run.request.mode.clone(),
            machine: active_coder
                .machine
                .clone()
                .or_else(|| run.request.machine.clone()),
            mentions: run.request.mentions.clone(),
            session_id: None,
            attachments: vec![],
        };
        let mut delegated = state
            .tasks
            .delegate_in_session(
                &state,
                by.clone(),
                make_rework_req(""),
                run.state.coder_asid.as_deref(),
                Some(&format!("Shepherd Rework #{next_round}")),
                run.request.auto_approve.unwrap_or(true),
                None,
            )
            .await;
        if delegated.is_err() && run.state.coder_asid.is_some() {
            // Previous lead session may have disappeared across a restart; retry cleanly in a fresh session.
            delegated = state
                .tasks
                .delegate_in_session(
                    &state,
                    by,
                    make_rework_req(":fresh"),
                    None,
                    Some(&format!("Shepherd Rework #{next_round}")),
                    run.request.auto_approve.unwrap_or(true),
                    None,
                )
                .await;
        }
        let rework_tid = match &delegated {
            Ok(task) => {
                if let Some((_, asid)) = agent_asid(&task.binding) {
                    run.state.coder_asid = Some(asid);
                }
                Some(task.task_id.clone())
            }
            Err(error) => {
                run.state.mao_phase = "failed".into();
                run.state.review_summary = Some(format!("Rework dispatch failed: {error}"));
                None
            }
        };
        run.state.steps.push(PipelineStep {
            kind: "rework".into(),
            round: next_round,
            title: format!("Rework #{next_round} · {}", active_coder.agent),
            detail: match &delegated {
                Ok(_) => concise_excerpt(&feedback, 220),
                Err(error) => error.to_string(),
            },
            status: if delegated.is_ok() {
                "running".into()
            } else {
                "failed".into()
            },
            asid: run.state.coder_asid.clone(),
            task_id: rework_tid,
            time_ms: now_ms(),
        });
        Ok(())
            }
            .boxed()
        }),
    )
    .await?;
    view(&state, &run.id).await
}

/// How long `cancel` waits for its state change before answering 202.
#[cfg(not(test))]
const CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

#[cfg(test)]
const CANCEL_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// How long `stop_run_tasks` waits for the run's task tree before stopping
/// only the tasks the run record names.
const STOP_TREE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Stop the run's root, reviewer and advisor tasks, every task a step
/// recorded (a coder rework task is tracked only there), and every unsettled
/// task of the run (`run_tasks_to_stop`: the root's tree and the tasks the
/// Lead started). A tree that cannot be read in time leaves the named
/// tasks. Stopping a task that has already settled, or is unknown, is a no-op.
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
    if let Some(root) = run.task_id.as_deref() {
        let tree = tokio::time::timeout(STOP_TREE_WAIT, run_tasks_to_stop(state, run, root)).await;
        match tree {
            Ok(Ok(found)) => ids.extend(found),
            Ok(Err(error)) => {
                tracing::warn!(run = %run.id, %error, "run task tree unreadable; stopping the named tasks")
            }
            Err(_) => {
                tracing::warn!(run = %run.id, "run task tree read timed out; stopping the named tasks")
            }
        }
    }
    ids.sort();
    ids.dedup();
    for id in ids {
        let _ = state.tasks.cancel(state, by, &TaskId(id)).await;
    }
}

/// The run as stored, with its task tree, without the lock and without a pass.
pub(in crate::orchestration) async fn observe(state: &AppState, run: &Run) -> Value {
    let tasks = match run.task_id.as_deref() {
        Some(root) => load_orchestration_tasks(state, run, root)
            .await
            .unwrap_or_default(),
        None => Vec::new(),
    };
    render(run, &tasks)
}

/// Cancel stays the way out of a run that is stuck: it stops the run's tasks
/// first, without the run's lock, which releases a pass waiting on an agent.
/// Then it queues the state change and waits for it for a bounded time; past
/// that it answers 202 with the run as stored, and the change still lands.
pub(super) async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let caller = require_device(&state, &headers)?;
    let seen = store::read(&state.db, id.clone())
        .await
        .map_err(internal)?
        .ok_or_else(run_not_found)?;
    let principal = TaskPrincipal {
        kind: PrincipalKind::Device,
        id: caller,
    };
    // A run that has finished stays as it ended: a cancel from an older
    // screen changes nothing and stops nothing.
    if super::attention::finished(&seen) {
        return Ok((StatusCode::OK, Json(observe(&state, &seen).await)));
    }
    stop_run_tasks(&state, &principal, &seen).await;
    let body_state = state.clone();
    let queued = spawn_write(
        &state,
        &id,
        None,
        "cancelled",
        Box::new(move |run: &mut Run| {
            async move {
                let state = body_state;
                // Nor does one that finished between this request and its
                // turn (an approval landing first stands).
                if super::attention::finished(run) {
                    return Ok(());
                }
                run.state.mao_phase = "cancelled".into();
                run.state.accepted = false;
                for step in &mut run.state.steps {
                    if step.status == "running" {
                        step.status = "cancelled".into();
                    }
                }
                run.state.steps.push(PipelineStep {
                    kind: "system".into(),
                    round: run.state.round,
                    title: "Stopped".into(),
                    detail: "Cancelled via control API".into(),
                    status: "cancelled".into(),
                    asid: None,
                    task_id: None,
                    time_ms: now_ms(),
                });
                // Tasks a pass started since the first stop.
                stop_run_tasks(&state, &principal, run).await;
                run.state.advisor_task_id = None;
                Ok(())
            }
            .boxed()
        }),
    );
    match tokio::time::timeout(CANCEL_WAIT, queued).await {
        Ok(written) => {
            let (run, _) = written.map_err(internal)??;
            Ok((StatusCode::OK, Json(observe(&state, &run).await)))
        }
        Err(_) => {
            let run = store::read(&state.db, id)
                .await
                .map_err(internal)?
                .ok_or_else(run_not_found)?;
            Ok((StatusCode::ACCEPTED, Json(observe(&state, &run).await)))
        }
    }
}
