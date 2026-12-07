//! The run kernel: every change to a run goes in as an `Input`, `decide`
//! turns it into the next state and planned actions, and the executor runs
//! them.
//!
//! Inputs to one run are taken one at a time by that run's loop
//! (`run_loop`). Each decision is committed in one transaction holding the
//! state, its revision, its `run_events` row, its actions and the answer for
//! its `client_ref` (`store::commit_decision`), and published after. The
//! executor (`executor`) runs due actions from the table, so a restart loses
//! none, and an action once finished never runs again.
#![allow(dead_code)]

pub(crate) mod decide;

mod executor;
mod run_loop;
pub(crate) mod store;
pub(crate) mod types;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt};
use tokio::sync::{mpsc, Notify, Semaphore};

/// `kernel::decide(state, input, now_ms)`, as the contract names it.
#[allow(unused_imports)]
pub(crate) use decide::decide;

use types::{Action, ActionOutcome, Decision, Input};

use super::{Run, RunState};
use crate::AppState;

/// How long `submit` waits for its input to be committed.
const SUBMIT_WAIT: Duration = Duration::from_secs(10);

/// The kernel's live part: per-run input senders and the executor wake-up.
/// Empty until the kernel starts (`spawn`, or `Kernel::start`).
#[derive(Clone, Default)]
pub(crate) struct Handle {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle")
            .field("started", &self.inner.wiring.get().is_some())
            .finish()
    }
}

struct Inner {
    /// What decides and what acts; set once, when the kernel starts.
    wiring: OnceLock<Wiring>,
    /// Each run's input queue, while its loop runs.
    runs: Mutex<HashMap<String, mpsc::UnboundedSender<run_loop::Job>>>,
    /// Wakes the executor after a commit that planned actions, and when an
    /// action's try ends.
    wake: Notify,
    /// The actions (run, key) handled in this process, with the task trying
    /// each, so a stopped run's try can be dropped.
    running: Mutex<HashMap<(String, String), Option<tokio::task::AbortHandle>>>,
    /// One permit per action being tried: the cap over all runs.
    permits: Arc<Semaphore>,
    /// Every task the kernel started, so a test can stop it like a restart.
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    /// Stopped runs whose dropped tries are awaited: since when, and whether
    /// the wait ran out and was logged.
    stopping: Mutex<HashMap<String, (std::time::Instant, bool)>>,
    /// Runs whose outcomes from before a restart are still being re-sent.
    resending: Mutex<std::collections::HashSet<String>>,
    /// Told whenever a run's re-sending ends.
    resent: Notify,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            wiring: OnceLock::new(),
            runs: Mutex::default(),
            wake: Notify::new(),
            running: Mutex::default(),
            permits: Arc::new(Semaphore::new(executor::ACTION_CAP)),
            tasks: Mutex::default(),
            stopping: Mutex::default(),
            resending: Mutex::default(),
            resent: Notify::new(),
        }
    }
}

impl Inner {
    fn track(&self, task: tokio::task::AbortHandle) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }
}

/// The pure step the kernel asks, and the effects it runs actions through.
#[derive(Clone)]
pub(crate) struct Wiring {
    decide: DecideFn,
    effects: Arc<dyn Effects>,
    /// A shorter deadline for urgent actions; only tests set it.
    urgent_deadline: Option<Duration>,
}

pub(crate) type DecideFn = fn(&RunState, &Input, u64) -> Decision;

/// A kernel to start on an `AppState`. Production uses `decide::decide` and,
/// until the real effects exist, `NoEffects`; tests bring their own.
pub(crate) struct Kernel {
    wiring: Wiring,
}

impl Kernel {
    pub(crate) fn with(decide: DecideFn, effects: Arc<dyn Effects>) -> Self {
        Self {
            wiring: Wiring {
                decide,
                effects,
                urgent_deadline: None,
            },
        }
    }

    /// The same kernel with urgent actions (`CancelTasks` per task and its
    /// sweep, `Interrupt`) given `deadline` instead of their production
    /// deadlines.
    #[cfg(test)]
    pub(crate) fn with_urgent_deadline(mut self, deadline: Duration) -> Self {
        self.wiring.urgent_deadline = Some(deadline);
        self
    }

    /// Start this kernel on `state`: its executor first resumes the actions
    /// left unfinished by an earlier process. Returns `false`, starting
    /// nothing, when `state` already has a kernel.
    pub(crate) fn start(self, state: &AppState) -> bool {
        let inner = &state.orchestration_kernel.inner;
        if inner.wiring.set(self.wiring.clone()).is_err() {
            return false;
        }
        let task = tokio::spawn(executor::run(state.clone(), self.wiring));
        inner.track(task.abort_handle());
        true
    }
}

/// The wiring of `state`'s kernel, starting the production kernel when none
/// was started.
fn wiring(state: &AppState) -> Wiring {
    let inner = &state.orchestration_kernel.inner;
    if let Some(wiring) = inner.wiring.get() {
        return wiring.clone();
    }
    Kernel::with(decide::decide, Arc::new(NoEffects)).start(state);
    inner
        .wiring
        .get()
        .cloned()
        .expect("the kernel was just started")
}

#[derive(Debug)]
pub(crate) enum KernelError {
    NotFound,
    Refused(&'static str),
    Unavailable,
    Store(anyhow::Error),
}

/// A committed input: the run as committed, and whether `client_ref` had
/// been taken before (the earlier answer is repeated).
pub(crate) struct Submitted {
    pub run: Run,
    pub repeated: bool,
}

/// Submit `input` to run `run_id` and wait (at most 10 s) for its commit.
///
/// Never call it while holding the run's lock (`write_run` bodies): the run's
/// loop takes that lock. `submit_later` is safe there.
pub(crate) async fn submit(
    state: &AppState,
    run_id: &str,
    input: Input,
    client_ref: Option<String>,
) -> Result<Submitted, KernelError> {
    let wiring = wiring(state);
    submit_with(state, &wiring, run_id, input, client_ref).await
}

async fn submit_with(
    state: &AppState,
    wiring: &Wiring,
    run_id: &str,
    input: Input,
    client_ref: Option<String>,
) -> Result<Submitted, KernelError> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    run_loop::enqueue(
        state,
        wiring,
        run_id,
        run_loop::Job {
            input,
            client_ref,
            reply: Some(reply),
        },
    );
    match tokio::time::timeout(SUBMIT_WAIT, answer).await {
        Ok(Ok(answer)) => answer,
        // Past the wait the input still lands; the caller reads the run.
        Ok(Err(_)) | Err(_) => Err(KernelError::Unavailable),
    }
}

/// Submit `input` from the task layer without waiting. Never blocks. The
/// input lives in memory until committed: one lost in a crash is derived
/// again by the reconcile pass of the integration.
pub(crate) fn submit_later(state: &AppState, run_id: &str, input: Input) {
    let wiring = wiring(state);
    run_loop::enqueue(
        state,
        &wiring,
        run_id,
        run_loop::Job {
            input,
            client_ref: None,
            reply: None,
        },
    );
}

/// Whether `lead_asid` is the Lead session of an unfinished, paused or
/// frozen run, whose wake-ups are held.
pub(crate) async fn holds_wakes(state: &AppState, lead_asid: &str) -> bool {
    store::lead_is_held(&state.db, lead_asid)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read whether a Lead's wake-ups are held");
            false
        })
}

/// Start the run loops and the executor.
pub(crate) fn spawn(state: AppState) {
    wiring(&state);
}

/// What running an action does to the world. `run` is the run as stored when
/// the action runs, `key` the action's `Planned.key`. Everything an effect
/// creates (delegations, commands, review tasks) carries
/// `store::effect_ref(run_id, key)` as its `client_ref`, so a try repeated
/// after a restart finds the earlier creation, and is bound to the run in the
/// same write that creates it, before anything is created remotely.
///
/// An effect must stop its work when its future is dropped (it owns and
/// aborts what it spawns, child processes are killed on drop, nothing is
/// created from detached work): the kernel drops it at the action's
/// deadline, when the run is stopped, and on a panic. A try that reaches its
/// deadline is final, and so is a panic; to be tried again, an effect
/// returns `ActionOutcome::Failed` instead of hanging.
///
/// Stops are the exception: `CancelTasks` and `Interrupt` must be idempotent
/// and create nothing; a try of theirs that runs out of time or panics is
/// tried again with backoff. `run` with `CancelTasks` gets one task id per
/// call and cancels that task only.
pub(crate) trait Effects: Send + Sync {
    fn run<'a>(
        &'a self,
        state: &'a AppState,
        run: &'a Run,
        key: &'a str,
        action: &'a Action,
    ) -> BoxFuture<'a, ActionOutcome>;

    /// Cancel every task bound to `run`, read when called: what tries the
    /// stop dropped had already created is found here. Idempotent, creates
    /// nothing; answers how many tasks it stopped. The kernel calls it once
    /// per try of a `CancelTasks` on a stopped (cancelled) run, after that
    /// run's running tries were dropped, and never for a run still going.
    fn stop_run<'a>(
        &'a self,
        state: &'a AppState,
        run: &'a Run,
    ) -> BoxFuture<'a, Result<usize, String>>;
}

/// The effects until the real ones exist: every action fails.
pub(crate) struct NoEffects;

impl Effects for NoEffects {
    fn run<'a>(
        &'a self,
        _state: &'a AppState,
        _run: &'a Run,
        _key: &'a str,
        _action: &'a Action,
    ) -> BoxFuture<'a, ActionOutcome> {
        async {
            ActionOutcome::Failed {
                reason: "actions are not available in this build".into(),
            }
        }
        .boxed()
    }

    fn stop_run<'a>(
        &'a self,
        _state: &'a AppState,
        _run: &'a Run,
    ) -> BoxFuture<'a, Result<usize, String>> {
        async { Err("stopping a run is not available in this build".into()) }.boxed()
    }
}

#[cfg(test)]
impl Kernel {
    /// Try one action as the executor read it (`pending`), outside the
    /// executor's loop.
    pub(crate) async fn try_action(&self, state: &AppState, pending: &store::Pending) {
        let action = serde_json::from_str(&pending.body).ok();
        executor::execute(state, &self.wiring, pending, action).await;
    }
}

#[cfg(test)]
impl Handle {
    /// Stop every loop and the executor, as a process exit would.
    pub(crate) fn stop(&self) {
        for task in self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            task.abort();
        }
    }
}
