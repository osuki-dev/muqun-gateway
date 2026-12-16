//! Which run sessions the Desktop watches, and how a run's Bots are named.

use super::*;

/// Run `id` whose Lead is `lead`, in `phase`, at `rev`.
fn run(id: &str, rev: u64, phase: &str, lead: &str) -> serde_json::Value {
    let mut run = gateway_run_json(id, rev, phase);
    run["state"]["coder_asid"] = serde_json::json!(lead);
    run
}

fn merge(s: &mut UiState, raw: serde_json::Value, view: Option<serde_json::Value>) {
    assert!(merge_gateway_run(s, "local", &raw, view.as_ref()).is_some());
}

fn watched(s: &UiState) -> Vec<String> {
    s.orchestration
        .tracked_asids()
        .into_iter()
        .map(|id| id.0)
        .collect()
}

#[test]
fn only_a_live_runs_sessions_are_watched_and_they_follow_its_phase() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let bots = serde_json::json!({"subtasks": [
        {"task_id": "t1", "state": "working", "agent_id": "claude", "asid": "bot-live"}
    ]});
    merge(&mut s, run("o_1", 1, "coding", "lead-live"), Some(bots));
    merge(&mut s, run("o_2", 1, "approved", "lead-approved"), None);
    merge(&mut s, run("o_3", 1, "failed", "lead-failed"), None);
    merge(&mut s, run("o_4", 1, "cancelled", "lead-cancelled"), None);
    merge(
        &mut s,
        run("o_5", 1, "changes_requested", "lead-waiting"),
        None,
    );
    assert_eq!(watched(&s), ["lead-live", "bot-live"]);

    // The live run finishes: nothing of it is watched any more.
    merge(&mut s, run("o_1", 2, "approved", "lead-live"), None);
    assert!(watched(&s).is_empty(), "{:?}", watched(&s));

    // The waiting run works again (a requirement was sent): watched again.
    merge(&mut s, run("o_5", 2, "coding", "lead-waiting"), None);
    assert_eq!(watched(&s), ["lead-waiting"]);
}

#[test]
fn a_bot_without_a_session_is_named_by_its_own_agent_or_as_a_bot() {
    let (tx, _rx) = crate::model::commands::channel();
    let s = UiState::new(tx);
    let failed_early = MaoSubtaskView {
        state: "failed".into(),
        ..MaoSubtaskView::default()
    };
    assert_eq!(
        bot_name(&s, &failed_early),
        tr(s.cfg.general.language, "Bot")
    );

    let claude = MaoSubtaskView {
        agent_id: Some("claude".into()),
        ..failed_early
    };
    assert_eq!(bot_name(&s, &claude), s.agent_name("claude"));
}
