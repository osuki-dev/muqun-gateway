//! The run kernel: ordered inputs, decisions committed with their actions,
//! actions that survive a restart, `client_ref`, refusals, and the
//! executor's timing, order, cap and failure handling. Every test drives the
//! loop with a `decide` of its own.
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

/// Effects that log when each try of each action starts and ends, wait
/// `delay`, and answer `Done`. A key listed in `fail_once` fails its first
/// try; with `panic_once` the very first try panics.
#[derive(Default)]
struct Recorder {
    delay: Duration,
    fail_once: Vec<&'static str>,
    panic_once: bool,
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
}

impl Effects for Recorder {
    fn run<'a>(
        &'a self,
        _state: &'a AppState,
        _run: &'a Run,
        key: &'a str,
        _action: &'a Action,
    ) -> BoxFuture<'a, ActionOutcome> {
        async move {
            let (n, tries_of_key) = {
                let mut calls = self.calls.lock().unwrap();
                calls.push((key.to_owned(), now_ms()));
                let tries = calls.iter().filter(|(k, _)| k == key).count();
                (calls.len(), tries)
            };
            self.events.lock().unwrap().push(format!("start {key}"));
            if self.panic_once && n == 1 {
                panic!("the first try panics");
            }
            let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(live, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            self.events.lock().unwrap().push(format!("end {key}"));
            if self.fail_once.contains(&key) && tries_of_key == 1 {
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
        note: None,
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
            Input::Tick => plan(state, vec![planned("send/t-1/1", send("t-1"), now + 400)]),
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
    assert_eq!(first["run"]["state"]["hold"]["kind"], "paused", "{first}");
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
async fn a_panicking_try_is_tried_again_after_the_backoff() {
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
    let run = new_run(&state, "retry").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();

    wait_until("the second try to finish", Duration::from_secs(8), || {
        !HEARD.lock().unwrap().is_empty()
    })
    .await;
    let calls = effects.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].1 - calls[0].1 >= 2_000);
    assert!(matches!(
        HEARD.lock().unwrap()[..],
        [(_, ActionOutcome::Done { .. })]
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
async fn a_cancel_of_all_waits_for_a_start_in_backoff_and_holds_later_starts() {
    static HEARD: Heard = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        heard(&HEARD, input);
        match input {
            Input::Tick => plan(state, vec![planned("start/t-1", start("t-1"), now)]),
            Input::Cancel => {
                let task_ids = vec!["t-1".into(), "t-2".into()];
                let cancel = Action::CancelTasks { task_ids };
                plan(state, vec![planned("cancel", cancel, now)])
            }
            Input::Approve => plan(state, vec![planned("start/t-2", start("t-2"), now)]),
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
    let run = new_run(&state, "cancel-order").await;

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
    kernel::submit(&state, &run.id, Input::Approve, None)
        .await
        .unwrap();
    wait_until("all three outcomes", Duration::from_secs(10), || {
        HEARD.lock().unwrap().len() == 3
    })
    .await;

    assert!(effects.last("end start/t-1") < effects.first("start cancel"));
    assert!(effects.last("end cancel") < effects.first("start start/t-2"));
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
    run.state.mao_phase = "cancelled".into();
    store::commit(&state.db, run.id.clone(), run.state.clone(), "test")
        .await
        .unwrap();
    assert!(!kernel::holds_wakes(&state, "lead-asid").await);
}
