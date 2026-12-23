//! Each run's input loop: inputs to one run are taken one at a time, in the
//! order they arrived. Each is decided, committed in one transaction with its
//! actions, then published.

use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::types::Input;
use super::{store as kernel_store, KernelError, Wiring};
use crate::orchestration::locks::reconcile_lock;
use crate::orchestration::{store, Run};
use crate::AppState;

/// One input waiting for its turn.
pub(super) struct Job {
    pub input: Input,
    pub client_ref: Option<String>,
    pub reply: Option<oneshot::Sender<Result<Run, KernelError>>>,
}

/// How long a run's loop waits for another input before it ends.
const IDLE: Duration = Duration::from_secs(30);

/// Queue `job` on run `run_id`'s loop, starting the loop if it is not running.
pub(super) fn enqueue(state: &AppState, wiring: &Wiring, run_id: &str, job: Job) {
    let inner = &state.orchestration_kernel.inner;
    // Senders are taken and used under this lock, and a loop only ends after
    // finding its queue empty under it, so no input is ever lost.
    let mut runs = inner.runs.lock().unwrap_or_else(|e| e.into_inner());
    let job = match runs.get(run_id) {
        Some(sender) => match sender.send(job) {
            Ok(()) => return,
            Err(mpsc::error::SendError(job)) => job,
        },
        None => job,
    };
    let (sender, receiver) = mpsc::unbounded_channel();
    let _ = sender.send(job);
    runs.insert(run_id.to_owned(), sender);
    let task = tokio::spawn(run(
        state.clone(),
        wiring.clone(),
        run_id.to_owned(),
        receiver,
    ));
    inner.track(task.abort_handle());
}

async fn run(
    state: AppState,
    wiring: Wiring,
    run_id: String,
    mut jobs: mpsc::UnboundedReceiver<Job>,
) {
    loop {
        let job = match tokio::time::timeout(IDLE, jobs.recv()).await {
            Ok(Some(job)) => job,
            Ok(None) => return,
            Err(_) => {
                let inner = &state.orchestration_kernel.inner;
                let mut runs = inner.runs.lock().unwrap_or_else(|e| e.into_inner());
                if jobs.is_empty() {
                    runs.remove(&run_id);
                    return;
                }
                continue;
            }
        };
        let answer = apply(&state, &wiring, &run_id, job.input, job.client_ref).await;
        if let Some(reply) = job.reply {
            let _ = reply.send(answer);
        }
    }
}

/// Decide and commit one input under the run's lock, then publish.
async fn apply(
    state: &AppState,
    wiring: &Wiring,
    run_id: &str,
    input: Input,
    client_ref: Option<String>,
) -> Result<Run, KernelError> {
    let guard = reconcile_lock(run_id).lock_owned().await;
    if let Some(client_ref) = client_ref.as_deref() {
        if let Some(answer) = kernel_store::answer_of(&state.db, run_id, client_ref)
            .await
            .map_err(KernelError::Store)?
        {
            let run: Run =
                serde_json::from_value(answer).map_err(|error| KernelError::Store(error.into()))?;
            return Ok(run);
        }
    }
    let read = store::read(&state.db, run_id.to_owned())
        .await
        .map_err(KernelError::Store)?
        .ok_or(KernelError::NotFound)?;
    // The Lead is the run's root task: a run bound before the kernel knew
    // of it (or whose announcement was lost) still has one.
    let mut current = read.state.clone();
    if let Some(effective) = crate::orchestration::settings::for_dispatch(&state.db, &read)
        .await
        .map_err(KernelError::Store)?
        .filter(|effective| effective.state.pool_settings_rev != current.pool_settings_rev)
    {
        let strong = crate::orchestration::candidates::probe_specs(
            state,
            effective.request.shepherd_pool,
            true,
        )
        .await;
        let fast = crate::orchestration::candidates::probe_specs(
            state,
            effective.request.agent_pool,
            false,
        )
        .await;
        if let Some(route) = &mut current.route_decision {
            route.candidates = strong;
        }
        current.worker_statuses = fast;
        current.pool_settings_rev = effective.state.pool_settings_rev;
    }
    if current.lead_task_id.is_none() {
        current.lead_task_id = read.task_id.clone();
    }
    let mut decision = (wiring.decide)(&current, &input, crate::tasks::domain::now_ms());
    if let Some(code) = decision.refused {
        return Err(KernelError::Refused(code));
    }
    let mut next = read.clone();
    next.state = decision.state.clone();
    // A finished run's attention follows from its state alone: recorded
    // with the decision, so reading it later writes nothing.
    if crate::orchestration::attention::finished_state(&next.state) {
        crate::orchestration::attention::record(&mut next, &[]);
        decision.state = next.state.clone();
    }
    // `commit_decision` stores the answer with the revision it assigned.
    let answer = serde_json::to_value(&next).map_err(|error| KernelError::Store(error.into()))?;
    let committed =
        kernel_store::commit_decision(&state.db, run_id, &decision, client_ref.as_deref(), &answer)
            .await
            .map_err(KernelError::Store)?;
    drop(guard);
    if let Some(rev) = committed {
        next.rev = rev;
        present_terminal_review_notice(state, &read, &next).await;
        crate::orchestration::changed(state, &next).await;
        // Every revision: it may have planned actions or stopped the run.
        state.orchestration_kernel.inner.wake.notify_one();
    }
    Ok(next)
}

/// Surface a collapsible `Independent review` notice card in the Lead session
/// timeline when the final review gate settles without starting another rework
/// turn (`Passed`, or `ChangesRequested` at `MAX_REVIEW_ROUNDS`).
async fn present_terminal_review_notice(state: &AppState, prev: &Run, next: &Run) {
    use crate::orchestration::kernel::types::{GateStatus, ReviewOutcome};
    if prev.state.gates.review == next.state.gates.review {
        return;
    }
    if !matches!(
        next.state.gates.review,
        GateStatus::Passed | GateStatus::ChangesRequested
    ) {
        return;
    }
    let Some(verdict) = next
        .state
        .gates
        .verdict
        .as_ref()
        .or(next.state.gates.rejection.as_ref())
    else {
        return;
    };
    let lead_asid = match next
        .state
        .coder_asid
        .as_deref()
        .or(next.request.asid.as_deref())
    {
        Some(asid) if !asid.trim().is_empty() => Some(asid.to_owned()),
        _ => {
            if let Some(lead_tid) = next.state.lead_task_id.as_ref().or(next.task_id.as_ref()) {
                match state
                    .tasks
                    .task(&crate::tasks::domain::TaskId(lead_tid.clone()))
                    .await
                {
                    Ok(Some(t)) => match t.binding {
                        crate::tasks::domain::TaskBinding::AgentSession { asid, .. } => Some(asid),
                        _ => None,
                    },
                    _ => None,
                }
            } else {
                None
            }
        }
    };
    let Some(lead_asid) = lead_asid else {
        return;
    };
    let Some(mgr) = state.agent_runtime.manager_for_session(&lead_asid).await else {
        return;
    };
    let status = match verdict.outcome {
        ReviewOutcome::Pass => "**Passed**",
        ReviewOutcome::ChangesRequested => "**Changes requested**",
    };
    let summary = verdict.summary.trim();
    let mut body = if summary.is_empty() {
        status.to_owned()
    } else {
        format!("{status} — {summary}")
    };
    if !verdict.issues.is_empty() {
        body.push_str("\n\n");
        for issue in &verdict.issues {
            let sev = issue.severity.trim().to_ascii_uppercase();
            let place = match (&issue.file, issue.line) {
                (Some(f), Some(l)) => format!(" `{f}:{l}` —"),
                (Some(f), None) => format!(" `{f}` —"),
                _ => String::new(),
            };
            body.push_str(&format!("- **[{sev}]**{place} {}\n", issue.note.trim()));
        }
    }
    mgr.mirror()
        .present_system_notice(
            &crate::agents::domain::AgentSessionId(lead_asid),
            "Independent review",
            body.trim(),
        )
        .await;
}
