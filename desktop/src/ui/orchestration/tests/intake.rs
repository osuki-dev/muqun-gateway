//! The composer of a Shepherd session leaves routing, the Lead and the
//! per-session switch to the gateway.

use super::*;
use crate::hub::{CallMethod, OrchestrationRequest};
use crate::model::compose::{ComposeCommand, Deliver, Target};

const INTAKE: &str = "agent_orchestration_intake_v1";
const SWITCH: &str = "agent_orchestration_session_switch_v1";

fn session(asid: &str, status: &str) -> AgentSessionInfo {
    serde_json::from_value(serde_json::json!({
        "asid": asid,
        "agent_id": "claude",
        "title": asid,
        "directory": "/tmp/repo",
        "status": status,
        "updated_ms": 1
    }))
    .unwrap()
}

/// A Desktop showing this computer, with the Shepherd on for session `s1`.
fn shepherd_session(status: &str) -> (UiState, crate::model::commands::CommandReceiver) {
    let (tx, rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.cfg.plugins_disabled.remove("mao");
    s.hub_label = "This computer".into();
    s.sessions = vec![session("s1", status)];
    s.selected = Some("s1".into());
    s.mode = crate::ui::Mode::Session;
    s.cfg.ui.mao.session_overrides.insert("s1".into(), true);
    (s, rx)
}

/// Run `o_1` of session `s1` on `computer`: unfinished, its gateway offers
/// `requirement`; finished, it offers nothing.
fn run_on(computer: &str, rev: u64, finished: bool) -> serde_json::Value {
    let mut run = gateway_run_json("o_1", rev, if finished { "approved" } else { "coding" });
    run["owner"] = serde_json::json!(computer);
    run["state"]["coder_asid"] = serde_json::json!("s1");
    let actions: &[&str] = if finished {
        &[]
    } else {
        &["requirement", "pause", "freeze", "cancel"]
    };
    run["attention"] = serde_json::json!({
        "state": if finished { "done" } else { "working" }, "line": "", "code": "working",
        "actions": actions, "params": {}
    });
    run
}

fn unfinished_run(rev: u64) -> serde_json::Value {
    run_on("local", rev, false)
}

fn legacy_requirement(s: &mut UiState, text: &str) {
    let token = s.next_token;
    s.next_token += 1;
    s.pending_submit = Some((token, crate::ui::Slot::Session));
    s.echo_sent("s1", token, text.into(), &[], None);
    assert!(super::super::gateway::submit(
        s,
        "s1",
        ShepherdMessage::new(token, text.into(), vec![], vec![], None),
        true,
        true
    ));
}

fn type_and_send(s: &mut UiState, text: &str) {
    s.draft = crate::ui::composer::fresh(text);
    crate::ui::composer::submit_session(s);
}

fn sent(rx: &mut crate::model::commands::CommandReceiver) -> Vec<Command> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn orchestration_requests(commands: &[Command]) -> Vec<(u64, OrchestrationRequest)> {
    commands
        .iter()
        .filter_map(|c| match c {
            Command::Orchestration {
                ticket, request, ..
            } => Some((*ticket, request.clone())),
            _ => None,
        })
        .collect()
}

fn submits(commands: &[Command]) -> Vec<&Command> {
    commands
        .iter()
        .filter(|c| matches!(c, Command::Compose(ComposeCommand::Submit { .. })))
        .collect()
}

fn starts(commands: &[Command]) -> Vec<(u64, serde_json::Value)> {
    orchestration_requests(commands)
        .into_iter()
        .filter_map(|(ticket, r)| match r {
            OrchestrationRequest::Start(body) => Some((ticket, body)),
            _ => None,
        })
        .collect()
}

fn start_body(commands: &[Command]) -> (u64, serde_json::Value) {
    let starts = starts(commands);
    let [start] = starts.as_slice() else {
        panic!("expected exactly one start, got {starts:?}");
    };
    start.clone()
}

/// The requirement calls sent, as `(ticket, path, body)`.
fn requirement_calls(commands: &[Command]) -> Vec<(u64, String, serde_json::Value)> {
    orchestration_requests(commands)
        .into_iter()
        .filter_map(|(ticket, r)| match r {
            OrchestrationRequest::Call {
                method: CallMethod::Post,
                path,
                body: Some(body),
            } if path.ends_with("/requirement") => Some((ticket, path, body)),
            _ => None,
        })
        .collect()
}

/// The `sessions/{asid}` calls sent, as `(ticket, method, asid, body)`.
fn switch_calls(commands: &[Command]) -> Vec<(u64, CallMethod, String, Option<serde_json::Value>)> {
    orchestration_requests(commands)
        .into_iter()
        .filter_map(|(ticket, r)| match r {
            OrchestrationRequest::Call { method, path, body } => path
                .strip_prefix("sessions/")
                .map(|asid| (ticket, method, asid.to_string(), body)),
            _ => None,
        })
        .collect()
}

const REVIEW_KEYS: [&str; 4] = [
    "reviewer",
    "max_review_rounds",
    "auto_review",
    "auto_failover",
];

#[test]
fn lead_followups_use_the_native_prompt_path_with_or_without_a_capability_report() {
    for status in ["idle", "busy"] {
        for connected in [false, true] {
            let (mut s, mut rx) = shepherd_session(status);
            if connected {
                report(&mut s, "local", &[INTAKE]);
            }
            assert!(merge_gateway_run(&mut s, "local", &unfinished_run(3), None).is_some());
            sent(&mut rx);
            type_and_send(&mut s, "also handle the empty case");
            let commands = sent(&mut rx);
            assert!(orchestration_requests(&commands).is_empty());
            let submits = submits(&commands);
            let [Command::Compose(ComposeCommand::Submit {
                target: Target::Session(asid),
                deliver: Deliver::Prompt(text),
                delivery,
                ..
            })] = submits.as_slice()
            else {
                panic!("expected one prompt: {commands:?}");
            };
            assert_eq!(asid.0, "s1");
            assert_eq!(text, "also handle the empty case");
            assert!(delivery.is_none(), "preserve native steering");
        }
    }
}

#[test]
fn a_plain_answer_sends_the_text_as_an_ordinary_prompt() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);

    type_and_send(&mut s, "what does this module do?");
    let commands = sent(&mut rx);
    assert!(submits(&commands).is_empty(), "the gateway decides first");
    let (ticket, body) = start_body(&commands);
    let token = s.pending_submit.expect("a pending submit").0;

    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"routed": "plain"})),
    );

    let commands = sent(&mut rx);
    assert!(orchestration_requests(&commands).is_empty());
    let [Command::Compose(ComposeCommand::Submit {
        token: sent_token,
        target: Target::Session(asid),
        deliver: Deliver::Prompt(text),
        ..
    })] = submits(&commands).as_slice()
    else {
        panic!("expected exactly one ordinary prompt, got {commands:?}");
    };
    assert_eq!(*sent_token, token);
    assert_eq!(asid.0, "s1");
    assert_eq!(text, "what does this module do?");
    assert_eq!(body["goal"], "what does this module do?");
}

#[test]
fn the_start_body_leaves_mode_and_lead_to_the_gateway() {
    let (mut s, mut rx) = shepherd_session("idle");
    s.cfg.ui.mao.shepherd_pool = vec![shepherd_entry("codex", "gpt-6", Some("high"))];
    report(&mut s, "local", &[INTAKE]);
    sent(&mut rx);

    // The first message after the gateway connected already leaves them out.
    type_and_send(&mut s, "add a retry to the upload");
    let (_, body) = start_body(&sent(&mut rx));
    for key in REVIEW_KEYS
        .iter()
        .chain(&["coordinator", "model", "variant"])
    {
        assert!(body.get(key).is_none(), "{key} is the gateway's: {body}");
    }
    assert_eq!(body["asid"], "s1");
    assert_eq!(body["goal"], "add a retry to the upload");
}

#[test]
fn a_capability_report_after_a_downgrade_restores_the_old_start_body() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    type_and_send(&mut s, "add a retry to the upload");
    assert!(start_body(&sent(&mut rx)).1.get("coordinator").is_none());

    // The gateway reconnects without the intake: it gets the Lead and the
    // review named again, so its runs are still reviewed.
    report(&mut s, "local", &[]);
    sent(&mut rx);
    type_and_send(&mut s, "add a retry to the download");
    let (_, body) = start_body(&sent(&mut rx));
    assert_eq!(body["coordinator"], "claude");
    for key in REVIEW_KEYS {
        assert!(
            body.get(key).is_some(),
            "an older gateway needs {key}: {body}"
        );
    }
}

#[test]
fn a_finished_run_turns_a_requirement_into_one_start() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    assert!(merge_gateway_run(&mut s, "local", &unfinished_run(3), None).is_some());
    sent(&mut rx);
    legacy_requirement(&mut s, "also handle the empty case");
    let [(ticket, _, requirement)] = requirement_calls(&sent(&mut rx)).try_into().unwrap();

    // The run finished meanwhile: 409 with the run as stored.
    let finished = run_on("local", 5, true);
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"conflict": {
            "code": "action_unavailable",
            "run": {"run": finished, "rev": 5}
        }})),
    );

    let commands = sent(&mut rx);
    assert!(submits(&commands).is_empty());
    assert!(requirement_calls(&commands).is_empty());
    let (_, body) = start_body(&commands);
    assert_eq!(body["goal"], "also handle the empty case");
    assert_eq!(body["client_ref"], requirement["client_ref"]);
}

/// An answer that never arrived: the connection dropped with the request
/// out.
fn lost() -> Result<serde_json::Value, crate::hub::OrchestrationError> {
    Err(crate::hub::OrchestrationError {
        message: "connection reset".into(),
        uncertain: true,
        unsupported: false,
    })
}

fn echo_state(s: &UiState, asid: &str, token: u64) -> Option<crate::ui::echo::EchoState> {
    s.echoes_of(asid)
        .iter()
        .find(|e| e.token == token)
        .map(|e| e.state)
}

/// The token of the echo the composer just sent.
fn last_token(s: &UiState) -> u64 {
    s.pending_submit.expect("a pending submit").0
}

#[test]
fn a_retried_start_goes_again_as_that_start_after_its_run_arrived() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    sent(&mut rx);
    type_and_send(&mut s, "add a retry to the upload");
    let token = last_token(&s);
    let (ticket, first) = start_body(&sent(&mut rx));

    // The answer is lost, but the gateway took it: its run arrives through
    // the feed and offers a requirement.
    on_gateway_orchestration(&mut s, "local", ticket, lost());
    assert_eq!(
        echo_state(&s, "s1", token),
        Some(crate::ui::echo::EchoState::Failed)
    );
    assert!(merge_gateway_run(&mut s, "local", &unfinished_run(4), None).is_some());
    sent(&mut rx);

    // Retry repeats the start, with its ref, not a requirement of that run.
    s.retry_echo("s1", token);
    let commands = sent(&mut rx);
    assert!(requirement_calls(&commands).is_empty() && submits(&commands).is_empty());
    let (ticket, again) = start_body(&commands);
    assert_eq!(again, first);

    // The gateway answers with the run it already started: the message is
    // shown once, as sent.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"run": unfinished_run(4), "coder": {"asid": "s1"}})),
    );
    let echoes = s.echoes_of("s1");
    assert_eq!(echoes.len(), 1, "{echoes:?}");
    assert_eq!(echoes[0].state, crate::ui::echo::EchoState::Sent);
}

#[test]
fn a_retried_requirement_goes_again_as_that_requirement_after_its_run_finished() {
    let (mut s, mut rx) = shepherd_session("busy");
    report(&mut s, "local", &[INTAKE]);
    assert!(merge_gateway_run(&mut s, "local", &unfinished_run(3), None).is_some());
    sent(&mut rx);
    legacy_requirement(&mut s, "also handle the empty case");
    let token = last_token(&s);
    let [(ticket, path, first)] = requirement_calls(&sent(&mut rx)).try_into().unwrap();

    on_gateway_orchestration(&mut s, "local", ticket, lost());
    assert!(orchestration_requests(&sent(&mut rx)).is_empty());
    // The run finishes meanwhile (perhaps with the message taken).
    assert!(merge_gateway_run(&mut s, "local", &run_on("local", 6, true), None).is_some());
    sent(&mut rx);

    // Retry repeats the requirement as it was, not a start.
    s.retry_echo("s1", token);
    let commands = sent(&mut rx);
    assert!(starts(&commands).is_empty() && submits(&commands).is_empty());
    let [(_, again_path, again)] = requirement_calls(&commands).try_into().unwrap();
    assert_eq!((again_path, again), (path, first));
}

#[test]
fn an_unanswered_message_fails_at_the_limit_and_a_late_answer_still_counts() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    type_and_send(&mut s, "add a retry to the upload");
    let token = last_token(&s);
    let (ticket, _) = start_body(&sent(&mut rx));
    let sent_at = std::time::Instant::now();

    let wait = expire_unanswered(&mut s, sent_at + std::time::Duration::from_secs(29));
    assert!(wait.is_some_and(|w| w <= std::time::Duration::from_secs(1)));
    assert_eq!(
        echo_state(&s, "s1", token),
        Some(crate::ui::echo::EchoState::Sending)
    );

    expire_unanswered(&mut s, sent_at + std::time::Duration::from_secs(31));
    assert_eq!(
        echo_state(&s, "s1", token),
        Some(crate::ui::echo::EchoState::Failed)
    );
    // Nothing goes as an ordinary prompt meanwhile.
    let commands = sent(&mut rx);
    assert!(submits(&commands).is_empty() && orchestration_requests(&commands).is_empty());

    // The answer comes late: it is taken, and Retry has nothing left to do.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"run": unfinished_run(4), "coder": {"asid": "s1"}})),
    );
    assert_eq!(
        echo_state(&s, "s1", token),
        Some(crate::ui::echo::EchoState::Sent)
    );
    assert!(!retry_shepherd_message(&mut s, "s1", token, 999));
}

#[test]
fn a_message_waits_for_its_computers_report_and_fails_without_one() {
    let (mut s, mut rx) = shepherd_session("idle");
    sent(&mut rx);
    let quiet = |rx: &mut crate::model::commands::CommandReceiver| {
        let commands = sent(rx);
        submits(&commands).is_empty() && orchestration_requests(&commands).is_empty()
    };

    // Unknown capabilities: the message is not sent on a guess.
    type_and_send(&mut s, "add a retry to the upload");
    let first = last_token(&s);
    assert!(quiet(&mut rx));
    let typed_at = std::time::Instant::now();
    expire_unanswered(&mut s, typed_at + std::time::Duration::from_secs(31));
    assert_eq!(
        echo_state(&s, "s1", first),
        Some(crate::ui::echo::EchoState::Failed)
    );
    assert!(quiet(&mut rx));

    // A later message waits too, and goes once the gateway reports.
    type_and_send(&mut s, "add a retry to the download");
    assert!(quiet(&mut rx));
    report(&mut s, "local", &[INTAKE]);
    let commands = sent(&mut rx);
    assert!(submits(&commands).is_empty());
    let (_, body) = start_body(&commands);
    assert_eq!(body["goal"], "add a retry to the download");

    // Retry of the failed one goes through the gateway now.
    s.retry_echo("s1", first);
    let commands = sent(&mut rx);
    assert!(submits(&commands).is_empty());
    let (_, body) = start_body(&commands);
    assert_eq!(body["goal"], "add a retry to the upload");
}

#[test]
fn a_route_the_gateway_lacks_falls_back_once() {
    let (mut s, mut rx) = shepherd_session("busy");
    report(&mut s, "local", &[INTAKE, SWITCH]);
    assert!(merge_gateway_run(&mut s, "local", &unfinished_run(3), None).is_some());
    let unsupported = || {
        Err(crate::hub::OrchestrationError {
            message: "not supported".into(),
            uncertain: false,
            unsupported: true,
        })
    };

    // The switch read finds no route: the switch stays local, and later
    // changes are not sent.
    let reads = switch_calls(&sent(&mut rx));
    let [(read, CallMethod::Get, _, _)] = reads.as_slice() else {
        panic!("expected one switch read, got {reads:?}");
    };
    on_gateway_orchestration(&mut s, "local", *read, unsupported());
    s.orchestration.enabled_sessions.insert("s1".into());
    set_session_mao_override(&mut s, "s1", false);
    set_session_mao_override(&mut s, "s1", true);
    assert!(switch_calls(&sent(&mut rx)).is_empty());

    // The requirement finds no route: the message starts work, once.
    legacy_requirement(&mut s, "also handle the empty case");
    let [(ticket, _, _)] = requirement_calls(&sent(&mut rx)).try_into().unwrap();
    on_gateway_orchestration(&mut s, "local", ticket, unsupported());
    let commands = sent(&mut rx);
    assert!(submits(&commands).is_empty());
    assert_eq!(
        start_body(&commands).1["goal"],
        "also handle the empty case"
    );

    // The next message there starts work directly.
    legacy_requirement(&mut s, "and the null case");
    let commands = sent(&mut rx);
    assert!(requirement_calls(&commands).is_empty() && submits(&commands).is_empty());
    assert_eq!(start_body(&commands).1["goal"], "and the null case");
}

/// A Desktop on Home, Shepherd on, that just started `text`.
fn home_start(
    text: &str,
) -> (
    UiState,
    crate::model::commands::CommandReceiver,
    u64,
    serde_json::Value,
) {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.cfg.plugins_disabled.remove("mao");
    s.hub_label = "This computer".into();
    s.cfg.ui.mao.enabled = true;
    s.start_agent = "claude".into();
    s.start_cwd = rune::TextEdit::new("/tmp/repo");
    report(&mut s, "local", &[INTAKE]);
    s.start_draft = rune::TextEdit::new(text);
    crate::ui::home::submit_start(&mut s);
    assert!(s.start_draft.text.is_empty());
    let (ticket, body) = start_body(&sent(&mut rx));
    (s, rx, ticket, body)
}

#[test]
fn a_home_start_without_an_answer_puts_its_text_back_and_a_late_answer_opens_the_run() {
    let (mut s, mut rx, ticket, _) = home_start("Fix the flaky upload test");
    let pending = s.pending_start.clone().expect("a pending start").0;

    expire_unanswered(
        &mut s,
        std::time::Instant::now() + std::time::Duration::from_secs(31),
    );
    assert_eq!(s.start_draft.text, "Fix the flaky upload test");
    assert!(s.pending_start.is_none());
    assert!(s.sessions.iter().all(|i| i.asid.0 != pending));
    assert!(submits(&sent(&mut rx)).is_empty());

    // The gateway had taken it: its run opens, and the text leaves the
    // composer.
    let mut run = gateway_run_json("o_9", 1, "coding");
    run["state"]["coder_asid"] = serde_json::json!("s9");
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"run": run, "coder": {"asid": "s9", "agent": "claude"}})),
    );
    assert!(s.sessions.iter().any(|i| i.asid.0 == "s9"));
    assert!(s.start_draft.text.is_empty());
}

#[test]
fn a_failed_home_start_made_again_unchanged_is_the_same_request() {
    let (mut s, mut rx, ticket, first) = home_start("Fix the flaky upload test");
    on_gateway_orchestration(&mut s, "local", ticket, lost());
    assert_eq!(s.start_draft.text, "Fix the flaky upload test");
    sent(&mut rx);
    crate::ui::home::submit_start(&mut s);
    let (_, again) = start_body(&sent(&mut rx));
    assert_eq!(again, first);

    // Started from another folder, it is another message.
    let (mut s, mut rx, ticket, first) = home_start("Fix the flaky upload test");
    on_gateway_orchestration(&mut s, "local", ticket, lost());
    sent(&mut rx);
    s.start_cwd = rune::TextEdit::new("/tmp/other");
    crate::ui::home::submit_start(&mut s);
    let (_, other) = start_body(&sent(&mut rx));
    assert_eq!(other["cwd"], "/tmp/other");
    assert_ne!(other["client_ref"], first["client_ref"]);
}

/// The answer to a Home start that ran as session `s9`.
fn started_as_s9() -> Result<serde_json::Value, crate::hub::OrchestrationError> {
    let mut run = gateway_run_json("o_9", 1, "coding");
    run["state"]["coder_asid"] = serde_json::json!("s9");
    Ok(serde_json::json!({"run": run, "coder": {"asid": "s9", "agent": "claude"}}))
}

fn opens(commands: &[Command]) -> bool {
    commands
        .iter()
        .any(|c| matches!(c, Command::OpenSession(_) | Command::FocusSession(_)))
}

#[test]
fn a_home_start_answered_after_a_computer_switch_stays_with_its_computer() {
    let (mut s, mut rx, ticket, _) = home_start("Fix the flaky upload test");
    s.switch_computer("mini".into());
    sent(&mut rx);
    let shown = (s.mode, s.selected.clone(), s.sessions.len());

    on_gateway_orchestration(&mut s, "local", ticket, started_as_s9());

    // Nothing of this computer's moved, and nothing opened.
    assert_eq!((s.mode, s.selected.clone(), s.sessions.len()), shown);
    assert!(!opens(&sent(&mut rx)));
    // The session is in its own computer's list, in place of the
    // placeholder.
    let local = &s.computer_data["local"];
    assert!(local.sessions.iter().any(|i| i.asid.0 == "s9"));
    assert!(local.sessions.iter().all(|i| !i.asid.0.starts_with("new-")));
    assert!(local.pending_start.is_none());
    assert_eq!(s.computer_of_session("s9").as_deref(), Some("local"));
}

#[test]
fn a_late_answer_to_another_computers_home_start_clears_the_text_put_back_there() {
    let (mut s, mut rx, ticket, _) = home_start("Fix the flaky upload test");
    expire_unanswered(
        &mut s,
        std::time::Instant::now() + std::time::Duration::from_secs(31),
    );
    assert_eq!(s.start_draft.text, "Fix the flaky upload test");
    s.switch_computer("mini".into());
    s.start_draft = rune::TextEdit::new("Something for mini");
    sent(&mut rx);

    on_gateway_orchestration(&mut s, "local", ticket, started_as_s9());

    assert_eq!(s.start_draft.text, "Something for mini");
    assert!(!opens(&sent(&mut rx)));
    let local = &s.computer_data["local"];
    assert!(local
        .start_draft
        .as_ref()
        .is_none_or(|d| d.text.trim().is_empty()));
    assert!(local.sessions.iter().any(|i| i.asid.0 == "s9"));
}

#[test]
fn a_home_start_accepted_without_a_session_is_finished_for_its_computer_after_a_switch() {
    let (mut s, mut rx, ticket, _) = home_start("Fix the flaky upload test");
    let token = s.pending_start.clone().expect("a pending start").1;
    s.switch_computer("mini".into());
    sent(&mut rx);
    let shown = (s.status.clone(), s.orchestration.selected_run.clone());

    // Accepted, the session not bound yet: the run is read on its own
    // computer.
    let mut run = gateway_run_json("o_9", 1, "coding");
    run["state"]["coder_asid"] = serde_json::json!("");
    on_gateway_orchestration(&mut s, "local", ticket, Ok(serde_json::json!({"run": run})));
    let reads: Vec<(String, u64)> = sent(&mut rx)
        .into_iter()
        .filter_map(|c| match c {
            Command::Orchestration {
                computer,
                ticket,
                request: OrchestrationRequest::Read(id),
            } if id == "o_9" => Some((computer, ticket)),
            _ => None,
        })
        .collect();
    let [(computer, read)] = reads.as_slice() else {
        panic!("expected one read of the run, got {reads:?}");
    };
    assert_eq!(computer, "local");

    // The run arrives bound: nothing changes on this computer.
    let mut run = gateway_run_json("o_9", 2, "coding");
    run["state"]["coder_asid"] = serde_json::json!("s9");
    on_gateway_orchestration(&mut s, "local", *read, Ok(serde_json::json!({"run": run})));
    assert_eq!(
        (s.status.clone(), s.orchestration.selected_run.clone()),
        shown
    );
    assert!(s.sessions.iter().all(|i| i.asid.0 != "s9"));

    // Back on its computer, it is finished: run adopted, message sent.
    s.switch_computer("local".into());
    assert!(s.sessions.iter().any(|i| i.asid.0 == "s9"));
    assert!(s.sessions.iter().all(|i| !i.asid.0.starts_with("new-")));
    assert!(s
        .echoes_of("s9")
        .iter()
        .any(|e| e.token == token && e.state == crate::ui::echo::EchoState::Sent));
}

#[test]
fn a_start_in_a_session_answered_with_another_session_keeps_both_on_their_computer() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    type_and_send(&mut s, "add a retry to the upload");
    let (ticket, _) = start_body(&sent(&mut rx));
    s.switch_computer("mini".into());

    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"run": unfinished_run(4), "coder": {"asid": "s2"}})),
    );

    let local = &s.computer_data["local"];
    for asid in ["s1", "s2"] {
        assert!(
            local.sessions.iter().any(|i| i.asid.0 == asid),
            "{asid} is missing"
        );
    }
}

#[test]
fn a_refused_start_is_retried_once_on_the_other_route() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    type_and_send(&mut s, "also handle the empty case");
    let token = last_token(&s);
    let (ticket, start) = start_body(&sent(&mut rx));

    // Refused outright: a run is already working in this session.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"conflict": {"code": "run_active"}})),
    );
    assert!(orchestration_requests(&sent(&mut rx)).is_empty());
    assert!(merge_gateway_run(&mut s, "local", &unfinished_run(4), None).is_some());
    sent(&mut rx);

    // One press, one request: a requirement of that run, with the same ref
    // (the gateway takes a ref once per route).
    s.retry_echo("s1", token);
    let commands = sent(&mut rx);
    assert!(starts(&commands).is_empty() && submits(&commands).is_empty());
    let [(_, path, body)] = requirement_calls(&commands).try_into().unwrap();
    assert_eq!(path, "o_1/requirement");
    assert_eq!(body["client_ref"], start["client_ref"]);
}

#[test]
fn a_remote_lead_followup_leaves_delivery_to_its_session_hub() {
    let (mut s, mut rx) = shepherd_session("busy");
    // `s1` lives on "mini"; this computer is shown.
    s.sessions.clear();
    s.computer_data.entry("mini".into()).or_default().sessions = vec![session("s1", "busy")];
    assert_eq!(s.computer_of_session("s1").as_deref(), Some("mini"));
    report(&mut s, "mini", &[INTAKE]);
    assert!(merge_gateway_run(&mut s, "mini", &run_on("mini", 3, false), None).is_some());
    sent(&mut rx);

    let message =
        ShepherdMessage::new(7, "also handle the empty case".into(), vec![], vec![], None);
    assert!(!submit_shepherd_message(&mut s, "s1", message, true));

    let commands = sent(&mut rx);
    let calls: Vec<&str> = commands
        .iter()
        .filter_map(|c| match c {
            Command::Orchestration {
                computer,
                request: OrchestrationRequest::Call { path, .. },
                ..
            } if path.ends_with("/requirement") => Some(computer.as_str()),
            _ => None,
        })
        .collect();
    assert!(calls.is_empty());
    assert!(submits(&commands).is_empty());
}

#[test]
fn a_late_answer_after_a_resend_delivers_once() {
    let (mut s, mut rx) = shepherd_session("idle");
    let connection = report(&mut s, "local", &[INTAKE]);
    type_and_send(&mut s, "what does this module do?");
    let (lost, first) = start_body(&sent(&mut rx));

    // A run feed resync is no reconnect, and neither is the same report
    // heard again when that computer is shown again: nothing goes again.
    on_gateway_feed(&mut s, "local", true);
    report_on(&mut s, "local", connection, &[INTAKE]);
    assert!(starts(&sent(&mut rx)).is_empty());

    // The gateway reconnects: the unanswered start goes once more, as is.
    report(&mut s, "local", &[INTAKE]);
    let (ticket, again) = start_body(&sent(&mut rx));
    assert_eq!(again, first);
    let plain = || Ok(serde_json::json!({"routed": "plain"}));
    on_gateway_orchestration(&mut s, "local", ticket, plain());
    assert_eq!(submits(&sent(&mut rx)).len(), 1);

    // The first copy's answer arrives late: nothing is delivered again.
    on_gateway_orchestration(&mut s, "local", lost, plain());
    let after = sent(&mut rx);
    assert!(submits(&after).is_empty() && starts(&after).is_empty());
}

#[test]
fn local_session_switches_are_sent_once_to_a_gateway_that_has_none() {
    let (mut s, mut rx) = shepherd_session("idle");
    s.sessions.push(session("s2", "idle"));
    s.cfg.ui.mao.session_overrides.insert("s2".into(), false);
    // A switch kept for a session on another computer is not sent here.
    s.cfg
        .ui
        .mao
        .session_overrides
        .insert("elsewhere".into(), true);
    sent(&mut rx);

    let connect = |s: &mut UiState,
                   rx: &mut crate::model::commands::CommandReceiver,
                   stored: &dyn Fn(&str) -> serde_json::Value| {
        report(s, "local", &[INTAKE, SWITCH]);
        let reads = switch_calls(&sent(rx));
        let mut asids: Vec<&str> = reads.iter().map(|(_, _, a, _)| a.as_str()).collect();
        asids.sort();
        assert_eq!(asids, ["s1", "s2"]);
        assert!(reads.iter().all(|(_, m, _, _)| *m == CallMethod::Get));
        for (ticket, _, asid, _) in &reads {
            on_gateway_orchestration(s, "local", *ticket, Ok(stored(asid)));
        }
        switch_calls(&sent(rx))
    };

    let writes = connect(
        &mut s,
        &mut rx,
        &|asid| serde_json::json!({"asid": asid, "enabled": null}),
    );
    let mut seeded: Vec<(String, Option<serde_json::Value>)> = writes
        .iter()
        .map(|(_, m, a, b)| {
            assert_eq!(*m, CallMethod::Put);
            (a.clone(), b.clone())
        })
        .collect();
    seeded.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        seeded,
        [
            ("s1".to_string(), Some(serde_json::json!({"enabled": true}))),
            (
                "s2".to_string(),
                Some(serde_json::json!({"enabled": false}))
            ),
        ]
    );
    for (ticket, _, asid, body) in &writes {
        let enabled = body.as_ref().unwrap()["enabled"].clone();
        on_gateway_orchestration(
            &mut s,
            "local",
            *ticket,
            Ok(serde_json::json!({"asid": asid, "enabled": enabled})),
        );
    }

    let again = connect(
        &mut s,
        &mut rx,
        &|asid| serde_json::json!({"asid": asid, "enabled": asid == "s1"}),
    );
    assert!(again.is_empty(), "nothing is written twice: {again:?}");
}

#[test]
fn an_offline_switch_edit_survives_a_restart_and_a_later_read() {
    let (mut s, mut rx) = shepherd_session("idle");
    s.orchestration.enabled_sessions.insert("s1".into());
    // Turned off while the gateway is out of reach.
    toggle_enabled(&mut s, Slot::Session);
    assert!(!is_session_mao_enabled(&s, "s1"));
    assert!(switch_calls(&sent(&mut rx)).is_empty());

    // The app restarts: only the configuration is kept.
    s.orchestration = View::default();
    report(&mut s, "local", &[SWITCH]);
    let reads = switch_calls(&sent(&mut rx));
    let [(ticket, CallMethod::Get, _, _)] = reads.as_slice() else {
        panic!("expected one read, got {reads:?}");
    };
    let ticket = *ticket;
    // The gateway still holds the old value: the change made here stands
    // and is sent.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"asid": "s1", "enabled": true})),
    );
    assert!(!is_session_mao_enabled(&s, "s1"));
    let writes = switch_calls(&sent(&mut rx));
    let [(ticket, CallMethod::Put, asid, Some(body))] = writes.as_slice() else {
        panic!("expected one write, got {writes:?}");
    };
    assert_eq!(
        (asid.as_str(), body),
        ("s1", &serde_json::json!({"enabled": false}))
    );
    let ticket = *ticket;

    // Once taken, a later read's value applies again.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"asid": "s1", "enabled": false})),
    );
    report(&mut s, "local", &[SWITCH]);
    let [(ticket, ..)] = switch_calls(&sent(&mut rx)).try_into().unwrap();
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"asid": "s1", "enabled": true})),
    );
    assert!(is_session_mao_enabled(&s, "s1"));
    assert!(switch_calls(&sent(&mut rx)).is_empty());
}

#[test]
fn a_switch_change_from_another_device_applies() {
    let (mut s, mut rx) = shepherd_session("idle");
    s.orchestration.enabled_sessions.insert("s1".into());
    assert!(is_session_mao_enabled(&s, "s1"));
    sent(&mut rx);

    on_gateway_settings(
        &mut s,
        "local",
        serde_json::json!({"asid": "s1", "enabled": false}),
    );

    assert!(!is_session_mao_enabled(&s, "s1"));
    assert_eq!(s.cfg.ui.mao.session_overrides.get("s1"), Some(&false));
    assert!(
        orchestration_requests(&sent(&mut rx)).is_empty(),
        "a heard switch is not sent back"
    );

    // The next message in that session is an ordinary prompt.
    type_and_send(&mut s, "add a retry to the upload");
    let commands = sent(&mut rx);
    assert!(orchestration_requests(&commands).is_empty());
    assert_eq!(submits(&commands).len(), 1);
}

#[test]
fn toggling_shepherd_pill_in_session_composer_only_writes_session_switch() {
    let (mut s, mut rx) = shepherd_session("idle");
    s.orchestration.enabled_sessions.insert("s1".into());
    report(&mut s, "local", &[INTAKE, SWITCH]);
    sent(&mut rx);

    // Click 1: disable Shepherd on the active session.
    toggle_enabled(&mut s, Slot::Session);
    assert!(!is_session_mao_enabled(&s, "s1"));
    let off_cmds = sent(&mut rx);
    assert!(
        !off_cmds
            .iter()
            .any(|cmd| matches!(cmd, Command::Compose(_))),
        "disabling Shepherd must not emit legacy compose commands: {off_cmds:?}"
    );
    let off_switches = switch_calls(&off_cmds);
    let [(off_ticket, CallMethod::Put, off_asid, Some(off_body))] = off_switches.as_slice() else {
        panic!("expected PUT sessions/s1");
    };
    assert_eq!(off_asid, "s1");
    assert_eq!(off_body, &serde_json::json!({"enabled": false}));
    on_gateway_orchestration(
        &mut s,
        "local",
        *off_ticket,
        Ok(serde_json::json!({"asid": "s1", "enabled": false})),
    );

    // Click 2: re-enable Shepherd on the active session (previously hit HTTP 404 on /auto-approve).
    toggle_enabled(&mut s, Slot::Session);
    assert!(is_session_mao_enabled(&s, "s1"));
    let on_cmds = sent(&mut rx);
    assert!(
        !on_cmds.iter().any(|cmd| matches!(cmd, Command::Compose(_))),
        "enabling Shepherd must not call removed /auto-approve compose route: {on_cmds:?}"
    );
    let on_switches = switch_calls(&on_cmds);
    let [(on_ticket, CallMethod::Put, on_asid, Some(on_body))] = on_switches.as_slice() else {
        panic!("expected PUT sessions/s1");
    };
    assert_eq!(on_asid, "s1");
    assert_eq!(on_body, &serde_json::json!({"enabled": true}));
    on_gateway_orchestration(
        &mut s,
        "local",
        *on_ticket,
        Ok(serde_json::json!({"asid": "s1", "enabled": true})),
    );
    assert!(s.error.is_none());
}

// Send stays disabled while `pending_submit` is set: every answer the gateway
// gives a message it routes must clear the marker of that message.

#[test]
fn a_home_start_taken_with_its_session_frees_the_composer() {
    let (mut s, _rx, ticket, _) = home_start("Fix the flaky upload test");
    assert!(s.pending_submit.is_some());

    on_gateway_orchestration(&mut s, "local", ticket, started_as_s9());

    assert!(s.pending_submit.is_none());
}

#[test]
fn a_home_start_taken_before_its_session_is_bound_frees_the_composer() {
    let (mut s, mut rx, ticket, _) = home_start("Fix the flaky upload test");
    let mut run = gateway_run_json("o_9", 1, "coding");
    run["state"]["coder_asid"] = serde_json::json!("");

    on_gateway_orchestration(&mut s, "local", ticket, Ok(serde_json::json!({"run": run})));
    assert!(s.pending_submit.is_none());

    // The run is read and arrives bound: its session is adopted, and both
    // composers can send.
    let reads: Vec<u64> = sent(&mut rx)
        .into_iter()
        .filter_map(|c| match c {
            Command::Orchestration {
                ticket,
                request: OrchestrationRequest::Read(id),
                ..
            } if id == "o_9" => Some(ticket),
            _ => None,
        })
        .collect();
    let [read] = reads.as_slice() else {
        panic!("expected one read of the run, got {reads:?}");
    };
    let mut run = gateway_run_json("o_9", 2, "coding");
    run["state"]["coder_asid"] = serde_json::json!("s9");
    on_gateway_orchestration(&mut s, "local", *read, Ok(serde_json::json!({"run": run})));
    assert!(s.sessions.iter().any(|i| i.asid.0 == "s9"));
    assert!(s.pending_submit.is_none());
    assert!(s.pending_start.is_none());
}

#[test]
fn a_message_in_a_shepherd_session_taken_as_new_work_or_a_requirement_frees_the_composer() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);

    // New work: the gateway starts a run in this session.
    type_and_send(&mut s, "add a retry to the upload");
    let (ticket, _) = start_body(&sent(&mut rx));
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"run": unfinished_run(4), "coder": {"asid": "s1"}})),
    );
    assert!(s.pending_submit.is_none());

    // A pending requirement from an older client still clears its send state.
    legacy_requirement(&mut s, "also handle the empty case");
    let [(ticket, _, _)] = requirement_calls(&sent(&mut rx)).try_into().unwrap();
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"run": unfinished_run(5), "rev": 5})),
    );
    assert!(s.pending_submit.is_none());
}

#[test]
fn a_refused_or_failed_start_frees_the_composer() {
    // Refused from Home: the text goes back and can be started again.
    let (mut s, _rx, ticket, _) = home_start("Fix the flaky upload test");
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"conflict": {"code": "run_active"}})),
    );
    assert_eq!(s.start_draft.text, "Fix the flaky upload test");
    assert!(s.pending_submit.is_none());

    // Failed in a session: the message shows as failed, for Retry.
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    type_and_send(&mut s, "add a retry to the upload");
    let token = last_token(&s);
    let (ticket, _) = start_body(&sent(&mut rx));
    on_gateway_orchestration(&mut s, "local", ticket, lost());
    assert_eq!(
        echo_state(&s, "s1", token),
        Some(crate::ui::echo::EchoState::Failed)
    );
    assert!(s.pending_submit.is_none());
}

#[test]
fn a_late_answer_to_an_older_message_keeps_the_newer_send_pending() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    type_and_send(&mut s, "add a retry to the upload");
    let (late, _) = start_body(&sent(&mut rx));
    expire_unanswered(
        &mut s,
        std::time::Instant::now() + std::time::Duration::from_secs(31),
    );
    assert!(s.pending_submit.is_none());

    type_and_send(&mut s, "add a retry to the download");
    let newer = last_token(&s);
    sent(&mut rx);

    // The first one's answer arrives now: it was taken.
    on_gateway_orchestration(
        &mut s,
        "local",
        late,
        Ok(serde_json::json!({"run": unfinished_run(4), "coder": {"asid": "s1"}})),
    );
    assert_eq!(s.pending_submit.map(|(token, _)| token), Some(newer));
}

#[test]
fn an_answer_for_a_computer_not_shown_frees_that_computers_composer() {
    let (mut s, mut rx, ticket, _) = home_start("Fix the flaky upload test");
    s.switch_computer("mini".into());
    sent(&mut rx);

    on_gateway_orchestration(&mut s, "local", ticket, started_as_s9());

    s.switch_computer("local".into());
    assert!(s.pending_submit.is_none());
}

#[test]
fn explicit_home_agent_model_and_effort_survive_shepherd_pool_and_plain_routing() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.cfg.plugins_disabled.remove("mao");
    s.hub_label = "This computer".into();
    s.cfg.ui.mao.enabled = true;
    s.cfg.ui.mao.shepherd_pool = vec![shepherd_entry("claude", "sonnet", Some("medium"))];
    report(&mut s, "local", &[INTAKE]);

    // User explicitly picks `codex` + `gpt-5.4` + `high` on Home even though
    // `shepherd_pool` defaults to `claude/sonnet/medium`.
    crate::ui::home::pick_agent(&mut s, "codex".into());
    s.start_model = Some(ModelRef {
        provider_id: "openai".into(),
        model_id: "gpt-5.4".into(),
        variant: Some("high".into()),
    });
    s.start_model_explicit = true;

    // Background Gateway Shepherd settings sync must not overwrite the explicit Home choice.
    let incoming_prefs = s.cfg.ui.mao.clone();
    store_mao_prefs(&mut s, incoming_prefs);
    assert_eq!(s.start_agent, "codex");
    assert_eq!(
        s.start_model.as_ref().map(|m| (
            m.provider_id.as_str(),
            m.model_id.as_str(),
            m.variant.as_deref()
        )),
        Some(("openai", "gpt-5.4", Some("high")))
    );

    s.start_cwd = rune::TextEdit::new("/tmp/repo");
    sent(&mut rx);
    s.start_draft = rune::TextEdit::new("Implement the handoff API");
    crate::ui::home::submit_start(&mut s);

    let (ticket, body) = start_body(&sent(&mut rx));
    assert!(
        body.get("coordinator").is_none(),
        "coordinator stays omitted so Gateway still classifies conversational vs run: {body}"
    );
    assert_eq!(body["preferred_coordinator"], "codex");
    assert_eq!(body["model"], "openai/gpt-5.4");
    assert_eq!(body["variant"], "high");

    // If Gateway classifies the prompt as `routed: "plain"`, fallback `Target::New`
    // also preserves the exact user-selected agent, model, and effort.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({"routed": "plain"})),
    );
    let commands = sent(&mut rx);
    let submitted = submits(&commands);
    assert_eq!(submitted.len(), 1);
    match submitted[0] {
        Command::Compose(ComposeCommand::Submit {
            target: Target::New { agent, model, .. },
            ..
        }) => {
            assert_eq!(agent, "codex");
            assert_eq!(
                model.as_ref().map(|m| (
                    m.provider_id.as_str(),
                    m.model_id.as_str(),
                    m.variant.as_deref()
                )),
                Some(("openai", "gpt-5.4", Some("high")))
            );
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn existing_session_lead_unavailable_falls_back_to_plain_submit_with_attachments() {
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    s.staged.push(crate::model::compose::StagedFile {
        draft_token: Some(1),
        path: "/uploads/screenshot.jpg".into(),
        name: "screenshot.jpg".into(),
        size: 12_345,
        image: true,
    });
    type_and_send(&mut s, "[Image #1] Fix this layout overflow");
    let token = last_token(&s);
    let (ticket, _) = start_body(&sent(&mut rx));

    // HTTP 409 `lead_unavailable` from Gateway must not fail chat or drop the image:
    // the open session receives the prompt and attachment directly via `send_plain`.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({
            "conflict": {
                "error": {
                    "code": "lead_unavailable",
                    "message": "This session's agent cannot lead an orchestration now"
                }
            }
        })),
    );
    let commands = sent(&mut rx);
    let submitted = submits(&commands);
    assert_eq!(submitted.len(), 1);
    match submitted[0] {
        Command::Compose(ComposeCommand::Submit {
            token: submit_tok,
            target: Target::Session(asid),
            deliver: crate::model::compose::Deliver::Prompt(words),
            attachments,
            ..
        }) => {
            assert_eq!(*submit_tok, token);
            assert_eq!(asid.0, "s1");
            assert_eq!(words, "[Image #1] Fix this layout overflow");
            assert_eq!(attachments, &["/uploads/screenshot.jpg".to_string()]);
        }
        other => panic!("unexpected fallback command: {other:?}"),
    }
    assert!(
        s.toasts.is_empty(),
        "fallback to plain session chat must not pop an orchestration error toast: {:?}",
        s.toasts
    );
    assert_ne!(
        echo_state(&s, "s1", token),
        Some(crate::ui::echo::EchoState::Failed)
    );
}

#[test]
fn attachment_only_message_in_idle_shepherd_session_routes_to_gateway_lead_without_client_parsing()
{
    let (mut s, mut rx) = shepherd_session("idle");
    report(&mut s, "local", &[INTAKE]);
    s.staged.push(crate::model::compose::StagedFile {
        draft_token: Some(1),
        path: "/uploads/only-image.png".into(),
        name: "only-image.png".into(),
        size: 4096,
        image: true,
    });
    type_and_send(&mut s, "[Image #1]");
    let commands = sent(&mut rx);
    assert!(
        submits(&commands).is_empty(),
        "Desktop must not hardcode prompt/attachment heuristics on the client: {commands:?}"
    );
    let (_, body) = start_body(&commands);
    assert_eq!(body["asid"], "s1");
    assert_eq!(body["goal"], "[Image #1]");
    assert_eq!(
        body["attachments"],
        serde_json::json!(["/uploads/only-image.png"])
    );
}
