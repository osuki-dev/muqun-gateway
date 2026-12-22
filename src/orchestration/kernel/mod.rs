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

pub(crate) mod decide;

pub(crate) mod effects;
mod executor;
pub(crate) mod feed;
mod run_loop;
pub(crate) mod store;
pub(crate) mod types;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::{mpsc, Notify, Semaphore};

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

impl Handle {
    /// Wake the executor immediately (e.g. after pool settings change expedites
    /// delayed quota picks).
    pub(crate) fn wake(&self) {
        self.inner.wake.notify_one();
    }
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
    /// The latest change of each run task its run was told of (the feed).
    fed: Mutex<HashMap<String, u64>>,
    /// Told whenever `fed` moves.
    fed_moved: Notify,
    /// Whether the feed follows the task changes.
    feed_listening: std::sync::atomic::AtomicBool,
    /// Review tasks whose settle reading runs off the listener, with the
    /// changes of theirs that came meanwhile, in order (see `feed`).
    reading: Mutex<HashMap<String, feed::Backlog>>,
    /// Tasks whose changes the feed let go (a reading that ended early, a
    /// backlog over its cap): the next re-check reads them from the store.
    reread: Mutex<std::collections::HashSet<String>>,
    /// Each review task's last settle read (its change, state and turn),
    /// with the version read: a republish of that same change is not read
    /// again.
    review_reads: Mutex<HashMap<String, (String, Option<String>)>>,
    /// Each session's last answer to which model it runs (`agent|asid`),
    /// and each agent that last did not answer in time (`agent`), with
    /// when: kept for one re-check period.
    session_models: Mutex<HashMap<String, (Option<String>, std::time::Instant)>>,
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
            fed: Mutex::default(),
            fed_moved: Notify::new(),
            feed_listening: std::sync::atomic::AtomicBool::new(false),
            reading: Mutex::default(),
            reread: Mutex::default(),
            review_reads: Mutex::default(),
            session_models: Mutex::default(),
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

/// A kernel to start on an `AppState`. Production uses `decide::decide` and
/// the real effects (`effects::RunEffects`); tests may bring their own.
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
    Kernel::with(decide::decide, Arc::new(effects::RunEffects)).start(state);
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

/// Submit `input` to run `run_id` and wait (at most 10 s) for its commit:
/// the run as committed (for a `client_ref` taken before, the earlier
/// answer).
///
/// Never call it while holding the run's lock (`write_run` bodies): the run's
/// loop takes that lock. `submit_later` is safe there.
pub(crate) async fn submit(
    state: &AppState,
    run_id: &str,
    input: Input,
    client_ref: Option<String>,
) -> Result<Run, KernelError> {
    let wiring = wiring(state);
    submit_with(state, &wiring, run_id, input, client_ref).await
}

async fn submit_with(
    state: &AppState,
    wiring: &Wiring,
    run_id: &str,
    input: Input,
    client_ref: Option<String>,
) -> Result<Run, KernelError> {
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

/// Observe successful ordinary chat without putting the kernel on the send
/// path. The adapter owns delivery; this must never enqueue a second prompt.
pub(crate) fn observe_lead_prompt(
    state: &AppState,
    agent: &str,
    asid: &str,
    text: &str,
    receipt: Option<&str>,
) {
    let (state, agent, asid, text) = (
        state.clone(),
        agent.to_owned(),
        asid.to_owned(),
        text.to_owned(),
    );
    let reference = format!(
        "native-prompt:{}",
        receipt
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    );
    tokio::spawn(async move {
        let run = match super::store::latest_for_caller(&state.db, Some(&asid), None).await {
            Ok(Some(run))
                if run.effective_coder().agent == agent
                    && run.state.coder_asid.as_deref() == Some(&asid)
                    && !super::attention::finished(&run) =>
            {
                run
            }
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(%error, "could not observe accepted Lead chat");
                return;
            }
        };
        if let Err(error) = submit(
            &state,
            &run.id,
            Input::LeadPromptAccepted { text },
            Some(reference),
        )
        .await
        {
            // On a timeout the queued input still commits. Do not retry it or
            // turn a successfully delivered chat message into a send error.
            tracing::warn!(run_id = %run.id, ?error, "Lead chat observation did not acknowledge promptly");
        }
    });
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

/// How long the start-up pass over the attempts ledger may take.
const RESTART_PASS: std::time::Duration = std::time::Duration::from_secs(120);

/// Start the run loops, the executor (which re-sends the outcomes a restart
/// left unreported), the feed from the task layer, and one pass over the
/// attempts ledger, none of them blocking start-up.
pub(crate) fn spawn(state: AppState) {
    wiring(&state);
    feed::spawn(state.clone());
    tokio::spawn(after_restart(state));
}

/// The start-up pass, bounded: the attempts ledger's repairs, and every
/// attempt end a crash kept from the kernel submitted to its run, so `decide`
/// hears it.
pub(crate) async fn after_restart(state: AppState) {
    let pass = async {
        for ended in state.tasks.reconcile_after_restart(&state).await {
            submit_later(
                &state,
                &ended.run_id,
                Input::AttemptEnded {
                    task_id: ended.task_id,
                    n: ended.n,
                    end: ended.end,
                },
            );
        }
        state.tasks.finish_restart_repairs(&state).await;
    };
    if tokio::time::timeout(RESTART_PASS, pass).await.is_err() {
        tracing::warn!("the attempts were not all repaired within the start-up pass");
    }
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
