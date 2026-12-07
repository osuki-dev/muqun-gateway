//! The executor: runs due actions through `Effects`, retries an error the
//! effect returned with backoff, records the outcome and reports it to the run
//! as `ActionDone`.
//!
//! Every action is read from `run_actions`, so an action stored but not
//! finished when the gateway stopped is found again after a restart. Each try
//! is claimed in the store before it runs (`store::begin_try`), so a stale
//! read can never run a try twice. An action is finished at most once, and its
//! outcome is reported under `store::done_ref(key)`, so the run takes it once.
//!
//! Order, per run:
//! - Actions start in commit order per target task: an action waits while an
//!   earlier action of its run with a conflicting lane has started and is
//!   unfinished (also in backoff) or is due and not started. A delayed action
//!   that was never tried blocks nothing.
//! - One action at a time per task: an action also waits while any other
//!   action with a conflicting lane is running, earlier or later.
//! - An action without a single target task is a barrier: its lane conflicts
//!   with every other.
//! - Urgent actions (`CancelTasks`, `Interrupt`) wait for nothing and take no
//!   slot of the cap; they still hold up later actions of their lane.
//! - When a run is stopped (cancelled), its actions other than urgent ones are
//!   finished as stopped: a waiting one never starts, a running one is dropped
//!   and its outcome discarded.
//!
//! The cap: at most `ACTION_CAP` non-urgent actions run at once over all runs;
//! a free slot goes to the action that has been due longest.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt};
use futures::stream::{self, StreamExt};

use super::store::{self as kernel_store, Pending};
use super::types::{Action, ActionOutcome, Input};
use super::{Inner, KernelError, Wiring};
use crate::orchestration::{store, Run};
use crate::AppState;

/// The waits before the second, third and fourth try. After the fourth
/// failed try the action is finished as `Failed`.
pub(super) const BACKOFF_MS: [u64; 3] = [2_000, 10_000, 60_000];
const MAX_TRIES: u32 = BACKOFF_MS.len() as u32 + 1;
/// At most this many non-urgent actions run at once, over all runs.
pub(super) const ACTION_CAP: usize = 16;
/// `CancelTasks` cancels this many tasks at once,
const CANCEL_CONCURRENCY: usize = 8;
/// and gives each this long.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest the executor sleeps without looking at the table.
const IDLE: Duration = Duration::from_secs(30);
/// Approved and cancelled runs keep their taken references and finished
/// actions this long.
const KEEP_CLOSED_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Tries to report one outcome before it is left stored for later.
const REPORT_TRIES: u32 = 8;
/// Runs whose unreported outcomes are re-sent at once after a start.
const REPORT_RUNS: usize = 16;

const MINUTE: Duration = Duration::from_secs(60);

/// How long one try of `action` may take. Expiry ends the action as failed.
fn deadline(action: &Action) -> Duration {
    match action {
        Action::PickCandidate { .. } | Action::Interrupt { .. } => 2 * MINUTE,
        Action::Send { .. } | Action::PrepareWorktree { .. } | Action::RemoveWorktree { .. } => {
            5 * MINUTE
        }
        Action::StartAttempt { .. }
        | Action::StartReview { .. }
        | Action::StartHeld { .. }
        | Action::Merge { .. } => 10 * MINUTE,
        Action::RunVerify { .. } => 60 * MINUTE,
        // Bounded per task by `CANCEL_TIMEOUT`.
        Action::CancelTasks { .. } => CANCEL_TIMEOUT,
    }
}

/// Whether a failed try of `action` may be tried again. A verification runs
/// once: its command may still be running.
fn retried(action: &Action) -> bool {
    match action {
        Action::RunVerify { .. } => false,
        Action::PickCandidate { .. }
        | Action::StartAttempt { .. }
        | Action::Interrupt { .. }
        | Action::Send { .. }
        | Action::StartReview { .. }
        | Action::CancelTasks { .. }
        | Action::StartHeld { .. }
        | Action::PrepareWorktree { .. }
        | Action::Merge { .. }
        | Action::RemoveWorktree { .. } => true,
    }
}

/// Stopping actions: they wait for nothing.
fn urgent(action: &Action) -> bool {
    match action {
        Action::CancelTasks { .. } | Action::Interrupt { .. } => true,
        Action::PickCandidate { .. }
        | Action::StartAttempt { .. }
        | Action::Send { .. }
        | Action::RunVerify { .. }
        | Action::StartReview { .. }
        | Action::StartHeld { .. }
        | Action::PrepareWorktree { .. }
        | Action::Merge { .. }
        | Action::RemoveWorktree { .. } => false,
    }
}

/// What an action must wait for among its run's other actions.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Lane {
    Task(String),
    /// No single target task: conflicts with every other action.
    Barrier,
}

fn lane(action: &Action) -> Lane {
    match action {
        Action::PickCandidate { task_id, .. }
        | Action::StartAttempt { task_id, .. }
        | Action::Interrupt { task_id, .. }
        | Action::Send { task_id, .. }
        | Action::StartHeld { task_id }
        | Action::PrepareWorktree { task_id }
        | Action::Merge { task_id }
        | Action::RemoveWorktree { task_id } => Lane::Task(task_id.clone()),
        Action::RunVerify { item, .. } => match item {
            Some(task_id) => Lane::Task(task_id.clone()),
            None => Lane::Barrier,
        },
        Action::CancelTasks { task_ids } => match task_ids.as_slice() {
            [task_id] => Lane::Task(task_id.clone()),
            _ => Lane::Barrier,
        },
        Action::StartReview { .. } => Lane::Barrier,
    }
}

fn conflict(a: &Lane, b: &Lane) -> bool {
    match (a, b) {
        (Lane::Task(a), Lane::Task(b)) => a == b,
        _ => true,
    }
}

/// The executor's loop. Forgets what old closed runs left, re-sends the
/// outcomes a restart left unreported, then starts due actions as the order
/// and the cap allow.
pub(super) async fn run(state: AppState, wiring: Wiring) {
    if let Err(error) = kernel_store::prune(&state.db, KEEP_CLOSED_MS).await {
        tracing::warn!(%error, "old run actions could not be pruned");
    }
    let reports = tokio::spawn(report_unreported(state.clone(), wiring.clone()));
    let inner = state.orchestration_kernel.inner.clone();
    inner.track(reports.abort_handle());
    loop {
        // Registered before reading the table, so a commit in between wakes us.
        let woken = inner.wake.notified();
        let sleep = match kernel_store::pending(&state.db).await {
            Ok(pending) => start_due(&state, &wiring, &inner, pending),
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

/// An unfinished action as one executor pass sees it.
struct Seen {
    pending: Pending,
    action: Option<Action>,
    lane: Lane,
    urgent: bool,
    running: bool,
}

/// Start every action the rules allow. Returns how long until the next
/// action falls due.
fn start_due(
    state: &AppState,
    wiring: &Wiring,
    inner: &Arc<Inner>,
    pending: Vec<Pending>,
) -> Duration {
    let now = crate::tasks::domain::now_ms();
    let mut sleep = IDLE;
    let mut runs: BTreeMap<String, Vec<Seen>> = BTreeMap::new();
    for pending in pending {
        // An unreadable action is finished as soon as it runs; until then it
        // holds up its run.
        let action = serde_json::from_str::<Action>(&pending.body).ok();
        let seen = Seen {
            lane: action.as_ref().map_or(Lane::Barrier, lane),
            urgent: action.as_ref().is_some_and(urgent),
            running: inner.is_running(&pending.run_id, &pending.key),
            action,
            pending,
        };
        runs.entry(seen.pending.run_id.clone())
            .or_default()
            .push(seen);
    }
    let mut ready: Vec<Seen> = Vec::new();
    for (_, actions) in runs {
        // `pending` is in commit order within each run.
        let running: Vec<Lane> = actions
            .iter()
            .filter(|seen| seen.running)
            .map(|seen| seen.lane.clone())
            .collect();
        let mut holding: Vec<Lane> = Vec::new();
        for seen in actions {
            let p = &seen.pending;
            if p.stopped && !seen.urgent {
                stop(state, wiring, inner, &seen);
                continue;
            }
            let started = seen.running || p.tries > 0;
            let due = p.not_before_ms <= now;
            if !due {
                sleep = sleep.min(Duration::from_millis(p.not_before_ms - now));
            }
            let free = seen.urgent
                || !holding
                    .iter()
                    .chain(&running)
                    .any(|other| conflict(other, &seen.lane));
            let hold = started || due;
            if hold {
                holding.push(seen.lane.clone());
            }
            if due && !seen.running && free {
                ready.push(seen);
            }
        }
    }
    // Urgent first; then whatever has been due longest.
    ready.sort_by_key(|seen| (!seen.urgent, seen.pending.not_before_ms, seen.pending.seq));
    for seen in ready {
        let permit = if seen.urgent {
            None
        } else {
            match inner.permits.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) => break,
            }
        };
        let mark = Running::new(inner, &seen.pending.run_id, &seen.pending.key);
        let id = mark.id.clone();
        let (state, wiring) = (state.clone(), wiring.clone());
        let task = tokio::spawn(async move {
            let finished = execute(&state, &wiring, &seen.pending, seen.action).await;
            drop(permit);
            drop(mark);
            if let Some(outcome) = finished {
                report(
                    &state,
                    &wiring,
                    &seen.pending.run_id,
                    &seen.pending.key,
                    outcome,
                )
                .await;
            }
        });
        if let Some(slot) = inner.running_map().get_mut(&id) {
            *slot = Some(task.abort_handle());
        }
        inner.track(task.abort_handle());
    }
    sleep
}

/// A stopped run's action: drop it if it runs here, otherwise finish it as
/// stopped (once), so it never starts.
fn stop(state: &AppState, wiring: &Wiring, inner: &Arc<Inner>, seen: &Seen) {
    let (run_id, key) = (&seen.pending.run_id, &seen.pending.key);
    if seen.running {
        inner.abort(run_id, key);
        return;
    }
    let mark = Running::new(inner, run_id, key);
    let (state, wiring, run_id, key) = (state.clone(), wiring.clone(), run_id.clone(), key.clone());
    let task = tokio::spawn(async move {
        let outcome = ActionOutcome::Failed {
            reason: "the run was stopped".into(),
        };
        let finished = finish(&state, &run_id, &key, outcome).await;
        drop(mark);
        if let Some(outcome) = finished {
            report(&state, &wiring, &run_id, &key, outcome).await;
        }
    });
    inner.track(task.abort_handle());
}

/// The mark of an action being handled in this process. Dropping it (also on
/// a panic or an abort) frees the action and wakes the executor.
struct Running {
    inner: Arc<Inner>,
    id: (String, String),
}

impl Running {
    fn new(inner: &Arc<Inner>, run_id: &str, key: &str) -> Self {
        let id = (run_id.to_owned(), key.to_owned());
        inner.running_map().insert(id.clone(), None);
        Self {
            inner: inner.clone(),
            id,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.inner.running_map().remove(&self.id);
        self.inner.wake.notify_one();
    }
}

type RunningMap = std::collections::HashMap<(String, String), Option<tokio::task::AbortHandle>>;

impl Inner {
    fn running_map(&self) -> std::sync::MutexGuard<'_, RunningMap> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_running(&self, run_id: &str, key: &str) -> bool {
        self.running_map()
            .contains_key(&(run_id.to_owned(), key.to_owned()))
    }

    /// Drop the try of `key` running here, if any.
    fn abort(&self, run_id: &str, key: &str) {
        if let Some(Some(task)) = self.running_map().get(&(run_id.to_owned(), key.to_owned())) {
            task.abort();
        }
    }
}

/// How one try ended.
enum Try {
    /// The effect answered.
    Returned(ActionOutcome),
    /// The effect panicked.
    Panicked,
    /// The deadline passed: final, the effect's work may still be running.
    Expired(Duration),
}

/// Try `pending` once. Returns the outcome to report when this try finished
/// the action.
pub(super) async fn execute(
    state: &AppState,
    wiring: &Wiring,
    pending: &Pending,
    action: Option<Action>,
) -> Option<ActionOutcome> {
    let (run_id, key) = (pending.run_id.as_str(), pending.key.as_str());
    let Some(action) = action else {
        let outcome = ActionOutcome::Failed {
            reason: "the stored action could not be read".into(),
        };
        return finish(state, run_id, key, outcome).await;
    };
    if pending.tries >= MAX_TRIES {
        // Every try so far was cut off (the process stopped during it).
        let outcome = ActionOutcome::Failed {
            reason: "the action was cut off on its last try".into(),
        };
        return finish(state, run_id, key, outcome).await;
    }
    let run = match store::read(&state.db, run_id.to_owned()).await {
        Ok(Some(run)) => run,
        Ok(None) => {
            // The run is gone: abandon the action, nobody is left to tell.
            let outcome = ActionOutcome::Failed {
                reason: "the run no longer exists".into(),
            };
            finish(state, run_id, key, outcome).await;
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, "a run could not be read for its action");
            tokio::time::sleep(Duration::from_secs(2)).await;
            return None;
        }
    };
    match kernel_store::begin_try(&state.db, pending, crate::tasks::domain::now_ms()).await {
        Ok(true) => {}
        // Finished, tried or put back since it was read: not this try's turn.
        Ok(false) => return None,
        Err(error) => {
            tracing::warn!(%error, "an action's try could not be claimed");
            tokio::time::sleep(Duration::from_secs(2)).await;
            return None;
        }
    }
    let tries = pending.tries + 1;
    let ended = match &action {
        Action::CancelTasks { task_ids } => cancel_all(state, wiring, &run, key, task_ids).await,
        _ => {
            guarded(
                wiring.effects.run(state, &run, key, &action),
                deadline(&action),
            )
            .await
        }
    };
    let outcome = match ended {
        Try::Returned(outcome) => outcome,
        Try::Panicked => ActionOutcome::Failed {
            reason: "the action panicked".into(),
        },
        Try::Expired(deadline) => {
            let outcome = ActionOutcome::Failed {
                reason: format!("the action took longer than {} s", deadline.as_secs()),
            };
            return finish(state, run_id, key, outcome).await;
        }
    };
    if let ActionOutcome::Failed { .. } = &outcome {
        let wait = BACKOFF_MS
            .get(tries as usize - 1)
            .filter(|_| retried(&action));
        if let Some(wait) = wait {
            let at = crate::tasks::domain::now_ms() + wait;
            persist("a retry time", || {
                kernel_store::retry_at(&state.db, run_id, key, at)
            })
            .await;
            return None;
        }
    }
    finish(state, run_id, key, outcome).await
}

/// One effect call with its deadline.
async fn guarded(effect: BoxFuture<'_, ActionOutcome>, deadline: Duration) -> Try {
    match tokio::time::timeout(deadline, AssertUnwindSafe(effect).catch_unwind()).await {
        Ok(Ok(outcome)) => Try::Returned(outcome),
        Ok(Err(_)) => Try::Panicked,
        Err(_) => Try::Expired(deadline),
    }
}

/// Cancel each task on its own, at most `CANCEL_CONCURRENCY` at once and
/// `CANCEL_TIMEOUT` each, so one stuck cancel holds up nothing else.
async fn cancel_all(
    state: &AppState,
    wiring: &Wiring,
    run: &Run,
    key: &str,
    task_ids: &[String],
) -> Try {
    let ends: Vec<(String, Try)> = stream::iter(task_ids.iter().cloned())
        .map(|task_id| async move {
            let action = Action::CancelTasks {
                task_ids: vec![task_id.clone()],
            };
            let ended = guarded(wiring.effects.run(state, run, key, &action), CANCEL_TIMEOUT).await;
            (task_id, ended)
        })
        .buffer_unordered(CANCEL_CONCURRENCY)
        .collect()
        .await;
    if ends
        .iter()
        .any(|(_, ended)| matches!(ended, Try::Expired(_)))
    {
        return Try::Expired(CANCEL_TIMEOUT);
    }
    let failed: Vec<String> = ends
        .into_iter()
        .filter(|(_, ended)| !matches!(ended, Try::Returned(ActionOutcome::Done { .. })))
        .map(|(task_id, _)| task_id)
        .collect();
    Try::Returned(if failed.is_empty() {
        ActionOutcome::Done {
            detail: serde_json::json!({ "cancelled": task_ids.len() }),
        }
    } else {
        ActionOutcome::Failed {
            reason: format!("could not cancel {}", failed.join(", ")),
        }
    })
}

/// Record the action's final outcome, retrying the write (never the effect)
/// while the store fails. Returns the outcome when this call finished it.
async fn finish(
    state: &AppState,
    run_id: &str,
    key: &str,
    outcome: ActionOutcome,
) -> Option<ActionOutcome> {
    let finished = persist("an action's outcome", || {
        kernel_store::finish(&state.db, run_id, key, &outcome)
    })
    .await;
    finished.then_some(outcome)
}

/// Run `op` until it succeeds, waiting 1 s, 2 s, 4 s... (at most 30 s)
/// between failures.
async fn persist<T, F, Fut>(what: &str, mut op: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    let mut wait = Duration::from_secs(1);
    loop {
        match op().await {
            Ok(value) => return value,
            Err(error) => {
                tracing::warn!(%error, "{what} could not be stored or read; trying again");
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(30));
            }
        }
    }
}

/// Report an action's outcome to its run: up to `REPORT_TRIES` tries, 1 s
/// doubling to 60 s apart. An outcome not taken stays stored; the next start
/// and the integration's reconcile pass find it. Returns whether it was taken.
pub(super) async fn report(
    state: &AppState,
    wiring: &Wiring,
    run_id: &str,
    key: &str,
    outcome: ActionOutcome,
) -> bool {
    let mut wait = Duration::from_secs(1);
    for attempt in 1..=REPORT_TRIES {
        let input = Input::ActionDone {
            key: key.to_owned(),
            outcome: outcome.clone(),
        };
        let done_ref = Some(kernel_store::done_ref(key));
        match super::submit_with(state, wiring, run_id, input, done_ref).await {
            Ok(_) => return true,
            Err(error @ (KernelError::NotFound | KernelError::Refused(_))) => {
                tracing::warn!(%run_id, %key, ?error, "an action's outcome was not taken");
                return false;
            }
            Err(error) if attempt == REPORT_TRIES => {
                tracing::warn!(%run_id, %key, ?error, "an action's outcome could not be reported; it stays stored");
            }
            Err(_) => {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        }
    }
    false
}

/// Re-send the outcomes a restart cut off between recording and reporting:
/// runs at once, each run's outcomes in order, so one run that cannot take
/// its outcome holds up no other.
async fn report_unreported(state: AppState, wiring: Wiring) {
    let rows = persist("unreported action outcomes", || {
        kernel_store::unreported(&state.db)
    })
    .await;
    let mut by_run: BTreeMap<String, Vec<(String, ActionOutcome)>> = BTreeMap::new();
    for (run_id, key, outcome) in rows {
        by_run.entry(run_id).or_default().push((key, outcome));
    }
    stream::iter(by_run)
        .for_each_concurrent(REPORT_RUNS, |(run_id, outcomes)| {
            let (state, wiring) = (&state, &wiring);
            async move {
                for (key, outcome) in outcomes {
                    if !report(state, wiring, &run_id, &key, outcome).await {
                        // Later outcomes of this run wait for the same cause.
                        return;
                    }
                }
            }
        })
        .await;
}
