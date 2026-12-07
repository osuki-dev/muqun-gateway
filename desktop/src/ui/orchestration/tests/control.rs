//! Shepherd buttons: what each press sends, to which computer, and what its
//! answer does.

use super::super::actions::{self, Act, Place};
use super::*;
use crate::hub::{CallMethod, OrchestrationError, OrchestrationRequest};

fn state() -> (UiState, crate::model::commands::CommandReceiver) {
    let (tx, rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "This computer".into();
    (s, rx)
}

/// A run held on computer `peer-b`, with the attention a gateway sent.
fn run_with(id: &str, code: &str, actions: &[&str], params: MaoAttentionParams) -> MaoRun {
    MaoRun {
        id: id.into(),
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
    }
}

/// One command sent: its ticket, the computer it went to, what it asks
/// (without its `client_ref`), and its `client_ref`.
struct Sent {
    ticket: u64,
    computer: String,
    what: String,
    client_ref: String,
}

fn sent(rx: &mut crate::model::commands::CommandReceiver) -> Vec<Sent> {
    let mut out = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        let Command::Orchestration {
            computer,
            ticket,
            request:
                OrchestrationRequest::Call {
                    method,
                    path,
                    body: Some(mut body),
                },
        } = cmd
        else {
            continue;
        };
        assert_eq!(method, CallMethod::Post);
        let client_ref = body
            .as_object_mut()
            .and_then(|map| map.remove("client_ref"))
            .and_then(|v| v.as_str().map(str::to_string))
            .expect("every command carries a client_ref");
        out.push(Sent {
            ticket,
            computer,
            what: format!("POST {path} {body}"),
            client_ref,
        });
    }
    out
}

/// The gateway's view of run `id` at `rev`, in phase `phase`, offering
/// `actions`.
fn view(id: &str, rev: u64, phase: &str, code: &str, actions: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "run": gateway_run_json(id, rev, phase),
        "rev": rev,
        "attention": {"state": "needs_you", "line": "line", "actions": actions,
                      "code": code, "params": {"round": 1, "max_rounds": 2}},
        "subtasks": []
    })
}

fn held(s: &UiState, id: &str) -> (u64, MaoPhase) {
    let run = s.orchestration.runs.iter().find(|r| r.id == id).unwrap();
    (run.rev, run.phase.clone())
}

#[test]
fn each_offered_action_becomes_one_button_and_nothing_else() {
    let (mut s, mut rx) = state();
    let failed_item = |item: &str| {
        run_with(
            "o_r",
            "item_failed",
            &["cancel", "skip_item", "requirement", "retry_item", "dance"],
            MaoAttentionParams {
                item: Some(item.into()),
                title: Some("Write the tests".into()),
                ..Default::default()
            },
        )
    };
    let item_failed = failed_item("t_7");
    let paused = run_with(
        "o_p",
        "paused",
        &["requirement", "cancel", "resume"],
        MaoAttentionParams::default(),
    );
    s.orchestration.runs = vec![item_failed.clone(), paused.clone()];
    let k = Kit::neutral(false);

    let retry = Act::RetryItem("t_7".into());
    let skip = Act::SkipItem("t_7".into());
    for place in [Place::Banner, Place::BannerCompact, Place::Detail] {
        assert_eq!(
            actions::offered(&s, &item_failed, place),
            [retry.clone(), skip.clone(), Act::Cancel],
            "{place:?}"
        );
        assert_eq!(
            actions::offered(&s, &paused, place),
            [Act::Resume, Act::Cancel],
            "{place:?}"
        );
        assert_eq!(actions::buttons(&s, &k, &item_failed, place).len(), 3);
        // An item id that is not one plain path segment gets no item button.
        assert_eq!(
            actions::offered(&s, &failed_item("../t_7"), place),
            [Act::Cancel]
        );
    }

    // Each press waits for its answer before the run takes another.
    let mut what = Vec::new();
    let mut refs = Vec::new();
    let mut press = |s: &mut UiState, run: &str, act: Act| {
        actions::press(s, run, act);
        let mut out = sent(&mut rx);
        assert_eq!(out.len(), 1);
        let one = out.remove(0);
        on_gateway_orchestration(s, "peer-b", one.ticket, Ok(serde_json::json!({})));
        what.push(one.what);
        refs.push(one.client_ref);
    };
    for act in actions::offered(&s, &item_failed, Place::Detail) {
        press(&mut s, "o_r", act);
    }
    s.orchestration.rework_note = TextEdit::new("Use the smaller fixture");
    s.orchestration.rework_note_run = Some("o_p".into());
    for act in actions::offered(&s, &paused, Place::Detail) {
        press(&mut s, "o_p", act);
    }
    assert_eq!(
        what,
        [
            "POST o_r/items/t_7/retry {}",
            "POST o_r/items/t_7/skip {}",
            "POST o_r/cancel {}",
            r#"POST o_p/resume {"note":"Use the smaller fixture"}"#,
            "POST o_p/cancel {}",
        ]
    );
    let unique: HashSet<&String> = refs.iter().collect();
    assert_eq!(unique.len(), refs.len(), "one client_ref per press");
    assert!(
        s.orchestration.rework_note.text.is_empty(),
        "the note goes once its resume succeeded"
    );
}

#[test]
fn a_button_goes_to_the_runs_own_computer_once_until_answered() {
    let (mut s, mut rx) = state();
    s.cfg.current_computer = "peer-a".into();
    s.orchestration.runs = vec![run_with(
        "o_r",
        "working",
        &["pause", "freeze", "cancel", "requirement"],
        MaoAttentionParams::default(),
    )];
    actions::press(&mut s, "o_r", Act::Freeze);
    // A double click: the second press finds the first in flight.
    actions::press(&mut s, "o_r", Act::Freeze);
    actions::press(&mut s, "o_r", Act::Cancel);
    let first = sent(&mut rx);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].computer, "peer-b");
    assert_eq!(first[0].what, r#"POST o_r/pause {"mode":"freeze"}"#);
    assert!(actions::pending(&s, "o_r"));

    on_gateway_orchestration(
        &mut s,
        "peer-b",
        first[0].ticket,
        Err(OrchestrationError {
            message: "unreachable".into(),
            uncertain: true,
            unsupported: false,
        }),
    );
    assert!(!actions::pending(&s, "o_r"));
    actions::press(&mut s, "o_r", Act::Pause);
    let second = sent(&mut rx);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].computer, "peer-b");
    assert_eq!(second[0].what, r#"POST o_r/pause {"mode":"after_turn"}"#);
}

#[test]
fn a_press_changes_nothing_until_the_gateway_answers() {
    let (mut s, mut rx) = state();
    let actions = ["rework", "approve", "cancel", "requirement"];
    on_gateway_orchestration(
        &mut s,
        "local",
        0,
        Ok(view(
            "o_w",
            3,
            "changes_requested",
            "changes_requested",
            &actions,
        )),
    );
    let steps = s.orchestration.runs[0].steps.len();
    let before = held(&s, "o_w");

    actions::press(&mut s, "o_w", Act::Approve);
    let out = sent(&mut rx);
    assert_eq!(out[0].what, "POST o_w/approve {}");
    assert_eq!(held(&s, "o_w"), before);
    assert_eq!(s.orchestration.runs[0].steps.len(), steps);

    let mut approved = view("o_w", 4, "approved", "approved", &[]);
    approved["attention"]["state"] = serde_json::json!("done");
    on_gateway_orchestration(&mut s, "local", out[0].ticket, Ok(approved));
    let after = held(&s, "o_w");
    assert_eq!(after.0, 4);
    assert!(
        matches!(after.1, MaoPhase::Approved { .. }),
        "{:?}",
        after.1
    );
}

#[test]
fn a_refused_action_takes_the_run_from_the_answer() {
    let (mut s, mut rx) = state();
    on_gateway_orchestration(
        &mut s,
        "local",
        0,
        Ok(view("o_c", 3, "coding", "working", &["pause", "cancel"])),
    );
    actions::press(&mut s, "o_c", Act::Pause);
    let ticket = sent(&mut rx)[0].ticket;
    // The run stopped before the press reached the gateway.
    let mut stopped = view("o_c", 5, "cancelled", "cancelled", &[]);
    stopped["attention"]["state"] = serde_json::json!("cancelled");
    let conflict =
        serde_json::json!({ "conflict": {"code": "action_unavailable", "run": stopped} });
    on_gateway_orchestration(&mut s, "local", ticket, Ok(conflict));

    assert_eq!(held(&s, "o_c"), (5, MaoPhase::Cancelled));
    let run = s.orchestration.runs[0].clone();
    assert!(actions::offered(&s, &run, Place::Detail).is_empty());
    assert!(!actions::pending(&s, "o_c"));
}

#[test]
fn a_failed_command_keeps_the_note_for_another_try() {
    let (mut s, mut rx) = state();
    s.orchestration.runs = vec![run_with(
        "o_n",
        "changes_requested",
        &["rework", "approve", "cancel"],
        MaoAttentionParams::default(),
    )];
    s.orchestration.rework_note = TextEdit::new("Only the high-priority ones");
    s.orchestration.rework_note_run = Some("o_n".into());
    actions::press(&mut s, "o_n", Act::Rework);
    let first = sent(&mut rx);
    assert!(first[0].what.contains("Only the high-priority ones"));
    on_gateway_orchestration(
        &mut s,
        "peer-b",
        first[0].ticket,
        Err(OrchestrationError {
            message: "Computer is not connected".into(),
            uncertain: false,
            unsupported: false,
        }),
    );
    assert_eq!(
        s.orchestration.rework_note.text,
        "Only the high-priority ones"
    );
    actions::press(&mut s, "o_n", Act::Rework);
    let second = sent(&mut rx);
    assert_eq!(second[0].what, first[0].what);
}

#[test]
fn a_run_with_attention_gets_exactly_its_actions() {
    let (s, _rx) = state();
    // A step-1 gateway offers only `rework` on a failed run.
    let mut failed = run_with("o_f", "failed", &["rework"], MaoAttentionParams::default());
    failed.phase = MaoPhase::Failed {
        error: "provider answered 429: quota exceeded".into(),
    };
    for place in [Place::Banner, Place::BannerCompact, Place::Detail] {
        assert_eq!(
            actions::offered(&s, &failed, place),
            [Act::Rework],
            "{place:?}"
        );
    }
    // Only a run the gateway sent no attention for keeps its phase buttons.
    let bare = MaoRun {
        attention: None,
        ..failed
    };
    assert_eq!(
        actions::offered(&s, &bare, Place::Detail),
        [Act::Rework, Act::Approve]
    );
}

#[tokio::test]
async fn an_answer_after_a_computer_switch_still_frees_the_run() {
    use crate::model::inbox::{Inbox, Update};
    let (mut s, mut rx) = state();
    s.orchestration.runs = vec![run_with(
        "o_s",
        "working",
        &["pause", "cancel"],
        MaoAttentionParams::default(),
    )];
    actions::press(&mut s, "o_s", Act::Pause);
    let ticket = sent(&mut rx)[0].ticket;
    assert!(actions::pending(&s, "o_s"));

    let inbox = Inbox::new();
    let hub = crate::hub::RemoteHub::start(crate::hub::LocalGateway {
        url: "http://127.0.0.1:1".into(),
        token: "test-only".into(),
        device_id: None,
        transport_key: None,
    })
    .unwrap();
    // Switched away and back: the run's computer has a newer connection
    // before the answer to the press arrives on the old one.
    crate::hub::ConnectionContext::new("peer-b".into(), 5, hub.clone())
        .scope(async {
            inbox.push(Update::AgentSessions {
                agent: "codex".into(),
                sessions: vec![],
            })
        })
        .await;
    s.apply_updates(inbox.take());
    let answer = view("o_s", 4, "coding", "paused", &["resume", "cancel"]);
    crate::hub::ConnectionContext::new("peer-b".into(), 1, hub)
        .scope(async {
            inbox.push(Update::Orchestration {
                computer: "peer-b".into(),
                ticket,
                result: Ok(answer),
            })
        })
        .await;
    s.apply_updates(inbox.take());

    assert!(!actions::pending(&s, "o_s"));
    let run = &s.orchestration.runs[0];
    assert_eq!((run.rev, run.computer.as_str()), (4, "peer-b"));
    assert_eq!(
        run.attention.as_ref().map(|a| a.code.as_str()),
        Some("paused")
    );
}

#[test]
fn a_press_never_holds_a_run_for_good() {
    let (mut s, mut rx) = state();
    s.orchestration.runs = vec![run_with(
        "o_h",
        "working",
        &["pause", "cancel"],
        MaoAttentionParams::default(),
    )];
    let t0 = std::time::Instant::now();
    // The run's computer is forgotten while a press waits.
    actions::press_at(&mut s, "o_h", Act::Pause, t0);
    s.forgotten_computers.insert("peer-b".into());
    assert!(!actions::pending_at(&s, "o_h", t0));
    s.forgotten_computers.clear();

    // An answer that never comes holds the buttons no longer than the
    // request could take.
    assert!(actions::pending_at(&s, "o_h", t0));
    let later = t0 + actions::PRESS_HOLD;
    assert!(!actions::pending_at(&s, "o_h", later));
    actions::press_at(&mut s, "o_h", Act::Cancel, later);
    assert_eq!(sent(&mut rx).len(), 2);
}

#[test]
fn a_command_pressed_again_before_any_answer_keeps_its_client_ref() {
    let (mut s, mut rx) = state();
    s.orchestration.runs = vec![run_with(
        "o_i",
        "item_failed",
        &["retry_item", "skip_item", "cancel"],
        MaoAttentionParams {
            item: Some("t_1".into()),
            ..Default::default()
        },
    )];
    let retry = || Act::RetryItem("t_1".into());
    let t0 = std::time::Instant::now();
    actions::press_at(&mut s, "o_i", retry(), t0);
    let first = sent(&mut rx).remove(0);

    // The request is still on its way when the press stops holding the
    // run: pressing the same command again names the same command.
    let later = t0 + actions::PRESS_HOLD;
    actions::press_at(&mut s, "o_i", retry(), later);
    let second = sent(&mut rx).remove(0);
    assert_eq!(second.what, first.what);
    assert_eq!(second.client_ref, first.client_ref);

    // Once an answer came, the next press is a new command.
    on_gateway_orchestration(&mut s, "peer-b", second.ticket, Ok(serde_json::json!({})));
    actions::press_at(&mut s, "o_i", retry(), later);
    let third = sent(&mut rx).remove(0);
    assert_ne!(third.client_ref, first.client_ref);
}

#[test]
fn a_retry_with_another_agent_is_a_new_command() {
    let (mut s, mut rx) = state();
    s.orchestration.runs = vec![run_with(
        "o_r",
        "item_failed",
        &["retry_item", "cancel"],
        MaoAttentionParams {
            item: Some("t_1".into()),
            ..Default::default()
        },
    )];
    let codex = serde_json::json!({"agent": "codex", "model": "gpt-5.6-luna"});
    let claude = serde_json::json!({"agent": "claude", "model": "sonnet"});
    let t0 = std::time::Instant::now();
    actions::retry_item(&mut s, "o_r", "t_1", Some(codex), t0);
    let first = sent(&mut rx).remove(0);

    // The first request is still unanswered when the person picks another
    // agent: the gateway must see a new command, not the first one again.
    let later = t0 + actions::PRESS_HOLD;
    actions::retry_item(&mut s, "o_r", "t_1", Some(claude.clone()), later);
    let second = sent(&mut rx).remove(0);
    assert_ne!(second.client_ref, first.client_ref);

    // The same choice pressed again is still the same command.
    let latest = later + actions::PRESS_HOLD;
    actions::retry_item(&mut s, "o_r", "t_1", Some(claude), latest);
    let third = sent(&mut rx).remove(0);
    assert_eq!(third.what, second.what);
    assert_eq!(third.client_ref, second.client_ref);
}

#[test]
fn gateway_text_is_one_safe_line() {
    // A bidi override, a zero-width space, a bell, a newline, a tag
    // character and a Hangul filler, then far too much text.
    let hostile = format!(
        "cargo\u{202E}test\u{200B} --all\u{7}\nrm x\u{E0041}\u{3164}{}",
        "\u{E9}".repeat(400)
    );
    let line = super::super::gateway_text(&hostile);
    assert!(line.starts_with("cargotest --all rm x\u{E9}"), "{line}");
    assert!(
        !line
            .chars()
            .any(|c| c.is_control()
                || matches!(c, '\u{202E}' | '\u{200B}' | '\u{E0041}' | '\u{3164}'))
    );
    // Cut on a character boundary, and marked as cut.
    assert_eq!(line.chars().count(), 160);
    assert!(line.ends_with('\u{2026}'));
}
