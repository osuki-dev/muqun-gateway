//! The executor: runs due actions through `Effects`, retries a failure with
//! backoff, records the outcome and reports it to the run as `ActionDone`.
//!
//! Every action is read from `run_actions`, so an action stored but not
//! finished when the gateway stopped is found again after a restart. An
//! action is finished at most once (`done_ms` is set once), and its outcome
//! is reported under the `client_ref` `action:{key}`, so the run takes it
//! once. Effects get the action key to pass as the `client_ref` of what they
//! create, so a try cut off by a restart finds its earlier creation.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::time::Duration;

use futures::stream::{self, StreamExt};

use super::store::{self as kernel_store, Pending};
use super::types::{Action, ActionOutcome, Input};
use super::Engine;
use crate::orchestration::store;
use crate::AppState;

/// The waits before the second, third and fourth try. After the fourth
/// failure the action is finished as `Failed`.
pub(super) const BACKOFF_MS: [u64; 3] = [2_000, 10_000, 60_000];
/// `CancelTasks` cancels this many tasks at once,
const CANCEL_CONCURRENCY: usize = 8;
/// and gives each this long.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest the executor sleeps without looking at the table.
const IDLE: Duration = Duration::from_secs(30);

/// The executor's loop. Reports outcomes a restart left unreported, then runs
/// every decision's due actions, one decision's actions in their order.
pub(super) async fn run(state: AppState, engine: Engine) {
    report_unreported(&state, &engine).await;
    let inner = state.orchestration_kernel.inner.clone();
    loop {
        // Registered before reading the table, so a commit in between wakes us.
        let woken = inner.wake.notified();
        let sleep = match kernel_store::pending(&state.db).await {
            Ok(pending) => start_due(&state, &engine, pending),
            Err(error) => {
                tracing::warn!(%error, "run actions could not be read");
                Duration::from_secs(2)
            }
        };
        tokio::select! {
            _ = woken => {}
            _ = tokio::time::sleep(sleep) => {}
        }
    }
}

/// Start a worker for every decision whose next action is due and that has
/// none running. Returns how long until the next action falls due.
fn start_due(state: &AppState, engine: &Engine, pending: Vec<Pending>) -> Duration {
    let now = crate::tasks::domain::now_ms();
    let mut next: BTreeMap<(String, u64), Pending> = BTreeMap::new();
    for action in pending {
        // `pending` is in order: the first of each decision is its next.
        next.entry(action.group()).or_insert(action);
    }
    let mut sleep = IDLE;
    let inner = &state.orchestration_kernel.inner;
    for (group, action) in next {
        if action.not_before_ms > now {
            sleep = sleep.min(Duration::from_millis(action.not_before_ms - now));
            continue;
        }
        if !inner.begin(&group) {
            continue;
        }
        let (state, engine) = (state.clone(), engine.clone());
        let task = tokio::spawn(async move {
            work_through(&state, &engine, &group).await;
            let inner = &state.orchestration_kernel.inner;
            inner.end(&group);
            inner.wake.notify_one();
        });
        inner.track(task.abort_handle());
    }
    sleep
}

/// Run one decision's actions in order while the next is due.
async fn work_through(state: &AppState, engine: &Engine, group: &(String, u64)) {
    loop {
        let next = match kernel_store::pending(&state.db).await {
            Ok(pending) => pending.into_iter().find(|action| &action.group() == group),
            Err(error) => {
                tracing::warn!(%error, "run actions could not be read");
                return;
            }
        };
        let Some(action) = next else { return };
        if action.not_before_ms > crate::tasks::domain::now_ms() {
            return;
        }
        if !execute(state, engine, &action).await {
            return;
        }
    }
}

/// Try `pending` once. Returns whether it finished (the next action of its
/// decision may go).
async fn execute(state: &AppState, engine: &Engine, pending: &Pending) -> bool {
    let Ok(action) = serde_json::from_str::<Action>(&pending.body) else {
        let outcome = ActionOutcome::Failed {
            reason: "the stored action could not be read".into(),
        };
        return conclude(state, engine, pending, outcome).await;
    };
    let run = match store::read(&state.db, pending.run_id.clone()).await {
        Ok(Some(run)) => run,
        Ok(None) => {
            // The run is gone: abandon the action, nobody is left to tell.
            let outcome = ActionOutcome::Failed {
                reason: "the run no longer exists".into(),
            };
            return kernel_store::finish(&state.db, &pending.run_id, &pending.key, &outcome)
                .await
                .is_ok();
        }
        Err(error) => {
            tracing::warn!(%error, "a run could not be read for its action");
            return false;
        }
    };
    let outcome = match &action {
        Action::CancelTasks { task_ids } => cancel_all(state, engine, &run, task_ids).await,
        _ => engine.effects.run(state, &run, &action).await,
    };
    if let ActionOutcome::Failed { .. } = &outcome {
        if let Some(wait) = BACKOFF_MS.get(pending.tries as usize) {
            let at = crate::tasks::domain::now_ms() + wait;
            if let Err(error) =
                kernel_store::retry_at(&state.db, &pending.run_id, &pending.key, at).await
            {
                tracing::warn!(%error, "a failed action could not be rescheduled");
            }
            return false;
        }
    }
    conclude(state, engine, pending, outcome).await
}

/// Cancel each task on its own, at most `CANCEL_CONCURRENCY` at once and
/// `CANCEL_TIMEOUT` each, so one stuck cancel holds up nothing else.
async fn cancel_all(
    state: &AppState,
    engine: &Engine,
    run: &crate::orchestration::Run,
    task_ids: &[String],
) -> ActionOutcome {
    let outcomes: Vec<(String, Option<ActionOutcome>)> = stream::iter(task_ids.iter().cloned())
        .map(|task_id| async move {
            let action = Action::CancelTasks {
                task_ids: vec![task_id.clone()],
            };
            let outcome =
                tokio::time::timeout(CANCEL_TIMEOUT, engine.effects.run(state, run, &action)).await;
            (task_id, outcome.ok())
        })
        .buffer_unordered(CANCEL_CONCURRENCY)
        .collect()
        .await;
    let failed: Vec<String> = outcomes
        .into_iter()
        .filter(|(_, outcome)| !matches!(outcome, Some(ActionOutcome::Done { .. })))
        .map(|(task_id, _)| task_id)
        .collect();
    if failed.is_empty() {
        ActionOutcome::Done {
            detail: serde_json::json!({ "cancelled": task_ids.len() }),
        }
    } else {
        ActionOutcome::Failed {
            reason: format!("could not cancel {}", failed.join(", ")),
        }
    }
}

/// Finish the action and report its outcome to the run.
async fn conclude(
    state: &AppState,
    engine: &Engine,
    pending: &Pending,
    outcome: ActionOutcome,
) -> bool {
    match kernel_store::finish(&state.db, &pending.run_id, &pending.key, &outcome).await {
        Ok(true) => {
            report(state, engine, &pending.run_id, &pending.key, outcome).await;
            true
        }
        Ok(false) => true,
        Err(error) => {
            tracing::warn!(%error, "an action's outcome could not be recorded");
            false
        }
    }
}

async fn report(
    state: &AppState,
    engine: &Engine,
    run_id: &str,
    key: &str,
    outcome: ActionOutcome,
) {
    let input = Input::ActionDone {
        key: key.to_owned(),
        outcome,
    };
    let done_ref = kernel_store::done_ref(key);
    if let Err(error) = super::submit_with(state, engine, run_id, input, Some(done_ref)).await {
        // Recorded already: the next start reports it again.
        tracing::warn!(?error, "an action's outcome could not be reported");
    }
}

/// Report the outcomes a restart cut off between recording and reporting.
async fn report_unreported(state: &AppState, engine: &Engine) {
    match kernel_store::unreported(&state.db).await {
        Ok(rows) => {
            for (run_id, key, outcome) in rows {
                report(state, engine, &run_id, &key, outcome).await;
            }
        }
        Err(error) => tracing::warn!(%error, "unreported action outcomes could not be read"),
    }
}
