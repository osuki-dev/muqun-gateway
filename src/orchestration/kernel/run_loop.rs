//! Each run's input loop: inputs to one run are taken one at a time, in the
//! order they arrived. Each is decided, committed in one transaction with its
//! actions, then published.
#![allow(dead_code)]

use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use super::types::Input;
use super::{store as kernel_store, Engine, KernelError, Submitted};
use crate::orchestration::locks::reconcile_lock;
use crate::orchestration::{store, Run};
use crate::AppState;

/// One input waiting for its turn.
pub(super) struct Job {
    pub input: Input,
    pub client_ref: Option<String>,
    pub reply: Option<oneshot::Sender<Result<Submitted, KernelError>>>,
}

/// How long a run's loop waits for another input before it ends.
const IDLE: Duration = Duration::from_secs(30);

/// Queue `job` on run `run_id`'s loop, starting the loop if it is not running.
pub(super) fn enqueue(state: &AppState, engine: &Engine, run_id: &str, job: Job) {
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
        engine.clone(),
        run_id.to_owned(),
        receiver,
    ));
    inner.track(task.abort_handle());
}

async fn run(
    state: AppState,
    engine: Engine,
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
        let answer = apply(&state, &engine, &run_id, job.input, job.client_ref).await;
        if let Some(reply) = job.reply {
            let _ = reply.send(answer);
        }
    }
}

/// Decide and commit one input under the run's lock, then publish.
async fn apply(
    state: &AppState,
    engine: &Engine,
    run_id: &str,
    input: Input,
    client_ref: Option<String>,
) -> Result<Submitted, KernelError> {
    let guard = reconcile_lock(run_id).lock_owned().await;
    if let Some(client_ref) = client_ref.as_deref() {
        if let Some(answer) = kernel_store::answer_of(&state.db, run_id, client_ref)
            .await
            .map_err(KernelError::Store)?
        {
            let run: Run =
                serde_json::from_value(answer).map_err(|error| KernelError::Store(error.into()))?;
            return Ok(Submitted {
                run,
                repeated: true,
            });
        }
    }
    let read = store::read(&state.db, run_id.to_owned())
        .await
        .map_err(KernelError::Store)?
        .ok_or(KernelError::NotFound)?;
    let decision = (engine.decide)(&read.state, &input, crate::tasks::domain::now_ms());
    if let Some(code) = decision.refused {
        return Err(KernelError::Refused(code));
    }
    let mut next = read.clone();
    next.state = decision.state.clone();
    if next.state != read.state || !decision.actions.is_empty() {
        next.rev = read.rev + 1;
    }
    let answer = serde_json::to_value(&next).map_err(|error| KernelError::Store(error.into()))?;
    let committed =
        kernel_store::commit_decision(&state.db, run_id, &decision, client_ref.as_deref(), &answer)
            .await
            .map_err(KernelError::Store)?;
    drop(guard);
    if let Some(rev) = committed {
        next.rev = rev;
        crate::orchestration::changed(state, &next).await;
        if !decision.actions.is_empty() {
            state.orchestration_kernel.inner.wake.notify_one();
        }
    }
    Ok(Submitted {
        run: next,
        repeated: false,
    })
}
