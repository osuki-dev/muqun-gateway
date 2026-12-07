use super::*;
use crate::model::commands::Command;
use muqun_gateway::agents::AgentSessionInfo;
use muqun_gateway::platform::discovery::{AgentAvailability, AgentFeatures};

fn test_agent(id: &str, name: &str) -> AgentDiscoveryInfo {
    AgentDiscoveryInfo {
        id: id.into(),
        name: name.into(),
        kind: "native".into(),
        status: AgentAvailability::Connected,
        enabled: true,
        version: None,
        reason: None,
        endpoint: None,
        models: vec![],
        modes: vec![],
        features: AgentFeatures {
            streaming: true,
            reasoning_effort: true,
            model_selection: true,
            tool_approvals: true,
            worktrees: true,
            revert: true,
            staged_revert: false,
            inbox: true,
            modes: false,
            skills: true,
            slash_commands: false,
            compaction: false,
            background_shells: true,
            attachments: true,
            attachments_by_path: false,
            extra: Default::default(),
        },
    }
}

fn test_session(asid: &str, agent_id: &str, title: &str) -> AgentSessionInfo {
    serde_json::from_value(serde_json::json!({
        "asid": asid,
        "agent_id": agent_id,
        "title": title,
        "directory": "/tmp/repo",
        "status": "busy",
        "updated_ms": 1
    }))
    .unwrap()
}

#[test]
fn an_old_cache_keeps_gateway_runs_and_drops_client_side_ones() {
    let raw = r#"[
            {"id": "mao-7", "computer": "local", "goal": "fix", "coder_asid": "s1",
             "pending_reviewer_token": 3, "pending_review_diff": true,
             "pre_review_msg_id": "m1", "last_diff_fingerprint": "abc:1",
             "snapshot_retries": 2, "phase": {"Coding": {"round": 1}}},
            {"id": "o_abc", "computer": "local", "goal": "fix", "coder_asid": "s2",
             "pending_reviewer_token": null, "pending_review_diff": false,
             "pre_review_msg_id": null, "last_diff_fingerprint": null,
             "snapshot_retries": 0, "phase": {"Approved": {"round": 1, "summary": "ok"}}}
        ]"#;
    let ids: Vec<String> = parse_persisted_runs(raw)
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, ["o_abc"]);
}

#[test]
fn cheap_model_prefers_luna() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let mut codex = test_agent("codex", "Codex");
    codex.models = serde_json::from_value(serde_json::json!([
            {"id": "gpt-6.2-astra", "name": "GPT-6.2-Astra", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]},
            {"id": "gpt-6.1-terra", "name": "GPT-6.1 Terra", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "medium"]},
            {"id": "gpt-5.6-luna", "name": "GPT-5.6-Luna", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "medium", "high"]}
        ]))
        .unwrap();
    s.agents = vec![codex];
    // Configure an unavailable legacy model -> must auto-fallback to gpt-5.6-luna / low.
    s.cfg.ui.mao = MaoPrefs {
        enabled: true,
        reviewer: Some(MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-5.1-codex-mini".into(),
                variant: Some("low".into()),
            }),
            machine: None,
        }),
        max_rounds: 2,
        ..Default::default()
    };

    let picked_cheap = preferred_cheap_model(&s, "codex").expect("cheap model");
    assert_eq!(picked_cheap.model_id, "gpt-5.6-luna");
    assert_eq!(picked_cheap.variant.as_deref(), Some("low"));

    // Default / stale-model Reviewer fallback must pick the strongest reasoning model (`high` effort).
    let picked_strong = preferred_strong_reviewer_model(&s, "codex").expect("strong model");
    assert_eq!(picked_strong.model_id, "gpt-6.2-astra");
    assert_eq!(picked_strong.variant.as_deref(), Some("high"));

    let eff = effective_reviewer(&s, "claude");
    assert_eq!(eff.model.as_ref().unwrap().model_id, "gpt-6.2-astra");
    assert_eq!(eff.model.as_ref().unwrap().variant.as_deref(), Some("high"));

    // Explicit user-configured valid model & effort must always be honored verbatim!
    s.cfg.ui.mao.reviewer = Some(MaoRoleConfig {
        agent: "codex".into(),
        model: Some(ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-6.1-terra".into(),
            variant: Some("medium".into()),
        }),
        machine: Some("mini".into()),
    });
    let user_eff = effective_reviewer(&s, "claude");
    assert_eq!(user_eff.model.as_ref().unwrap().model_id, "gpt-6.1-terra");
    assert_eq!(
        user_eff.model.as_ref().unwrap().variant.as_deref(),
        Some("medium")
    );
    assert_eq!(user_eff.machine.as_deref(), Some("mini"));
}

#[test]
fn a_list_row_with_a_newer_revision_brings_its_own_attention() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let run = |rev: u64, phase: &str| {
        serde_json::json!({
            "id": "o_a",
            "rev": rev,
            "created_ms": 1000,
            "request": {"goal": "Fix it", "cwd": "/repo", "coordinator": "claude", "reviewer": {"agent": "codex"}},
            "state": {"mao_phase": phase, "round": 1, "max_rounds": 2, "coder_asid": "coder-1", "steps": []}
        })
    };
    let view = serde_json::json!({
        "run": run(3, "coding"),
        "rev": 3,
        "attention": {"state": "working", "line": "Lead is coding", "actions": ["cancel"]},
        "subtasks": []
    });
    on_gateway_orchestration(&mut s, "local", 0, Ok(view));

    let mut row = run(5, "changes_requested");
    row["attention"] = serde_json::json!({
        "state": "needs_you",
        "line": "Review found 2 issues",
        "actions": ["approve", "rework", "cancel"]
    });
    on_gateway_orchestration(&mut s, "local", 1, Ok(serde_json::json!({ "runs": [row] })));

    let held = &s.orchestration.runs[0];
    assert_eq!(held.rev, 5);
    assert_eq!(
        held.attention.as_ref().map(|a| a.line.as_str()),
        Some("Review found 2 issues")
    );
    assert_eq!(
        held.attention
            .as_ref()
            .map(|a| (a.state.as_str(), a.actions.clone())),
        Some((
            "needs_you",
            vec!["approve".to_string(), "rework".into(), "cancel".into()]
        ))
    );
}

#[test]
fn a_view_with_a_lower_revision_does_not_replace_a_newer_one() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let view = |id: &str, rev: u64, phase: &str| {
        serde_json::json!({
            "run": {
                "id": id,
                "rev": rev,
                "created_ms": 1000,
                "request": {"goal": "Fix it", "cwd": "/repo", "coordinator": "claude", "reviewer": {"agent": "codex"}},
                "state": {"mao_phase": phase, "round": 1, "max_rounds": 2, "coder_asid": "coder-1", "steps": []}
            },
            "rev": rev,
            "subtasks": []
        })
    };
    let held = |s: &UiState, id: &str| {
        let run = s.orchestration.runs.iter().find(|r| r.id == id).unwrap();
        (run.rev, run.phase.clone())
    };

    on_gateway_orchestration(&mut s, "local", 0, Ok(view("o_a", 5, "reviewing")));
    on_gateway_orchestration(&mut s, "local", 0, Ok(view("o_a", 4, "coding")));
    assert_eq!(held(&s, "o_a"), (5, MaoPhase::Reviewing { round: 1 }));

    on_gateway_orchestration(&mut s, "local", 0, Ok(view("o_a", 6, "approved")));
    let (rev, phase) = held(&s, "o_a");
    assert_eq!(rev, 6);
    assert!(matches!(phase, MaoPhase::Approved { .. }));

    on_gateway_orchestration(&mut s, "local", 0, Ok(view("o_b", 0, "reviewing")));
    on_gateway_orchestration(&mut s, "local", 0, Ok(view("o_b", 0, "coding")));
    assert_eq!(held(&s, "o_b"), (0, MaoPhase::Coding { round: 1 }));
}

#[test]
fn a_run_feed_resync_reads_the_list_and_a_live_feed_stops_polling() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.demo = false;
    s.hub_label = "This computer".into();
    s.orchestration.runs.push(MaoRun {
        id: "o_live".into(),
        coder_asid: "coder-1".into(),
        phase: MaoPhase::Coding { round: 1 },
        ..Default::default()
    });
    let sent = |rx: &mut crate::model::commands::CommandReceiver| {
        let mut requests = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration { request, .. } = cmd {
                if !matches!(&request, crate::hub::OrchestrationRequest::SettingsRead)
                    && !matches!(
                        &request,
                        crate::hub::OrchestrationRequest::Call { path, .. } if path == "bots"
                    )
                {
                    requests.push(request);
                }
            }
        }
        requests
    };

    on_gateway_feed(&mut s, "local", true);
    assert!(matches!(
        sent(&mut rx).as_slice(),
        [crate::hub::OrchestrationRequest::List]
    ));
    poll_active_gateway_runs(&mut s, true);
    on_session_status(&mut s, "coder-1", AgentSessionStatus::Idle);
    assert!(sent(&mut rx).is_empty());

    on_gateway_feed(&mut s, "local", false);
    assert!(matches!(
        sent(&mut rx).as_slice(),
        [crate::hub::OrchestrationRequest::List]
    ));
    poll_active_gateway_runs(&mut s, true);
    assert!(matches!(
        sent(&mut rx).as_slice(),
        [crate::hub::OrchestrationRequest::Read(id)] if id == "o_live"
    ));
}

#[test]
fn the_run_poller_asks_the_shown_computer_only_about_its_own_runs() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.demo = false;
    s.hub_label = "mini".into();
    s.cfg.current_computer = "mini".into();
    for (id, computer) in [
        ("o_mini", "mini"),
        ("o_here", "local"),
        ("o_studio", "studio"),
    ] {
        s.orchestration.runs.push(MaoRun {
            id: id.into(),
            computer: computer.into(),
            phase: MaoPhase::Coding { round: 1 },
            ..Default::default()
        });
    }
    poll_active_gateway_runs(&mut s, true);
    let mut reads = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            computer,
            request: crate::hub::OrchestrationRequest::Read(id),
            ..
        } = cmd
        {
            reads.push((computer, id));
        }
    }
    assert_eq!(reads, [("mini".to_string(), "o_mini".to_string())]);
}

#[test]
fn a_failed_run_explains_an_error_beyond_the_attention_line() {
    let run = MaoRun {
        id: "o_failed".into(),
        phase: MaoPhase::Failed {
            error: "Review stopped\nprovider answered 429: quota exceeded".into(),
        },
        attention: Some(MaoAttention {
            state: "failed".into(),
            line: "Review stopped".into(),
            actions: vec![],
            code: "failed".into(),
            params: MaoAttentionParams::default(),
        }),
        ..Default::default()
    };
    let Shown::Phase(MaoPhase::Failed { error }) = shown(&run, Language::En) else {
        panic!("a failed run shows its failure");
    };
    assert_eq!(
            humanize_failure_reason(&run, &error, Language::En),
            tr(
                Language::En,
                "The selected agent reached its usage limit. Add backup agents to your pool or retry with another model."
            )
        );
}

/// A gateway run in the shape `GET /api/orchestrations` lists it.
fn gateway_run_json(id: &str, rev: u64, phase: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "rev": rev,
        "created_ms": 1000,
        "request": {"goal": "Fix it", "cwd": "/repo", "coordinator": "claude", "reviewer": {"agent": "codex"}},
        "state": {"mao_phase": phase, "round": 1, "max_rounds": 2, "coder_asid": "coder-1", "steps": []}
    })
}

/// The run requests (not settings) sent since the last call.
fn run_requests(
    rx: &mut crate::model::commands::CommandReceiver,
) -> Vec<(u64, crate::hub::OrchestrationRequest)> {
    let mut out = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            ticket, request, ..
        } = cmd
        {
            if !matches!(
                request,
                crate::hub::OrchestrationRequest::SettingsRead
                    | crate::hub::OrchestrationRequest::SettingsWrite(_)
            ) {
                out.push((ticket, request));
            }
        }
    }
    out
}

#[test]
fn a_list_sync_reads_each_run_it_advanced() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.demo = false;
    s.hub_label = "This computer".into();
    let subtask = |id: &str, state: &str| serde_json::json!({"task_id": id, "title": id, "kind": "worker", "state": state});
    let view = |run: serde_json::Value, subtasks: serde_json::Value| {
        let rev = run["rev"].clone();
        serde_json::json!({"run": run, "rev": rev, "subtasks": subtasks})
    };
    let shown = |s: &UiState, id: &str| -> Vec<(String, String)> {
        let run = s.orchestration.runs.iter().find(|r| r.id == id).unwrap();
        run.subtasks
            .iter()
            .map(|t| (t.task_id.clone(), t.state.clone()))
            .collect()
    };
    on_gateway_orchestration(
        &mut s,
        "local",
        0,
        Ok(view(
            gateway_run_json("o_held", 3, "coding"),
            serde_json::json!([
                subtask("a", "working"),
                subtask("b", "working"),
                subtask("c", "working")
            ]),
        )),
    );
    on_gateway_orchestration(
        &mut s,
        "local",
        0,
        Ok(view(
            gateway_run_json("o_same", 2, "approved"),
            serde_json::json!([]),
        )),
    );
    on_gateway_feed(&mut s, "local", true);
    run_requests(&mut rx);

    let list = serde_json::json!({"runs": [
        gateway_run_json("o_held", 6, "approved"),
        gateway_run_json("o_same", 2, "approved"),
    ]});
    on_gateway_orchestration(&mut s, "local", 901, Ok(list.clone()));
    let sent = run_requests(&mut rx);
    let [(ticket, crate::hub::OrchestrationRequest::Read(id))] = sent.as_slice() else {
        panic!("expected one read, got {sent:?}");
    };
    assert_eq!(id, "o_held");

    on_gateway_orchestration(
        &mut s,
        "local",
        *ticket,
        Ok(view(
            gateway_run_json("o_held", 6, "approved"),
            serde_json::json!([subtask("a", "done"), subtask("b", "done")]),
        )),
    );
    assert_eq!(
        shown(&s, "o_held"),
        [
            ("a".to_string(), "done".to_string()),
            ("b".into(), "done".into())
        ]
    );
    assert!(run_requests(&mut rx).is_empty());

    // The same list again advances nothing.
    on_gateway_orchestration(&mut s, "local", 902, Ok(list));
    assert!(run_requests(&mut rx).is_empty());

    // A run new to this desktop is read too.
    let with_new = serde_json::json!({"runs": [
        gateway_run_json("o_held", 6, "approved"),
        gateway_run_json("o_new", 1, "coding"),
    ]});
    on_gateway_orchestration(&mut s, "local", 903, Ok(with_new));
    let sent = run_requests(&mut rx);
    assert!(
        matches!(sent.as_slice(), [(_, crate::hub::OrchestrationRequest::Read(id))] if id == "o_new"),
        "{sent:?}"
    );

    // Without a live feed, polling reads them instead.
    note_gateway_feed(&mut s, "local", false);
    on_gateway_orchestration(
        &mut s,
        "local",
        904,
        Ok(serde_json::json!({"runs": [gateway_run_json("o_held", 7, "approved")]})),
    );
    assert!(run_requests(&mut rx).is_empty());
}

#[test]
fn a_queued_cancel_keeps_the_run_cancelled() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.demo = false;
    s.hub_label = "This computer".into();
    let mut stored = serde_json::json!({
        "run": gateway_run_json("o_stop", 4, "coding"),
        "rev": 4,
        "attention": {"state": "working", "line": "Working (round 1)", "actions": ["cancel"],
                      "code": "working", "params": {"round": 1}},
        "subtasks": []
    });
    on_gateway_orchestration(&mut s, "local", 0, Ok(stored.clone()));
    on_gateway_feed(&mut s, "local", true);
    run_requests(&mut rx);

    cancel_run(&mut s, "o_stop");
    let ticket = run_requests(&mut rx)
        .into_iter()
        .find_map(|(ticket, request)| {
            matches!(request, crate::hub::OrchestrationRequest::Cancel(_)).then_some(ticket)
        })
        .expect("the cancel is sent");
    // `202`: the write is still queued; the answer is the run as stored.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({ "queued": stored.clone() })),
    );
    let held = |s: &UiState| {
        let run = s
            .orchestration
            .runs
            .iter()
            .find(|r| r.id == "o_stop")
            .unwrap();
        (run.rev, run.phase.clone())
    };
    assert_eq!(held(&s), (4, MaoPhase::Cancelled));
    let idle = AgentLiveSnapshot {
        status_label: String::new(),
        activity_line: "editing".into(),
        waiting_attention: false,
    };
    assert_eq!(
        banner_summary(&s, &s.orchestration.runs[0], true, &idle, &idle),
        "Shepherd stopped.",
        "the banner no longer words the run as working"
    );

    stored["run"] = gateway_run_json("o_stop", 5, "cancelled");
    stored["rev"] = serde_json::json!(5);
    stored["attention"] = serde_json::json!({
        "state": "cancelled", "line": "Stopped", "actions": [], "code": "cancelled", "params": {}
    });
    on_gateway_orchestration(&mut s, "local", 0, Ok(stored));
    assert_eq!(held(&s), (5, MaoPhase::Cancelled));
    let run = &s.orchestration.runs[0];
    assert_eq!(
        run.attention.as_ref().map(|a| a.code.as_str()),
        Some("cancelled")
    );
}

#[test]
fn the_banner_words_the_gateways_situation_in_the_desktops_language() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let language = Language::ZhCn;
    s.cfg.general.language = language;
    let live = |line: &str| AgentLiveSnapshot {
        status_label: String::new(),
        activity_line: line.into(),
        waiting_attention: false,
    };
    let (coder_live, rev_live) = (live("编辑 main.rs"), live("读取 diff"));
    let lead = s.agent_name("claude");
    let reviewer = s.agent_name("codex");
    let t = |en: &str| tr(language, en);
    let finding = |severity: &str| MaoFinding {
        severity: severity.into(),
        location: "workspace".into(),
        message: "fix".into(),
    };
    let base = MaoRun {
        id: "o_1".into(),
        coder: MaoRole {
            agent: "claude".into(),
            model: None,
            machine: None,
        },
        reviewer: MaoRole {
            agent: "codex".into(),
            model: None,
            machine: None,
        },
        coder_asid: "coder-1".into(),
        reviewer_asid: Some("rev-1".into()),
        findings: vec![finding("high"), finding("low")],
        ..Default::default()
    };
    let with = |phase: MaoPhase, code: &str, line: &str, params: MaoAttentionParams| MaoRun {
        phase,
        attention: Some(MaoAttention {
            state: "working".into(),
            line: line.into(),
            actions: vec![],
            code: code.into(),
            params,
        }),
        ..base.clone()
    };
    let round = MaoAttentionParams {
        round: Some(1),
        max_rounds: Some(2),
        count: None,
        ..Default::default()
    };
    let none = MaoAttentionParams::default();
    let coding = MaoPhase::Coding { round: 1 };
    let approved = MaoPhase::Approved {
        round: 1,
        summary: String::new(),
    };
    let model_led = MaoRun {
        reviewer_asid: None,
        findings: vec![],
        model_led: true,
        ..with(
            approved.clone(),
            "completed_model_led",
            "Completed (model-led)",
            none.clone(),
        )
    };
    let cases = [
            (
                with(coding.clone(), "working", "Working (round 1)", round.clone()),
                format!("{lead} · 编辑 main.rs"),
                format!("{lead} {}", t("is working on your goal.")),
            ),
            (
                with(
                    MaoPhase::Reviewing { round: 1 },
                    "reviewing",
                    "Reviewing (round 1 of 2)",
                    round.clone(),
                ),
                format!("{reviewer} · 读取 diff"),
                format!("{reviewer} {} (1/2)", t("is reviewing workspace changes")),
            ),
            (
                with(
                    MaoPhase::ChangesRequested {
                        round: 1,
                        feedback: "Fix the two issues".into(),
                    },
                    "changes_requested",
                    "Review requested changes (round 1 of 2)",
                    round.clone(),
                ),
                format!("2 {} (1 {})", t("issues"), t("high priority")),
                format!(
                    "1 {} · {} 2",
                    t("high-priority issues need your decision"),
                    t("Total")
                ),
            ),
            (
                with(
                    MaoPhase::Failed {
                        error: "Failed".into(),
                    },
                    "failed",
                    "Coder task failed: provider quota exhausted",
                    none.clone(),
                ),
                t("The selected agent reached its usage limit. Add backup agents to your pool or retry with another model."),
                t("Execution paused due to an error"),
            ),
            (
                with(approved, "approved", "Approved", none.clone()),
                format!("{reviewer} · #1 {}", t("approved the changes.")),
                format!("{} {reviewer} (#1)", t("Reviewed and approved by")),
            ),
            (
                model_led,
                format!("{lead} · {}", t("Completed")),
                format!("{} {lead}", t("Completed by")),
            ),
            (
                with(MaoPhase::Cancelled, "cancelled", "Stopped", none.clone()),
                t("Shepherd stopped."),
                t("Collaboration stopped."),
            ),
            (
                with(
                    coding.clone(),
                    "waiting_children",
                    "Waiting for 3 sub-task(s)",
                    MaoAttentionParams {
                        count: Some(3),
                        ..none.clone()
                    },
                ),
                t("Waiting for {count} sub-task(s)").replace("{count}", "3"),
                t("Waiting for {count} sub-task(s)").replace("{count}", "3"),
            ),
            (
                with(
                    coding.clone(),
                    "waiting_answer",
                    "A session is waiting for your answer",
                    none.clone(),
                ),
                t("A session is waiting for your answer"),
                t("A session is waiting for your answer"),
            ),
            (
                with(coding.clone(), "paused_by_rule", "Paused by a rule", none.clone()),
                "Paused by a rule".to_string(),
                "Paused by a rule".to_string(),
            ),
            (
                with(coding, "", "Lead is coding", none.clone()),
                "Lead is coding".to_string(),
                "Lead is coding".to_string(),
            ),
        ];
    for (run, banner, headline) in cases {
        let code = run.attention.as_ref().map(|a| a.code.clone());
        assert_eq!(
            banner_summary(&s, &run, true, &coder_live, &rev_live),
            banner,
            "banner for {code:?}"
        );
        assert_eq!(
            detail_headline(&run, &lead, &reviewer, true, language),
            headline,
            "headline for {code:?}"
        );
    }
}

#[test]
fn merges_gateway_orchestration_runs_from_hub_update() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let payload = serde_json::json!({
        "runs": [{
            "id": "gw-run-1",
            "owner": "dev-1",
            "created_ms": 1700000000000u64,
            "request": {
                "client_ref": "c1",
                "goal": "Fix webhook retry backoff",
                "cwd": "/repo",
                "coordinator": "claude",
                "model": "anthropic/claude-haiku-4-5",
                "variant": "low",
                "reviewer": {
                    "agent": "codex",
                    "model": "openai/gpt-5.1-codex-mini",
                    "variant": "low"
                },
                "max_review_rounds": 2
            },
            "state": {
                "round": 1,
                "max_rounds": 2,
                "mao_phase": "changes_requested",
                "accepted": false,
                "coder_asid": "coder-s1",
                "reviewer_asid": "rev-s1",
                "base_commit": "abc1234",
                "files": [{"path": "src/webhook.rs", "additions": 12, "deletions": 3}],
                "coder_summary": "Added capped exponential backoff.",
                "review_summary": "Cap max retry delay at 30s.",
                "findings": [{
                    "severity": "high",
                    "location": "src/webhook.rs:51",
                    "message": "Cap backoff delay to avoid overflow"
                }],
                "steps": [{
                    "kind": "review",
                    "round": 1,
                    "title": "Code review #1 · codex",
                    "detail": "Cap max retry delay at 30s.",
                    "status": "warning",
                    "asid": "rev-s1",
                    "time_ms": 1700000005000u64
                }]
            }
        }]
    });

    on_gateway_orchestration(&mut s, "local", 1, Ok(payload));
    assert_eq!(s.orchestration.runs.len(), 1);
    let run = &s.orchestration.runs[0];
    assert_eq!(run.id, "gw-run-1");
    assert_eq!(run.files.len(), 1);
    assert_eq!(run.findings.len(), 1);
    assert_eq!(run.findings[0].severity, "high");
    assert!(matches!(
        run.phase,
        MaoPhase::ChangesRequested { round: 1, .. }
    ));
}

#[test]
fn gateway_dispatch_start_and_cross_machine_reviewer_control_actions() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "Local Gateway".into();
    s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
    s.cfg.ui.mao = MaoPrefs {
        enabled: true,
        reviewer: Some(MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-5.6-luna".into(),
                variant: Some("low".into()),
            }),
            machine: Some("mac-studio".into()),
        }),
        max_rounds: 3,
        ..Default::default()
    };
    s.pending_start = Some(("new-7".into(), 7));
    s.selected = Some("new-7".into());
    s.echo_sent("new-7", 7, "Cross-machine refactor".into(), &[], None);

    assert!(dispatch_gateway_start(
        &mut s,
        "new-7",
        7,
        "Cross-machine refactor",
        "/tmp/repo",
        "claude",
        None,
        None,
        None,
        &[],
    ));

    let mut start_ticket = None;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            ticket,
            request: crate::hub::OrchestrationRequest::Start(body),
            ..
        } = cmd
        {
            assert_eq!(body["coordinator"], "claude");
            assert_eq!(body["auto_approve"], true);
            assert_eq!(body["reviewer"]["agent"], "codex");
            assert_eq!(body["reviewer"]["machine"], "mac-studio");
            assert_eq!(body["max_review_rounds"], 3);
            start_ticket = Some(ticket);
        }
    }
    let ticket = start_ticket.expect("gateway orchestration start dispatched");

    // Simulate Gateway response adopting the created Coder session.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({
            "run": {
                "id": "o_gw_99",
                "owner": "local",
                "created_ms": 1700000000000u64,
                "request": {
                    "client_ref": "c99",
                    "goal": "Cross-machine refactor",
                    "cwd": "/tmp/repo",
                    "coordinator": "claude",
                    "reviewer": {
                        "agent": "codex",
                        "model": "openai/gpt-5.6-luna",
                        "variant": "low",
                        "machine": "mac-studio"
                    },
                    "max_review_rounds": 3
                },
                "state": {
                    "round": 1,
                    "max_rounds": 3,
                    "mao_phase": "coding",
                    "accepted": false,
                    "coder_asid": "coder-gw-99",
                    "steps": []
                }
            },
            "coder": { "agent": "claude", "asid": "coder-gw-99" }
        })),
    );
    assert_eq!(s.selected.as_deref(), Some("coder-gw-99"));
    assert!(s.orchestration.is_session_enabled("coder-gw-99"));
    assert_eq!(
        s.orchestration.runs[0].reviewer.machine.as_deref(),
        Some("mac-studio")
    );
    // Echo must leave `Sending` immediately once Gateway accepts the orchestration.
    assert_eq!(
        s.echoes
            .get("coder-gw-99")
            .and_then(|list| list.first())
            .map(|e| e.state),
        Some(super::super::echo::EchoState::Sent)
    );
    // Wrapped provider user row reconciles and drops the optimistic echo cleanly.
    s.timelines
            .entry("coder-gw-99".into())
            .or_default()
            .replace(vec![serde_json::from_value(serde_json::json!({
                "id": "u1",
                "message_id": "m_u1",
                "role": "user",
                "part": {
                    "type": "text",
                    "text": "Implement and verify the user goal carefully. Honor repository instructions, run relevant checks/tests to confirm your changes work cleanly, and finish with changed files, commands executed, and results.\n\nUser goal:\nCross-machine refactor\n\nYou were started for a Muqun task: call tasks.complete."
                },
                "seq": 1,
                "updated_ms": 2,
                "ordinal": 0
            }))
            .unwrap()]);
    s.echo_rows("coder-gw-99");
    assert!(
        s.echoes
            .get("coder-gw-99")
            .is_none_or(|list| list.is_empty()),
        "optimistic echo should reconcile against wrapped orchestration prompt"
    );

    // Control actions on o_* runs forward to Gateway endpoints (with optional extra rework note).
    s.orchestration.rework_note = TextEdit::new("Also add a regression unit test.");
    s.orchestration.rework_note_run = Some("o_gw_99".into());
    continue_rework(&mut s, "o_gw_99");
    assert!(s.orchestration.rework_note.text.is_empty());
    mark_approved(&mut s, "o_gw_99");
    cancel_run(&mut s, "o_gw_99");
    let mut saw = (false, false, false);
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration { request, .. } = cmd {
            match request {
                crate::hub::OrchestrationRequest::Rework { run, feedback, .. }
                    if run == "o_gw_99" =>
                {
                    assert!(feedback
                        .as_deref()
                        .is_some_and(|f| f.contains("regression unit test")));
                    saw.0 = true;
                }
                crate::hub::OrchestrationRequest::Approve(run) if run == "o_gw_99" => {
                    saw.1 = true;
                }
                crate::hub::OrchestrationRequest::Cancel(run) if run == "o_gw_99" => {
                    saw.2 = true;
                }
                _ => {}
            }
        }
    }
    assert_eq!(saw, (true, true, true));

    // Active Gateway run polling emits Read(id) and throttles rapid repeats.
    s.orchestration.runs[0].phase = MaoPhase::Reviewing { round: 1 };
    s.orchestration.last_gateway_poll_ms = 0;
    poll_active_gateway_runs(&mut s, false);
    let mut reads = 0usize;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            request: crate::hub::OrchestrationRequest::Read(id),
            ..
        } = cmd
        {
            assert_eq!(id, "o_gw_99");
            reads += 1;
        }
    }
    assert_eq!(reads, 1);
    poll_active_gateway_runs(&mut s, false);
    assert!(rx.try_recv().is_err());
}

#[test]
fn gateway_start_without_coder_asid_marks_echo_sent_and_adopts_on_followup_sync() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "Local Gateway".into();
    s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
    s.cfg.ui.mao.enabled = true;
    s.pending_start = Some(("new-11".into(), 11));
    s.selected = Some("new-11".into());
    s.echo_sent("new-11", 11, "Move ready cards to review".into(), &[], None);

    assert!(dispatch_gateway_start(
        &mut s,
        "new-11",
        11,
        "Move ready cards to review",
        "/tmp/repo",
        "claude",
        None,
        None,
        None,
        &[],
    ));
    let mut start_ticket = None;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            ticket,
            request: crate::hub::OrchestrationRequest::Start(_),
            ..
        } = cmd
        {
            start_ticket = Some(ticket);
        }
    }
    let ticket = start_ticket.expect("start command dispatched");

    // LocalHub / async response without `coder.asid` must still mark echo Sent (not Failed)
    // and schedule a follow-up Read for deferred session adoption.
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({
            "run": {
                "id": "o_local_11",
                "owner": "local",
                "created_ms": 1700000000000u64,
                "request": {
                    "client_ref": "c11",
                    "goal": "Move ready cards to review",
                    "cwd": "/tmp/repo",
                    "coordinator": "claude",
                    "reviewer": { "agent": "codex" }
                }
            },
            "phase": "working"
        })),
    );
    assert_eq!(
        s.echoes
            .get("new-11")
            .and_then(|list| list.first())
            .map(|e| e.state),
        Some(super::super::echo::EchoState::Sent)
    );
    assert!(s
        .orchestration
        .pending_start_runs
        .contains_key("o_local_11"));
    let mut saw_read = false;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            request: crate::hub::OrchestrationRequest::Read(id),
            ..
        } = cmd
        {
            if id == "o_local_11" {
                saw_read = true;
            }
        }
    }
    assert!(
        saw_read,
        "expected follow-up Read for deferred coder binding"
    );

    // Follow-up Read response delivers canonical coder_asid -> adopts session & migrates echo.
    on_gateway_orchestration(
        &mut s,
        "local",
        999,
        Ok(serde_json::json!({
            "run": {
                "id": "o_local_11",
                "owner": "local",
                "created_ms": 1700000000000u64,
                "request": {
                    "client_ref": "c11",
                    "goal": "Move ready cards to review",
                    "cwd": "/tmp/repo",
                    "coordinator": "claude",
                    "reviewer": { "agent": "codex" }
                },
                "state": {
                    "round": 1,
                    "max_rounds": 2,
                    "mao_phase": "coding",
                    "accepted": false,
                    "coder_asid": "coder-real-11",
                    "steps": []
                }
            }
        })),
    );
    assert_eq!(s.selected.as_deref(), Some("coder-real-11"));
    assert!(!s
        .orchestration
        .pending_start_runs
        .contains_key("o_local_11"));
    assert_eq!(
        s.echoes
            .get("coder-real-11")
            .and_then(|list| list.first())
            .map(|e| e.state),
        Some(super::super::echo::EchoState::Sent)
    );

    // Canonical user row arrives -> echo reconciles cleanly.
    s.timelines
        .entry("coder-real-11".into())
        .or_default()
        .replace(vec![serde_json::from_value(serde_json::json!({
            "id": "u11",
            "message_id": "m_u11",
            "role": "user",
            "part": { "type": "text", "text": "Move ready cards to review" },
            "seq": 1,
            "updated_ms": 2,
            "ordinal": 0
        }))
        .unwrap()]);
    s.echo_rows("coder-real-11");
    assert!(s
        .echoes
        .get("coder-real-11")
        .is_none_or(|list| list.is_empty()));
}

/// A Home start with Shepherd on, answered with coder session `coder-21`:
/// the UI after adopting it, with the commands it sent drained.
fn adopt_shepherd_start(goal: &str) -> UiState {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "Local Gateway".into();
    s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
    s.cfg.ui.mao.enabled = true;
    s.pending_start = Some(("new-21".into(), 21));
    s.selected = Some("new-21".into());
    s.echo_sent("new-21", 21, goal.into(), &[], None);
    assert!(dispatch_gateway_start(
        &mut s,
        "new-21",
        21,
        goal,
        "/tmp/repo",
        "claude",
        None,
        None,
        None,
        &[],
    ));
    let ticket = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|cmd| match cmd {
            Command::Orchestration {
                ticket,
                request: crate::hub::OrchestrationRequest::Start(_),
                ..
            } => Some(ticket),
            _ => None,
        })
        .expect("start dispatched");
    on_gateway_orchestration(
        &mut s,
        "local",
        ticket,
        Ok(serde_json::json!({
            "run": {
                "id": "o_21",
                "owner": "local",
                "created_ms": 1700000000000u64,
                "request": {
                    "client_ref": "c21",
                    "goal": goal,
                    "cwd": "/tmp/repo",
                    "coordinator": "claude"
                },
                "state": {
                    "round": 1,
                    "max_rounds": 2,
                    "mao_phase": "coding",
                    "accepted": false,
                    "coder_asid": "coder-21",
                    "steps": []
                }
            },
            "coder": { "agent": "claude", "asid": "coder-21" }
        })),
    );
    assert_eq!(s.selected.as_deref(), Some("coder-21"));
    assert!(
        std::iter::from_fn(|| rx.try_recv().ok())
            .any(|cmd| matches!(cmd, Command::OpenSession(asid) if asid.0 == "coder-21")),
        "adoption reads the session's timeline"
    );
    s
}

fn row(id: &str, role: &str, text: &str, seq: u64) -> muqun_gateway::agents::TimelineItem {
    serde_json::from_value(serde_json::json!({
        "id": id, "message_id": format!("m_{id}"), "role": role,
        "part": { "type": "text", "text": text },
        "seq": seq, "updated_ms": seq, "ordinal": 0
    }))
    .unwrap()
}

/// Rows of `coder-21` streamed in, as of `seq`.
fn upsert(
    items: Vec<muqun_gateway::agents::TimelineItem>,
    seq: u64,
) -> crate::model::inbox::Update {
    crate::model::inbox::Update::event(muqun_gateway::agents::AgentDomainEvent::TimelineUpsert {
        asid: AgentSessionId("coder-21".into()),
        items,
        groups: vec![],
        seq,
    })
}

/// A read of `coder-21`'s whole timeline, as of `seq`; `refresh` for the
/// warm open's second read.
fn coder_read(
    timeline: Vec<muqun_gateway::agents::TimelineItem>,
    seq: u64,
    refresh: bool,
) -> crate::model::inbox::Update {
    let info: AgentSessionInfo = serde_json::from_value(serde_json::json!({
        "asid": "coder-21", "agent_id": "claude", "title": "coder",
        "status": "busy", "directory": "/tmp/repo", "updated_ms": 1
    }))
    .unwrap();
    let snapshot = Box::new(muqun_gateway::agents::ports::AgentSessionSnapshot {
        info,
        timeline,
        permissions: vec![],
        forms: vec![],
        inbox: vec![],
        seq,
    });
    if refresh {
        crate::model::inbox::Update::SnapshotRefresh(snapshot)
    } else {
        crate::model::inbox::Update::Snapshot(snapshot)
    }
}

fn ids(s: &UiState) -> Vec<String> {
    s.timelines["coder-21"]
        .items
        .iter()
        .map(|i| i.id.clone())
        .collect()
}

/// A Shepherd start answers after its prompt went out, so the first rows
/// streamed before the Desktop knew the session: adopting it reads the
/// timeline once, the first message meets its row and stays on top, and
/// rows streaming in around that read are neither lost nor doubled.
#[test]
fn adopted_shepherd_start_reads_its_timeline_and_keeps_the_first_message_on_top() {
    let goal = "Tidy the release notes";
    let mut s = adopt_shepherd_start(goal);

    let user = || {
        row(
            "u1",
            "user",
            &format!(
                "{goal}\n\nShepherd Lead mode — You are the Architect, Dispatcher & Reviewer."
            ),
            1,
        )
    };
    // Rows that streamed in while the read was on its way: one the read
    // also holds, one newer than it, and a row the read holds in an older
    // version (a call that was running at the read and finished after).
    s.apply_updates(vec![upsert(
        vec![
            row("a1", "assistant", "Looking", 3),
            row("t1", "assistant", "Tool finished", 6),
            row("a2", "assistant", "Edited notes", 5),
        ],
        6,
    )]);
    s.apply_updates(vec![coder_read(
        vec![
            user(),
            row("a1", "assistant", "Looking", 3),
            row("t1", "assistant", "Tool running", 2),
        ],
        4,
        false,
    )]);
    assert!(
        s.echoes_of("coder-21").is_empty(),
        "the first message met its row"
    );
    assert_eq!(ids(&s), ["u1", "a1", "t1", "a2"]);
    assert_eq!(s.timelines["coder-21"].items[0].role, TimelineRole::User);
    assert!(matches!(
        &s.timelines["coder-21"].items[2].part,
        AgentPart::Text { text } if text == "Tool finished"
    ));

    // Rows after the read: an update replaces its row, a new one follows.
    s.apply_updates(vec![upsert(
        vec![
            row("a1", "assistant", "Looked", 6),
            row("a3", "assistant", "Done", 7),
        ],
        7,
    )]);
    assert_eq!(ids(&s), ["u1", "a1", "t1", "a2", "a3"]);
    assert!(matches!(
        &s.timelines["coder-21"].items[1].part,
        AgentPart::Text { text } if text == "Looked"
    ));

    // The warm open reads the session again after waking it; a row newer
    // than that second read survives it too.
    let read_so_far = || {
        vec![
            user(),
            row("a1", "assistant", "Looked", 6),
            row("t1", "assistant", "Tool finished", 6),
            row("a2", "assistant", "Edited notes", 5),
            row("a3", "assistant", "Done", 7),
        ]
    };
    s.apply_updates(vec![upsert(vec![row("a4", "assistant", "Tests", 9)], 9)]);
    s.apply_updates(vec![coder_read(read_so_far(), 8, true)]);
    assert_eq!(ids(&s), ["u1", "a1", "t1", "a2", "a3", "a4"]);

    // A later, ordinary read is a plain snapshot again.
    s.apply_updates(vec![upsert(vec![row("a5", "assistant", "Late", 12)], 12)]);
    let mut later = read_so_far();
    later.push(row("a4", "assistant", "Tests", 9));
    s.apply_updates(vec![coder_read(later, 11, false)]);
    assert_eq!(ids(&s), ["u1", "a1", "t1", "a2", "a3", "a4"]);
}

/// A read that fails ends the adoption: a later ordinary read of the
/// session is a plain snapshot, as for any session.
#[test]
fn a_failed_adoption_read_leaves_later_reads_ordinary() {
    let mut s = adopt_shepherd_start("Tidy the release notes");
    s.apply_updates(vec![upsert(vec![row("a2", "assistant", "Stale", 5)], 5)]);
    s.apply_updates(vec![crate::model::inbox::Update::SessionOpenFailed {
        asid: "coder-21".into(),
        message: "timed out".into(),
    }]);
    s.apply_updates(vec![coder_read(
        vec![row("u1", "user", "Tidy", 1)],
        2,
        false,
    )]);
    assert_eq!(ids(&s), ["u1"]);
}

#[test]
fn conversational_followups_bypass_mao_orchestration_creation() {
    for q in [
        "你改了什么？ 为什么现在发消息明明发出去了还显示发送中",
        "还差哪些没有好的？ 你改了什么今天",
        "权限管理做哪里了",
        "那具体来说要怎样做？ 会不会把项目搞烂了",
        "每个消息都走一遍流程么？？",
        "what changed in this commit?",
    ] {
        assert!(
            is_conversational_query(q),
            "expected conversational query to bypass MAO: {q}"
        );
    }
    for cmd in [
        "修复 warm_agent 目录校验并补单测",
        "帮我把这个按钮改一下，改成双行布局",
        "把好了的card 移到 review里面",
        "Implement rate limiting for /api/search",
    ] {
        assert!(
            !is_conversational_query(cmd),
            "expected actionable task to remain eligible for MAO: {cmd}"
        );
    }
}

fn shepherd_entry(agent: &str, model: &str, effort: Option<&str>) -> MaoRoleConfig {
    MaoRoleConfig {
        agent: agent.into(),
        model: Some(ModelRef {
            provider_id: "prov".into(),
            model_id: model.into(),
            variant: effort.map(str::to_string),
        }),
        machine: None,
    }
}

fn gateway_ui() -> (UiState, crate::model::commands::CommandReceiver) {
    let (tx, rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.demo = false;
    s.hub_label = "This computer".into();
    (s, rx)
}

/// The settings requests sent since the last call, with their tickets.
fn settings_requests(
    rx: &mut crate::model::commands::CommandReceiver,
) -> Vec<(u64, crate::hub::OrchestrationRequest)> {
    let mut out = Vec::new();
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            ticket, request, ..
        } = cmd
        {
            if matches!(
                request,
                crate::hub::OrchestrationRequest::SettingsRead
                    | crate::hub::OrchestrationRequest::SettingsWrite(_)
            ) {
                out.push((ticket, request));
            }
        }
    }
    out
}

/// The run feed (re)starts and the gateway answers the settings read
/// with `settings`; the settings requests that follow.
fn connect_with_settings(
    s: &mut UiState,
    rx: &mut crate::model::commands::CommandReceiver,
    settings: serde_json::Value,
) -> Vec<(u64, crate::hub::OrchestrationRequest)> {
    on_gateway_feed(s, "local", true);
    let (ticket, _) = settings_requests(rx)
        .into_iter()
        .find(|(_, r)| matches!(r, crate::hub::OrchestrationRequest::SettingsRead))
        .expect("the settings are read on connect");
    on_gateway_orchestration(s, "local", ticket, Ok(settings));
    settings_requests(rx)
}

fn settings_json(
    rev: u64,
    enabled: bool,
    shepherd: &[MaoRoleConfig],
    agents: &[MaoRoleConfig],
) -> serde_json::Value {
    serde_json::json!({
        "rev": rev,
        "enabled": enabled,
        "shepherd_pool": build_role_slice_json(shepherd),
        "agent_pool": build_role_slice_json(agents),
    })
}

#[test]
fn local_pools_are_sent_once_to_a_gateway_with_no_settings() {
    let (mut s, mut rx) = gateway_ui();
    let lead = shepherd_entry("codex", "gpt-6", Some("high"));
    s.cfg.ui.mao.enabled = true;
    s.cfg.ui.mao.shepherd_pool = vec![lead.clone()];

    let sent = connect_with_settings(&mut s, &mut rx, settings_json(0, false, &[], &[]));
    let [(ticket, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice() else {
        panic!("expected exactly one settings write, got {sent:?}");
    };
    assert_eq!(
        body,
        &serde_json::json!({
            "enabled": true,
            "shepherd_pool": build_role_slice_json(std::slice::from_ref(&lead)),
            "agent_pool": [],
            "base_rev": 0,
        })
    );
    on_gateway_orchestration(
        &mut s,
        "local",
        *ticket,
        Ok(settings_json(1, true, std::slice::from_ref(&lead), &[])),
    );
    assert!(settings_requests(&mut rx).is_empty());
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![lead.clone()]);

    let again = connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(1, true, std::slice::from_ref(&lead), &[]),
    );
    assert!(again.is_empty(), "nothing is written twice: {again:?}");
}

#[test]
fn gateway_settings_replace_local_values() {
    let (mut s, mut rx) = gateway_ui();
    s.cfg.ui.mao.enabled = false;
    s.cfg.ui.mao.shepherd_pool = vec![shepherd_entry("codex", "gpt-6", Some("high"))];
    let lead = shepherd_entry("claude", "opus-9", Some("max"));
    let worker = MaoRoleConfig {
        agent: "opencode".into(),
        model: None,
        machine: Some("mini".into()),
    };

    let sent = connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(
            3,
            true,
            std::slice::from_ref(&lead),
            std::slice::from_ref(&worker),
        ),
    );
    assert!(sent.is_empty(), "no write is sent: {sent:?}");
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![lead]);
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker]);
}

#[test]
fn an_older_settings_frame_is_ignored() {
    let (mut s, mut rx) = gateway_ui();
    let held = shepherd_entry("codex", "gpt-6", None);
    let older = shepherd_entry("claude", "opus-8", None);
    let newer = shepherd_entry("claude", "opus-9", Some("high"));
    connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(5, true, std::slice::from_ref(&held), &[]),
    );

    on_gateway_settings(
        &mut s,
        "local",
        settings_json(4, false, std::slice::from_ref(&older), &[]),
    );
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![held]);

    on_gateway_settings(
        &mut s,
        "local",
        settings_json(6, false, std::slice::from_ref(&newer), &[]),
    );
    assert!(!s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![newer]);
    assert!(settings_requests(&mut rx).is_empty());
}

#[test]
fn a_refused_edit_takes_the_gateway_value() {
    let (mut s, mut rx) = gateway_ui();
    let held = shepherd_entry("codex", "gpt-6", None);
    let theirs = shepherd_entry("claude", "opus-9", Some("high"));
    connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(2, true, std::slice::from_ref(&held), &[]),
    );

    let mut edit = s.cfg.ui.mao.clone();
    edit.enabled = false;
    save_mao_prefs(&mut s, edit);
    assert!(
        !s.cfg.ui.mao.enabled,
        "the edit shows while it is in flight"
    );
    let sent = settings_requests(&mut rx);
    let [(ticket, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice() else {
        panic!("expected one settings write, got {sent:?}");
    };
    assert_eq!(body, &serde_json::json!({"enabled": false, "base_rev": 2}));
    let mut held_edit = s.cfg.ui.mao.clone();
    held_edit.agent_pool = vec![shepherd_entry("opencode", "glm-9", None)];
    save_mao_prefs(&mut s, held_edit);

    on_gateway_orchestration(
        &mut s,
        "local",
        *ticket,
        Ok(serde_json::json!({
            "conflict": settings_json(3, true, std::slice::from_ref(&theirs), &[])
        })),
    );
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![theirs]);
    assert!(
        s.cfg.ui.mao.agent_pool.is_empty(),
        "the held edit is dropped"
    );
    assert!(settings_requests(&mut rx).is_empty());
    assert!(s.toasts.iter().any(|t| t.level == ToastLevel::Warning
        && t.title == "Shepherd settings were changed on another device"));

    // The gateway's state was reset: its conflict answer carries a lower
    // `rev`, and it is what the next edit builds on.
    let reset = shepherd_entry("opencode", "glm-9", None);
    let mut edit = s.cfg.ui.mao.clone();
    edit.enabled = false;
    save_mao_prefs(&mut s, edit);
    let sent = settings_requests(&mut rx);
    let [(ticket, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice() else {
        panic!("expected one settings write, got {sent:?}");
    };
    assert_eq!(body["base_rev"], 3);
    on_gateway_orchestration(
        &mut s,
        "local",
        *ticket,
        Ok(serde_json::json!({
            "conflict": settings_json(1, true, std::slice::from_ref(&reset), &[])
        })),
    );
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![reset]);
    let mut edit = s.cfg.ui.mao.clone();
    edit.enabled = false;
    save_mao_prefs(&mut s, edit);
    let sent = settings_requests(&mut rx);
    let [(_, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice() else {
        panic!("expected one settings write, got {sent:?}");
    };
    assert_eq!(body, &serde_json::json!({"enabled": false, "base_rev": 1}));
}

#[test]
fn settings_edits_go_to_the_gateway_one_at_a_time() {
    let (mut s, mut rx) = gateway_ui();
    let worker = shepherd_entry("opencode", "glm-9", None);
    connect_with_settings(&mut s, &mut rx, settings_json(4, false, &[], &[]));

    let mut edit = s.cfg.ui.mao.clone();
    edit.enabled = true;
    save_mao_prefs(&mut s, edit);
    let mut edit = s.cfg.ui.mao.clone();
    edit.agent_pool = vec![worker.clone()];
    save_mao_prefs(&mut s, edit);
    let sent = settings_requests(&mut rx);
    let [(first, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice() else {
        panic!("expected one settings write in flight, got {sent:?}");
    };
    assert_eq!(body, &serde_json::json!({"enabled": true, "base_rev": 4}));
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker.clone()]);

    // The gateway's own frame for the first write comes before its answer.
    on_gateway_settings(&mut s, "local", settings_json(5, true, &[], &[]));
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker.clone()]);
    on_gateway_orchestration(
        &mut s,
        "local",
        *first,
        Ok(settings_json(5, true, &[], &[])),
    );
    let sent = settings_requests(&mut rx);
    let [(second, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice() else {
        panic!("expected the held edit to follow, got {sent:?}");
    };
    assert_eq!(
        body,
        &serde_json::json!({
            "agent_pool": build_role_slice_json(std::slice::from_ref(&worker)),
            "base_rev": 5,
        })
    );
    on_gateway_orchestration(
        &mut s,
        "local",
        *second,
        Ok(settings_json(6, true, &[], std::slice::from_ref(&worker))),
    );
    assert!(settings_requests(&mut rx).is_empty());
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker]);
}

#[test]
fn a_held_settings_edit_follows_its_gateway_after_switching_computers() {
    let (mut s, mut rx) = gateway_ui();
    let worker = shepherd_entry("opencode", "glm-9", None);
    connect_with_settings(&mut s, &mut rx, settings_json(4, false, &[], &[]));
    let writes = |rx: &mut crate::model::commands::CommandReceiver| {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                computer,
                ticket,
                request,
            } = cmd
            {
                out.push((computer, ticket, request));
            }
        }
        out
    };

    let mut edit = s.cfg.ui.mao.clone();
    edit.enabled = true;
    save_mao_prefs(&mut s, edit);
    let mut edit = s.cfg.ui.mao.clone();
    edit.agent_pool = vec![worker.clone()];
    save_mao_prefs(&mut s, edit);
    let sent = writes(&mut rx);
    let [(_, first, crate::hub::OrchestrationRequest::SettingsWrite(_))] = sent.as_slice() else {
        panic!("expected one settings write in flight, got {sent:?}");
    };

    s.cfg.current_computer = "mini".into();
    on_gateway_orchestration(
        &mut s,
        "local",
        *first,
        Ok(settings_json(5, true, &[], &[])),
    );
    let sent = writes(&mut rx);
    let [(target, second, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice()
    else {
        panic!("expected the held edit to follow, got {sent:?}");
    };
    assert_eq!(target, "local");
    assert_eq!(
        body,
        &serde_json::json!({
            "agent_pool": build_role_slice_json(std::slice::from_ref(&worker)),
            "base_rev": 5,
        })
    );

    // The answer comes back while another computer is shown.
    on_gateway_orchestration(
        &mut s,
        "mini",
        *second,
        Ok(settings_json(6, true, &[], std::slice::from_ref(&worker))),
    );
    assert!(writes(&mut rx).is_empty());

    s.cfg.current_computer = "local".into();
    let mut edit = s.cfg.ui.mao.clone();
    edit.enabled = false;
    save_mao_prefs(&mut s, edit);
    let sent = writes(&mut rx);
    let [(target, _, crate::hub::OrchestrationRequest::SettingsWrite(body))] = sent.as_slice()
    else {
        panic!("expected the next edit to be sent at once, got {sent:?}");
    };
    assert_eq!(target, "local");
    assert_eq!(body, &serde_json::json!({"enabled": false, "base_rev": 6}));
}

#[test]
fn another_clients_frame_does_not_wipe_an_edit_in_flight() {
    let (mut s, mut rx) = gateway_ui();
    let mine = shepherd_entry("codex", "gpt-6", Some("high"));
    let theirs = shepherd_entry("opencode", "glm-9", None);
    connect_with_settings(&mut s, &mut rx, settings_json(2, false, &[], &[]));

    let mut edit = s.cfg.ui.mao.clone();
    edit.shepherd_pool = vec![mine.clone()];
    save_mao_prefs(&mut s, edit);
    assert_eq!(settings_requests(&mut rx).len(), 1);

    on_gateway_settings(
        &mut s,
        "local",
        settings_json(3, true, &[], std::slice::from_ref(&theirs)),
    );
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![mine]);
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![theirs]);
}

#[test]
fn another_computers_gateway_leaves_the_settings_local() {
    let (mut s, mut rx) = gateway_ui();
    let lead = shepherd_entry("codex", "gpt-6", Some("high"));
    let worker = shepherd_entry("opencode", "glm-9", None);
    connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(
            2,
            true,
            std::slice::from_ref(&lead),
            std::slice::from_ref(&worker),
        ),
    );
    s.cfg.current_computer = "mini".into();

    on_gateway_feed(&mut s, "mini", true);
    assert!(settings_requests(&mut rx).is_empty());

    on_gateway_settings(&mut s, "mini", settings_json(9, false, &[], &[]));
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![lead]);
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker]);

    assert!(dispatch_gateway_start(
        &mut s,
        "new-9",
        9,
        "Fix it",
        "/tmp",
        "codex",
        None,
        None,
        None,
        &[],
    ));
    let mut body = None;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            request: crate::hub::OrchestrationRequest::Start(payload),
            ..
        } = cmd
        {
            body = Some(payload);
        }
    }
    let body = body.expect("expected an orchestration start");
    assert!(body.get("shepherd_pool").is_some(), "{body}");
    assert!(body.get("agent_pool").is_some(), "{body}");
}

#[test]
fn an_edit_while_another_computer_is_shown_goes_to_this_computers_gateway() {
    let (mut s, mut rx) = gateway_ui();
    let worker = shepherd_entry("opencode", "glm-9", None);
    let mut gateway = settings_json(2, true, &[], &[]);
    connect_with_settings(&mut s, &mut rx, gateway.clone());
    s.cfg.current_computer = "mini".into();

    let mut edit = s.cfg.ui.mao.clone();
    edit.agent_pool = vec![worker.clone()];
    save_mao_prefs(&mut s, edit);
    let writes = serve_this_computers_gateway(&mut s, &mut rx, &mut gateway);
    assert_eq!(
        writes,
        vec![serde_json::json!({
            "agent_pool": build_role_slice_json(std::slice::from_ref(&worker)),
            "base_rev": 2,
        })]
    );

    // Back on this computer, a fresh read shows what the gateway holds.
    s.cfg.current_computer = "local".into();
    assert!(connect_with_settings(&mut s, &mut rx, gateway).is_empty());
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker]);
}

/// Answer the settings requests sent so far as this computer's gateway
/// holding `gateway` would, until none is left; the writes it received.
/// Any settings request to another computer fails the test.
fn serve_this_computers_gateway(
    s: &mut UiState,
    rx: &mut crate::model::commands::CommandReceiver,
    gateway: &mut serde_json::Value,
) -> Vec<serde_json::Value> {
    let mut writes = Vec::new();
    loop {
        let mut answered = false;
        while let Ok(cmd) = rx.try_recv() {
            let Command::Orchestration {
                computer,
                ticket,
                request,
            } = cmd
            else {
                continue;
            };
            let answer = match request {
                crate::hub::OrchestrationRequest::SettingsRead => gateway.clone(),
                crate::hub::OrchestrationRequest::SettingsWrite(body) => {
                    writes.push(body.clone());
                    if body["base_rev"] == gateway["rev"] {
                        for key in SETTINGS_KEYS {
                            if let Some(value) = body.get(key) {
                                gateway[key] = value.clone();
                            }
                        }
                        gateway["rev"] = serde_json::json!(gateway["rev"].as_u64().unwrap() + 1);
                        gateway.clone()
                    } else {
                        serde_json::json!({ "conflict": gateway.clone() })
                    }
                }
                _ => continue,
            };
            assert_eq!(computer, "local", "settings went to another computer");
            on_gateway_orchestration(s, &computer, ticket, Ok(answer));
            answered = true;
        }
        if !answered {
            return writes;
        }
    }
}

#[test]
fn an_edit_made_before_the_settings_were_read_goes_out_on_the_rev_read() {
    let (mut s, mut rx) = gateway_ui();
    s.cfg.current_computer = "mini".into();
    let lead = shepherd_entry("codex", "gpt-6", Some("high"));
    let worker = shepherd_entry("opencode", "glm-9", None);
    let mut gateway = settings_json(3, true, std::slice::from_ref(&lead), &[]);

    let mut edit = s.cfg.ui.mao.clone();
    edit.agent_pool = vec![worker.clone()];
    save_mao_prefs(&mut s, edit);
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker.clone()]);
    let writes = serve_this_computers_gateway(&mut s, &mut rx, &mut gateway);
    assert_eq!(
        writes,
        vec![serde_json::json!({
            "agent_pool": build_role_slice_json(std::slice::from_ref(&worker)),
            "base_rev": 3,
        })]
    );
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![lead]);
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker.clone()]);

    // A gateway that never had settings gets the edit with the seed.
    let (mut s, mut rx) = gateway_ui();
    s.cfg.current_computer = "mini".into();
    let mut gateway = settings_json(0, false, &[], &[]);
    let mut edit = s.cfg.ui.mao.clone();
    edit.agent_pool = vec![worker.clone()];
    save_mao_prefs(&mut s, edit);
    let writes = serve_this_computers_gateway(&mut s, &mut rx, &mut gateway);
    let [seed] = writes.as_slice() else {
        panic!("expected one seed write, got {writes:?}");
    };
    assert_eq!(seed["base_rev"], 0);
    assert_eq!(
        seed["agent_pool"],
        serde_json::json!(build_role_slice_json(std::slice::from_ref(&worker)))
    );
    assert_eq!(s.cfg.ui.mao.agent_pool, vec![worker]);
}

#[test]
fn a_read_sent_before_a_taken_write_answer_is_ignored() {
    let (mut s, mut rx) = gateway_ui();
    connect_with_settings(&mut s, &mut rx, settings_json(2, false, &[], &[]));
    let read = |s: &mut UiState, rx: &mut crate::model::commands::CommandReceiver| {
        on_gateway_feed(s, "local", true);
        settings_requests(rx)
            .into_iter()
            .find(|(_, r)| matches!(r, crate::hub::OrchestrationRequest::SettingsRead))
            .expect("a settings read")
            .0
    };

    let old_read = read(&mut s, &mut rx);
    let mut edit = s.cfg.ui.mao.clone();
    edit.enabled = true;
    save_mao_prefs(&mut s, edit);
    let [(write, _)] = settings_requests(&mut rx)[..] else {
        panic!("expected one settings write");
    };
    on_gateway_orchestration(&mut s, "local", write, Ok(settings_json(3, true, &[], &[])));
    on_gateway_orchestration(
        &mut s,
        "local",
        old_read,
        Ok(settings_json(2, false, &[], &[])),
    );
    assert!(s.cfg.ui.mao.enabled);
    assert_eq!(s.orchestration.settings[SETTINGS_GATEWAY].rev, 3);

    // A read sent later wins even with a lower `rev` (a reset database).
    let fresh_read = read(&mut s, &mut rx);
    on_gateway_orchestration(
        &mut s,
        "local",
        fresh_read,
        Ok(settings_json(1, false, &[], &[])),
    );
    assert!(!s.cfg.ui.mao.enabled);
    assert_eq!(s.orchestration.settings[SETTINGS_GATEWAY].rev, 1);
}

#[test]
fn a_settings_edit_the_gateway_never_got_restores_the_previous_value() {
    let (mut s, mut rx) = gateway_ui();
    let held = shepherd_entry("codex", "gpt-6", None);
    connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(2, true, std::slice::from_ref(&held), &[]),
    );

    let mut edit = s.cfg.ui.mao.clone();
    edit.shepherd_pool.clear();
    save_mao_prefs(&mut s, edit);
    let sent = settings_requests(&mut rx);
    let [(ticket, _)] = sent.as_slice() else {
        panic!("expected one settings write, got {sent:?}");
    };
    on_gateway_orchestration(
        &mut s,
        "local",
        *ticket,
        Err(crate::hub::OrchestrationError {
            message: "the gateway did not answer".into(),
            uncertain: true,
            unsupported: false,
        }),
    );
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![held.clone()]);
    assert!(settings_requests(&mut rx).is_empty());

    // The gateway applied the edit and said so before the answer was lost.
    let mut edit = s.cfg.ui.mao.clone();
    edit.shepherd_pool.clear();
    save_mao_prefs(&mut s, edit);
    let sent = settings_requests(&mut rx);
    let [(ticket, _)] = sent.as_slice() else {
        panic!("expected one settings write, got {sent:?}");
    };
    on_gateway_settings(&mut s, "local", settings_json(3, true, &[], &[]));
    on_gateway_orchestration(
        &mut s,
        "local",
        *ticket,
        Err(crate::hub::OrchestrationError {
            message: "the gateway did not answer".into(),
            uncertain: true,
            unsupported: false,
        }),
    );
    assert!(s.cfg.ui.mao.shepherd_pool.is_empty());
}

#[test]
fn a_gateway_without_settings_keeps_pools_local_and_in_the_start_body() {
    let (mut s, mut rx) = gateway_ui();
    let lead = shepherd_entry("codex", "gpt-6", Some("high"));
    let refused = |unsupported: bool| crate::hub::OrchestrationError {
        message: "This Gateway needs the Shepherd settings update".into(),
        uncertain: false,
        unsupported,
    };
    let read_refused = |s: &mut UiState,
                        rx: &mut crate::model::commands::CommandReceiver,
                        err: crate::hub::OrchestrationError| {
        on_gateway_feed(s, "local", true);
        let (ticket, _) = settings_requests(rx)
            .into_iter()
            .find(|(_, r)| matches!(r, crate::hub::OrchestrationRequest::SettingsRead))
            .expect("the settings are read on connect");
        on_gateway_orchestration(s, "local", ticket, Err(err));
    };
    let start_pools = |s: &mut UiState, rx: &mut crate::model::commands::CommandReceiver| {
        assert!(dispatch_gateway_start(
            s,
            "new-8",
            8,
            "Fix it",
            "/tmp",
            "codex",
            None,
            None,
            None,
            &[],
        ));
        let mut body = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::Start(payload),
                ..
            } = cmd
            {
                body = Some(payload);
            }
        }
        body.expect("expected an orchestration start")
            .get("shepherd_pool")
            .is_some()
    };

    read_refused(&mut s, &mut rx, refused(true));
    let mut edit = s.cfg.ui.mao.clone();
    edit.shepherd_pool = vec![lead.clone()];
    save_mao_prefs(&mut s, edit);
    assert!(settings_requests(&mut rx).is_empty());
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![lead.clone()]);
    assert!(start_pools(&mut s, &mut rx));

    // A gateway that held settings and lost them after an update.
    connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(4, true, std::slice::from_ref(&lead), &[]),
    );
    assert!(!start_pools(&mut s, &mut rx));
    read_refused(&mut s, &mut rx, refused(false));
    assert!(!start_pools(&mut s, &mut rx), "a passing refusal keeps it");
    read_refused(&mut s, &mut rx, refused(true));
    assert!(start_pools(&mut s, &mut rx));
}

#[test]
fn start_body_leaves_pools_to_the_gateway() {
    let start_body = |s: &mut UiState, rx: &mut crate::model::commands::CommandReceiver| {
        assert!(dispatch_gateway_start(
            s,
            "new-7",
            7,
            "Refactor auth middleware",
            "/tmp",
            "codex",
            None,
            None,
            None,
            &[],
        ));
        let mut body = None;
        while let Ok(cmd) = rx.try_recv() {
            if let Command::Orchestration {
                request: crate::hub::OrchestrationRequest::Start(payload),
                ..
            } = cmd
            {
                body = Some(payload);
            }
        }
        body.expect("expected an orchestration start")
    };
    let lead = shepherd_entry("codex", "gpt-6", Some("high"));
    let worker = shepherd_entry("opencode", "glm-9", None);

    let (mut s, mut rx) = gateway_ui();
    s.cfg.ui.mao.shepherd_pool = vec![lead.clone()];
    s.cfg.ui.mao.agent_pool = vec![worker.clone()];
    let body = start_body(&mut s, &mut rx);
    assert!(body.get("shepherd_pool").is_some());
    assert!(body.get("agent_pool").is_some());

    // A gateway still at `rev` 0 (the seed failed) would use empty pools.
    let seed = connect_with_settings(&mut s, &mut rx, settings_json(0, false, &[], &[]));
    let [(ticket, _)] = seed.as_slice() else {
        panic!("expected the seed write, got {seed:?}");
    };
    on_gateway_orchestration(
        &mut s,
        "local",
        *ticket,
        Err(crate::hub::OrchestrationError {
            message: "bad request".into(),
            uncertain: false,
            unsupported: false,
        }),
    );
    assert_eq!(s.cfg.ui.mao.shepherd_pool, vec![lead.clone()]);
    let body = start_body(&mut s, &mut rx);
    assert!(body.get("shepherd_pool").is_some(), "{body}");
    assert!(body.get("agent_pool").is_some(), "{body}");

    let (mut s, mut rx) = gateway_ui();
    connect_with_settings(
        &mut s,
        &mut rx,
        settings_json(
            2,
            true,
            std::slice::from_ref(&lead),
            std::slice::from_ref(&worker),
        ),
    );
    let body = start_body(&mut s, &mut rx);
    assert!(body.get("shepherd_pool").is_none(), "{body}");
    assert!(body.get("agent_pool").is_none(), "{body}");
    assert!(body.get("reviewer").is_some());

    // Another computer's gateway gets this computer's pools even when
    // both are empty, so its own stored pools do not apply.
    let (mut s, mut rx) = gateway_ui();
    s.cfg.current_computer = "mini".into();
    let body = start_body(&mut s, &mut rx);
    assert_eq!(body["shepherd_pool"], serde_json::json!([]), "{body}");
    assert_eq!(body["agent_pool"], serde_json::json!([]), "{body}");
    // This computer's gateway without settings: empty pools stay out.
    s.cfg.current_computer = "local".into();
    let body = start_body(&mut s, &mut rx);
    assert!(body.get("shepherd_pool").is_none(), "{body}");
    assert!(body.get("agent_pool").is_none(), "{body}");
}

#[test]
fn model_and_effort_survive_the_round_trip() {
    let entries = vec![
        MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-6".into(),
                variant: Some("xhigh".into()),
            }),
            machine: Some("mini".into()),
        },
        MaoRoleConfig {
            agent: "claude".into(),
            model: None,
            machine: None,
        },
    ];
    assert_eq!(
        parse_role_slice_json(&build_role_slice_json(&entries)),
        entries
    );
}

#[test]
fn dispatch_gateway_start_includes_user_agent_pool_and_auto_failover() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "gateway".into();
    s.cfg.ui.mao.auto_failover = true;
    s.cfg.ui.mao.agent_pool = vec![
        MaoRoleConfig {
            agent: "claude".into(),
            model: Some(ModelRef {
                provider_id: "anthropic".into(),
                model_id: "claude-opus-4-6".into(),
                variant: Some("high".into()),
            }),
            machine: None,
        },
        MaoRoleConfig {
            agent: "codex".into(),
            model: Some(ModelRef {
                provider_id: "openai".into(),
                model_id: "gpt-5.6".into(),
                variant: None,
            }),
            machine: Some("mini".into()),
        },
    ];

    assert!(dispatch_gateway_start(
        &mut s,
        "new-99",
        99,
        "Refactor auth middleware",
        "/tmp",
        "claude",
        None,
        None,
        None,
        &[],
    ));
    let mut body = None;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            request: crate::hub::OrchestrationRequest::Start(payload),
            ..
        } = cmd
        {
            body = Some(payload);
        }
    }
    let body = body.expect("expected orchestration start command");
    assert_eq!(body["auto_failover"], true);
    let pool = body["agent_pool"].as_array().expect("agent_pool array");
    assert_eq!(pool.len(), 2);
    assert_eq!(pool[0]["agent"], "claude");
    assert_eq!(pool[0]["model"], "anthropic/claude-opus-4-6");
    assert_eq!(pool[0]["variant"], "high");
    assert_eq!(pool[1]["agent"], "codex");
    assert_eq!(pool[1]["machine"], "mini");
}

#[test]
fn merge_gateway_run_reflects_active_failover_coder_and_step() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let raw = serde_json::json!({
        "id": "o_fo_1",
        "created_ms": 1000,
        "request": {
            "goal": "Implement pool",
            "cwd": "/tmp",
            "coordinator": "claude",
            "reviewer": { "agent": "codex" }
        },
        "state": {
            "mao_phase": "coding",
            "round": 1,
            "max_rounds": 2,
            "coder_asid": "codex-fo-asid",
            "active_coder": { "agent": "codex", "model": "openai/gpt-5.6" },
            "failover_count": 1,
            "steps": [
                {
                    "kind": "failover",
                    "round": 1,
                    "title": "Auto-switched Coder: claude → codex (openai/gpt-5.6)",
                    "detail": "rate limit reached",
                    "status": "warning",
                    "time_ms": 1001
                }
            ]
        }
    });
    assert!(merge_gateway_run(&mut s, "local", &raw, None).is_some());
    let run = s.orchestration.runs.last().unwrap();
    assert_eq!(run.coder.agent, "codex");
    assert_eq!(
        run.coder.model.as_ref().map(|m| m.model_id.as_str()),
        Some("gpt-5.6")
    );
    assert_eq!(run.steps[0].kind, MaoStepKind::Failover);
}

#[test]
fn session_mao_toggle_off_persists_across_gateway_sync_and_reopen() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.agents = vec![test_agent("claude", "Claude"), test_agent("codex", "Codex")];
    s.selected = Some("sess-keep-off".into());

    // Turn ON for this session -> persisted in session_overrides.
    toggle_enabled(&mut s, Slot::Session);
    assert!(is_slot_enabled(&s, Slot::Session));
    assert_eq!(
        s.cfg.ui.mao.session_overrides.get("sess-keep-off"),
        Some(&true)
    );

    // Turn OFF for this session -> persisted as false.
    toggle_enabled(&mut s, Slot::Session);
    assert!(!is_slot_enabled(&s, Slot::Session));
    assert_eq!(
        s.cfg.ui.mao.session_overrides.get("sess-keep-off"),
        Some(&false)
    );

    // Gateway syncs an active or historical run for this session -> must NOT re-enable it!
    let gw_run = serde_json::json!({
        "id": "o_hist_1",
        "created_ms": 1000,
        "request": {
            "goal": "Earlier task",
            "cwd": "/tmp",
            "coordinator": "claude",
            "reviewer": { "agent": "codex" }
        },
        "state": {
            "mao_phase": "coding",
            "round": 1,
            "max_rounds": 2,
            "coder_asid": "sess-keep-off",
            "steps": []
        }
    });
    assert!(merge_gateway_run(&mut s, "local", &gw_run, None).is_some());
    assert!(
        !is_slot_enabled(&s, Slot::Session),
        "Gateway sync must never flip a user-disabled session back to enabled"
    );

    // Switching to another session and coming back keeps it OFF.
    s.selected = Some("sess-other".into());
    assert!(!is_slot_enabled(&s, Slot::Session));
    s.selected = Some("sess-keep-off".into());
    assert!(!is_slot_enabled(&s, Slot::Session));
}

#[test]
fn session_custom_mao_config_overrides_global_without_affecting_other_sessions() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "gateway".into();
    s.agents = vec![
        test_agent("claude", "Claude"),
        test_agent("codex", "Codex"),
        test_agent("antigravity", "Antigravity"),
    ];
    // Global defaults: reviewer = codex, max_rounds = 2, auto_failover = true.
    s.cfg.ui.mao.reviewer = Some(MaoRoleConfig {
        agent: "codex".into(),
        model: None,
        machine: None,
    });
    s.cfg.ui.mao.max_rounds = 2;
    s.cfg.ui.mao.auto_failover = true;

    // Both Session A and Session B inherit global defaults initially.
    assert_eq!(
        effective_reviewer_for(&s, "claude", Some("sess-a")).agent,
        "codex"
    );
    assert_eq!(effective_max_rounds(&s, Some("sess-a")), 2);
    assert!(effective_auto_failover(&s, Some("sess-a")));

    // Customize ONLY Session A via Slot::Session.
    s.selected = Some("sess-a".into());
    set_reviewer_agent(&mut s, MaoMenuAnchor::SessionComposer, "antigravity".into());
    set_max_rounds(&mut s, MaoMenuAnchor::SessionComposer, 4);
    toggle_auto_failover(&mut s, MaoMenuAnchor::SessionComposer);

    // Session A uses its own overrides; global & Session B are untouched!
    assert!(has_session_config_override(&s, Some("sess-a")));
    assert!(!has_session_config_override(&s, Some("sess-b")));
    assert_eq!(
        effective_reviewer_for(&s, "claude", Some("sess-a")).agent,
        "antigravity"
    );
    assert_eq!(effective_max_rounds(&s, Some("sess-a")), 4);
    assert!(!effective_auto_failover(&s, Some("sess-a")));

    assert_eq!(
        s.cfg.ui.mao.reviewer.as_ref().map(|r| r.agent.as_str()),
        Some("codex")
    );
    assert_eq!(s.cfg.ui.mao.max_rounds, 2);
    assert!(s.cfg.ui.mao.auto_failover);
    assert_eq!(
        effective_reviewer_for(&s, "claude", Some("sess-b")).agent,
        "codex"
    );
    assert_eq!(effective_max_rounds(&s, Some("sess-b")), 2);
    assert!(effective_auto_failover(&s, Some("sess-b")));

    // Gateway dispatch for Session A carries Session A's custom config.
    assert!(dispatch_gateway_start(
        &mut s,
        "sess-a",
        101,
        "Task on A",
        "/tmp",
        "claude",
        None,
        None,
        Some("sess-a"),
        &[],
    ));
    let mut body_a = None;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            request: crate::hub::OrchestrationRequest::Start(payload),
            ..
        } = cmd
        {
            body_a = Some(payload);
        }
    }
    let body_a = body_a.expect("dispatch payload for A");
    assert_eq!(body_a["reviewer"]["agent"], "antigravity");
    assert_eq!(body_a["max_review_rounds"], 4);
    assert_eq!(body_a["auto_failover"], false);

    // Resetting Session A restores global inheritance.
    reset_session_mao_config(&mut s, MaoMenuAnchor::SessionComposer);
    assert!(!has_session_config_override(&s, Some("sess-a")));
    assert_eq!(
        effective_reviewer_for(&s, "claude", Some("sess-a")).agent,
        "codex"
    );
    assert_eq!(effective_max_rounds(&s, Some("sess-a")), 2);
    assert!(effective_auto_failover(&s, Some("sess-a")));
}

#[test]
fn agent_default_failover_does_not_leak_original_model_and_adopts_fallback_session() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "gateway".into();
    s.selected = Some("existing-claude-1".into());
    s.echo_sent("existing-claude-1", 44, "Fix bug".into(), &[], None);
    s.orchestration
        .gateway_start_tokens
        .insert(700, ("existing-claude-1".into(), 44));

    // Pre-dispatch failover switched from claude (with explicit model) to codex (agent default).
    let payload = serde_json::json!({
        "run": {
            "id": "o_fo_default_1",
            "created_ms": 2000,
            "request": {
                "goal": "Fix bug",
                "cwd": "/tmp",
                "coordinator": "claude",
                "model": "anthropic/claude-opus-4-6",
                "variant": "high",
                "machine": "mini",
                "reviewer": { "agent": "antigravity" }
            },
            "state": {
                "mao_phase": "coding",
                "round": 1,
                "max_rounds": 2,
                "coder_asid": "codex-fallback-2",
                "active_coder": { "agent": "codex" },
                "failover_count": 1,
                "steps": []
            }
        },
        "coder": {
            "agent": "codex",
            "asid": "codex-fallback-2"
        }
    });
    on_gateway_orchestration(&mut s, "local", 700, Ok(payload));

    // 1. Coder role must NOT inherit claude's model/variant/machine!
    let run = s.orchestration.runs.last().unwrap();
    assert_eq!(run.coder.agent, "codex");
    assert!(run.coder.model.is_none());
    assert!(run.coder.machine.is_none());

    // 2. Existing session failover created a new session stub and focused it!
    assert!(s.session_by_id("codex-fallback-2").is_some());
    assert_eq!(s.selected.as_deref(), Some("codex-fallback-2"));
}

#[test]
fn orchestration_preserves_original_session_title_while_allowing_manual_rename() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "gateway".into();
    s.sessions
        .push(test_session("orig-1", "claude", "我的原始会话标题"));
    s.selected = Some("orig-1".into());
    toggle_enabled(&mut s, Slot::Session);

    assert!(dispatch_gateway_start(
        &mut s,
        "orig-1",
        12,
        "帮我修一下样式",
        "/tmp",
        "claude",
        None,
        None,
        Some("orig-1"),
        &[],
    ));

    // Agent/backend tries to overwrite the session title during MAO rework.
    s.merge_sessions(vec![test_session(
        "orig-1",
        "claude",
        "[MAO Automated Rework · Round 2/2] 帮我修一下样式",
    )]);
    assert_eq!(
        s.session_by_id("orig-1").map(|i| i.title.as_str()),
        Some("我的原始会话标题")
    );

    // Explicit manual user rename still updates the preserved title cleanly.
    on_user_renamed_session(&mut s, "orig-1", "手动改的新标题");
    s.merge_sessions(vec![test_session("orig-1", "claude", "任何自动生成标题")]);
    assert_eq!(
        s.session_by_id("orig-1").map(|i| i.title.as_str()),
        Some("手动改的新标题")
    );
}

#[test]
fn signal_cascade_session_grouping_hidden_children_advisor_and_selective_rework() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.hub_label = "gateway".into();
    s.agents = vec![
        test_agent("claude", "Claude"),
        test_agent("cursor", "Cursor"),
        test_agent("codex", "Codex"),
    ];

    // 1. Two turns in the same primary session (`sess-1`) group into 1 primary session row,
    //    while internal reviewer/advisor/subtask sessions are marked hidden from Recent Sessions.
    let turn1 = serde_json::json!({
        "run": {
            "id": "o_turn_1",
            "created_ms": 1000,
            "request": {
                "goal": "First turn",
                "cwd": "/tmp/repo",
                "coordinator": "claude",
                "reviewer": { "agent": "cursor" },
                "max_review_rounds": 2
            },
            "state": {
                "mao_phase": "approved",
                "round": 1,
                "max_rounds": 2,
                "coder_asid": "sess-1",
                "reviewer_asid": "rev-1",
                "skip_review": true,
                "route_decision": {
                    "engine": "signal_cascade",
                    "action": "direct_fast",
                    "cache_warm": true,
                    "skip_review": true,
                    "chosen_agent": "claude",
                    "reason": "Warm session cache on claude · lightweight query",
                    "latency_ms": 1,
                    "candidates": [
                        { "spec": { "agent": "claude" }, "health": "healthy" },
                        { "spec": { "agent": "codex" }, "health": "exhausted", "reason": "rate limit" }
                    ]
                },
                "steps": []
            }
        },
        "subtasks": []
    });
    let turn2 = serde_json::json!({
        "run": {
            "id": "o_turn_2",
            "created_ms": 2000,
            "request": {
                "goal": "Implement lean router",
                "cwd": "/tmp/repo",
                "coordinator": "claude",
                "reviewer": { "agent": "cursor" },
                "max_review_rounds": 2
            },
            "state": {
                "mao_phase": "coding",
                "round": 1,
                "max_rounds": 2,
                "coder_asid": "sess-1",
                "reviewer_asid": "rev-2",
                "advisor_asid": "adv-2",
                "steps": []
            }
        },
        "subtasks": [
            {
                "task_id": "t_sub_1",
                "title": "Run tests",
                "goal": "cargo test",
                "kind": "delegation",
                "state": "working",
                "agent_id": "cursor",
                "asid": "sub-asid-1",
                "updated_ms": 2005
            }
        ]
    });
    on_gateway_orchestration(&mut s, "local", 1, Ok(turn1));
    on_gateway_orchestration(&mut s, "local", 2, Ok(turn2));

    let groups = s.orchestration.grouped_sessions(Filter::All);
    assert_eq!(
        groups.len(),
        1,
        "two turns in one primary session must collapse into 1 row"
    );
    assert_eq!(groups[0].0.id, "o_turn_2");
    assert_eq!(groups[0].1, 2);
    assert!(!s.orchestration.is_internal_child_session("sess-1"));
    assert!(s.orchestration.is_internal_child_session("rev-1"));
    assert!(s.orchestration.is_internal_child_session("rev-2"));
    assert!(s.orchestration.is_internal_child_session("adv-2"));
    assert!(s.orchestration.is_internal_child_session("sub-asid-1"));

    // 2. Selective findings rework excludes unchecked finding index.
    let run2 = s
        .orchestration
        .runs
        .iter_mut()
        .find(|r| r.id == "o_turn_2")
        .unwrap();
    run2.phase = MaoPhase::ChangesRequested {
        round: 1,
        feedback: "Fix issues".into(),
    };
    run2.findings = vec![
        MaoFinding {
            severity: "high".into(),
            location: "a.rs:1".into(),
            message: "Bug 1".into(),
        },
        MaoFinding {
            severity: "low".into(),
            location: "b.rs:2".into(),
            message: "Nit 2".into(),
        },
    ];
    toggle_finding_selected(&mut s, "o_turn_2", 1);
    continue_rework(&mut s, "o_turn_2");
    let mut saw_rework = false;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Orchestration {
            request:
                crate::hub::OrchestrationRequest::Rework {
                    run,
                    selected_findings,
                    ..
                },
            ..
        } = cmd
        {
            assert_eq!(run, "o_turn_2");
            assert_eq!(selected_findings, Some(vec![0]));
            saw_rework = true;
        }
    }
    assert!(saw_rework);
}

#[test]
fn universal_task_classification_dir_grouping_and_error_humanization() {
    let general = MaoRun {
        id: "o_gen".into(),
        goal: "Draft Q3 pricing plan".into(),
        findings: vec![MaoFinding {
            severity: "high".into(),
            location: "Pricing · Legacy users".into(),
            message: "Explain migration protection".into(),
        }],
        ..Default::default()
    };
    assert!(!is_code_task(&general));

    let mut code = MaoRun {
        id: "o_code".into(),
        files: [
            "desktop/locales/desktop/en.json",
            "desktop/locales/desktop/zh-CN.json",
            "desktop/locales/desktop/ja.json",
            "desktop/locales/desktop/ko.json",
            "src/orchestration/routes.rs",
        ]
        .into_iter()
        .map(|p| MaoDeliverableFile {
            path: p.into(),
            additions: 10,
            deletions: 2,
        })
        .collect(),
        ..Default::default()
    };
    assert!(is_code_task(&code));

    let groups = group_files_by_dir(&code.files);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].dir, "desktop/locales/desktop/");
    assert_eq!(groups[0].files.len(), 4);
    assert_eq!(groups[0].additions, 40);
    assert_eq!(groups[0].deletions, 8);
    assert_eq!(groups[1].dir, "src/orchestration/");
    assert_eq!(groups[1].files.len(), 1);

    code.findings.push(MaoFinding {
        severity: "high".into(),
        location: "src/orchestration/routes.rs:10".into(),
        message: "Fix".into(),
    });
    let raw =
        "Reviewer dispatch failed: no terminal session '0facb893-322a-41a5-8419-b65bcc398e2d'";
    let human = humanize_failure_reason(&code, raw, Language::En);
    assert!(
        !human.contains("0facb893"),
        "humanized message should not expose raw internal UUID: {human}"
    );
    assert!(human.contains("findings were preserved"));
}

#[test]
fn disabling_mao_plugin_gates_start_session_and_banner() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.cfg.ui.mao.enabled = true;
    s.selected = Some("s1".into());
    s.orchestration.enabled_sessions.insert("s1".into());
    s.cfg.ui.mao.session_overrides.insert("s1".into(), true);

    assert!(plugin_enabled(&s));
    assert!(is_start_enabled(&s));
    assert!(is_slot_enabled(&s, Slot::Start));
    assert!(is_slot_enabled(&s, Slot::Session));
    assert!(is_session_mao_enabled(&s, "s1"));

    s.cfg.plugins_disabled.insert("mao".into());

    assert!(!plugin_enabled(&s));
    assert!(!is_start_enabled(&s));
    assert!(!is_slot_enabled(&s, Slot::Start));
    assert!(!is_slot_enabled(&s, Slot::Session));
    assert!(!is_session_mao_enabled(&s, "s1"));

    assert!(!dispatch_gateway_start(
        &mut s,
        "new-99",
        1,
        "Fix bug",
        "/tmp/repo",
        "claude",
        None,
        None,
        None,
        &[],
    ));
    let k = Kit::neutral(true);
    assert!(session_banner(&s, &k).is_none());
}

#[test]
fn per_tile_banner_priority_grouping_and_candidate_dedup() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.selected = Some("sess-running".into());

    let done_run = MaoRun {
        id: "o_done".into(),
        coder_asid: "sess-done".into(),
        phase: MaoPhase::Approved {
            round: 1,
            summary: "ok".into(),
        },
        updated_ms: 300,
        ..Default::default()
    };
    let running_run = MaoRun {
        id: "o_run".into(),
        coder_asid: "sess-running".into(),
        phase: MaoPhase::Coding { round: 1 },
        updated_ms: 200,
        ..Default::default()
    };
    let attention_run = MaoRun {
        id: "o_attn".into(),
        coder_asid: "sess-attn".into(),
        phase: MaoPhase::ChangesRequested {
            round: 1,
            feedback: "fix".into(),
        },
        updated_ms: 100,
        ..Default::default()
    };
    s.orchestration.runs = vec![done_run, running_run, attention_run];

    // Priority order in Filter::All: Needs decision -> Running -> Completed.
    let ordered: Vec<&str> = s
        .orchestration
        .grouped_sessions(Filter::All)
        .into_iter()
        .map(|(r, _)| r.id.as_str())
        .collect();
    assert_eq!(ordered, vec!["o_attn", "o_run", "o_done"]);

    // Per-tile banner renders independently for unfocused split tile (`sess-attn`)
    // even while `s.selected` is `sess-running`.
    let k = Kit::neutral(true);
    assert!(session_banner_for(&s, &k, "sess-running", true).is_some());
    assert!(session_banner_for(&s, &k, "sess-attn", true).is_some());
    assert!(session_banner_for(&s, &k, "sess-unknown", true).is_none());

    // Candidate health strip drops bare `antigravity` when concrete models exist.
    let candidates = vec![
        MaoCandidateStatus {
            agent: "codex".into(),
            model: None,
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(75),
        },
        MaoCandidateStatus {
            agent: "antigravity".into(),
            model: None,
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(80),
        },
        MaoCandidateStatus {
            agent: "antigravity".into(),
            model: Some("antigravity/gemini-4-neon".into()),
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(80),
        },
        MaoCandidateStatus {
            agent: "antigravity".into(),
            model: Some("antigravity/gemini-4-carbon".into()),
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(80),
        },
    ];
    assert!(candidate_health_strip(&s, &k, &candidates, "test").is_some());
}

#[test]
fn quota_exhausted_session_renders_banner_and_switches_to_user_configured_fallback() {
    let (tx, mut rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    s.agents = vec![
        test_agent("claude", "Claude Code"),
        test_agent("cursor", "Cursor"),
        test_agent("codex", "Codex"),
    ];
    let mut sess = test_session("sess-q1", "claude", "Refactor auth");
    sess.directory = Some("/tmp/auth-repo".into());
    s.sessions = vec![sess];
    s.selected = Some("sess-q1".into());
    // User explicitly configured `codex` (gpt-5-codex · high) ahead of `cursor` in pool.
    s.cfg.ui.mao.agent_pool = vec![MaoRoleConfig {
        agent: "codex".into(),
        model: Some(ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-5-codex".into(),
            variant: Some("high".into()),
        }),
        machine: None,
    }];
    s.account_limits.insert(
        "claude".into(),
        Some(serde_json::json!({
            "status": "available",
            "observed_at_ms": 1,
            "ordinary_usage_allowed": false,
            "limits": []
        })),
    );

    let k = Kit::neutral(true);
    assert!(
        session_banner_for(&s, &k, "sess-q1", false).is_some(),
        "quota-exhausted ordinary session must surface 1-click switch banner"
    );

    switch_session_to_fallback(&mut s, "sess-q1");
    let mut submitted_agent = None;
    let mut submitted_model = None;
    while let Ok(cmd) = rx.try_recv() {
        if let Command::Compose(ComposeCommand::Submit {
            target: Target::New { agent, model, .. },
            deliver: Deliver::Prompt(prompt),
            ..
        }) = cmd
        {
            assert!(prompt.contains("git status"));
            submitted_agent = Some(agent);
            submitted_model = model;
        }
    }
    assert_eq!(submitted_agent.as_deref(), Some("codex"));
    assert_eq!(
        submitted_model.as_ref().map(|m| m.model_id.as_str()),
        Some("gpt-5-codex")
    );
}

#[test]
fn model_led_run_suppresses_unused_reviewer_and_recommended_setup_skips_low_quota() {
    let (tx, _rx) = crate::model::commands::channel();
    let mut s = UiState::new(tx);
    let mut agy = test_agent("antigravity", "Antigravity");
    agy.models = serde_json::from_value(serde_json::json!([
            {"id": "gemini-3.8-flash", "name": "Gemini 3.8 Flash", "providerId": "antigravity", "supportsReasoning": false, "reasoningEffortTiers": []},
            {"id": "gemini-4-carbon", "name": "Gemini 4 Carbon", "providerId": "antigravity", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]}
        ]))
        .unwrap();
    let mut codex = test_agent("codex", "Codex");
    codex.models = serde_json::from_value(serde_json::json!([
            {"id": "gpt-6.2-sol", "name": "GPT-6.2-Sol", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]},
            {"id": "gpt-6.2-astra", "name": "GPT-6.2-Astra", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "high"]},
            {"id": "gpt-6-luna", "name": "GPT-6-Luna", "providerId": "openai", "supportsReasoning": true, "reasoningEffortTiers": ["low", "medium", "high"]}
        ]))
        .unwrap();
    let mut opencode = test_agent("opencode", "OpenCode");
    opencode.models = serde_json::from_value(serde_json::json!([
            {"id": "hy4-flash", "name": "HY4 Flash", "providerId": "opencode-go", "supportsReasoning": false, "reasoningEffortTiers": []}
        ]))
        .unwrap();
    let claude = test_agent("claude", "Claude Code");
    let cursor = test_agent("cursor", "Cursor");
    s.agents = vec![agy, codex, opencode, claude, cursor];

    // Simulate Claude at 2% low quota and Cursor at 0% exhausted quota, Antigravity at 97%, Codex at 47%.
    s.account_limits.insert(
            "antigravity".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": true,
                "limits": [{"id": "antigravity-gemini", "windows": [{"id": "w1", "unit": "percent", "remaining": 97.0}]}]
            })),
        );
    s.account_limits.insert(
            "codex".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": true,
                "limits": [{"id": "codex", "windows": [{"id": "w1", "unit": "percent", "remaining": 47.0}]}]
            })),
        );
    s.account_limits.insert(
            "claude".into(),
            Some(serde_json::json!({
                "status": "available",
                "observed_at_ms": 1,
                "ordinary_usage_allowed": true,
                "limits": [{"id": "claude", "windows": [{"id": "w1", "unit": "percent", "remaining": 2.0}]}]
            })),
        );
    s.account_limits.insert(
        "cursor".into(),
        Some(serde_json::json!({
            "status": "available",
            "observed_at_ms": 1,
            "ordinary_usage_allowed": false,
            "limits": []
        })),
    );

    apply_recommended_shepherd_pools(&mut s);
    assert_eq!(s.cfg.ui.mao.shepherd_pool.len(), 2);
    assert_eq!(s.cfg.ui.mao.shepherd_pool[0].agent, "antigravity");
    assert_eq!(
        s.cfg.ui.mao.shepherd_pool[0]
            .model
            .as_ref()
            .map(|m| m.model_id.as_str()),
        Some("gemini-4-carbon")
    );
    assert_eq!(s.cfg.ui.mao.shepherd_pool[1].agent, "codex");
    assert_eq!(
        s.cfg.ui.mao.shepherd_pool[1]
            .model
            .as_ref()
            .map(|m| m.model_id.as_str()),
        Some("gpt-6.2-astra")
    );
    assert!(
        !s.cfg
            .ui
            .mao
            .agent_pool
            .iter()
            .any(|w| w.agent == "claude" || w.agent == "cursor"),
        "recommended worker pool must exclude low-quota Claude (2%) and exhausted Cursor (0%)"
    );
    assert_eq!(s.cfg.ui.mao.agent_pool[0].agent, "opencode");

    // Model-led turn with a stale weak Reviewer in `request.reviewer` must NOT render external review or scratch files.
    let raw = serde_json::json!({
        "id": "o_model_led_11",
        "created_ms": 1000,
        "request": {
            "goal": "Fix UI styles",
            "cwd": "/home/ryu/Work/muqun/gateway-desktop",
            "coordinator": "antigravity",
            "model": "antigravity/gemini-4-carbon",
            "auto_review": false,
            "reviewer": {
                "agent": "codex",
                "model": "openai/gpt-5.6-luna",
                "variant": "low"
            }
        },
        "state": {
            "mao_phase": "approved",
            "verdict": "model_led",
            "round": 1,
            "max_rounds": 2,
            "coder_asid": "sess-main-11",
            "coder_summary": "All checks passed.",
            "review_summary": "Completed by Lead Model (model-led orchestration).",
            "files": [
                {"path": "desktop/src/ui/orchestration.rs", "additions": 40, "deletions": 10},
                {"path": "/home/ryu/.gemini/antigravity-cli/brain/3439/scratch/e2e.py", "additions": 492, "deletions": 20}
            ],
            "steps": []
        }
    });
    assert!(merge_gateway_run(&mut s, "local", &raw, None).is_some());
    let run = s.orchestration.runs.last().unwrap();
    assert!(run.model_led);
    assert!(!run.has_external_review());
    assert_eq!(run.clean_review_summary(), "");
    let visible = run.workspace_files();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].path, "desktop/src/ui/orchestration.rs");
    assert!(is_session_mao_enabled(&s, "sess-main-11"));

    // Shepherd lead promotion enforces configured reasoning effort (`variant`) even when model_id matches.
    let mut custom = s.cfg.ui.mao.clone();
    custom.enabled = true;
    custom.shepherd_pool = vec![MaoRoleConfig {
        agent: "codex".into(),
        model: Some(ModelRef {
            provider_id: "openai".into(),
            model_id: "gpt-6.2-astra".into(),
            variant: Some("medium".into()),
        }),
        machine: None,
    }];
    save_mao_prefs(&mut s, custom);
    assert_eq!(s.start_agent, "codex");
    assert_eq!(
        s.start_model.as_ref().and_then(|m| m.variant.as_deref()),
        Some("medium")
    );
    let stale_low = ModelRef {
        provider_id: "openai".into(),
        model_id: "gpt-6.2-astra".into(),
        variant: Some("low".into()),
    };
    let promoted =
        resolve_shepherd_lead_for_new_start(&s, "codex", Some(&stale_low)).expect("promote");
    assert_eq!(
        promoted.model.as_ref().and_then(|m| m.variant.as_deref()),
        Some("medium")
    );

    // Completed Shepherd roles never stay stuck on "Running · Active tool" from an unclosed
    // historical shell/tool call, and truncated summaries expand from the loaded timeline.
    let stale_tool: muqun_gateway::agents::TimelineItem =
        serde_json::from_value(serde_json::json!({
            "id": "t-stale",
            "message_id": "m-1",
            "role": "assistant",
            "part": {
                "type": "shell",
                "shell_id": "sh-1",
                "command": "rg -n foo",
                "output": "",
                "status": "running"
            },
            "updated_ms": 1u64,
            "seq": 1u64,
        }))
        .unwrap();
    let full_reply_text = "#968 建议先改卡片再开工。对照 Osuki 主分支和 `venue-mini`，**有两处可以直接纠正现状描述**。\n\n| 卡片条目 | 建议怎么改 |\n|---|---|\n| **§3 取消原因** | 补齐小程序入口 [订单 API](/tmp/api.ts:450) |";
    let full_reply: muqun_gateway::agents::TimelineItem =
        serde_json::from_value(serde_json::json!({
            "id": "m-full",
            "message_id": "m-2",
            "role": "assistant",
            "part": {
                "type": "text",
                "text": full_reply_text
            },
            "updated_ms": 2u64,
            "seq": 2u64,
        }))
        .unwrap();
    s.timelines
        .entry("sess-main-11".into())
        .or_default()
        .replace(vec![stale_tool, full_reply]);
    let kit = rune_kit::Kit::neutral(true);
    let snap = inspect_agent_live(
        &s,
        &kit,
        Some("sess-main-11"),
        false,
        crate::config::Language::En,
    );
    assert_eq!(snap.status_label, "Completed");
    assert!(!snap.activity_line.contains("Active tool"));

    s.orchestration.runs.last_mut().unwrap().coder_summary = concise_excerpt(full_reply_text, 48);
    let recovered = full_or_saved_coder_summary(&s, s.orchestration.runs.last().unwrap());
    assert_eq!(recovered.as_ref(), full_reply_text);
}

mod control;
mod intake;
mod items;
mod scheduling;
