//! The run kernel: ordered inputs, decisions committed with their actions,
//! actions that survive a restart, `client_ref`, refusals and the executor's
//! timing. Every test drives the loop with a `decide` of its own.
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
use crate::orchestration::{store, Run, RunState};
use crate::tasks::domain::now_ms;
use crate::AppState;

/// Effects that record every action and when it started, wait `delay`, and
/// answer `Done` (or `Failed` on the first call with `fail_first`).
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(Action, u64)>>,
    delay: Duration,
    fail_first: bool,
    live: AtomicUsize,
    peak: AtomicUsize,
}

impl Recorder {
    fn calls(&self) -> Vec<(Action, u64)> {
        self.calls.lock().unwrap().clone()
    }
}

impl Effects for Recorder {
    fn run<'a>(
        &'a self,
        _state: &'a AppState,
        _run: &'a Run,
        action: &'a Action,
    ) -> BoxFuture<'a, ActionOutcome> {
        async move {
            let n = {
                let mut calls = self.calls.lock().unwrap();
                calls.push((action.clone(), now_ms()));
                calls.len()
            };
            let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(live, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            if self.fail_first && n == 1 {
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

fn send_at(state: &RunState, not_before_ms: u64) -> Decision {
    Decision {
        state: state.clone(),
        actions: vec![Planned {
            key: String::new(),
            action: Action::Send {
                task_id: "t-1".into(),
                text: "continue".into(),
                mode: SendMode::Turn,
            },
            not_before_ms,
        }],
        cause: "planned",
        refused: None,
    }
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
        send_at(&next, now)
    }
    let state = state();
    Kernel::with(decide, Arc::new(Recorder::default())).start(&state);
    let run = new_run(&state, "atomic").await;
    // The key the decision's first action will get is already taken.
    let action = send_at(&run.state, 0).actions.remove(0).action;
    let (run_id, key) = (
        run.id.clone(),
        kernel_store::action_key(run.rev + 1, 0, &action),
    );
    state
        .db
        .call(move |db| {
            db.execute(
                "INSERT INTO run_actions(run_id,key,kind,body,not_before_ms,created_ms,done_ms)
                 VALUES(?1,?2,'send','{}',0,0,0)",
                rusqlite::params![run_id, key],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let refused = kernel::submit(&state, &run.id, Input::Tick, None).await;
    assert!(matches!(refused, Err(KernelError::Store(_))));
    let after = stored(&state, &run).await;
    assert_eq!(after.state, run.state);
    assert_eq!(after.rev, run.rev);
    assert_eq!(run_event_count(&state, &run.id).await, 0);
}

#[tokio::test]
async fn an_action_left_pending_by_a_restart_runs_once() {
    static DONE: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Tick => send_at(state, now + 400),
            Input::ActionDone { key, .. } => {
                DONE.lock().unwrap().push(key.clone());
                unchanged(state)
            }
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
        || !DONE.lock().unwrap().is_empty(),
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
    assert_eq!(DONE.lock().unwrap().len(), 1);
    third.orchestration_kernel.stop();
}

#[tokio::test]
async fn an_outcome_recorded_before_a_restart_is_reported_once() {
    static DONE: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, _now: u64) -> Decision {
        match input {
            // Planned far ahead, so no kernel runs it in this test.
            Input::Tick => send_at(state, u64::MAX / 4),
            Input::ActionDone { key, .. } => {
                DONE.lock().unwrap().push(key.clone());
                unchanged(state)
            }
            _ => unchanged(state),
        }
    }
    let path = crate::test_state_dir().join(format!("kernel-{}.sqlite3", uuid::Uuid::new_v4()));
    let first = state_on(&path);
    Kernel::with(decide, Arc::new(Recorder::default())).start(&first);
    let run = new_run(&first, "reported").await;
    let committed = kernel::submit(&first, &run.id, Input::Tick, None)
        .await
        .unwrap();
    first.orchestration_kernel.stop();
    // The gateway stopped right after recording the outcome.
    let key = kernel_store::action_key(
        committed.run.rev,
        0,
        &send_at(&run.state, 0).actions[0].action,
    );
    let outcome = ActionOutcome::Done {
        detail: Value::Null,
    };
    assert!(kernel_store::finish(&first.db, &run.id, &key, &outcome)
        .await
        .unwrap());
    drop(first);

    for _ in 0..2 {
        let next = state_on(&path);
        let effects = Arc::new(Recorder::default());
        Kernel::with(decide, effects.clone()).start(&next);
        wait_until(
            "the outcome to reach decide",
            Duration::from_secs(10),
            || !DONE.lock().unwrap().is_empty(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        next.orchestration_kernel.stop();
        assert!(effects.calls().is_empty());
    }
    assert_eq!(*DONE.lock().unwrap(), vec![key]);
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
    static DONE: Mutex<Vec<ActionOutcome>> = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Cancel => Decision {
                actions: vec![Planned {
                    key: String::new(),
                    action: Action::CancelTasks {
                        task_ids: (0..20).map(|n| format!("task-{n}")).collect(),
                    },
                    not_before_ms: now,
                }],
                cause: "cancelled",
                ..unchanged(state)
            },
            Input::ActionDone { outcome, .. } => {
                DONE.lock().unwrap().push(outcome.clone());
                unchanged(state)
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        delay: Duration::from_secs(3),
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "cancel").await;

    let start = Instant::now();
    kernel::submit(&state, &run.id, Input::Cancel, None)
        .await
        .unwrap();
    wait_until("the cancels to finish", Duration::from_secs(20), || {
        !DONE.lock().unwrap().is_empty()
    })
    .await;
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert!(effects.peak.load(Ordering::SeqCst) <= 8);
    assert_eq!(effects.calls().len(), 20);
    assert!(matches!(
        DONE.lock().unwrap()[..],
        [ActionOutcome::Done { .. }]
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
                send_at(state, due)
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
async fn a_failed_action_is_tried_again_after_the_backoff() {
    static DONE: Mutex<Vec<ActionOutcome>> = Mutex::new(Vec::new());
    fn decide(state: &RunState, input: &Input, now: u64) -> Decision {
        match input {
            Input::Tick => send_at(state, now),
            Input::ActionDone { outcome, .. } => {
                DONE.lock().unwrap().push(outcome.clone());
                unchanged(state)
            }
            _ => unchanged(state),
        }
    }
    let state = state();
    let effects = Arc::new(Recorder {
        fail_first: true,
        ..Recorder::default()
    });
    Kernel::with(decide, effects.clone()).start(&state);
    let run = new_run(&state, "retry").await;
    kernel::submit(&state, &run.id, Input::Tick, None)
        .await
        .unwrap();

    wait_until("the second try to finish", Duration::from_secs(8), || {
        !DONE.lock().unwrap().is_empty()
    })
    .await;
    let calls = effects.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].1 - calls[0].1 >= 2_000);
    assert!(matches!(
        DONE.lock().unwrap()[..],
        [ActionOutcome::Done { .. }]
    ));
}

#[tokio::test]
async fn only_the_lead_of_a_paused_run_holds_its_wakes() {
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
}
