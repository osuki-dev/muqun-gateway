//! The run kernel: ordered inputs, decisions committed with their actions,
//! actions that survive a restart, `client_ref`, refusals, and the
//! executor's timing, order, cap and failure handling. Every test drives the
//! loop with a `decide` of its own.
use crate::orchestration::Phase;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use futures::future::{BoxFuture, FutureExt};
use serde_json::{json, Value};

use super::{call, request, run_event_count, state};
use crate::orchestration::kernel::{
    self, store as kernel_store,
    types::{
        Action, ActionOutcome, Decision, Hold, Input, PauseMode, Planned, Requirement, SendMode,
    },
    Effects, Kernel, KernelError,
};
use crate::orchestration::{store, ReviewerSpec, Run, RunState};
use crate::tasks::domain::now_ms;
use crate::AppState;

/// Effects that log when each try of each action starts, ends and is
/// dropped, wait `delay` (or the key's own wait in `slow`), and answer
/// `Done`. A key listed in `fail_once` fails its first try, one in
/// `fail_always` every try, one in `hang_once` hangs on its first call; with
/// `panic_once` the very first try panics.
#[derive(Default)]
struct Recorder {
    delay: Duration,
    hang_once: Vec<&'static str>,
    /// Task ids whose first cancel panics, and whose first cancel fails.
    cancel_panic_once: Vec<&'static str>,
    cancel_fail_once: Vec<&'static str>,
    /// The first sweep of a stopped run fails, or hangs.
    sweep_fail_once: bool,
    sweep_hang_once: bool,
    sweeps: AtomicUsize,
    /// Every per-id cancel, by task id.
    cancels: Mutex<Vec<String>>,
    /// Tasks alive in the fake world: a review start creates `review`, a
    /// cancel removes its task, a sweep removes all.
    alive: Mutex<std::collections::BTreeSet<String>>,
    /// How long dropping a try takes (it is logged at the end).
    slow_drop: Duration,
    slow: Vec<(&'static str, Duration)>,
    fail_once: Vec<&'static str>,
    fail_always: Vec<&'static str>,
    panic_once: bool,
    /// Keys whose first try panics.
    panic_key_once: Vec<&'static str>,
    calls: Mutex<Vec<(String, u64)>>,
    events: Mutex<Vec<String>>,
    live: AtomicUsize,
    peak: AtomicUsize,
}

impl Recorder {
    fn calls(&self) -> Vec<(String, u64)> {
        self.calls.lock().unwrap().clone()
    }

    fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }

    fn first(&self, event: &str) -> usize {
        let events = self.events();
        events
            .iter()
            .position(|e| e == event)
            .unwrap_or_else(|| panic!("no {event} in {events:?}"))
    }

    fn last(&self, event: &str) -> usize {
        let events = self.events();
        events
            .iter()
            .rposition(|e| e == event)
            .unwrap_or_else(|| panic!("no {event} in {events:?}"))
    }

    fn cancels_of(&self, id: &str) -> usize {
        self.cancels
            .lock()
            .unwrap()
            .iter()
            .filter(|c| *c == id)
            .count()
    }
}

impl Effects for Recorder {
    fn stop_run<'a>(
        &'a self,
        _state: &'a AppState,
        _run: &'a Run,
    ) -> BoxFuture<'a, Result<usize, String>> {
        async move {
            let n = self.sweeps.fetch_add(1, Ordering::SeqCst) + 1;
            self.events.lock().unwrap().push("start sweep".into());
            if self.sweep_hang_once && n == 1 {
                std::future::pending::<()>().await;
            }
            if self.sweep_fail_once && n == 1 {
                return Err("busy".into());
            }
            let mut alive = self.alive.lock().unwrap();
            let count = alive.len();
            alive.clear();
            Ok(count)
        }
        .boxed()
    }

    fn run<'a>(
        &'a self,
        _state: &'a AppState,
        _run: &'a Run,
        key: &'a str,
        action: &'a Action,
    ) -> BoxFuture<'a, ActionOutcome> {
        async move {
            if let Action::StartReview { .. } = action {
                self.alive.lock().unwrap().insert("review".into());
            }
            if let Action::CancelTasks { task_ids } = action {
                let id = task_ids[0].as_str();
                let cancels = {
                    let mut cancels = self.cancels.lock().unwrap();
                    cancels.push(id.to_owned());
                    cancels.iter().filter(|c| *c == id).count()
                };
                if self.cancel_panic_once.contains(&id) && cancels == 1 {
                    panic!("this cancel panics");
                }
                if self.cancel_fail_once.contains(&id) && cancels == 1 {
                    return ActionOutcome::Failed {
                        reason: "busy".into(),
                    };
                }
                if !self.hang_once.contains(&key) {
                    self.alive.lock().unwrap().remove(id);
                }
            }
            let (n, tries_of_key) = {
                let mut calls = self.calls.lock().unwrap();
                calls.push((key.to_owned(), now_ms()));
                let tries = calls.iter().filter(|(k, _)| k == key).count();
                (calls.len(), tries)
            };
            self.events.lock().unwrap().push(format!("start {key}"));
            let _dropped = DropLog {
                events: &self.events,
                key,
                takes: self.slow_drop,
            };
            if self.hang_once.contains(&key) && tries_of_key == 1 {
                std::future::pending::<()>().await;
            }
            if self.panic_key_once.contains(&key) && tries_of_key == 1 {
                panic!("this key's first try panics");
            }
            if self.panic_once && n == 1 {
                panic!("the first try panics");
            }
            let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(live, Ordering::SeqCst);
            let delay = self
                .slow
                .iter()
                .find(|(k, _)| *k == key)
                .map_or(self.delay, |(_, d)| *d);
            tokio::time::sleep(delay).await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            self.events.lock().unwrap().push(format!("end {key}"));
            let fail = self.fail_always.contains(&key)
                || (self.fail_once.contains(&key) && tries_of_key == 1);
            if fail {
                ActionOutcome::Failed {
                    reason: "the first try fails".into(),
                }
            } else {
                ActionOutcome::Done {
                    detail: Value::Null,
                }
            }
        }
        .boxed()
    }
}

/// Logs `drop {key}` when a try's future is dropped, finished or not.
struct DropLog<'a> {
    events: &'a Mutex<Vec<String>>,
    key: &'a str,
    takes: Duration,
}

impl Drop for DropLog<'_> {
    fn drop(&mut self) {
        std::thread::sleep(self.takes);
        let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        events.push(format!("drop {}", self.key));
    }
}

fn unchanged(state: &RunState) -> Decision {
    Decision {
        state: state.clone(),
        actions: Vec::new(),
        cause: "noop",
        refused: None,
    }
}

fn planned(key: &str, action: Action, not_before_ms: u64) -> Planned {
    Planned {
        key: key.into(),
        action,
        not_before_ms,
    }
}

fn send(task_id: &str) -> Action {
    Action::Send {
        task_id: task_id.into(),
        text: "continue".into(),
        mode: SendMode::Turn,
        told: vec![],
    }
}

fn start(task_id: &str) -> Action {
    Action::StartAttempt {
        task_id: task_id.into(),
        spec: ReviewerSpec {
            agent: "opencode".into(),
            model: None,
            variant: None,
            machine: None,
        },
        takeover: false,
        explicit: false,
        note: None,
        told: vec![],
    }
}

fn plan(state: &RunState, actions: Vec<Planned>) -> Decision {
    Decision {
        actions,
        cause: "planned",
        ..unchanged(state)
    }
}

/// Every `ActionDone` a test's `decide` saw, as (key, outcome).
type Heard = Mutex<Vec<(String, ActionOutcome)>>;

fn heard(log: &Heard, input: &Input) {
    if let Input::ActionDone { key, outcome } = input {
        log.lock().unwrap().push((key.clone(), outcome.clone()));
    }
}

fn keys(log: &Heard) -> Vec<String> {
    log.lock().unwrap().iter().map(|(k, _)| k.clone()).collect()
}

/// A run in an empty workspace of its own.
async fn new_run(state: &AppState, client_ref: &str) -> Run {
    let ws = crate::test_state_dir().join(format!("kernel-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let mut req = request();
    req.client_ref = client_ref.into();
    req.cwd = ws.to_string_lossy().into_owned();
    store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap()
        .0
}

async fn stored(state: &AppState, run: &Run) -> Run {
    store::read(&state.db, run.id.clone())
        .await
        .unwrap()
        .unwrap()
}

/// A gateway state whose store is the file at `path`.
fn state_on(path: &Path) -> AppState {
    let mut state = state();
    state.db = crate::platform::store::sqlite::SqliteStore::open(
        path,
        None,
        crate::platform::store::sqlite::ALL_MIGRATIONS,
    )
    .unwrap();
    state
}

async fn sql(state: &AppState, statement: &'static str) {
    state
        .db
        .call(move |db| {
            db.execute_batch(statement)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn wait_until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn inputs_to_one_run_are_applied_in_order() {
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        let mut next = state.clone();
        if let Input::Requirement { text, .. } = input {
            next.requirements.push(Requirement {
                text: text.clone(),
                at_ms: now,
                delivered: false,
                tries: 0,
                sending: None,
                carrier: 0,
                into_turn: false,
            });
        }
        Decision {
            cause: "requirement",
            ..unchanged(&next)
        }
    }
    let state = state();
    Kernel::with(decide, Arc::new(Recorder::default())).start(&state);
    let run = new_run(&state, "ordered").await;

    let submits = (0..50).map(|n| {
        let (state, id) = (state.clone(), run.id.clone());
        tokio::spawn(async move {
            let input = Input::Requirement {
                text: format!("requirement {n}"),
                lead_busy: false,
            };
            kernel::submit(&state, &id, input, None).await.map(|_| ())
        })
    });
    for submitted in futures::future::join_all(submits).await {
        submitted.unwrap().unwrap();
    }

    let after = stored(&state, &run).await;
    let mut texts: Vec<_> = after
        .state
        .requirements
        .iter()
        .map(|r| r.text.clone())
        .collect();
    texts.sort();
    texts.dedup();
    assert_eq!(texts.len(), 50, "no input was lost or applied twice");
    assert_eq!(after.rev, run.rev + 50);
    assert_eq!(run_event_count(&state, &run.id).await, 50);
}

#[tokio::test]
async fn a_decision_and_its_actions_commit_together() {
    fn decide(state: &RunState, _input: &Input, now: u64) -> Decision {
        let mut next = state.clone();
        next.requirements.push(Requirement {
            text: "never stored".into(),
            at_ms: now,
            delivered: false,
            tries: 0,
            sending: None,
            carrier: 0,
            into_turn: false,
        });
        plan(&next, vec![planned("send/t-1", send("t-1"), now)])
    }
    let state = state();
    Kernel::with(decide, Arc::new(Recorder::default())).start(&state);
    let run = new_run(&state, "atomic").await;
    // The store refuses every action.
    sql(
        &state,
        "CREATE TRIGGER refuse_actions BEFORE INSERT ON run_actions
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .await;

    let refused = kernel::submit(&state, &run.id, Input::Tick, None).await;
    assert!(matches!(refused, Err(KernelError::Store(_))));
    let after = stored(&state, &run).await;
    assert_eq!(after.state, run.state);
    assert_eq!(after.rev, run.rev);
    assert_eq!(run_event_count(&state, &run.id).await, 0);
}

#[tokio::test]
async fn an_action_left_pending_by_a_restart_runs_once() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(state, vec![planned("send/t-1/1", send("t-1"), now + 2_000)]),
            _ => unchanged(state),
        }
    }
    let path = crate::test_state_dir().join(format!("kernel-{}.sqlite3", uuid::Uuid::new_v4()));

    // The decision commits; the gateway stops before its action is due.
    let first = state_on(&path);
    let before = Arc::new(Recorder::default());
    Kernel::with(decide, before.clone()).start(&first);
    let run = new_run(&first, "restart").await;
    kernel::submit(&first, &run.id, Input::Tick, None)
        .await
        .unwrap();
    first.orchestration_kernel.stop();
    drop(first);

    // A new kernel over the same file finds the action and runs it.
    let second = state_on(&path);
    let after = Arc::new(Recorder::default());
    Kernel::with(decide, after.clone()).start(&second);
    wait_until(
        "the outcome to reach decide",
        Duration::from_secs(10),
        || !HEARD.lock().unwrap().is_empty(),
    )
    .await;
    assert!(before.calls().is_empty());
    assert_eq!(after.calls().len(), 1);
    second.orchestration_kernel.stop();
    drop(second);

    // Once more: nothing is left to run or to report.
    let third = state_on(&path);
    let last = Arc::new(Recorder::default());
    Kernel::with(decide, last.clone()).start(&third);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(last.calls().is_empty());
    assert_eq!(keys(&HEARD), vec!["send/t-1/1"]);
    third.orchestration_kernel.stop();
}

#[tokio::test]
async fn an_outcome_recorded_before_a_restart_is_reported_once() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, _now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            // Planned far ahead, so no kernel runs it in this test.
            Input::Tick => plan(state, vec![planned("send/t-1", send("t-1"), u64::MAX)]),
            _ => unchanged(state),
        }
    }
    let path = crate::test_state_dir().join(format!("kernel-{}.sqlite3", uuid::Uuid::new_v4()));
    let first = state_on(&path);
    Kernel::with(decide, Arc::new(Recorder::default())).start(&first);
    let run = new_run(&first, "reported").await;
    kernel::submit(&first, &run.id, Input::Tick, None)
        .await
        .unwrap();
    first.orchestration_kernel.stop();
    // The gateway stopped right after recording the outcome.
    let outcome = ActionOutcome::Done {
        detail: Value::Null,
    };
    assert!(
        kernel_store::finish(&first.db, &run.id, "send/t-1", &outcome)
            .await
            .unwrap()
    );
    drop(first);

    for _ in 0..2 {
        let next = state_on(&path);
        let effects = Arc::new(Recorder::default());
        Kernel::with(decide, effects.clone()).start(&next);
        wait_until(
            "the outcome to reach decide",
            Duration::from_secs(10),
            || !HEARD.lock().unwrap().is_empty(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        next.orchestration_kernel.stop();
        assert!(effects.calls().is_empty());
    }
    assert_eq!(keys(&HEARD), vec!["send/t-1"]);
}

#[tokio::test]
async fn a_key_planned_again_runs_once_and_its_outcome_carries_the_key() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(state, vec![planned("pick/t-1/r1", send("t-1"), now + 300)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder::default());
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "replanned").await;

    // Planned twice while pending, and once more after it finished.
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    wait_until(
        "the outcome to reach decide",
        Duration::from_secs(5),
        || !HEARD.lock().unwrap().is_empty(),
    )
    .await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;

    assert_eq!(effects.calls().len(), 1);
    assert_eq!(keys(&HEARD), vec!["pick/t-1/r1"]);
}

#[tokio::test]
async fn a_repeated_client_ref_returns_the_first_answer() {
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        let mut next = state.clone();
        if let Input::Pause { mode, fingerprint } = input {
            // `at_ms` differs on every decision, so a second one would show.
            next.hold = Hold::Paused {
                mode: *mode,
                at_ms: now,
                fingerprint: fingerprint.clone(),
                settled: false,
            };
        }
        Decision {
            cause: "paused",
            ..unchanged(&next)
        }
    }
    let state = state();
    Kernel::with(decide, Arc::new(Recorder::default())).start(&state);
    let run = new_run(&state, "repeat").await;
    let path = format!("/api/orchestrations/{}/pause", run.id);
    let body = json!({"mode": "freeze", "client_ref": "pause-1"});

    let (status, first) = call(&state, "token", "POST", &path, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["hold"]["kind"], "paused", "{first}");
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (status, second) = call(&state, "token", "POST", &path, body).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(first, second);
    assert_eq!(run_event_count(&state, &run.id).await, 1);
    assert_eq!(stored(&state, &run).await.rev, run.rev + 1);
}

#[tokio::test]
async fn a_device_cannot_use_the_kernels_references() {
    fn decide(state: &RunState, _input: &Input, now: u64) -> Decision {
        let mut next = state.clone();
        next.hold = Hold::Paused {
            mode: PauseMode::Freeze,
            at_ms: now,
            fingerprint: None,
            settled: false,
        };
        unchanged(&next)
    }
    let state = state();
    Kernel::with(decide, Arc::new(Recorder::default())).start(&state);
    let run = new_run(&state, "reserved").await;
    let path = format!("/api/orchestrations/{}/pause", run.id);
    let body = json!({"mode": "freeze", "client_ref": "action:done:send/t-1"});

    let (status, answer) = call(&state, "token", "POST", &path, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(run_event_count(&state, &run.id).await, 0);
    // Nor the start's own space.
    let body = json!({"mode": "freeze", "client_ref": format!("start:{}", run.request.client_ref)});
    let (status, answer) = call(&state, "token", "POST", &path, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(run_event_count(&state, &run.id).await, 0);

    // The requirement and the start take a caller's reference too.
    let path = format!("/api/orchestrations/{}/requirement", run.id);
    let body = json!({"text": "Also this", "client_ref": format!("action:{}:send/t-1", run.id)});
    let (status, answer) = call(&state, "token", "POST", &path, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(run_event_count(&state, &run.id).await, 0);
    let mut start = request();
    start.client_ref = format!("action:{}:review/run/1.1", run.id);
    let (status, answer) = call(&state, "token", "POST", "/api/orchestrations", json!(start)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
}

#[tokio::test]
async fn a_command_not_offered_is_refused() {
    fn decide(state: &RunState, _input: &Input, _now: u64) -> Decision {
        Decision {
            refused: Some("action_unavailable"),
            ..unchanged(state)
        }
    }
    let state = state();
    Kernel::with(decide, Arc::new(Recorder::default())).start(&state);
    let run = new_run(&state, "refused").await;
    let path = format!("/api/orchestrations/{}/resume", run.id);

    let (status, body) = call(&state, "token", "POST", &path, json!({"client_ref": "r-1"})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "action_unavailable");
    assert_eq!(body["run"]["run"]["id"], json!(run.id));
    assert_eq!(body["run"]["rev"], json!(run.rev));
    assert_eq!(run_event_count(&state, &run.id).await, 0);
    assert_eq!(stored(&state, &run).await.state, run.state);
}

#[tokio::test]
async fn cancels_run_concurrently_and_bounded() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Cancel => {
                let task_ids = (0..20).map(|n| format!("task-{n}")).collect();
                let cancel = Action::CancelTasks { task_ids };
                plan(state, vec![planned("cancel", cancel, now)])
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        delay: Duration::from_secs(1),
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "cancel").await;

    let start = Instant::now();
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();
    wait_until("the cancels to finish", Duration::from_secs(30), || {
        !HEARD.lock().unwrap().is_empty()
    })
    .await;
    // One at a time would take 20 s; eight at a time takes 3 s.
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert!(effects.peak.load(Ordering::SeqCst) <= 8);
    assert_eq!(effects.calls().len(), 20);
    assert!(matches!(
        HEARD.lock().unwrap()[..],
        [(_, ActionOutcome::Done { .. })]
    ));
}

#[tokio::test]
async fn an_action_is_not_run_before_its_time() {
    static DUE: AtomicUsize = AtomicUsize::new(0);
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Tick => {
                let due = now + 1_000;
                DUE.store(due as usize, Ordering::SeqCst);
                plan(state, vec![planned("send/t-1", send("t-1"), due)])
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder::default());
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "timed").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(effects.calls().is_empty());
    wait_until("the action to run", Duration::from_secs(5), || {
        !effects.calls().is_empty()
    })
    .await;
    assert!(effects.calls()[0].1 >= DUE.load(Ordering::SeqCst) as u64);
}

#[tokio::test]
async fn a_panicking_try_is_final() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(state, vec![planned("send/t-1", send("t-1"), now)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        panic_once: true,
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "panic").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();

    wait_until("the outcome", Duration::from_secs(5), || {
        !HEARD.lock().unwrap().is_empty()
    })
    .await;
    // A retry would have come 2 s later and ended `Done`.
    assert_eq!(effects.calls().len(), 1);
    assert!(matches!(
        HEARD.lock().unwrap()[..],
        [(_, ActionOutcome::Failed { .. })]
    ));
}

#[tokio::test]
async fn a_store_error_on_the_outcome_does_not_run_the_effect_again() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(state, vec![planned("send/t-1", send("t-1"), now)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder::default());
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "store-error").await;
    sql(
        &state,
        "CREATE TRIGGER refuse_outcomes BEFORE UPDATE OF done_ms ON run_actions
         WHEN NEW.done_ms IS NOT NULL BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();

    wait_until("the effect to run", Duration::from_secs(5), || {
        !effects.calls().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(effects.calls().len(), 1);
    sql(&state, "DROP TRIGGER refuse_outcomes;").await;
    wait_until(
        "the outcome to reach decide",
        Duration::from_secs(10),
        || !HEARD.lock().unwrap().is_empty(),
    )
    .await;
    assert_eq!(effects.calls().len(), 1);
    assert_eq!(keys(&HEARD), vec!["send/t-1"]);
}

#[tokio::test]
async fn an_interrupt_in_backoff_holds_a_later_send_to_its_task() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        let interrupt = Action::Interrupt {
            task_id: "t-1".into(),
            end: None,
        };
        match input {
            Input::Pause { .. } => plan(state, vec![planned("interrupt/t-1", interrupt, now)]),
            Input::Resume { .. } => plan(state, vec![planned("send/t-1", send("t-1"), now)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        delay: Duration::from_millis(50),
        fail_once: vec!["interrupt/t-1"],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "interrupt-order").await;

    let pause = Input::Pause {
        mode: PauseMode::Freeze,
        fingerprint: None,
    };
    kernel::submit(&state, &run.id, pause, None).await.unwrap();
    wait_until("the first try to fail", Duration::from_secs(5), || {
        effects.events().contains(&"end interrupt/t-1".to_string())
    })
    .await;
    let resume = Input::Resume {
        note: None,
        agent: None,
        workspace_changed: false,
    };
    kernel::submit(&state, &run.id, resume, None).await.unwrap();
    wait_until("both outcomes", Duration::from_secs(10), || {
        HEARD.lock().unwrap().len() == 2
    })
    .await;

    assert!(effects.last("end interrupt/t-1") < effects.first("start send/t-1"));
    assert_eq!(keys(&HEARD), vec!["interrupt/t-1", "send/t-1"]);
}

#[tokio::test]
async fn a_barrier_waits_for_a_start_in_backoff_and_holds_later_starts() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(state, vec![planned("start/t-1", start("t-1"), now)]),
            // A review has no single target task.
            Input::Cancel => {
                let review = Action::StartReview {
                    reviewer: ReviewerSpec {
                        agent: "opencode".into(),
                        model: None,
                        variant: None,
                        machine: None,
                    },
                };
                plan(state, vec![planned("review", review, now)])
            }
            Input::Approve { .. } => plan(state, vec![planned("start/t-2", start("t-2"), now)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        delay: Duration::from_millis(50),
        fail_once: vec!["start/t-1"],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "barrier-order").await;

    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    wait_until("the first try to fail", Duration::from_secs(5), || {
        effects.events().contains(&"end start/t-1".to_string())
    })
    .await;
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();
    kernel::submit(
        &state,
        &run.id,
        Input::Approve {
            leads_elsewhere: Vec::new(),
        },
        None,
    )
    .await
    .unwrap();
    wait_until("all three outcomes", Duration::from_secs(10), || {
        HEARD.lock().unwrap().len() == 3
    })
    .await;

    assert!(effects.last("end start/t-1") < effects.first("start review"));
    assert!(effects.last("end review") < effects.first("start start/t-2"));
}

#[tokio::test]
async fn actions_of_all_runs_share_one_cap() {
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Tick => plan(state, vec![planned("send/t-1", send("t-1"), now)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        delay: Duration::from_secs(1),
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    for n in 0..20 {
        let run = new_run(&state, &format!("capped-{n}")).await;
        kernel::submit(&state, &run.id, Input::Tick, None)
            .await
            .unwrap();
    }

    wait_until("every action to run", Duration::from_secs(10), || {
        effects.calls().len() == 20
    })
    .await;
    assert!(effects.peak.load(Ordering::SeqCst) <= 16);
}

#[tokio::test]
async fn only_the_lead_of_an_unfinished_paused_run_holds_its_wakes() {
    let state = state();
    let mut run = new_run(&state, "held").await;
    run.state.coder_asid = Some("lead-asid".into());
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    assert!(!kernel::holds_wakes(&state, "lead-asid").await);

    run.state.hold = Hold::Paused {
        mode: PauseMode::Freeze,
        at_ms: now_ms(),
        fingerprint: None,
        settled: false,
    };
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    assert!(kernel::holds_wakes(&state, "lead-asid").await);
    assert!(!kernel::holds_wakes(&state, "another-asid").await);

    // Cancelled while paused: the Lead is not held any more.
    run.state.mao_phase = Phase::Cancelled;
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    assert!(!kernel::holds_wakes(&state, "lead-asid").await);
}

#[tokio::test]
async fn a_try_is_claimed_once() {
    fn decide(state: &RunState, _input: &Input, now: u64) -> Decision {
        plan(
            state,
            vec![
                planned("send/t-1", send("t-1"), now),
                planned("send/t-2", send("t-2"), now),
            ],
        )
    }
    let state = state();
    let run = new_run(&state, "claimed").await;
    let decision = decide(&run.state, &Input::Tick, now_ms());
    kernel_store::commit_decision(&state.db, &run.id, &decision, None, &Value::Null)
        .await
        .unwrap();
    let effects = Arc::new(Recorder {
        fail_once: vec!["send/t-1"],
        ..Recorder::default()
    });
    let kernel = Kernel::with(decide, effects.clone());
    // Both read before either try: what a pass holds when a try ends.
    let read = kernel_store::pending(&state.db).await.unwrap();
    assert_eq!(read.len(), 2);

    // A failed try put back for later, then the same read again: no try
    // before its backoff.
    kernel.try_action(&state, &read[0]).await;
    kernel.try_action(&state, &read[0]).await;
    // A finished action, then the same read again: no second try.
    kernel.try_action(&state, &read[1]).await;
    kernel.try_action(&state, &read[1]).await;

    let keys: Vec<_> = effects.calls().into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, vec!["send/t-1", "send/t-2"]);
}

#[tokio::test]
async fn a_delayed_action_waits_for_a_later_one_running_on_its_task() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(
                state,
                vec![
                    planned("pick/t-1", send("t-1"), now + 2_000),
                    planned("start/t-1", start("t-1"), now),
                ],
            ),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        delay: Duration::from_millis(20),
        slow: vec![("start/t-1", Duration::from_millis(3_000))],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "delayed").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    wait_until("both outcomes", Duration::from_secs(10), || {
        HEARD.lock().unwrap().len() == 2
    })
    .await;

    assert!(effects.last("end start/t-1") < effects.first("start pick/t-1"));
}

#[tokio::test]
async fn a_cancel_behind_a_long_action_starts_at_once() {
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Tick => plan(state, vec![planned("start/t-1", start("t-1"), now)]),
            Input::Cancel => {
                let task_ids = vec!["t-1".into(), "t-2".into()];
                let cancel = Action::CancelTasks { task_ids };
                plan(state, vec![planned("cancel", cancel, now)])
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        slow: vec![("start/t-1", Duration::from_secs(30))],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "urgent").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    wait_until("the start to run", Duration::from_secs(5), || {
        effects.events().contains(&"start start/t-1".to_string())
    })
    .await;

    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();
    wait_until("the cancel to run", Duration::from_secs(3), || {
        effects.events().contains(&"end cancel".to_string())
    })
    .await;
    assert!(!effects.events().contains(&"end start/t-1".to_string()));
    state.orchestration_kernel.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_runs_actions_never_start_and_running_ones_are_dropped() {
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Tick => plan(
                state,
                vec![
                    planned("start/t-1", start("t-1"), now),
                    planned("send/t-2", send("t-2"), now + 2_000),
                ],
            ),
            Input::Cancel => {
                let mut next = state.clone();
                next.mao_phase = Phase::Cancelled;
                let task_ids = vec!["t-1".into(), "t-2".into()];
                let cancel = Action::CancelTasks { task_ids };
                plan(&next, vec![planned("cancel", cancel, now)])
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        slow: vec![("start/t-1", Duration::from_secs(30))],
        // Dropping the start takes a while: the cancel must wait for it.
        slow_drop: Duration::from_millis(100),
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "stopped").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    wait_until("the start to run", Duration::from_secs(5), || {
        effects.events().contains(&"start start/t-1".to_string())
    })
    .await;
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();

    let (db, run_id) = (state.db.clone(), run.id.clone());
    let unfinished = move || {
        let (db, run_id) = (db.clone(), run_id.clone());
        async move {
            db.call(move |db| {
                Ok(db.query_row(
                    "SELECT COUNT(1) FROM run_actions WHERE run_id=?1 AND done_ms IS NULL",
                    [run_id],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap()
        }
    };
    let start = Instant::now();
    while unfinished().await > 0 {
        assert!(start.elapsed() < Duration::from_secs(5), "actions left");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let events = effects.events();
    assert!(events.contains(&"end cancel".to_string()), "{events:?}");
    assert!(
        !events.contains(&"start send/t-2".to_string()),
        "{events:?}"
    );
    // The cancel started only once the dropped start was really gone.
    assert!(effects.first("drop start/t-1") < effects.first("start cancel"));
}

#[tokio::test]
async fn a_verification_is_tried_once() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        let verify = Action::RunVerify {
            item: Some("t-1".into()),
            command: "cargo test".into(),
        };
        match input {
            Input::Tick => plan(state, vec![planned("verify/t-1", verify, now)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        fail_always: vec!["verify/t-1"],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "verify").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    wait_until("the outcome", Duration::from_secs(5), || {
        !HEARD.lock().unwrap().is_empty()
    })
    .await;

    assert_eq!(effects.calls().len(), 1);
    assert!(matches!(
        HEARD.lock().unwrap()[..],
        [(_, ActionOutcome::Failed { .. })]
    ));
}

#[tokio::test]
async fn a_run_that_cannot_take_its_outcome_holds_up_no_other_at_start() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, _now: u64) -> Decision {
        if let Input::ActionDone { .. } = input {
            assert_ne!(
                state.coder_asid.as_deref(),
                Some("stuck"),
                "this run cannot decide"
            );
        }
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(state, vec![planned("send/t-1", send("t-1"), u64::MAX)]),
            _ => unchanged(state),
        }
    }
    let state = state();
    // The stuck run comes first in every order the re-sending could use: the
    // smaller id, and the earlier outcome.
    let (a, b) = (new_run(&state, "a").await, new_run(&state, "b").await);
    let (mut stuck, healthy) = if a.id < b.id { (a, b) } else { (b, a) };
    stuck.state.coder_asid = Some("stuck".into());
    store::commit(&state.db, stuck.id.clone(), stuck.state.clone(), "test")
        .await
        .unwrap();
    let done = ActionOutcome::Done {
        detail: Value::Null,
    };
    // Both outcomes were recorded, the stuck run's first, and not reported.
    for run in [&stuck, &healthy] {
        let run = stored(&state, run).await;
        let decision = decide(&run.state, &Input::Tick, 0);
        kernel_store::commit_decision(&state.db, &run.id, &decision, None, &Value::Null)
            .await
            .unwrap();
        kernel_store::finish(&state.db, &run.id, "send/t-1", &done)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    Kernel::with(decide, Arc::new(Recorder::default())).start(&state);
    wait_until("the healthy run's outcome", Duration::from_secs(3), || {
        !HEARD.lock().unwrap().is_empty()
    })
    .await;
    state.orchestration_kernel.stop();
}

#[tokio::test]
async fn pruning_forgets_only_old_closed_runs() {
    let state = state();
    let day = 24 * 60 * 60 * 1000;
    let mut runs = Vec::new();
    for (name, phase, age) in [
        ("old-cancelled", "cancelled", 8 * day),
        ("old-approved", "approved", 8 * day),
        ("old-failed", "failed", 8 * day),
        ("old-open", "coding", 8 * day),
        ("new-cancelled", "cancelled", day),
    ] {
        let mut run = new_run(&state, name).await;
        run.state.mao_phase = Phase::named(phase).unwrap();
        store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
            .await
            .unwrap();
        let (id, at) = (run.id.clone(), (now_ms() - age) as i64);
        state
            .db
            .call(move |db| {
                db.execute("UPDATE run_events SET at_ms=?2 WHERE run_id=?1", rusqlite::params![id, at])?;
                db.execute(
                    "INSERT INTO run_actions(run_id,key,kind,body,not_before_ms,created_ms,done_ms,outcome)
                     VALUES(?1,'k','send','{}',0,0,?2,'{}')",
                    rusqlite::params![id, at],
                )?;
                db.execute(
                    "INSERT INTO run_inputs(run_id,client_ref,at_ms,answer) VALUES(?1,'r',?2,'{}')",
                    rusqlite::params![id, at],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        runs.push((name, run.id));
    }

    kernel_store::prune(&state.db, 7 * day).await.unwrap();

    for (name, id) in runs {
        let kept: i64 = state
            .db
            .call(move |db| {
                Ok(db.query_row(
                    "SELECT (SELECT COUNT(1) FROM run_actions WHERE run_id=?1)
                          + (SELECT COUNT(1) FROM run_inputs WHERE run_id=?1)",
                    [id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        let forgotten = matches!(name, "old-cancelled" | "old-approved");
        assert_eq!(kept, if forgotten { 0 } else { 2 }, "{name}");
    }
}

#[tokio::test]
async fn a_stop_that_runs_out_of_time_is_tried_again() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Cancel => {
                let task_ids = vec!["t-1".into(), "t-2".into()];
                let cancel = Action::CancelTasks { task_ids };
                let interrupt = Action::Interrupt {
                    task_id: "t-3".into(),
                    end: None,
                };
                plan(
                    state,
                    vec![
                        planned("cancel", cancel, now),
                        planned("interrupt/t-3", interrupt, now),
                    ],
                )
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    // The first per-task cancel and the first interrupt hang past their
    // deadline.
    let effects = Arc::new(Recorder {
        hang_once: vec!["cancel", "interrupt/t-3"],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone())
        .with_urgent_deadline(Duration::from_millis(300))
        .start(&state);
    let run = new_run(&state, "slow-stop").await;
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();

    wait_until("both outcomes", Duration::from_secs(8), || {
        HEARD.lock().unwrap().len() == 2
    })
    .await;
    // Two cancels and an interrupt in the first try, the same in the retry.
    assert_eq!(effects.calls().len(), 6);
    assert!(HEARD
        .lock()
        .unwrap()
        .iter()
        .all(|(_, outcome)| matches!(outcome, ActionOutcome::Done { .. })));
}

#[tokio::test]
async fn a_stop_without_actions_or_outside_the_kernel_drops_running_tries_at_once() {
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Tick => plan(state, vec![planned("start/t-1", start("t-1"), now)]),
            // A stop that plans nothing.
            Input::Cancel => {
                let mut next = state.clone();
                next.mao_phase = Phase::Cancelled;
                unchanged(&next)
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        slow: vec![("start/t-1", Duration::from_secs(60))],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    for legacy in [false, true] {
        let run = new_run(&state, &format!("wake-{legacy}")).await;
        let before = effects.events().len();
        kernel::submit(&state, &run.id, Input::Tick, None)
            .await
            .unwrap();
        wait_until("the start to run", Duration::from_secs(5), || {
            effects.events()[before..].contains(&"start start/t-1".to_string())
        })
        .await;
        if legacy {
            let path = format!("/api/orchestrations/{}/cancel", run.id);
            let (status, body) = call(&state, "token", "POST", &path, Value::Null).await;
            assert!(status.is_success(), "{body}");
        } else {
            kernel::submit(&state, &run.id, Input::Cancel, None)
                .await
                .unwrap();
        }
        // Well before the executor's idle look (30 s).
        wait_until("the start to be dropped", Duration::from_secs(5), || {
            effects.events()[before..].contains(&"drop start/t-1".to_string())
        })
        .await;
    }
}

#[tokio::test]
async fn outcomes_after_a_restart_reach_decide_in_order() {
    static HEARD: Heard = Mutex::new(Vec::new());
    static FAILED_ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        if let Input::ActionDone { key, .. } = input {
            // The first re-send of the earlier outcome cannot be taken.
            assert!(
                key != "send/t-1" || FAILED_ONCE.swap(true, Ordering::SeqCst),
                "not now"
            );
        }
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(
                state,
                vec![
                    planned("send/t-1", send("t-1"), u64::MAX),
                    planned("send/t-2", send("t-2"), now),
                ],
            ),
            _ => unchanged(state),
        }
    }
    let path = crate::test_state_dir().join(format!("kernel-{}.sqlite3", uuid::Uuid::new_v4()));
    // Before the restart: both planned, the first finished, not reported.
    let first = state_on(&path);
    let run = new_run(&first, "in-order").await;
    let decision = decide(&run.state, &Input::Tick, now_ms());
    kernel_store::commit_decision(&first.db, &run.id, &decision, None, &Value::Null)
        .await
        .unwrap();
    let done = ActionOutcome::Done {
        detail: Value::Null,
    };
    kernel_store::finish(&first.db, &run.id, "send/t-1", &done)
        .await
        .unwrap();
    drop(first);

    // After it: the second runs at once, while the first is re-sent.
    let second = state_on(&path);
    Kernel::with(decide, Arc::new(Recorder::default())).start(&second);
    wait_until("both outcomes", Duration::from_secs(10), || {
        HEARD.lock().unwrap().len() == 2
    })
    .await;
    assert_eq!(keys(&HEARD), vec!["send/t-1", "send/t-2"]);
    second.orchestration_kernel.stop();
}

#[tokio::test]
async fn a_stopped_runs_sweep_finds_what_an_aborted_try_created() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        let review = Action::StartReview {
            reviewer: ReviewerSpec {
                agent: "opencode".into(),
                model: None,
                variant: None,
                machine: None,
            },
        };
        match input {
            Input::Tick => plan(state, vec![planned("review/1", review, now)]),
            // The stop knows only the Lead, not the review task.
            Input::Cancel => {
                let mut next = state.clone();
                next.mao_phase = Phase::Cancelled;
                let cancel = Action::CancelTasks {
                    task_ids: vec!["lead".into()],
                };
                plan(&next, vec![planned("cancel", cancel, now)])
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        slow: vec![("review/1", Duration::from_secs(60))],
        sweep_fail_once: true,
        ..Recorder::default()
    });
    effects.alive.lock().unwrap().insert("lead".into());
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "sweep").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();
    wait_until("the review to start", Duration::from_secs(5), || {
        effects.events().contains(&"start review/1".to_string())
    })
    .await;
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();

    wait_until("the stop's outcome", Duration::from_secs(10), || {
        keys(&HEARD).contains(&"cancel".to_string())
    })
    .await;
    // The first sweep failed, so the stop was tried again; it is done only
    // once a sweep succeeded, and nothing is left alive.
    assert_eq!(effects.sweeps.load(Ordering::SeqCst), 2);
    let outcome = HEARD
        .lock()
        .unwrap()
        .iter()
        .find(|(k, _)| k == "cancel")
        .cloned();
    assert!(
        matches!(outcome, Some((_, ActionOutcome::Done { .. }))),
        "{outcome:?}"
    );
    assert!(effects.alive.lock().unwrap().is_empty());
    assert!(effects.first("drop review/1") < effects.first("start sweep"));
}

#[tokio::test]
async fn a_cancel_of_one_task_in_a_live_run_does_not_sweep() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => {
                let cancel = Action::CancelTasks {
                    task_ids: vec!["stale-review".into()],
                };
                plan(state, vec![planned("cancel/stale-review", cancel, now)])
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder::default());
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "no-sweep").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();

    wait_until("the outcome", Duration::from_secs(5), || {
        !HEARD.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(effects.cancels_of("stale-review"), 1);
    assert_eq!(effects.sweeps.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_stop_with_no_task_listed_still_sweeps_and_a_slow_sweep_is_tried_again() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Cancel => {
                let mut next = state.clone();
                next.mao_phase = Phase::Cancelled;
                let cancel = Action::CancelTasks { task_ids: vec![] };
                plan(&next, vec![planned("cancel", cancel, now)])
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        sweep_hang_once: true,
        ..Recorder::default()
    });
    effects.alive.lock().unwrap().insert("unlisted".into());
    Kernel::with(decide, effects.clone())
        .with_urgent_deadline(Duration::from_millis(300))
        .start(&state);
    let run = new_run(&state, "empty-stop").await;
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();

    wait_until("the outcome", Duration::from_secs(8), || {
        !HEARD.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(effects.sweeps.load(Ordering::SeqCst), 2);
    assert!(matches!(
        HEARD.lock().unwrap()[..],
        [(_, ActionOutcome::Done { .. })]
    ));
    assert!(effects.alive.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_stop_that_panics_or_fails_is_tried_again() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Cancel => {
                let both = Action::CancelTasks {
                    task_ids: vec!["t-1".into(), "t-2".into()],
                };
                let lone = Action::CancelTasks {
                    task_ids: vec!["t-3".into()],
                };
                let interrupt = Action::Interrupt {
                    task_id: "t-4".into(),
                    end: None,
                };
                plan(
                    state,
                    vec![
                        planned("cancel", both, now),
                        planned("cancel/t-3", lone, now),
                        planned("interrupt/t-4", interrupt, now),
                    ],
                )
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        cancel_panic_once: vec!["t-1", "t-3"],
        cancel_fail_once: vec!["t-2"],
        panic_key_once: vec!["interrupt/t-4"],
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "panicking-stops").await;
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();

    wait_until("the outcomes", Duration::from_secs(8), || {
        HEARD.lock().unwrap().len() == 3
    })
    .await;
    // A panic in a cancel or an interrupt is a failed try like any other:
    // every stop ran twice and ended done.
    for id in ["t-1", "t-2", "t-3"] {
        assert_eq!(effects.cancels_of(id), 2, "{id}");
    }
    let interrupts = effects
        .calls()
        .iter()
        .filter(|(k, _)| k == "interrupt/t-4")
        .count();
    assert_eq!(interrupts, 2);
    let heard = HEARD.lock().unwrap();
    assert!(
        heard
            .iter()
            .all(|(_, o)| matches!(o, ActionOutcome::Done { .. })),
        "{heard:?}"
    );
}

#[tokio::test]
async fn after_a_stop_only_a_stop_can_be_claimed() {
    fn decide(state: &RunState, _input: &Input, now: u64) -> Decision {
        let interrupt = Action::Interrupt {
            task_id: "t-1".into(),
            end: None,
        };
        plan(
            state,
            vec![
                planned("send/t-1", send("t-1"), now),
                planned("interrupt/t-1", interrupt, now),
            ],
        )
    }
    let state = state();
    let mut run = new_run(&state, "claim-after-stop").await;
    let decision = decide(&run.state, &Input::Tick, now_ms());
    kernel_store::commit_decision(&state.db, &run.id, &decision, None, &Value::Null)
        .await
        .unwrap();
    // Read before the stop commits.
    let read = kernel_store::pending(&state.db).await.unwrap();
    run.state.mao_phase = Phase::Cancelled;
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();

    let effects = Arc::new(Recorder::default());
    let kernel = Kernel::with(decide, effects.clone());
    for pending in &read {
        kernel.try_action(&state, pending).await;
    }
    let keys: Vec<_> = effects.calls().into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, vec!["interrupt/t-1"]);
}

#[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
#[tokio::test]
async fn concurrent_commands_with_the_real_decide_are_each_taken_once() {
    let state = state();
    let effects = Arc::new(Recorder::default());
    Kernel::with(kernel::decide::decide, effects.clone()).start(&state);
    let run = new_run(&state, "real-decide").await;
    store::set_task_id(&state.db, run.id.clone(), "lead-task".into())
        .await
        .unwrap();
    // The Lead is in a turn: every requirement steers it.
    let submits = (0..30).map(|n| {
        let (state, id) = (state.clone(), run.id.clone());
        tokio::spawn(async move {
            let input = Input::Requirement {
                text: format!("requirement {n}"),
                lead_busy: true,
            };
            kernel::submit(&state, &id, input, Some(format!("req-{n}")))
                .await
                .map(|_| ())
        })
    });
    let cancel = {
        let (state, id) = (state.clone(), run.id.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            kernel::submit(&state, &id, Input::Cancel, Some("stop".into()))
                .await
                .map(|_| ())
        })
    };
    let answers = futures::future::join_all(submits).await;
    cancel.await.unwrap().unwrap();
    let after = stored(&state, &run).await;
    assert_eq!(after.state.mao_phase, Phase::Cancelled);
    // Taken before the stop: stored and sent once each; refused after it.
    let taken = answers.iter().filter(|a| matches!(a, Ok(Ok(())))).count();
    assert_eq!(after.state.requirements.len(), taken);
    for answer in &answers {
        assert!(matches!(
            answer,
            Ok(Ok(())) | Ok(Err(KernelError::Refused(_)))
        ));
    }
    let keys: Vec<String> = sql_keys(&state, &run.id).await;
    let sends = keys.iter().filter(|k| k.starts_with("send/")).count();
    assert_eq!(sends, taken, "{keys:?}");
    assert_eq!(keys.iter().filter(|k| k.starts_with("cancel/")).count(), 1);
}

async fn sql_keys(state: &AppState, run_id: &str) -> Vec<String> {
    let run_id = run_id.to_owned();
    state
        .db
        .call(move |db| {
            let mut query = db.prepare("SELECT key FROM run_actions WHERE run_id=?1")?;
            let keys = query
                .query_map([run_id], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            Ok(keys)
        })
        .await
        .unwrap()
}
