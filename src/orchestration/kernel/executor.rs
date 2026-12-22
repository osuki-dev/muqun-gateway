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
//!   and its outcome discarded. The run's `CancelTasks` starts only once the
//!   dropped tries are really gone (at most `STOP_WAIT`).
//! - A deadline or a panic ends an action as failed, except for urgent
//!   actions: their tries that ran out of time or panicked are tried again.
//! - A `CancelTasks` on a stopped run also sweeps the run (`Effects::stop_run`)
//!   once per try, alongside its per-id cancels.
//!
//! The cap: at most `ACTION_CAP` non-urgent actions run at once over all runs;
//! a free slot goes to the action that has been due longest.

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
/// A stopped run's sweep of every task bound to it gets this long.
const SWEEP_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest the executor sleeps without looking at the table.
const IDLE: Duration = Duration::from_secs(30);
/// Approved and cancelled runs keep their taken references and finished
/// actions this long.
const KEEP_CLOSED_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Tries to report one outcome before it is left stored for later.
const REPORT_TRIES: u32 = 8;
/// Runs whose unreported outcomes are re-sent at once after a start.
const REPORT_RUNS: usize = 16;
/// How long a stopped run's cancel waits for its dropped tries to be gone.
const STOP_WAIT: Duration = Duration::from_secs(2);

const MINUTE: Duration = Duration::from_secs(60);

/// How long one try of `action` may take. Expiry ends the action as failed,
/// except for urgent actions, whose expiry is a failed try (they are retried).
fn deadline(wiring: &Wiring, action: &Action) -> Duration {
    if urgent(action) {
        if let Some(deadline) = wiring.urgent_deadline {
            return deadline;
        }
    }
    match action {
        Action::PickCandidate { .. } => 2 * MINUTE,
        // Above one `request_interrupt`'s worst case (about 6 min): it is
        // given no shorter outer timeout.
        Action::Interrupt { .. } => 7 * MINUTE,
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
        Action::CloseRun { .. } => SWEEP_TIMEOUT,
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
        | Action::CloseRun { .. }
        | Action::StartHeld { .. }
        | Action::PrepareWorktree { .. }
        | Action::Merge { .. }
        | Action::RemoveWorktree { .. } => true,
    }
}

/// Stopping actions: they wait for nothing.
fn urgent(action: &Action) -> bool {
    match action {
        Action::CancelTasks { .. } | Action::Interrupt { .. } | Action::CloseRun { .. } => true,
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
        Action::StartReview { .. } | Action::CloseRun { .. } => Lane::Barrier,
    }
}

/// The task an action targets, for a reason a person reads.
fn lane_name(action: &Action) -> String {
    match lane(action) {
        Lane::Task(task_id) => task_id,
        Lane::Barrier => "the run's tasks".into(),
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
    let inner = state.orchestration_kernel.inner.clone();
    let rows = persist("unreported action outcomes", || {
        kernel_store::unreported(&state.db)
    })
    .await;
    let mut by_run: BTreeMap<String, Vec<(String, ActionOutcome)>> = BTreeMap::new();
    for (run_id, key, outcome) in rows {
        by_run.entry(run_id).or_default().push((key, outcome));
    }
    inner.resending_set().extend(by_run.keys().cloned());
    let reports = tokio::spawn(report_unreported(state.clone(), wiring.clone(), by_run));
    inner.track(reports.abort_handle());
    // Any committed revision, also one written outside the kernel (the
    // legacy cancel), may stop a run: look again at once.
    let mut revisions = state.orchestration_events.subscribe();
    let woken_by_revisions = inner.clone();
    let listener = tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match revisions.recv().await {
                Ok(super::super::events::OrchestrationEvent::Updated(_))
                | Ok(super::super::events::OrchestrationEvent::Settings(_))
                | Err(RecvError::Lagged(_)) => woken_by_revisions.wake.notify_one(),
                Ok(_) => {}
                Err(RecvError::Closed) => return,
            }
        }
    });
    inner.track(listener.abort_handle());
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
    inner
        .stopping
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|run_id, _| runs.contains_key(run_id));
    let mut ready: Vec<Seen> = Vec::new();
    for (run_id, actions) in runs {
        // `pending` is in commit order within each run.
        let running: Vec<Lane> = actions
            .iter()
            .filter(|seen| seen.running)
            .map(|seen| seen.lane.clone())
            .collect();
        // A stopped run's cancel starts once its dropped tries are gone.
        let cleared = match actions.first() {
            Some(first) if first.pending.stopped => {
                let dropping: Vec<&str> = actions
                    .iter()
                    .filter(|seen| seen.running && !seen.urgent)
                    .map(|seen| seen.pending.key.as_str())
                    .collect();
                let (cleared, wait) = inner.stop_cleared(&run_id, &dropping);
                if let Some(wait) = wait {
                    sleep = sleep.min(wait);
                }
                cleared
            }
            _ => {
                inner.stop_done(&run_id);
                true
            }
        };
        let mut holding: Vec<Lane> = Vec::new();
        for seen in actions {
            let p = &seen.pending;
            if p.stopped && !seen.urgent {
                stop(state, wiring, inner, &seen);
                continue;
            }
            let held_by_stop = !cleared && matches!(seen.action, Some(Action::CancelTasks { .. }));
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
            if due && !seen.running && free && !held_by_stop {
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
            let try_once = execute(&state, &wiring, &seen.pending, seen.action.clone());
            let finished = Tracked {
                future: Box::pin(try_once),
                _mark: mark,
                _permit: permit,
            }
            .await;
            if let Some(outcome) = finished {
                let (run_id, key) = (&seen.pending.run_id, &seen.pending.key);
                report(&state, &wiring, run_id, key, outcome).await;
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

/// A try with its mark: the try's future is dropped before the mark (fields
/// drop in order), so a freed mark means the try is really gone, also when
/// it is aborted.
struct Tracked<F> {
    future: std::pin::Pin<Box<F>>,
    _mark: Running,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl<F: std::future::Future> std::future::Future for Tracked<F> {
    type Output = F::Output;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<F::Output> {
        self.future.as_mut().poll(cx)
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

    fn resending_set(&self) -> std::sync::MutexGuard<'_, std::collections::HashSet<String>> {
        self.resending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a stopped run's cancel may start: none of its tries being
    /// dropped (`dropping`) is still alive, or `STOP_WAIT` has passed since the
    /// stop was seen (then one warning names them). Otherwise also how long to
    /// wait at most.
    fn stop_cleared(&self, run_id: &str, dropping: &[&str]) -> (bool, Option<Duration>) {
        let mut stopping = self.stopping.lock().unwrap_or_else(|e| e.into_inner());
        if dropping.is_empty() {
            stopping.remove(run_id);
            return (true, None);
        }
        let (since, warned) = stopping
            .entry(run_id.to_owned())
            .or_insert_with(|| (std::time::Instant::now(), false));
        let waited = since.elapsed();
        if waited < STOP_WAIT {
            return (false, Some(STOP_WAIT - waited));
        }
        if !*warned {
            *warned = true;
            tracing::warn!(
                %run_id,
                keys = ?dropping,
                "a stopped run's tries were not gone in time; cancelling anyway"
            );
        }
        (true, None)
    }

    fn stop_done(&self, run_id: &str) {
        self.stopping
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(run_id);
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
    let now = crate::tasks::domain::now_ms();
    match kernel_store::begin_try(&state.db, pending, now, urgent(&action)).await {
        Ok(true) => {}
        // Finished, tried or put back since it was read, or its run was
        // stopped: not this try's turn.
        Ok(false) => return None,
        Err(error) => {
            tracing::warn!(%error, "an action's try could not be claimed");
            tokio::time::sleep(Duration::from_secs(2)).await;
            return None;
        }
    }
    let tries = pending.tries + 1;
    let ended = match &action {
        Action::CancelTasks { task_ids } => {
            cancel_all(state, wiring, &run, key, task_ids, pending.stopped).await
        }
        _ => {
            // Built inside the guard: a panic while making the future is
            // caught as one while running it.
            let effect = async { wiring.effects.run(state, &run, key, &action).await }.boxed();
            guarded(effect, deadline(wiring, &action)).await
        }
    };
    let outcome = match ended {
        Try::Returned(outcome) => outcome,
        // A stop creates nothing, so a panicked stop is tried again.
        Try::Panicked if urgent(&action) => {
            let kind = kernel_store::kind_of(&action);
            tracing::error!(%run_id, %key, %kind, "a stop panicked");
            ActionOutcome::Failed {
                reason: format!("could not stop {}: it panicked", lane_name(&action)),
            }
        }
        // Final: work the dropped try spawned may still run, and a retry
        // under the same reference could collide with it.
        Try::Panicked => {
            let kind = kernel_store::kind_of(&action);
            tracing::error!(%run_id, %key, %kind, "an action panicked");
            let outcome = ActionOutcome::Failed {
                reason: "the action panicked".into(),
            };
            return finish(state, run_id, key, outcome).await;
        }
        // Stopping must be reliable: a stop that ran out of time is tried
        // again (stopping is idempotent).
        Try::Expired(deadline) if urgent(&action) => ActionOutcome::Failed {
            reason: format!(
                "could not stop {}: it took longer than {} s",
                lane_name(&action),
                deadline.as_secs_f32()
            ),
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
    stopped: bool,
) -> Try {
    let timeout = wiring.urgent_deadline.unwrap_or(CANCEL_TIMEOUT);
    let sweep_timeout = wiring.urgent_deadline.unwrap_or(SWEEP_TIMEOUT);
    let kind = "cancel_tasks";
    // The listed tasks, each on its own.
    let per_id = stream::iter(task_ids.iter().cloned())
        .map(|task_id| async move {
            let action = Action::CancelTasks {
                task_ids: vec![task_id.clone()],
            };
            let effect = async { wiring.effects.run(state, run, key, &action).await }.boxed();
            let ended = guarded(effect, timeout).await;
            (task_id, ended)
        })
        .buffer_unordered(CANCEL_CONCURRENCY)
        .collect::<Vec<_>>();
    // A stopped run also sweeps every task bound to it, which finds what an
    // aborted try created and nobody listed. It runs alongside the per-id
    // cancels: both only stop things, neither needs the other first, and a
    // slow sweep must not hold up the listed tasks.
    let sweep = async {
        // Only a stopped run is swept, as the action table says it is.
        if !stopped {
            return None;
        }
        // Built inside the guard, as an effect is.
        let swept =
            AssertUnwindSafe(async { wiring.effects.stop_run(state, run).await }).catch_unwind();
        Some(match tokio::time::timeout(sweep_timeout, swept).await {
            Ok(Ok(Ok(count))) => Ok(count),
            Ok(Ok(Err(reason))) => Err(reason),
            Ok(Err(_)) => {
                tracing::error!(run_id = %run.id, %key, %kind, "a run's sweep panicked");
                Err("panicked".into())
            }
            Err(_) => Err(format!(
                "took longer than {} s",
                sweep_timeout.as_secs_f32()
            )),
        })
    };
    let (ends, swept) = futures::join!(per_id, sweep);
    // Every failure of this try is named and the action is tried again:
    // a cancel creates nothing, so trying again collides with nothing.
    let mut failed: Vec<String> = ends
        .into_iter()
        .filter_map(|(task_id, ended)| match ended {
            Try::Returned(ActionOutcome::Done { .. }) => None,
            Try::Returned(ActionOutcome::Failed { reason }) => {
                Some(format!("{task_id} ({reason})"))
            }
            Try::Returned(_) => Some(format!("{task_id} (unexpected answer)")),
            Try::Expired(_) => Some(format!(
                "{task_id} (took longer than {} s)",
                timeout.as_secs_f32()
            )),
            Try::Panicked => {
                tracing::error!(run_id = %run.id, %key, %kind, %task_id, "a cancel panicked");
                Some(format!("{task_id} (panicked)"))
            }
        })
        .collect();
    let swept = match swept {
        None => None,
        Some(Ok(count)) => Some(count),
        Some(Err(reason)) => {
            failed.push(format!("the run's other tasks ({reason})"));
            None
        }
    };
    Try::Returned(if failed.is_empty() {
        let mut detail = serde_json::json!({ "cancelled": task_ids.len() });
        if let Some(count) = swept {
            detail["swept"] = count.into();
        }
        ActionOutcome::Done { detail }
    } else {
        ActionOutcome::Failed {
            reason: format!(
                "could not stop all of the run's tasks: {}",
                failed.join(", ")
            ),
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

/// How one report of an outcome ended.
enum Sent {
    Taken,
    /// The run refused this outcome; later ones may still be taken.
    Refused,
    /// The run is gone, or did not take it after `REPORT_TRIES` tries.
    Stuck,
}

/// Report an action's outcome as it finishes. A run whose outcomes from
/// before a restart are still being re-sent gets this one after them.
pub(super) async fn report(
    state: &AppState,
    wiring: &Wiring,
    run_id: &str,
    key: &str,
    outcome: ActionOutcome,
) {
    let inner = &state.orchestration_kernel.inner;
    loop {
        let resent = inner.resent.notified();
        tokio::pin!(resent);
        resent.as_mut().enable();
        if !inner.resending_set().contains(run_id) {
            break;
        }
        resent.await;
    }
    send(state, wiring, run_id, key, outcome).await;
}

/// Send an outcome to its run: up to `REPORT_TRIES` tries, 1 s doubling to
/// 60 s apart. An outcome not taken stays stored; the next start and the
/// integration's reconcile pass find it.
async fn send(
    state: &AppState,
    wiring: &Wiring,
    run_id: &str,
    key: &str,
    outcome: ActionOutcome,
) -> Sent {
    let mut wait = Duration::from_secs(1);
    for attempt in 1..=REPORT_TRIES {
        let input = Input::ActionDone {
            key: key.to_owned(),
            outcome: outcome.clone(),
        };
        let done_ref = Some(kernel_store::done_ref(key));
        match super::submit_with(state, wiring, run_id, input, done_ref).await {
            Ok(_) => return Sent::Taken,
            Err(error @ KernelError::Refused(_)) => {
                tracing::warn!(%run_id, %key, ?error, "an action's outcome was refused");
                return Sent::Refused;
            }
            Err(error @ KernelError::NotFound) => {
                tracing::warn!(%run_id, %key, ?error, "an action's outcome has no run");
                return Sent::Stuck;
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
    Sent::Stuck
}

/// Re-send the outcomes a restart cut off between recording and reporting
/// (`by_run`, each run's in the order they finished): runs at once, so one
/// run that cannot take its outcome holds up no other. Each run's live
/// outcomes wait until its re-sending ends.
async fn report_unreported(
    state: AppState,
    wiring: Wiring,
    by_run: BTreeMap<String, Vec<(String, ActionOutcome)>>,
) {
    stream::iter(by_run)
        .for_each_concurrent(REPORT_RUNS, |(run_id, outcomes)| {
            let (state, wiring) = (&state, &wiring);
            async move {
                for (key, outcome) in outcomes {
                    if let Sent::Stuck = send(state, wiring, &run_id, &key, outcome).await {
                        // Later outcomes of this run wait for the same cause.
                        break;
                    }
                }
                let inner = &state.orchestration_kernel.inner;
                inner.resending_set().remove(&run_id);
                inner.resent.notify_waiters();
            }
        })
        .await;
}
