use serde_json::{json, Value};

use crate::agents::domain::{AgentPart, AgentSessionId, TimelineRole};
use crate::orchestration::{concise_excerpt, Run};
use crate::tasks::{
    domain::{TaskBinding, TaskId, TaskKind, TaskState},
    service::TaskView,
};
use crate::AppState;

/// The most tasks a run's view lists: exactly this many means some may be
/// left out (`truncated`).
pub(super) const TASKS_SHOWN: usize = 1000;

/// The run's tasks: its root's tree, and every task filed under it (a Lead
/// delegating from a session filed under the run files its Bots there), at
/// most [`TASKS_SHOWN`].
pub(super) async fn load_orchestration_tasks(
    state: &AppState,
    run: &Run,
    root_id: &str,
) -> anyhow::Result<Vec<TaskView>> {
    let mut tasks = state
        .tasks
        .tree(&TaskId(root_id.to_string()), None, TASKS_SHOWN)
        .await?;
    let filed = state
        .tasks
        .tasks_of_run(&run.id)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    for task in filed {
        if tasks.len() >= TASKS_SHOWN {
            break;
        }
        if !tasks.iter().any(|known| known.task_id == task.task_id) {
            tasks.push(task);
        }
    }
    Ok(tasks)
}

/// Every unsettled task filed under the run, for Stop.
pub(super) async fn run_tasks_to_stop(state: &AppState, run: &Run) -> anyhow::Result<Vec<String>> {
    Ok(state
        .tasks
        .tasks_of_run(&run.id)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .into_iter()
        .filter(|task| !task.state.is_terminal())
        .map(|task| task.task_id)
        .collect())
}

pub(in crate::orchestration) async fn latest_assistant_text(
    state: &AppState,
    agent_id: &str,
    asid: &str,
) -> Option<String> {
    let manager = state.agent_runtime.manager_for_agent(agent_id).await?;
    let snapshot = manager
        .sessions()
        .get_snapshot(&AgentSessionId(asid.to_string()))
        .await
        .ok()?;
    let last_msg_id = snapshot
        .timeline
        .iter()
        .rev()
        .find(|item| {
            item.role == TimelineRole::Assistant && matches!(item.part, AgentPart::Text { .. })
        })?
        .message_id
        .clone();
    let mut text = String::new();
    for item in &snapshot.timeline {
        if item.role == TimelineRole::Assistant && item.message_id == last_msg_id {
            if let AgentPart::Text { text: chunk } = &item.part {
                if !text.is_empty() && !chunk.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
    }
    (!text.trim().is_empty()).then_some(text)
}

/// A sub-task the run waits for: not its root, not one of its own step tasks
/// (the gate's review and checks among them), and still running.
/// `attention` counts these.
pub(in crate::orchestration) fn is_active_subtask(
    task: &TaskView,
    root: &str,
    run_task_ref: &str,
) -> bool {
    task.task_id != root
        && !is_internal_step_task(task, run_task_ref)
        && matches!(
            task.state,
            TaskState::Queued | TaskState::Dispatching | TaskState::Working
        )
}

pub(in crate::orchestration) fn is_internal_step_task(task: &TaskView, run_task_ref: &str) -> bool {
    let review_prefix = format!("{run_task_ref}:review:");
    let rework_prefix = format!("{run_task_ref}:rework:");
    let failover_prefix = format!("{run_task_ref}:failover:");
    let advisor_prefix = format!("{run_task_ref}:advisor:");
    // What the kernel opened for one of the run's actions.
    let kernel_prefix = run_task_ref
        .strip_prefix("orchestration:")
        .map(|run_id| crate::orchestration::kernel::store::effect_ref(run_id, ""));
    // A Lead's try under the run's own reference (one the start gave away)
    // is told by the run's takeover, not as a sub-task.
    task.client_ref.as_deref().is_some_and(|cref| {
        cref == run_task_ref
            || kernel_prefix
                .as_deref()
                .is_some_and(|prefix| cref.starts_with(prefix))
            || cref.starts_with(&review_prefix)
            || cref.starts_with(&rework_prefix)
            || cref.starts_with(&failover_prefix)
            || cref.starts_with(&advisor_prefix)
    })
}

pub(super) fn extract_subtasks_view(
    tasks: &[TaskView],
    root_id: &str,
    run_task_ref: &str,
) -> Vec<Value> {
    tasks
        .iter()
        .filter(|task| task.task_id != root_id && !is_internal_step_task(task, run_task_ref))
        .take(32)
        .map(|task| {
            let (agent_id, asid, machine) = match &task.binding {
                TaskBinding::AgentSession { agent_id, asid } => {
                    (Some(agent_id.clone()), Some(asid.clone()), None)
                }
                TaskBinding::Peer { peer_name, .. } => (None, None, Some(peer_name.clone())),
                TaskBinding::Pane { agent_id, .. } => (agent_id.clone(), None, None),
                TaskBinding::None => (None, None, None),
            };
            json!({
                "task_id": task.task_id,
                "title": task.title,
                "goal": concise_excerpt(&task.goal, 180),
                "kind": match task.kind {
                    TaskKind::Delegation => "delegation",
                    TaskKind::Command => "command",
                },
                "state": task.state,
                "agent_id": agent_id,
                "asid": asid,
                "machine": machine,
                "summary": task.summary.as_deref().map(|s| concise_excerpt(s, 220)),
                "progress": task.progress,
                "updated_ms": task.updated_ms,
            })
        })
        .collect()
}
