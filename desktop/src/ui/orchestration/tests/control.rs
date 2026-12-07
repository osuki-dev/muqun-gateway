//! Shepherd buttons: what each press sends, and to which computer.

use super::super::actions::{self, Act, Place};
use super::*;
use crate::hub::{CallMethod, OrchestrationRequest};

fn state() -> (UiState, crate::model::commands::CommandReceiver) {
    let (tx, rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.demo = false;
    s.hub_label = "This computer".into();
    (s, rx)
}

/// A run held on computer `peer-b`, as a step-2 gateway shows it.
fn run_with(code: &str, actions: &[&str], params: MaoAttentionParams) -> MaoRun {
    let mut run = MaoRun {
        id: "o_r".into(),
        computer: "peer-b".into(),
        coder_asid: "coder-1".into(),
        rev: 3,
        attention: Some(MaoAttention {
            state: "needs_you".into(),
            line: "English line".into(),
            actions: actions.iter().map(|a| a.to_string()).collect(),
            code: code.into(),
            params,
        }),
        ..Default::default()
    };
    run.v2.hold.kind = "none".into();
    run
}

/// Each command sent since the last call: the computer it went to, and
/// what it asks.
fn sent(rx: &mut crate::model::commands::CommandReceiver) -> Vec<(String, String)> {
    let mut out = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        let Command::Orchestration {
            computer, request, ..
        } = cmd
        else {
            continue;
        };
        let what = match request {
            OrchestrationRequest::Approve(run) => format!("approve {run}"),
            OrchestrationRequest::Cancel(run) => format!("cancel {run}"),
            OrchestrationRequest::Rework { run, feedback, .. } => {
                format!("rework {run} {}", feedback.unwrap_or_default())
            }
            OrchestrationRequest::Call { method, path, body } => {
                assert_eq!(method, CallMethod::Post);
                match body {
                    Some(body) => format!("POST {path} {body}"),
                    None => format!("POST {path}"),
                }
            }
            OrchestrationRequest::SettingsRead | OrchestrationRequest::SettingsWrite(_) => continue,
            other => format!("{other:?}"),
        };
        out.push((computer, what));
    }
    out
}

#[test]
fn each_offered_action_becomes_one_button_and_nothing_else() {
    let (mut s, mut rx) = state();
    let item_failed = run_with(
        "item_failed",
        &["cancel", "skip_item", "requirement", "retry_item", "dance"],
        MaoAttentionParams {
            item: Some("t_7".into()),
            title: Some("Write the tests".into()),
            ..Default::default()
        },
    );
    let paused = MaoRun {
        id: "o_p".into(),
        ..run_with(
            "paused",
            &["requirement", "cancel", "resume"],
            MaoAttentionParams::default(),
        )
    };
    s.orchestration.runs = vec![item_failed.clone(), paused.clone()];
    let k = Kit::neutral(false);

    for place in [Place::Banner, Place::BannerCompact, Place::Detail] {
        assert_eq!(
            actions::offered(&s, &item_failed, place),
            [Act::RetryItem, Act::SkipItem, Act::Cancel],
            "{place:?}"
        );
        assert_eq!(
            actions::offered(&s, &paused, place),
            [Act::Resume, Act::Cancel],
            "{place:?}"
        );
        assert_eq!(actions::buttons(&s, &k, &item_failed, place).len(), 3);
    }

    for act in actions::offered(&s, &item_failed, Place::Detail) {
        actions::press(&mut s, "o_r", act);
    }
    // The resume carries the note typed for its run.
    s.orchestration.rework_note = TextEdit::new("Use the smaller fixture");
    s.orchestration.rework_note_run = Some("o_p".into());
    for act in actions::offered(&s, &paused, Place::Detail) {
        actions::press(&mut s, "o_p", act);
    }
    let what: Vec<String> = sent(&mut rx).into_iter().map(|(_, what)| what).collect();
    assert_eq!(
        what,
        [
            "POST o_r/items/t_7/retry",
            "POST o_r/items/t_7/skip",
            "cancel o_r",
            r#"POST o_p/resume {"note":"Use the smaller fixture"}"#,
            "cancel o_p",
        ]
    );
    assert!(s.orchestration.rework_note.text.is_empty());
}

#[test]
fn a_button_goes_to_the_runs_own_computer() {
    let (mut s, mut rx) = state();
    s.cfg.current_computer = "peer-a".into();
    s.orchestration.runs = vec![run_with(
        "changes_requested",
        &["rework", "approve", "cancel", "requirement"],
        MaoAttentionParams::default(),
    )];
    for act in [Act::Rework, Act::Approve, Act::Freeze, Act::Pause] {
        actions::press(&mut s, "o_r", act);
    }
    let sent = sent(&mut rx);
    assert_eq!(sent.len(), 4, "{sent:?}");
    assert!(
        sent.iter().all(|(computer, _)| computer == "peer-b"),
        "{sent:?}"
    );
    assert_eq!(sent[2].1, r#"POST o_r/pause {"mode":"freeze"}"#);
    assert_eq!(sent[3].1, r#"POST o_r/pause {"mode":"after_turn"}"#);
}

#[test]
fn approve_and_cancel_wait_for_the_gateway() {
    let (mut s, mut rx) = state();
    let view = |rev: u64, phase: &str| {
        serde_json::json!({
            "run": gateway_run_json("o_w", rev, phase),
            "rev": rev,
            "attention": {"state": "needs_you", "line": "Review requested changes",
                          "actions": ["rework", "approve", "cancel", "requirement"],
                          "code": "changes_requested", "params": {"round": 1, "max_rounds": 2}},
            "subtasks": []
        })
    };
    on_gateway_orchestration(&mut s, "local", 0, Ok(view(3, "changes_requested")));
    let held = |s: &UiState| {
        let run = s.orchestration.runs.iter().find(|r| r.id == "o_w").unwrap();
        (
            run.rev,
            run.phase.clone(),
            run.steps.len(),
            run.attention.clone(),
        )
    };
    let before = held(&s);
    assert!(matches!(before.1, MaoPhase::ChangesRequested { .. }));

    actions::press(&mut s, "o_w", Act::Approve);
    actions::press(&mut s, "o_w", Act::Cancel);
    let what: Vec<String> = sent(&mut rx).into_iter().map(|(_, what)| what).collect();
    assert_eq!(what, ["approve o_w", "cancel o_w"]);
    assert_eq!(
        held(&s),
        before,
        "nothing changes before the gateway says so"
    );

    let mut approved = view(4, "approved");
    approved["attention"] = serde_json::json!({
        "state": "done", "line": "Approved", "actions": [], "code": "approved", "params": {}
    });
    on_gateway_orchestration(&mut s, "local", 0, Ok(approved));
    let after = held(&s);
    assert_eq!(after.0, 4);
    assert!(
        matches!(after.1, MaoPhase::Approved { .. }),
        "{:?}",
        after.1
    );
}

#[test]
fn a_refused_action_takes_the_run_from_the_answer() {
    let (mut s, _rx) = state();
    on_gateway_orchestration(
        &mut s,
        "local",
        0,
        Ok(serde_json::json!({ "run": gateway_run_json("o_c", 3, "coding"), "rev": 3 })),
    );
    // The run stopped before the press reached the gateway.
    let conflict = serde_json::json!({ "conflict": {
        "code": "action_unavailable",
        "run": {
            "run": gateway_run_json("o_c", 5, "cancelled"),
            "rev": 5,
            "attention": {"state": "cancelled", "line": "Stopped", "actions": [],
                          "code": "cancelled", "params": {}}
        }
    }});
    actions::on_control_answer(&mut s, "local", Ok(conflict));
    let run = s.orchestration.runs.iter().find(|r| r.id == "o_c").unwrap();
    assert_eq!((run.rev, run.phase.clone()), (5, MaoPhase::Cancelled));
    assert!(actions::offered(&s, run, Place::Detail).is_empty());
}

#[test]
fn an_older_gateway_keeps_todays_buttons() {
    let (mut s, mut rx) = state();
    // A step-1 gateway: no `hold`, and only `approve`, `rework`, `cancel`.
    let old = |phase: MaoPhase, actions: &[&str]| {
        let mut run = run_with("working", actions, MaoAttentionParams::default());
        run.v2 = MaoV2::default();
        run.phase = phase;
        run
    };
    let failed = old(
        MaoPhase::Failed {
            error: "boom".into(),
        },
        &["rework"],
    );
    let working = old(MaoPhase::Coding { round: 1 }, &["cancel"]);
    let review = old(
        MaoPhase::ChangesRequested {
            round: 1,
            feedback: "Fix it".into(),
        },
        &["rework", "approve", "cancel"],
    );
    s.orchestration.runs = vec![failed.clone()];

    assert_eq!(
        actions::offered(&s, &failed, Place::Detail),
        [Act::Rework, Act::Approve]
    );
    assert_eq!(actions::offered(&s, &working, Place::Detail), [Act::Cancel]);
    assert_eq!(actions::offered(&s, &working, Place::Banner), [Act::Cancel]);
    assert_eq!(
        actions::offered(&s, &review, Place::Banner),
        [Act::Approve, Act::Rework]
    );
    assert_eq!(
        actions::offered(&s, &review, Place::BannerCompact),
        [Act::Review]
    );
    // The same failed run from a step-2 gateway offers what it lists.
    let mut v2 = failed.clone();
    v2.v2.hold.kind = "none".into();
    assert_eq!(actions::offered(&s, &v2, Place::Detail), [Act::Rework]);

    for act in actions::offered(&s, &failed, Place::Detail) {
        actions::press(&mut s, "o_r", act);
    }
    let what: Vec<String> = sent(&mut rx).into_iter().map(|(_, what)| what).collect();
    assert_eq!(what, ["rework o_r ", "approve o_r"]);
}
