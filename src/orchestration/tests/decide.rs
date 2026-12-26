//! `kernel::decide` and `attention` v2: pure, one state and one input in, the
//! next state and the planned actions out.

use super::super::attention::{attention, AttentionParams};
use super::super::candidates::CandidateStatus;
use super::super::kernel::decide::{
    decide, LEAD_KEPT, MAX_QUOTA_WAITS, MAX_STALE_RESTARTS, QUOTA_RETRY_MS,
};
use super::super::kernel::types::{
    Action, ActionOutcome, AttemptEnd, Decision, GateStatus, Hold, Input, Item, ItemStatus,
    PauseMode, PendingRun, Planned, ReviewIssue, ReviewOutcome, ReviewVerdict, Role, SendMode,
    Tier, VerifyClaim, VerifyRun, WorkResult, WorkSpec,
};
use super::super::{ReviewerSpec, Run, RunState};
use super::{failed_step, request, task_view};
use crate::orchestration::Phase;
use crate::tasks::domain::TaskState;

fn spec(agent: &str) -> ReviewerSpec {
    ReviewerSpec {
        agent: agent.into(),
        model: Some(format!("{agent}-model")),
        variant: None,
        machine: None,
    }
}

fn item(task_id: &str, role: Role, status: ItemStatus) -> Item {
    Item {
        task_id: task_id.into(),
        role,
        title: format!("{task_id} title"),
        spec: WorkSpec::default(),
        status,
        attempt: 1,
        takeovers: 0,
        fix_rounds: 0,
        agent: Some(spec(&format!("{task_id}-agent"))),
        worktree: None,
        merge: None,
    }
}

fn with_verify(mut item: Item, command: &str) -> Item {
    item.spec.verify = vec![command.into()];
    item
}

/// A run in `coding` whose Lead is task `lead`.
fn run_state(items: Vec<Item>) -> RunState {
    RunState {
        lead_task_id: Some("lead".into()),
        items,
        ..Default::default()
    }
}

fn running_run() -> RunState {
    run_state(vec![
        item("lead", Role::Lead, ItemStatus::Running),
        item("bot", Role::Bot, ItemStatus::Running),
    ])
}

#[test]
fn start_acknowledgements_record_actual_models_and_ignore_older_attempts() {
    for role in [Role::Lead, Role::Review, Role::Bot] {
        let id = if role == Role::Lead { "lead" } else { "work" };
        let mut work = item(id, role, ItemStatus::Running);
        work.attempt = 2;
        let before = run_state(vec![work]);
        let mut actual = spec("new-agent");
        actual.variant = Some("high".into());
        actual.machine = Some("worker".into());
        let acknowledgement = |n, spec: &ReviewerSpec| {
            done(
                &format!("start/{id}/{n}"),
                ActionOutcome::Done {
                    detail: serde_json::json!({"attempt": n, "asid": "actual-session", "spec": spec}),
                },
            )
        };
        let accepted = decide(&before, &acknowledgement(2, &actual), 10);
        assert_eq!(accepted.state.items[0].agent.as_ref(), Some(&actual));
        match role {
            Role::Lead => {
                assert_eq!(accepted.state.active_coder.as_ref(), Some(&actual));
                assert_eq!(accepted.state.coder_asid.as_deref(), Some("actual-session"));
                assert!(accepted.state.gates.authors.contains(&actual));
            }
            Role::Review => assert_eq!(accepted.state.active_reviewer.as_ref(), Some(&actual)),
            _ => assert!(accepted.state.gates.authors.contains(&actual)),
        }
        let stale = decide(&accepted.state, &acknowledgement(1, &spec("old-agent")), 11);
        assert_eq!(stale.state.items[0].agent.as_ref(), Some(&actual));
        let late_failure = decide(
            &accepted.state,
            &done(
                &format!("start/{id}/1"),
                ActionOutcome::Failed {
                    reason: "Old attempt failed".into(),
                },
            ),
            12,
        );
        assert_eq!(late_failure.state.items[0], accepted.state.items[0]);
    }
}

#[test]
fn a_failed_start_excludes_the_actual_candidate_not_the_plan() {
    let before = running_run();
    let actual = spec("replacement");
    let failed = decide(
        &before,
        &done(
            "start/bot/1",
            ActionOutcome::StartFailed {
                reason: "Native session could not start".into(),
                spec: actual.clone(),
            },
        ),
        10,
    );
    assert_eq!(failed.state.items[1].agent.as_ref(), Some(&actual));
    assert_eq!(failed.state.gates.failed_agents.len(), 1);
    assert_eq!(
        failed.state.gates.failed_agents[0].agent,
        super::super::candidate_key(&actual)
    );
    let unavailable = decide(
        &before,
        &done(
            "start/bot/1",
            ActionOutcome::Failed {
                reason: "No configured candidate is available".into(),
            },
        ),
        10,
    );
    assert!(unavailable.state.gates.failed_agents.is_empty());
    let mut newer = before;
    newer.items[1].attempt = 2;
    let stale = decide(
        &newer,
        &done(
            "start/bot/1",
            ActionOutcome::StartFailed {
                reason: "Older launch failed late".into(),
                spec: actual,
            },
        ),
        11,
    );
    assert_eq!(stale.state.items, newer.items);
    assert!(stale.state.gates.failed_agents.is_empty());
}

fn settled(task_id: &str, state: &str) -> Input {
    Input::TaskSettled {
        task_id: task_id.into(),
        state: state.into(),
        summary: None,
        result: None,
        turn: None,
        fingerprint: None,
    }
}

fn done(key: &str, outcome: ActionOutcome) -> Input {
    Input::ActionDone {
        key: key.into(),
        outcome,
    }
}

fn verified(exit_code: i32) -> ActionOutcome {
    ActionOutcome::Verified {
        exit_code,
        fingerprint: Some("fp".into()),
        changed: false,
        task_id: "t_cmd".into(),
    }
}

fn actions(decision: &Decision) -> Vec<Action> {
    decision.actions.iter().map(|p| p.action.clone()).collect()
}

fn find<'a>(state: &'a RunState, task_id: &str) -> &'a Item {
    state
        .items
        .iter()
        .find(|item| item.task_id == task_id)
        .expect("item")
}

/// The key of the only action matching `pick`.
fn key_of(decision: &Decision, pick: impl Fn(&Action) -> bool) -> String {
    let keys: Vec<&String> = decision
        .actions
        .iter()
        .filter(|p| pick(&p.action))
        .map(|p| &p.key)
        .collect();
    assert_eq!(keys.len(), 1, "{:?}", decision.actions);
    keys[0].clone()
}

fn sends_to(decision: &Decision, task_id: &str) -> Vec<(String, SendMode)> {
    actions(decision)
        .into_iter()
        .filter_map(|action| match action {
            Action::Send {
                task_id: to,
                text,
                mode,
                ..
            } if to == task_id => Some((text, mode)),
            _ => None,
        })
        .collect()
}

fn as_run(state: RunState) -> Run {
    Run {
        id: "o_1".into(),
        owner: "owner".into(),
        request: request(),
        created_ms: 1,
        task_id: Some("root".into()),
        state,
        rev: 1,
    }
}

fn code_of(state: &RunState) -> &'static str {
    attention(&as_run(state.clone()), &[]).code
}

fn frozen() -> RunState {
    let decision = decide(
        &running_run(),
        &Input::Pause {
            mode: PauseMode::Freeze,
            fingerprint: Some("fp".into()),
        },
        100,
    );
    decision.state
}

#[test]
fn freeze_interrupts_every_running_item_and_keeps_them_open() {
    let mut state = running_run();
    state.items.push(item(
        "finished",
        Role::Bot,
        ItemStatus::Settled {
            state: "done".into(),
        },
    ));
    let decision = decide(
        &state,
        &Input::Pause {
            mode: PauseMode::Freeze,
            fingerprint: Some("fp".into()),
        },
        100,
    );
    assert_eq!(decision.refused, None);
    assert_eq!(
        actions(&decision),
        vec![
            Action::Interrupt {
                task_id: "lead".into(),
                end: None
            },
            Action::Interrupt {
                task_id: "bot".into(),
                end: None
            },
        ]
    );
    let next = &decision.state;
    assert_eq!(find(next, "lead").status, ItemStatus::Between);
    assert_eq!(find(next, "bot").status, ItemStatus::Between);
    assert_eq!(
        find(next, "finished").status,
        ItemStatus::Settled {
            state: "done".into()
        }
    );
    assert!(matches!(
        &next.hold,
        Hold::Paused { mode: PauseMode::Freeze, at_ms: 100, fingerprint: Some(fp), .. } if fp == "fp"
    ));
    assert_eq!(next.mao_phase, Phase::Coding);
    assert_eq!(code_of(next), "frozen");
}

#[test]
fn a_bot_settling_while_paused_plans_nothing() {
    let mut state = running_run();
    state.items[1] = with_verify(state.items[1].clone(), "cargo test");
    let paused = decide(
        &state,
        &Input::Pause {
            mode: PauseMode::AfterTurn,
            fingerprint: None,
        },
        100,
    );
    assert!(paused.actions.is_empty());
    assert_eq!(code_of(&paused.state), "pausing");

    let bot_done = decide(&paused.state, &settled("bot", "done"), 110);
    assert!(bot_done.actions.is_empty(), "{:?}", bot_done.actions);
    assert_eq!(
        find(&bot_done.state, "bot").status,
        ItemStatus::Settled {
            state: "done".into()
        }
    );

    let created = decide(
        &bot_done.state,
        &Input::ItemCreated {
            task_id: "late".into(),
            role: Role::Bot,
            title: "late".into(),
            spec: WorkSpec::default(),
            agent: None,
        },
        120,
    );
    assert!(created.actions.is_empty());
    assert!(created
        .state
        .items
        .iter()
        .any(|item| item.task_id == "late"));

    // The Lead's turn ends: the pause is reached, and no next step starts.
    let lead_done = decide(&created.state, &settled("lead", "done"), 130);
    assert!(lead_done.actions.is_empty(), "{:?}", lead_done.actions);
    assert!(matches!(
        lead_done.state.hold,
        Hold::Paused {
            mode: PauseMode::AfterTurn,
            settled: true,
            ..
        }
    ));
    assert_eq!(lead_done.state.gates.verification, GateStatus::Pending);
    assert_eq!(code_of(&lead_done.state), "paused");
}

#[test]
fn resume_continues_the_same_tasks_and_warns_of_workspace_changes() {
    let decision = decide(
        &frozen(),
        &Input::Resume {
            note: Some("Use the new fixture".into()),
            agent: None,
            workspace_changed: true,
        },
        200,
    );
    assert_eq!(decision.refused, None);
    assert_eq!(decision.state.hold, Hold::None);
    for task in ["lead", "bot"] {
        let sends = sends_to(&decision, task);
        assert_eq!(sends.len(), 1, "{task}: {:?}", decision.actions);
        let (text, mode) = &sends[0];
        assert_eq!(*mode, SendMode::Turn);
        assert!(text.contains("Use the new fixture"), "{text}");
        assert!(text.contains("git status"), "{text}");
        assert_eq!(find(&decision.state, task).status, ItemStatus::Running);
    }
    assert_eq!(decision.actions.len(), 2, "{:?}", decision.actions);

    // Without a change in the workspace there is no warning.
    let quiet = decide(
        &frozen(),
        &Input::Resume {
            note: None,
            agent: None,
            workspace_changed: false,
        },
        200,
    );
    let (text, _) = &sends_to(&quiet, "lead")[0];
    assert!(!text.contains("git status"), "{text}");
}

#[test]
fn a_requirement_while_frozen_waits_for_resume() {
    let decision = decide(
        &frozen(),
        &Input::Requirement {
            text: "Also cover the empty list".into(),
            lead_busy: false,
        },
        150,
    );
    assert_eq!(decision.refused, None);
    assert!(decision.actions.is_empty(), "{:?}", decision.actions);
    assert_eq!(decision.state.requirements.len(), 1);
    assert!(!decision.state.requirements[0].delivered);

    let resumed = decide(
        &decision.state,
        &Input::Resume {
            note: None,
            agent: None,
            workspace_changed: false,
        },
        200,
    );
    // One turn carries the continuation and the requirement.
    let to_lead = sends_to(&resumed, "lead");
    assert_eq!(to_lead.len(), 1, "{:?}", resumed.actions);
    assert_eq!(to_lead[0].1, SendMode::Turn);
    assert!(to_lead[0].0.contains("Also cover the empty list"));
    assert!(resumed.state.outbox.is_empty());
    // Delivered when that message is.
    let send = key_of(
        &resumed,
        |a| matches!(a, Action::Send { task_id, .. } if task_id == "lead"),
    );
    let answered = decide(&resumed.state, &answered_done(&send), 210);
    assert!(answered.state.requirements[0].delivered);
}

#[test]
fn a_requirement_while_working_steers_a_busy_lead_and_starts_an_idle_one() {
    let busy = decide(
        &running_run(),
        &Input::Requirement {
            text: "Keep the old flag".into(),
            lead_busy: true,
        },
        10,
    );
    assert_eq!(sends_to(&busy, "lead")[0].1, SendMode::Steer);
    let send = key_of(&busy, |a| matches!(a, Action::Send { .. }));
    let answered = decide(&busy.state, &answered_done(&send), 20);
    assert!(answered.state.requirements[0].delivered);
    let idle = decide(
        &running_run(),
        &Input::Requirement {
            text: "Keep the old flag".into(),
            lead_busy: false,
        },
        10,
    );
    assert_eq!(sends_to(&idle, "lead")[0].1, SendMode::Turn);
}

#[test]
fn a_bots_quota_end_picks_the_next_model_without_waking_the_lead() {
    let decision = decide(
        &running_run(),
        &Input::AttemptEnded {
            task_id: "bot".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    assert_eq!(
        actions(&decision),
        vec![Action::PickCandidate {
            task_id: "bot".into(),
            tier: Tier::Fast,
            exclude: vec![super::super::candidate_key(&spec("bot-agent"))],
        }]
    );
    let bot = find(&decision.state, "bot");
    assert_eq!(bot.takeovers, 1);
    assert_eq!(bot.status, ItemStatus::Between);
    assert_eq!(find(&decision.state, "lead").status, ItemStatus::Running);
    assert_eq!(code_of(&decision.state), "taking_over");
}

#[test]
fn a_takeover_reverifies_before_the_next_attempt() {
    let mut state = running_run();
    state.items[1] = with_verify(state.items[1].clone(), "cargo test");
    let ended = decide(
        &state,
        &Input::AttemptEnded {
            task_id: "bot".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let picked = decide(
        &ended.state,
        &done(
            &pick,
            ActionOutcome::Picked {
                spec: Some(spec("next")),
                resets_at_ms: None,
            },
        ),
        20,
    );
    assert_eq!(
        actions(&picked),
        vec![Action::RunVerify {
            item: Some("bot".into()),
            command: "cargo test".into()
        }]
    );
    // What the check finds goes to the successor; it starts either way.
    let verify = key_of(&picked, |a| matches!(a, Action::RunVerify { .. }));
    let started = decide(&picked.state, &done(&verify, verified(1)), 30);
    assert_eq!(
        actions(&started),
        vec![Action::StartAttempt {
            task_id: "bot".into(),
            spec: spec("next"),
            takeover: true,
            explicit: false,
            note: None,
            told: vec![],
        }]
    );
    let bot = find(&started.state, "bot");
    assert_eq!(bot.attempt, 2);
    assert_eq!(bot.status, ItemStatus::Running);
    assert_eq!(bot.agent, Some(spec("next")));
}

#[test]
fn the_strong_tier_waits_for_quota_instead_of_using_a_fast_model() {
    let ended = decide(
        &running_run(),
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Quota {
                resets_at_ms: Some(5_000),
            },
        },
        10,
    );
    assert_eq!(
        actions(&ended),
        vec![Action::PickCandidate {
            task_id: "lead".into(),
            tier: Tier::Strong,
            exclude: vec![super::super::candidate_key(&spec("lead-agent"))],
        }]
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let waiting = decide(
        &ended.state,
        &done(
            &pick,
            ActionOutcome::Picked {
                spec: None,
                resets_at_ms: Some(5_000),
            },
        ),
        20,
    );
    assert!(waiting
        .actions
        .iter()
        .all(|p| !matches!(p.action, Action::StartAttempt { .. })));
    assert_eq!(
        waiting.state.hold,
        Hold::WaitingQuota {
            until_ms: Some(5_000),
            resumes: 1
        }
    );
    let shown = attention(&as_run(waiting.state.clone()), &[]);
    assert_eq!(shown.code, "waiting_quota");
    assert_eq!(shown.params.resets_at_ms, Some(5_000));
}

#[test]
fn a_lead_working_on_another_computer_is_not_taken_over_here_and_the_person_is_asked() {
    let ended = decide(
        &running_run(),
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let answered = decide(&ended.state, &done(&pick, ActionOutcome::Elsewhere {}), 20);
    assert!(answered.actions.is_empty(), "{:?}", answered.actions);
    assert_eq!(code_of(&answered.state), "quota_exhausted");
}

#[test]
fn waiting_for_quota_resumes_at_the_reset_and_asks_the_person_after_eight() {
    let ended = decide(
        &running_run(),
        &Input::AttemptEnded {
            task_id: "bot".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let mut pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let mut state = ended.state;
    let mut keys = vec![pick.clone()];
    for wait in 1..=MAX_QUOTA_WAITS {
        let now = 100_000 * u64::from(wait);
        // A reset in the future is waited for; one in the past, a missing
        // one, or one more than 31 days ahead means another try in 15 min.
        let (reset, until) = match wait % 4 {
            0 => (Some(now + 5_000), now + 5_000),
            1 => (Some(now - 1), now + QUOTA_RETRY_MS),
            2 => (None, now + QUOTA_RETRY_MS),
            _ => (Some(now + 32 * 24 * 3_600_000), now + QUOTA_RETRY_MS),
        };
        let answer = done(
            &pick,
            ActionOutcome::Picked {
                spec: None,
                resets_at_ms: reset,
            },
        );
        let waiting = decide(&state, &answer, now);
        assert_eq!(
            waiting.state.hold,
            Hold::WaitingQuota {
                until_ms: Some(until),
                resumes: wait
            },
            "wait {wait}"
        );
        assert_eq!(waiting.actions.len(), 1, "{:?}", waiting.actions);
        assert_eq!(waiting.actions[0].not_before_ms, until);
        pick = waiting.actions[0].key.clone();
        assert!(!keys.contains(&pick), "wait {wait} reuses {pick}");
        keys.push(pick.clone());
        state = waiting.state;
    }
    let answer = done(
        &pick,
        ActionOutcome::Picked {
            spec: None,
            resets_at_ms: Some(99_000_000),
        },
    );
    let last_pick = pick.clone();
    let given_up = decide(&state, &answer, 9_000_000);
    assert!(given_up.actions.is_empty(), "{:?}", given_up.actions);
    assert_eq!(code_of(&given_up.state), "quota_exhausted");

    // The person resumes; the same stale reset comes back: the new wait is a
    // new action, not a key the run already used.
    let resumed = decide(
        &given_up.state,
        &Input::Resume {
            note: None,
            agent: None,
            workspace_changed: false,
        },
        9_100_000,
    );
    let pick = key_of(&resumed, |a| matches!(a, Action::PickCandidate { .. }));
    let stale = done(
        &pick,
        ActionOutcome::Picked {
            spec: None,
            resets_at_ms: Some(99_000),
        },
    );
    let again = decide(&resumed.state, &stale, 9_200_000);
    assert_eq!(again.actions.len(), 1, "{:?}", again.actions);
    assert!(!keys.contains(&again.actions[0].key));
    assert_eq!(code_of(&again.state), "waiting_quota");

    // A model coming back starts the work and lifts the hold.
    let back = decide(
        &state,
        &done(
            &last_pick,
            ActionOutcome::Picked {
                spec: Some(spec("next")),
                resets_at_ms: None,
            },
        ),
        4_000,
    );
    assert_eq!(back.state.hold, Hold::None);
    assert!(matches!(
        actions(&back)[..],
        [Action::StartAttempt {
            takeover: true,
            explicit: false,
            ..
        }]
    ));
}

#[test]
fn a_takeover_excludes_every_exhausted_model() {
    let quota = |n| Input::AttemptEnded {
        task_id: "bot".into(),
        n,
        end: AttemptEnd::Quota { resets_at_ms: None },
    };
    let first = decide(&running_run(), &quota(1), 10);
    let pick = key_of(&first, |a| matches!(a, Action::PickCandidate { .. }));
    let started = decide(
        &first.state,
        &done(
            &pick,
            ActionOutcome::Picked {
                spec: Some(spec("next")),
                resets_at_ms: None,
            },
        ),
        20,
    );
    let second = decide(&started.state, &quota(2), 30);
    let Action::PickCandidate { exclude, .. } = &actions(&second)[0] else {
        panic!("{:?}", second.actions);
    };
    for agent in ["bot-agent", "next"] {
        let full = super::super::candidate_key(&spec(agent));
        assert!(exclude.contains(&full), "{agent}: {exclude:?}");
    }
}

#[test]
fn each_takeover_of_one_task_is_its_own_action() {
    let quota = |n| Input::AttemptEnded {
        task_id: "bot".into(),
        n,
        end: AttemptEnd::Quota { resets_at_ms: None },
    };
    let pick_of = |d: &Decision| key_of(d, |a| matches!(a, Action::PickCandidate { .. }));
    let start_of = |d: &Decision| key_of(d, |a| matches!(a, Action::StartAttempt { .. }));
    let picked = |key: &str, agent: &str| {
        done(
            key,
            ActionOutcome::Picked {
                spec: Some(spec(agent)),
                resets_at_ms: None,
            },
        )
    };
    let wait = |key: &str| {
        done(
            key,
            ActionOutcome::Picked {
                spec: None,
                resets_at_ms: Some(9_000),
            },
        )
    };
    let first = decide(&running_run(), &quota(1), 10);
    let first_wait = decide(&first.state, &wait(&pick_of(&first)), 11);
    let first_start = decide(
        &first_wait.state,
        &picked(&pick_of(&first_wait), "a"),
        9_000,
    );
    let second = decide(&first_start.state, &quota(2), 9_100);
    let second_wait = decide(&second.state, &wait(&pick_of(&second)), 9_101);
    let second_start = decide(
        &second_wait.state,
        &picked(&pick_of(&second_wait), "b"),
        9_200,
    );
    assert_ne!(pick_of(&first), pick_of(&second));
    // The same reset time on a later wait still asks again.
    assert_ne!(pick_of(&first_wait), pick_of(&second_wait));
    assert_ne!(start_of(&first_start), start_of(&second_start));
}

#[test]
fn the_takeover_cap_fails_the_item() {
    let mut state = running_run();
    state.items[1].takeovers = 3;
    let decision = decide(
        &state,
        &Input::AttemptEnded {
            task_id: "bot".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    assert!(decision.actions.is_empty());
    assert!(matches!(
        find(&decision.state, "bot").status,
        ItemStatus::Failed { .. }
    ));
    assert_eq!(code_of(&decision.state), "item_failed");
}

#[test]
fn a_failed_item_stops_only_that_item() {
    let mut state = run_state(vec![
        item("lead", Role::Lead, ItemStatus::Running),
        with_verify(item("a", Role::Bot, ItemStatus::Running), "cargo test"),
        item("b", Role::Bot, ItemStatus::Running),
    ]);
    // Two rounds back to the Bot, then up to the Lead.
    for round in 0..3 {
        let settle = decide(&state, &settled("a", "done"), 10 + round);
        let verify = key_of(&settle, |a| matches!(a, Action::RunVerify { .. }));
        let failed = decide(&settle.state, &done(&verify, verified(1)), 11 + round);
        let to_bot = sends_to(&failed, "a");
        let to_lead = sends_to(&failed, "lead");
        if round < 2 {
            assert_eq!(
                (to_bot.len(), to_lead.len()),
                (1, 0),
                "{:?}",
                failed.actions
            );
        } else {
            assert_eq!(
                (to_bot.len(), to_lead.len()),
                (0, 1),
                "{:?}",
                failed.actions
            );
        }
        assert!(failed.actions.iter().all(|p| !matches!(
            p.action,
            Action::CancelTasks { .. } | Action::Interrupt { .. }
        )));
        assert_eq!(find(&failed.state, "b").status, ItemStatus::Running);
        state = failed.state;
    }
    // The other Bot finishes as usual.
    state = decide(&state, &settled("b", "done"), 50).state;
    // The Lead ends its turn: the item is checked again, and fails when it
    // still does not pass. Nothing else is touched.
    let ended = decide(&state, &settled("lead", "idle_unconfirmed"), 60);
    let recheck = key_of(
        &ended,
        |a| matches!(a, Action::RunVerify { item: Some(task), .. } if task == "a"),
    );
    assert_eq!(ended.actions.len(), 1, "{:?}", ended.actions);
    let lead = decide(&ended.state, &done(&recheck, verified(1)), 61);
    assert!(lead.actions.is_empty(), "{:?}", lead.actions);
    assert!(matches!(
        find(&lead.state, "a").status,
        ItemStatus::Failed { .. }
    ));
    assert_eq!(
        find(&lead.state, "b").status,
        ItemStatus::Settled {
            state: "done".into()
        }
    );
    let shown = attention(&as_run(lead.state.clone()), &[]);
    assert_eq!(shown.code, "item_failed");
    assert_eq!(shown.params.item.as_deref(), Some("a"));

    let retried = decide(
        &lead.state,
        &Input::RetryItem {
            task_id: "a".into(),
            agent: Some(spec("strong")),
        },
        70,
    );
    assert!(matches!(
        &actions(&retried)[..],
        [Action::StartAttempt { task_id, spec: s, .. }] if task_id == "a" && *s == spec("strong")
    ));
    let skipped = decide(
        &lead.state,
        &Input::SkipItem {
            task_id: "a".into(),
        },
        70,
    );
    assert_eq!(find(&skipped.state, "a").status, ItemStatus::Skipped);
    assert!(sends_to(&skipped, "lead").is_empty());
}

#[test]
fn verification_failure_never_reaches_done() {
    let mut state = running_run();
    state.items[1] = with_verify(
        item(
            "bot",
            Role::Bot,
            ItemStatus::Settled {
                state: "done".into(),
            },
        ),
        "cargo test",
    );
    state.gates.verification = GateStatus::Running;
    state.gates.pending.push(final_run(0, "cargo test", 5));
    let mut key = "verify/final/0".to_owned();
    for round in 0..3u64 {
        let failed = decide(&state, &done(&key, verified(101)), 100 + round * 10);
        assert_ne!(failed.state.mao_phase, Phase::Approved);
        if round < 2 {
            assert_eq!(sends_to(&failed, "lead").len(), 1, "{:?}", failed.actions);
            // The Lead's next turn ends: the failed command runs again.
            let again = decide(&failed.state, &settled("lead", "done"), 105 + round * 10);
            assert_ne!(again.state.mao_phase, Phase::Approved);
            assert_eq!(again.state.gates.verification, GateStatus::Running);
            key = key_of(
                &again,
                |a| matches!(a, Action::RunVerify { item: None, command } if command == "cargo test"),
            );
            state = again.state;
        } else {
            assert!(failed.actions.is_empty(), "{:?}", failed.actions);
            assert_eq!(failed.state.gates.verification, GateStatus::Failed);
            let shown = attention(&as_run(failed.state.clone()), &[]);
            assert_eq!(shown.code, "verify_failed");
            assert_eq!(shown.params.command.as_deref(), Some("cargo test"));
            state = failed.state;
        }
    }
    assert_eq!(attention(&as_run(state), &[]).state, "needs_you");
}

#[test]
fn no_verify_command_finishes_unverified() {
    let decision = decide(&running_run_with_bot_done(), &settled("lead", "done"), 10);
    assert!(decision
        .actions
        .iter()
        .all(|p| !matches!(p.action, Action::RunVerify { .. })));
    assert_eq!(decision.state.gates.verification, GateStatus::Unverified);
    assert_eq!(decision.state.mao_phase, Phase::Approved);
    let shown = attention(&as_run(decision.state), &[]);
    assert_eq!((shown.state, shown.code), ("done", "completed_unverified"));
}

fn running_run_with_bot_done() -> RunState {
    let mut state = running_run();
    state.items[1].status = ItemStatus::Settled {
        state: "done".into(),
    };
    state
}

#[test]
fn review_changes_go_back_to_the_author_then_to_the_person() {
    let mut state = run_state(vec![item(
        "lead",
        Role::Lead,
        ItemStatus::Settled {
            state: "done".into(),
        },
    )]);
    state.gates.verification = GateStatus::Passed;
    state.gates.review = GateStatus::Running;
    state.gates.review_rounds = 1;
    state.gates.review_task_id = Some("review".into());
    let changes = Input::TaskSettled {
        task_id: "review".into(),
        state: "done".into(),
        summary: None,
        result: Some(WorkResult {
            review: Some(ReviewVerdict {
                outcome: ReviewOutcome::ChangesRequested,
                summary: "Two problems".into(),
                issues: vec![ReviewIssue {
                    severity: "high".into(),
                    file: Some("src/lib.rs".into()),
                    line: Some(7),
                    note: "the empty list panics".into(),
                }],
            }),
            ..Default::default()
        }),
        turn: None,
        fingerprint: None,
    };
    let first = decide(&state, &changes, 10);
    let to_lead = sends_to(&first, "lead");
    assert_eq!(to_lead.len(), 1, "{:?}", first.actions);
    assert_eq!(first.state.gates.review, GateStatus::Pending);
    assert_ne!(first.state.mao_phase, Phase::Approved);

    state.gates.review_rounds = 2;
    let second = decide(&state, &changes, 20);
    assert!(second.actions.is_empty(), "{:?}", second.actions);
    assert_eq!(second.state.gates.review, GateStatus::ChangesRequested);
    let shown = attention(&as_run(second.state.clone()), &[]);
    assert_eq!(shown.code, "changes_requested");
    assert_eq!(
        (shown.params.round, shown.params.max_rounds),
        (Some(2), Some(2))
    );

    let rework = decide(
        &second.state,
        &Input::Rework {
            feedback: Some("Handle it in the parser".into()),
            chosen: false,
        },
        30,
    );
    assert_eq!(rework.refused, None);
    let to_lead = sends_to(&rework, "lead");
    assert!(to_lead[0].0.contains("Handle it in the parser"));
    assert_eq!(rework.state.gates.review, GateStatus::Pending);
    assert_eq!(code_of(&rework.state), "working");
}

#[test]
fn a_run_without_auto_review_or_reviewer_finishes_after_its_lead() {
    // A step-1 run stuck in `coding`: no items, no reviewer.
    let state = RunState {
        lead_task_id: Some("lead".into()),
        active_coder: Some(spec("lead-agent")),
        ..Default::default()
    };
    let decision = decide(&state, &settled("lead", "idle_unconfirmed"), 10);
    assert_eq!(decision.state.mao_phase, Phase::Approved);
    assert_eq!(attention(&as_run(decision.state), &[]).state, "done");
}

#[test]
fn cancel_stops_every_task_of_the_run_once() {
    let decision = decide(&running_run(), &Input::Cancel, 10);
    assert_eq!(decision.state.mao_phase, Phase::Cancelled);
    assert_eq!(
        actions(&decision),
        vec![Action::CancelTasks {
            task_ids: vec!["lead".into(), "bot".into()]
        }]
    );
    // D4: a second cancel answers the run unchanged.
    let again = decide(&decision.state, &Input::Cancel, 20);
    assert_eq!(again.refused, None);
    assert!(again.actions.is_empty());
    assert_eq!(again.state, decision.state);
}

#[test]
fn commands_outside_the_offered_actions_are_refused() {
    let freeze = Input::Pause {
        mode: PauseMode::Freeze,
        fingerprint: None,
    };
    let pause = Input::Pause {
        mode: PauseMode::AfterTurn,
        fingerprint: None,
    };
    let resume = Input::Resume {
        note: None,
        agent: None,
        workspace_changed: false,
    };
    let requirement = Input::Requirement {
        text: "more".into(),
        lead_busy: false,
    };
    let retry = |task: &str| Input::RetryItem {
        task_id: task.into(),
        agent: None,
    };
    let done_run = RunState {
        mao_phase: Phase::Approved,
        accepted: true,
        ..running_run()
    };
    let failed_run = RunState {
        mao_phase: Phase::Failed,
        ..running_run()
    };
    let pausing = RunState {
        hold: Hold::Paused {
            mode: PauseMode::AfterTurn,
            at_ms: 1,
            fingerprint: None,
            settled: false,
        },
        ..running_run()
    };
    let waiting_quota = RunState {
        hold: Hold::WaitingQuota {
            until_ms: Some(9),
            resumes: 1,
        },
        ..running_run()
    };
    let mut item_failed = running_run();
    item_failed.items[1].status = ItemStatus::Failed { reason: "x".into() };
    let mut lead_failed = running_run();
    lead_failed.items[0].status = ItemStatus::Failed { reason: "x".into() };
    let mut changes = running_run();
    changes.gates.review = GateStatus::ChangesRequested;
    let cases = [
        ("done: requirement", done_run, requirement.clone()),
        ("failed: resume", failed_run.clone(), resume.clone()),
        ("failed: requirement", failed_run, requirement),
        ("pausing: resume", pausing, resume.clone()),
        ("frozen: freeze", frozen(), freeze.clone()),
        ("waiting quota: retry", waiting_quota, retry("bot")),
        ("item failed: pause", item_failed.clone(), pause.clone()),
        (
            "item failed: retry another item",
            item_failed,
            retry("lead"),
        ),
        ("changes requested: freeze", changes, freeze),
        (
            "item failed: skip the Lead",
            lead_failed,
            Input::SkipItem {
                task_id: "lead".into(),
            },
        ),
        ("working: resume", running_run(), resume),
        (
            "working: approve",
            running_run(),
            Input::Approve {
                leads_elsewhere: Vec::new(),
            },
        ),
        (
            "working: skip",
            running_run(),
            Input::SkipItem {
                task_id: "bot".into(),
            },
        ),
    ];
    for (case, state, input) in cases {
        let decision = decide(&state, &input, 50);
        assert_eq!(decision.refused, Some("action_unavailable"), "{case}");
        assert_eq!(decision.state, state, "{case}");
        assert!(decision.actions.is_empty(), "{case}");
    }
    // What the run offers goes through.
    assert_eq!(decide(&running_run(), &pause, 50).refused, None);
}

#[test]
fn attention_follows_the_v2_table() {
    let working = &["pause", "freeze", "cancel", "requirement"][..];
    let held = &["resume", "cancel", "requirement"][..];
    let decide_now = &["rework", "approve", "cancel", "requirement"][..];
    let none = AttentionParams::default;
    let base = || RunState {
        round: 2,
        max_rounds: 3,
        ..running_run()
    };
    let with = |edit: &dyn Fn(&mut RunState)| {
        let mut state = base();
        edit(&mut state);
        state
    };
    let paused = |mode, settled| {
        move |s: &mut RunState| {
            s.hold = Hold::Paused {
                mode,
                at_ms: 1,
                fingerprint: None,
                settled,
            }
        }
    };
    let failed_item =
        |s: &mut RunState| s.items[1].status = ItemStatus::Failed { reason: "x".into() };
    let internal = Some("orchestration:o_1:review:1".to_owned());
    let open_children = vec![
        task_view("root", None, TaskState::Working),
        task_view("review", internal, TaskState::Working),
        task_view("a", None, TaskState::Working),
        task_view("b", None, TaskState::Queued),
        task_view("c", None, TaskState::Done),
        task_view("d", None, TaskState::IdleUnconfirmed),
    ];
    let lead_waiting = vec![task_view("lead", None, TaskState::Waiting)];
    type Case = (
        &'static str,
        RunState,
        Vec<crate::tasks::service::TaskView>,
        &'static str,
        &'static str,
        Vec<&'static str>,
        AttentionParams,
    );
    let cases: Vec<Case> = vec![
        (
            "1 cancelled, even with a session waiting",
            with(&|s| s.mao_phase = Phase::Cancelled),
            lead_waiting.clone(),
            "cancelled",
            "cancelled",
            vec![],
            none(),
        ),
        (
            "2 approved by a person",
            with(&|s| {
                s.mao_phase = Phase::Approved;
                s.accepted = true;
            }),
            vec![],
            "done",
            "approved",
            vec![],
            none(),
        ),
        (
            "3 both gates passed",
            with(&|s| {
                s.mao_phase = Phase::Approved;
                s.gates.verification = GateStatus::Passed;
                s.gates.review = GateStatus::Passed;
            }),
            vec![],
            "done",
            "completed",
            vec![],
            none(),
        ),
        (
            "4 unverified",
            with(&|s| {
                s.mao_phase = Phase::Approved;
                s.gates.verification = GateStatus::Unverified;
                s.gates.review = GateStatus::Passed;
            }),
            vec![],
            "done",
            "completed_unverified",
            vec![],
            none(),
        ),
        (
            "5 not independently reviewed",
            with(&|s| {
                s.mao_phase = Phase::Approved;
                s.gates.verification = GateStatus::Passed;
                s.gates.review = GateStatus::NotIndependent;
            }),
            vec![],
            "done",
            "completed_self_reviewed",
            vec![],
            none(),
        ),
        (
            "6 a stored model-led run",
            with(&|s| {
                s.mao_phase = Phase::Approved;
                s.accepted = true;
                s.verdict = Some("model_led".into());
            }),
            vec![],
            "done",
            "completed_model_led",
            vec![],
            none(),
        ),
        (
            "7 failed",
            with(&|s| s.mao_phase = Phase::Failed),
            vec![],
            "failed",
            "failed",
            vec!["rework", "approve", "cancel"],
            none(),
        ),
        (
            "8 pausing",
            with(&paused(PauseMode::AfterTurn, false)),
            vec![],
            "working",
            "pausing",
            vec!["freeze", "cancel", "requirement"],
            none(),
        ),
        (
            "9 paused",
            with(&paused(PauseMode::AfterTurn, true)),
            vec![],
            "paused",
            "paused",
            held.to_vec(),
            none(),
        ),
        (
            "10 frozen",
            with(&paused(PauseMode::Freeze, true)),
            vec![],
            "paused",
            "frozen",
            held.to_vec(),
            none(),
        ),
        (
            "11 waiting for the quota reset",
            with(&|s| {
                s.hold = Hold::WaitingQuota {
                    until_ms: Some(5_000),
                    resumes: 1,
                }
            }),
            vec![],
            "waiting_quota",
            "waiting_quota",
            held.to_vec(),
            AttentionParams {
                resets_at_ms: Some(5_000),
                ..none()
            },
        ),
        (
            "12 out of quota with no reset known",
            with(&|s| {
                s.hold = Hold::WaitingQuota {
                    until_ms: None,
                    resumes: 3,
                }
            }),
            vec![],
            "needs_you",
            "quota_exhausted",
            held.to_vec(),
            none(),
        ),
        (
            "13 a failed item, over open sub-tasks (13 over 20)",
            with(&failed_item),
            open_children.clone(),
            "needs_you",
            "item_failed",
            vec!["retry_item", "skip_item", "cancel", "requirement"],
            AttentionParams {
                item: Some("bot".into()),
                title: Some("bot title".into()),
                ..none()
            },
        ),
        (
            "14 the Lead waits for an answer",
            base(),
            lead_waiting,
            "needs_you",
            "waiting_answer",
            working.to_vec(),
            none(),
        ),
        (
            "14 does not take a Bot's own question",
            with(&|s| {
                s.items[1].status = ItemStatus::Settled {
                    state: "blocked".into(),
                }
            }),
            vec![task_view("bot", None, TaskState::Waiting)],
            "working",
            "working",
            working.to_vec(),
            AttentionParams {
                round: Some(2),
                ..none()
            },
        ),
        (
            "15 review changes past the cap",
            with(&|s| {
                s.gates.review = GateStatus::ChangesRequested;
                s.gates.review_rounds = 2;
            }),
            vec![],
            "needs_you",
            "changes_requested",
            decide_now.to_vec(),
            AttentionParams {
                round: Some(2),
                max_rounds: Some(2),
                ..none()
            },
        ),
        (
            "16 verification failed past the cap",
            with(&|s| {
                s.gates.verification = GateStatus::Failed;
                s.gates.runs = vec![VerifyRun {
                    command: "cargo test".into(),
                    task_id: Some("t_cmd".into()),
                    exit_code: Some(1),
                    fingerprint: None,
                    at_ms: 1,
                    item: None,
                }];
            }),
            vec![],
            "needs_you",
            "verify_failed",
            decide_now.to_vec(),
            AttentionParams {
                command: Some("cargo test".into()),
                ..none()
            },
        ),
        (
            "17 verifying",
            with(&|s| s.gates.verification = GateStatus::Running),
            vec![],
            "working",
            "verifying",
            working.to_vec(),
            none(),
        ),
        (
            "18 reviewing",
            with(&|s| {
                s.gates.review = GateStatus::Running;
                s.gates.review_rounds = 1;
            }),
            vec![],
            "working",
            "reviewing",
            working.to_vec(),
            AttentionParams {
                round: Some(1),
                max_rounds: Some(2),
                ..none()
            },
        ),
        (
            "19 taking over",
            with(&|s| {
                s.items[1].status = ItemStatus::Between;
                s.items[1].agent = Some(spec("next"));
            }),
            vec![],
            "working",
            "taking_over",
            working.to_vec(),
            AttentionParams {
                agent: Some("next".into()),
                title: Some("bot title".into()),
                ..none()
            },
        ),
        (
            "20 open sub-tasks: not the root, step tasks, finished or idle ones",
            base(),
            open_children.clone(),
            "waiting_children",
            "waiting_children",
            working.to_vec(),
            AttentionParams {
                count: Some(2),
                ..none()
            },
        ),
        (
            "21 working",
            base(),
            vec![],
            "working",
            "working",
            working.to_vec(),
            AttentionParams {
                round: Some(2),
                ..none()
            },
        ),
        (
            "14 over 20: a waiting session over open sub-tasks",
            base(),
            {
                let mut tasks = open_children.clone();
                tasks.push(task_view("e", None, TaskState::Waiting));
                tasks
            },
            "needs_you",
            "waiting_answer",
            working.to_vec(),
            none(),
        ),
        (
            "14 over 18: a waiting session over the review",
            with(&|s| {
                s.gates.review = GateStatus::Running;
                s.gates.review_rounds = 1;
            }),
            vec![task_view("lead", None, TaskState::Waiting)],
            "needs_you",
            "waiting_answer",
            working.to_vec(),
            none(),
        ),
        (
            "15 over 14: changes requested while the root waits",
            with(&|s| s.mao_phase = Phase::ChangesRequested),
            vec![task_view("root", None, TaskState::Waiting)],
            "needs_you",
            "changes_requested",
            decide_now.to_vec(),
            AttentionParams {
                round: Some(2),
                max_rounds: Some(3),
                ..none()
            },
        ),
        (
            "13 for the Lead: it can be retried, not skipped",
            with(&|s| s.items[0].status = ItemStatus::Failed { reason: "x".into() }),
            vec![],
            "needs_you",
            "item_failed",
            vec!["retry_item", "cancel", "requirement"],
            AttentionParams {
                item: Some("lead".into()),
                title: Some("lead title".into()),
                ..none()
            },
        ),
    ];
    for (case, state, tasks, kind, code, actions, params) in cases {
        let shown = attention(&as_run(state), &tasks);
        assert_eq!(
            (shown.state, shown.code, shown.actions, shown.params),
            (kind, code, actions, params),
            "{case}"
        );
    }
}

#[test]
fn a_failed_run_says_why() {
    let failed = |edit: &dyn Fn(&mut RunState)| {
        let mut state = RunState {
            mao_phase: Phase::Failed,
            ..Default::default()
        };
        edit(&mut state);
        attention(&as_run(state), &[]).line
    };
    assert_eq!(
        failed(&|s| {
            s.steps = vec![failed_step("first"), failed_step("Coder crashed")];
            s.steps.push(super::super::PipelineStep {
                status: "done".into(),
                ..failed_step("later, not failed")
            });
        }),
        "Coder crashed"
    );
    assert_eq!(failed(&|s| s.steps = vec![failed_step("")]), "Failed");
    assert_eq!(
        failed(&|s| {
            s.steps = vec![failed_step("Investigate terminal delay and verify the fix")];
            s.review_summary =
                Some("\n  Coder task failed: provider quota exhausted  \nstack trace".into());
        }),
        "Coder task failed: provider quota exhausted"
    );
}

/// The Lead's turn has ended, the final verification passed, and the review
/// runs as task `review`.
fn reviewing() -> RunState {
    let mut state = running_run_with_bot_done();
    state.items[0].status = ItemStatus::Settled {
        state: "done".into(),
    };
    state.gates.verification = GateStatus::Passed;
    state.gates.review = GateStatus::Running;
    state.gates.review_rounds = 1;
    state.gates.reviews = 1;
    state.gates.generation = 1;
    state.gates.review_task_id = Some("review".into());
    state.gates.verified = Some("fp".into());
    state.gates.review_fingerprint = Some("fp".into());
    state
}

/// The Lead's turn has ended and the final verification of `cargo test` is
/// under way as run 0.
fn verifying() -> RunState {
    let mut state = running_run_with_bot_done();
    state.items[0].status = ItemStatus::Settled {
        state: "done".into(),
    };
    state.items[1].spec.verify = vec!["cargo test".into()];
    state.gates.verification = GateStatus::Running;
    state.gates.pending.push(final_run(0, "cargo test", 5));
    state
}

/// A final-gate run waiting for its answer.
fn final_run(id: usize, command: &str, at_ms: u64) -> PendingRun {
    PendingRun {
        id,
        command: command.into(),
        at_ms,
        item: None,
        kind: "verify".into(),
        batch: id,
        failed: None,
        attempt: 0,
    }
}

fn review_passes() -> Input {
    review_passes_by("review")
}

fn review_passes_by(task_id: &str) -> Input {
    Input::TaskSettled {
        task_id: task_id.into(),
        state: "done".into(),
        summary: None,
        result: Some(WorkResult {
            review: Some(ReviewVerdict {
                outcome: ReviewOutcome::Pass,
                summary: "Fine".into(),
                issues: vec![],
            }),
            ..Default::default()
        }),
        turn: None,
        fingerprint: Some("fp".into()),
    }
}

#[test]
fn a_turn_during_the_review_makes_the_gate_run_again() {
    // The person adds a requirement while the review runs.
    let asked = decide(
        &reviewing(),
        &Input::Requirement {
            text: "Also log it".into(),
            lead_busy: false,
        },
        10,
    );
    assert_eq!(sends_to(&asked, "lead").len(), 1);
    assert_ne!(asked.state.gates.review, GateStatus::Running);
    // The review of the older version passes: it counts for nothing.
    let late = decide(&asked.state, &review_passes(), 20);
    assert!(late.actions.is_empty(), "{:?}", late.actions);
    assert_ne!(late.state.mao_phase, Phase::Approved);
    // The Lead's next turn ends: the gate runs again on the new version.

    // A turn end of the Lead while the review runs is not dropped either.
    let ended = decide(&reviewing(), &settled("lead", "done"), 10);
    let late = decide(&ended.state, &review_passes(), 20);
    assert_ne!(code_of(&late.state), "completed");
}

#[test]
fn a_turn_during_verification_discards_the_old_results() {
    let working = decide(&verifying(), &settled("lead", "working"), 10);
    let late = decide(&working.state, &done("verify/final/0", verified(0)), 20);
    assert!(late.actions.is_empty(), "{:?}", late.actions);
    assert_ne!(late.state.mao_phase, Phase::Approved);
    assert_ne!(late.state.gates.verification, GateStatus::Passed);
    // A Bot's turn during the gate makes it stale too.
    let bot = decide(&verifying(), &settled("bot", "working"), 10);
    let late = decide(&bot.state, &done("verify/final/0", verified(0)), 20);
    assert_ne!(late.state.mao_phase, Phase::Approved);
}

#[test]
fn resume_runs_the_gate_only_after_the_leads_turn_ended() {
    let pause = Input::Pause {
        mode: PauseMode::AfterTurn,
        fingerprint: None,
    };
    let resume = Input::Resume {
        note: None,
        agent: None,
        workspace_changed: false,
    };
    // The Lead ran out of quota: it is between attempts.
    let ended = decide(
        &running_run_with_bot_done(),
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let paused = decide(&ended.state, &pause, 20);
    let resumed = decide(&paused.state, &resume, 30);
    assert_eq!(resumed.state.mao_phase, Phase::Coding);
    assert!(actions(&resumed)
        .iter()
        .any(|a| matches!(a, Action::PickCandidate { task_id, .. } if task_id == "lead")));
    // The Lead waits on a question.
    let mut asking = running_run_with_bot_done();
    asking.items[0].status = ItemStatus::Settled {
        state: "waiting".into(),
    };
    let paused = decide(&asking, &pause, 20);
    let resumed = decide(&paused.state, &resume, 30);
    assert_eq!(resumed.state.mao_phase, Phase::Coding);
    assert!(resumed.actions.is_empty(), "{:?}", resumed.actions);
}

#[test]
fn freezing_during_the_final_verification_resumes_into_the_review() {
    let frozen = decide(
        &verifying(),
        &Input::Pause {
            mode: PauseMode::Freeze,
            fingerprint: None,
        },
        10,
    );
    let checked = decide(&frozen.state, &done("verify/final/0", verified(0)), 20);
    assert!(checked.actions.is_empty(), "{:?}", checked.actions);
    assert_eq!(checked.state.mao_phase, Phase::Coding);
    let resumed = decide(
        &checked.state,
        &Input::Resume {
            note: None,
            agent: None,
            workspace_changed: false,
        },
        30,
    );
    // The gate goes on: with no independent reviewer known, it finishes.
    assert_eq!(resumed.state.mao_phase, Phase::Approved);
}

#[test]
fn a_lead_that_fails_or_is_cancelled_while_paused_ends_the_run_at_resume() {
    let resume = Input::Resume {
        note: None,
        agent: None,
        workspace_changed: false,
    };
    let pausing = decide(
        &running_run(),
        &Input::Pause {
            mode: PauseMode::AfterTurn,
            fingerprint: None,
        },
        10,
    );
    let failed = decide(&pausing.state, &settled("lead", "failed"), 20);
    let resumed = decide(&failed.state, &resume, 30);
    assert_eq!(attention(&as_run(resumed.state), &[]).state, "failed");

    let cancelled = decide(&frozen(), &settled("lead", "cancelled"), 200);
    let resumed = decide(&cancelled.state, &resume, 300);
    assert_eq!(resumed.state.mao_phase, Phase::Cancelled);
    assert!(actions(&resumed)
        .iter()
        .any(|a| matches!(a, Action::CancelTasks { .. })));
}

#[test]
fn the_lead_fixing_a_failed_item_itself_gets_it_verified_again() {
    let mut fixed = with_verify(
        item(
            "a",
            Role::Bot,
            ItemStatus::Settled {
                state: "verify_failed".into(),
            },
        ),
        "cargo test",
    );
    fixed.fix_rounds = 2;
    let state = run_state(vec![item("lead", Role::Lead, ItemStatus::Running), fixed]);
    let ended = decide(&state, &settled("lead", "done"), 10);
    let recheck = key_of(&ended, |a| matches!(a, Action::RunVerify { .. }));
    let passed = decide(&ended.state, &done(&recheck, verified(0)), 20);
    assert_eq!(
        find(&passed.state, "a").status,
        ItemStatus::Settled {
            state: "done".into()
        }
    );
    assert_ne!(code_of(&passed.state), "item_failed");
}

#[test]
fn a_failed_send_or_a_lost_review_needs_the_person() {
    let failure = ActionOutcome::Failed {
        reason: "session gone".into(),
    };
    // The "fix it" message cannot reach the Bot.
    let state = run_state(vec![
        item("lead", Role::Lead, ItemStatus::Running),
        with_verify(item("a", Role::Bot, ItemStatus::Running), "cargo test"),
    ]);
    let settle = decide(&state, &settled("a", "done"), 10);
    let verify = key_of(&settle, |a| matches!(a, Action::RunVerify { .. }));
    let fix = decide(&settle.state, &done(&verify, verified(1)), 20);
    let send = key_of(&fix, |a| matches!(a, Action::Send { .. }));
    let lost = decide(&fix.state, &done(&send, failure.clone()), 30);
    assert!(matches!(
        find(&lost.state, "a").status,
        ItemStatus::Failed { .. }
    ));
    assert_eq!(code_of(&lost.state), "item_failed");

    // A requirement cannot reach the Lead.
    let asked = decide(
        &running_run(),
        &Input::Requirement {
            text: "more".into(),
            lead_busy: false,
        },
        10,
    );
    let send = key_of(&asked, |a| matches!(a, Action::Send { .. }));
    let lost = decide(&asked.state, &done(&send, failure), 20);
    assert_eq!(code_of(&lost.state), "item_failed");
    assert!(!lost.state.requirements[0].delivered);

    // A review started without telling which task it is.
    let mut state = reviewing();
    state.gates.review_task_id = None;
    let started = decide(
        &state,
        &done(
            "review/run/1.1",
            ActionOutcome::Done {
                detail: serde_json::json!({}),
            },
        ),
        10,
    );
    let shown = attention(&as_run(started.state), &[]);
    assert_eq!(shown.state, "failed");
    assert!(shown.actions.contains(&"rework"));
}

#[test]
fn repeated_inputs_change_nothing() {
    let twice = |state: &RunState, input: &Input| {
        let once = decide(state, input, 10);
        let again = decide(&once.state, input, 20);
        (once, again)
    };
    let verify_bot = run_state(vec![
        item("lead", Role::Lead, ItemStatus::Running),
        with_verify(item("bot", Role::Bot, ItemStatus::Running), "cargo test"),
    ]);
    // A Bot's done.
    let (settle, again) = twice(&verify_bot, &settled("bot", "done"));
    assert!(again.actions.is_empty(), "{:?}", again.actions);
    assert_eq!(again.state, settle.state);
    // An item's verify result.
    let verify = key_of(&settle, |a| matches!(a, Action::RunVerify { .. }));
    let (_, again) = twice(&settle.state, &done(&verify, verified(1)));
    assert!(again.actions.is_empty(), "{:?}", again.actions);
    assert_eq!(find(&again.state, "bot").fix_rounds, 1);
    // An attempt's end.
    let quota = Input::AttemptEnded {
        task_id: "bot".into(),
        n: 1,
        end: AttemptEnd::Quota { resets_at_ms: None },
    };
    let (ended, again) = twice(&verify_bot, &quota);
    assert!(again.actions.is_empty(), "{:?}", again.actions);
    assert_eq!(find(&again.state, "bot").takeovers, 1);
    // A pick that found nobody: the same wait, under the same key.
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let nobody = done(
        &pick,
        ActionOutcome::Picked {
            spec: None,
            resets_at_ms: Some(5_000),
        },
    );
    let (wait, again) = twice(&ended.state, &nobody);
    assert_eq!(again.state.hold, wait.state.hold);
    let keys = |d: &Decision| d.actions.iter().map(|p| p.key.clone()).collect::<Vec<_>>();
    assert_eq!(keys(&again), keys(&wait));
    // A pick that found someone, with a check before the handover.
    let someone = done(
        &pick,
        ActionOutcome::Picked {
            spec: Some(spec("next")),
            resets_at_ms: None,
        },
    );
    let (_, again) = twice(&ended.state, &someone);
    assert!(again.actions.is_empty(), "{:?}", again.actions);
}

#[test]
fn a_stale_review_is_stopped_and_its_late_start_ignored() {
    let requirement = Input::Requirement {
        text: "Also log it".into(),
        lead_busy: false,
    };
    // The review task of the older version is stopped, and its round is
    // given back (the next gate's generation keeps the keys new).
    let asked = decide(&reviewing(), &requirement, 10);
    assert!(actions(&asked).contains(&Action::CancelTasks {
        task_ids: vec!["review".into()]
    }));
    assert_eq!(asked.state.gates.review_rounds, 0);
    // The older review had not started yet: when it does, it is stopped and
    // not taken for the current one.
    let mut pending = reviewing();
    pending.gates.review_task_id = None;
    let asked = decide(&pending, &requirement, 10);
    let started = decide(
        &asked.state,
        &done(
            "review/run/0.1",
            ActionOutcome::Done {
                detail: serde_json::json!({ "task_id": "r_old" }),
            },
        ),
        20,
    );
    assert_eq!(started.state.gates.review_task_id, None);
    assert!(actions(&started).contains(&Action::CancelTasks {
        task_ids: vec!["r_old".into()]
    }));
}

#[test]
fn the_gate_waits_for_the_leads_turn_after_the_last_bot() {
    // A Bot's turn starts and ends during the review: the gate is stale, and
    // runs again after the Lead's turn that hears of it.
    let working = decide(&reviewing(), &settled("bot", "working"), 10);
    let finished = decide(&working.state, &settled("bot", "done"), 20);
    assert_ne!(finished.state.gates.review, GateStatus::Running);
    assert_ne!(finished.state.mao_phase, Phase::Approved);
    let lead = lead_turn(&finished.state, 30);
    assert_eq!(lead.state.mao_phase, Phase::Approved);
    // The Lead finished first and waited for its Bot.
    let lead_done = decide(&running_run(), &settled("lead", "done"), 10);
    assert_eq!(lead_done.cause, "waiting_children");
    let bot_done = decide(&lead_done.state, &settled("bot", "done"), 20);
    assert_ne!(bot_done.state.mao_phase, Phase::Approved);
    let heard = lead_turn(&bot_done.state, 30);
    assert_eq!(heard.state.mao_phase, Phase::Approved);
}

#[test]
fn the_gates_own_tasks_neither_restart_nor_hold_it() {
    let created = decide(
        &verifying(),
        &Input::ItemCreated {
            task_id: "review".into(),
            role: Role::Review,
            title: "Review".into(),
            spec: WorkSpec::default(),
            agent: None,
        },
        10,
    );
    assert_eq!(created.state.gates.verification, GateStatus::Running);
    let mut state = running_run();
    state.items[1] = item("check", Role::Verify, ItemStatus::Running);
    let lead_done = decide(&state, &settled("lead", "done"), 10);
    assert_ne!(lead_done.cause, "waiting_children");
}

#[test]
fn work_finished_without_a_lead_fails_visibly() {
    let mut state = run_state(vec![item("bot", Role::Bot, ItemStatus::Running)]);
    state.lead_task_id = None;
    let finished = decide(&state, &settled("bot", "done"), 10);
    assert_eq!(finished.state.mao_phase, Phase::Failed);
    assert_eq!(code_of(&finished.state), "failed");
}

// --- The gate with the real quality module ----------------------------------

fn healthy(spec: ReviewerSpec) -> CandidateStatus {
    CandidateStatus {
        spec,
        health: "healthy".into(),
        reason: None,
        remaining_pct: None,
        resets_at_ms: None,
    }
}

/// The Lead's turn is about to end; the Bot finished and declared `cargo
/// test` unless `declared` is false; `reviewer` is a healthy model if given.
fn gate_run(declared: bool, reviewer: Option<ReviewerSpec>) -> RunState {
    let mut state = running_run_with_bot_done();
    if declared {
        state.items[1].spec.verify = vec!["cargo test".into()];
    }
    set_review_candidates(&mut state, reviewer.into_iter().map(healthy).collect());
    state
}

fn set_review_candidates(state: &mut RunState, candidates: Vec<CandidateStatus>) {
    state.route_decision = Some(crate::orchestration::router::RouteDecision {
        engine: "signal_cascade".into(),
        action: "stay".into(),
        cache_warm: false,
        skip_review: false,
        chosen_agent: "lead-agent".into(),
        chosen_model: None,
        reason: String::new(),
        latency_ms: 0,
        candidates,
    });
}

/// A Lead turn the task layer started (its notice) begins and ends.
fn lead_turn(state: &RunState, at: u64) -> Decision {
    let working = decide(state, &settled("lead", "working"), at);
    decide(&working.state, &settled("lead", "done"), at + 1)
}

/// The Lead's turn ends (with a turn that hears of the Bots' results, if it
/// has not) and every final command passes on `fp`.
fn through_verification(state: &RunState, fp: Option<&str>) -> Decision {
    let mut ended = decide(state, &settled("lead", "done"), 10);
    if ended.cause == "waiting_lead" {
        ended = lead_turn(&ended.state, 11);
    }
    let mut state = ended.state.clone();
    let mut last = ended;
    let keys: Vec<String> = last
        .actions
        .iter()
        .filter(|p| matches!(p.action, Action::RunVerify { item: None, .. }))
        .map(|p| p.key.clone())
        .collect();
    for key in keys {
        last = decide(
            &state,
            &done(
                &key,
                ActionOutcome::Verified {
                    exit_code: 0,
                    fingerprint: fp.map(str::to_owned),
                    changed: false,
                    task_id: "t_cmd".into(),
                },
            ),
            20,
        );
        state = last.state.clone();
    }
    last
}

/// The review planned in `decision` starts as task `review` and answers
/// with `result`, the workspace unchanged since the final verification.
fn reviewed(decision: &Decision, result: Option<WorkResult>, at: u64) -> Decision {
    let fp = decision.state.gates.verified.clone();
    let fp = fp.as_deref().unwrap_or("ws");
    reviewed_between(decision, result, at, Some(fp), Some(fp))
}

/// [`reviewed`], the workspace read as `started` when the review began and
/// as `settled` when it answered.
fn reviewed_between(
    decision: &Decision,
    result: Option<WorkResult>,
    at: u64,
    started: Option<&str>,
    settled: Option<&str>,
) -> Decision {
    let key = key_of(decision, |a| matches!(a, Action::StartReview { .. }));
    let started = decide(
        &decision.state,
        &done(
            &key,
            ActionOutcome::Done {
                detail: serde_json::json!({ "task_id": "review", "fingerprint": started }),
            },
        ),
        at,
    );
    decide(
        &started.state,
        &Input::TaskSettled {
            task_id: "review".into(),
            state: "done".into(),
            summary: Some("MAO_VERDICT: APPROVED".into()),
            result,
            turn: None,
            fingerprint: settled.map(str::to_owned),
        },
        at + 1,
    )
}

#[test]
fn a_pass_on_another_version_than_the_one_reviewed_runs_the_gate_again() {
    let verified = through_verification(&gate_run(true, Some(spec("reviewer"))), Some("fp1"));
    // Changed during the review; or the review read the same version
    // throughout, but not the one the verification passed on.
    for (started, settled) in [("fp1", "changed"), ("ws", "ws")] {
        let passed = reviewed_between(
            &verified,
            verdict(ReviewOutcome::Pass),
            30,
            Some(started),
            Some(settled),
        );
        assert_ne!(
            passed.state.mao_phase,
            Phase::Approved,
            "{started} {settled}"
        );
        assert_eq!(passed.state.gates.stale, verified.state.gates.stale + 1);
        assert!(
            actions(&passed)
                .iter()
                .any(|a| matches!(a, Action::RunVerify { .. })),
            "the gate checks again: {:?}",
            passed.actions
        );
    }
    // Without verification commands the review's own two readings decide.
    let unverified = through_verification(&gate_run(false, Some(spec("reviewer"))), Some("fp1"));
    assert_eq!(unverified.state.gates.verification, GateStatus::Unverified);
    let passed = reviewed_between(
        &unverified,
        verdict(ReviewOutcome::Pass),
        30,
        Some("ws"),
        Some("ws"),
    );
    assert_eq!(passed.state.mao_phase, Phase::Approved);
}

#[test]
fn a_review_of_a_workspace_whose_version_cannot_be_read_ends_at_the_person() {
    let verified = through_verification(&gate_run(true, Some(spec("reviewer"))), Some("fp1"));
    for (started, settled) in [(None, Some("fp1")), (Some("fp1"), None), (None, None)] {
        let passed = reviewed_between(
            &verified,
            verdict(ReviewOutcome::Pass),
            30,
            started,
            settled,
        );
        // One review, its pass shown, and nothing more started or finished.
        assert_ne!(
            passed.state.mao_phase,
            Phase::Approved,
            "{started:?} {settled:?}"
        );
        assert_eq!(passed.state.gates.stale, verified.state.gates.stale);
        assert_eq!(passed.state.gates.review, GateStatus::Unconfirmed);
        assert!(passed.state.gates.verdict.is_some());
        assert!(!actions(&passed)
            .iter()
            .any(|a| matches!(a, Action::RunVerify { .. } | Action::StartReview { .. })));
        let shown = crate::orchestration::attention::of_state(&passed.state, false, 0);
        assert_eq!((shown.state, shown.code), ("needs_you", "version_unknown"));
        assert!(shown.line.contains("could not be read"), "{}", shown.line);
        assert!(["rework", "approve", "cancel"]
            .iter()
            .all(|action| shown.actions.contains(action)));
        // The person decides.
        let approved = decide(
            &passed.state,
            &Input::Approve {
                leads_elsewhere: Vec::new(),
            },
            40,
        );
        assert_eq!(approved.state.mao_phase, Phase::Approved);
        // A rework is the person's: the pass is no request for changes.
        let reworked = decide(
            &passed.state,
            &Input::Rework {
                feedback: Some("Also the short flag".into()),
                chosen: false,
            },
            40,
        );
        let sent: Vec<String> = actions(&reworked)
            .into_iter()
            .filter_map(|action| match action {
                Action::Send { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(sent.len(), 1, "{:?}", reworked.actions);
        assert!(!sent[0].contains("Looked at it"), "{}", sent[0]);
    }
    // Changes requested on an unreadable workspace go the normal way.
    let rejected = reviewed_between(
        &verified,
        verdict(ReviewOutcome::ChangesRequested),
        30,
        None,
        None,
    );
    assert_eq!(rejected.cause, "review_changes");
}

#[test]
fn a_final_check_the_workspace_changed_under_runs_the_gate_again() {
    let mut ended = decide(
        &gate_run(true, Some(spec("reviewer"))),
        &settled("lead", "done"),
        10,
    );
    if ended.cause == "waiting_lead" {
        ended = lead_turn(&ended.state, 11);
    }
    let key = key_of(&ended, |a| {
        matches!(a, Action::RunVerify { item: None, .. })
    });
    let answered = decide(
        &ended.state,
        &done(
            &key,
            ActionOutcome::Verified {
                exit_code: 0,
                fingerprint: None,
                changed: true,
                task_id: "t_cmd".into(),
            },
        ),
        20,
    );
    assert_eq!(answered.state.gates.stale, ended.state.gates.stale + 1);
    let again = key_of(&answered, |a| {
        matches!(a, Action::RunVerify { item: None, .. })
    });
    assert_ne!(again, key, "the gate checks again");
    assert_eq!(answered.state.gates.review, GateStatus::Pending);
}

#[test]
fn final_review_never_uses_a_healthy_coding_pool_candidate() {
    let mut state = gate_run(true, None);
    state.worker_statuses = vec![healthy(spec("unused-coding-model"))];
    let gated = through_verification(&state, Some("fp"));
    assert_eq!(gated.state.gates.review, GateStatus::NotIndependent);
    assert!(!actions(&gated)
        .iter()
        .any(|a| matches!(a, Action::StartReview { .. })));
}

#[test]
fn an_author_whose_model_is_unreported_at_the_gate_leaves_nobody_independent() {
    let mut state = gate_run(true, Some(spec("reviewer")));
    // A Bot on another computer that has not reported its model.
    state.items[1].agent = None;
    let gated = through_verification(&state, Some("fp"));
    assert_eq!(gated.state.gates.review, GateStatus::NotIndependent);
    assert!(!actions(&gated)
        .iter()
        .any(|a| matches!(a, Action::StartReview { .. })));
}

#[test]
fn an_author_whose_model_is_reported_before_the_gate_gets_a_review() {
    let mut state = gate_run(true, Some(spec("reviewer")));
    state.items[1].agent = None;
    let reported = decide(
        &state,
        &Input::ItemCreated {
            task_id: "bot".into(),
            role: Role::Bot,
            title: "bot".into(),
            spec: WorkSpec::default(),
            agent: Some(spec("remote")),
        },
        5,
    );
    assert!(reported.state.gates.authors.contains(&spec("remote")));
    let gated = through_verification(&reported.state, Some("fp"));
    assert!(
        actions(&gated)
            .iter()
            .any(|a| matches!(a, Action::StartReview { .. })),
        "{:?}",
        gated.actions
    );
}

#[test]
fn every_end_of_a_run_closes_it() {
    let closes = |decision: &Decision| {
        actions(decision)
            .iter()
            .any(|a| matches!(a, Action::CloseRun { .. }))
    };
    let failed = decide(&running_run(), &settled("lead", "failed"), 10);
    assert_eq!(failed.state.mao_phase, Phase::Failed);
    assert!(closes(&failed), "a failed Lead: {:?}", failed.actions);
    let approved = decide(
        &failed.state,
        &Input::Approve {
            leads_elsewhere: Vec::new(),
        },
        20,
    );
    assert!(closes(&approved), "approved: {:?}", approved.actions);
    let verified = through_verification(&gate_run(true, Some(spec("reviewer"))), Some("fp"));
    let finished = reviewed(&verified, verdict(ReviewOutcome::Pass), 30);
    assert_eq!(finished.state.mao_phase, Phase::Approved);
    assert!(closes(&finished), "finished: {:?}", finished.actions);
    // A failed run can still be stopped: everything goes.
    let stopped = decide(&failed.state, &Input::Cancel, 40);
    assert_eq!(stopped.state.mao_phase, Phase::Cancelled);
    assert!(actions(&stopped)
        .iter()
        .any(|a| matches!(a, Action::CancelTasks { .. })));
}

#[test]
fn rework_of_a_failed_run_starts_the_lead_again() {
    let failed = decide(&running_run(), &settled("lead", "failed"), 10);
    let rework = decide(
        &failed.state,
        &Input::Rework {
            feedback: Some("Use the other flag".into()),
            chosen: false,
        },
        20,
    );
    let started = actions(&rework).into_iter().find_map(|a| match a {
        Action::StartAttempt { task_id, note, .. } => Some((task_id, note)),
        _ => None,
    });
    let (task_id, note) = started.expect("a new attempt of the Lead");
    assert_eq!(task_id, "lead");
    assert!(note.unwrap_or_default().contains("Use the other flag"));
}

#[test]
fn a_send_refused_between_attempts_goes_with_the_next_attempt() {
    let asked = decide(
        &running_run(),
        &Input::Requirement {
            text: "Also add docs".into(),
            lead_busy: true,
        },
        5,
    );
    let send = key_of(&asked, |a| matches!(a, Action::Send { .. }));
    let ended = decide(
        &asked.state,
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        6,
    );
    let refused = decide(
        &ended.state,
        &done(&send, ActionOutcome::BetweenAttempts {}),
        7,
    );
    assert_eq!(find(&refused.state, "lead").status, ItemStatus::Between);
    assert!(!refused.state.requirements[0].delivered);
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let next = decide(&refused.state, &done(&pick, picked(Some("y"))), 8);
    let note = actions(&next).into_iter().find_map(|a| match a {
        Action::StartAttempt { task_id, note, .. } if task_id == "lead" => note,
        _ => None,
    });
    assert!(
        note.as_deref().is_some_and(|n| n.contains("Also add docs")),
        "{:?}",
        next.actions
    );
}

fn verdict(outcome: ReviewOutcome) -> Option<WorkResult> {
    Some(WorkResult {
        review: Some(ReviewVerdict {
            outcome,
            summary: "Looked at it".into(),
            issues: vec![],
        }),
        ..Default::default()
    })
}

#[test]
fn a_single_strong_model_finishes_not_independently_reviewed() {
    // The only healthy model is the Lead's, under another agent.
    let same_model = ReviewerSpec {
        agent: "other".into(),
        model: Some("Provider/LEAD-AGENT-MODEL".into()),
        variant: None,
        machine: None,
    };
    let done = through_verification(&gate_run(true, Some(same_model)), Some("fp1"));
    assert!(actions(&done)
        .iter()
        .all(|a| !matches!(a, Action::StartReview { .. })));
    assert_eq!(done.state.gates.verification, GateStatus::Passed);
    assert_eq!(code_of(&done.state), "completed_self_reviewed");
}

#[test]
fn an_approved_review_on_the_verified_version_completes() {
    let verified = through_verification(&gate_run(true, Some(spec("reviewer"))), Some("fp1"));
    assert_eq!(verified.state.gates.verification, GateStatus::Passed);
    let approved = reviewed(&verified, verdict(ReviewOutcome::Pass), 30);
    assert_eq!(code_of(&approved.state), "completed");
}

#[test]
fn an_approved_review_without_a_verified_version_completes_unverified() {
    // No command declared.
    let unverified = through_verification(&gate_run(false, Some(spec("reviewer"))), Some("fp1"));
    let approved = reviewed(&unverified, verdict(ReviewOutcome::Pass), 30);
    assert_eq!(code_of(&approved.state), "completed_unverified");
    // Declared and passed, but with no fingerprint of the version checked.
    let unknown = through_verification(&gate_run(true, Some(spec("reviewer"))), None);
    assert_eq!(unknown.state.gates.verification, GateStatus::Unverified);
    let approved = reviewed(&unknown, verdict(ReviewOutcome::Pass), 30);
    assert_eq!(code_of(&approved.state), "completed_unverified");
}

#[test]
fn commands_only_a_bot_reported_are_never_run() {
    let mut state = gate_run(false, None);
    state.items[1].status = ItemStatus::Running;
    let reported = Some(WorkResult {
        verification: vec![VerifyClaim {
            command: "cargo test".into(),
            passed: Some(true),
        }],
        ..Default::default()
    });
    let bot = decide(
        &state,
        &Input::TaskSettled {
            task_id: "bot".into(),
            state: "done".into(),
            summary: None,
            result: reported,
            turn: None,
            fingerprint: None,
        },
        5,
    );
    // A claim is evidence: the gate runs nothing and is not passed.
    let done = through_verification(&bot.state, Some("fp1"));
    assert!(done.state.gates.runs.is_empty());
    assert_eq!(done.state.gates.verification, GateStatus::Unverified);
    assert_eq!(code_of(&done.state), "completed_unverified");
}

#[test]
fn a_check_a_bot_reported_failing_fails_the_verification_until_it_reports_otherwise() {
    let mut state = gate_run(true, None);
    state.items[1].status = ItemStatus::Running;
    let claims = |passed: bool| {
        Some(WorkResult {
            verification: vec![VerifyClaim {
                command: "cargo clippy".into(),
                passed: Some(passed),
            }],
            ..Default::default()
        })
    };
    let settle = |passed: bool| Input::TaskSettled {
        task_id: "bot".into(),
        state: "done".into(),
        summary: None,
        result: claims(passed),
        turn: None,
        fingerprint: None,
    };
    let bot = decide(&state, &settle(false), 5);
    let bot_check = key_of(&bot, |a| matches!(a, Action::RunVerify { .. }));
    let bot = decide(&bot.state, &done(&bot_check, verified(0)), 6);
    // The declared check passes; the claim still fails the verification,
    // and the Lead is asked to fix it. The claim itself never runs.
    let failed = through_verification(&bot.state, Some("fp1"));
    assert_ne!(failed.state.gates.verification, GateStatus::Passed);
    assert_eq!(sends_to(&failed, "lead").len(), 1, "{:?}", failed.actions);
    assert!(!failed
        .state
        .gates
        .runs
        .iter()
        .any(|run| run.command == "cargo clippy"));
    // The Bot's next result no longer reports it failing: the gate passes.
    let mut state = gate_run(true, None);
    state.items[1].status = ItemStatus::Running;
    let first = decide(&state, &settle(false), 5);
    let check = key_of(&first, |a| matches!(a, Action::RunVerify { .. }));
    let first = decide(&first.state, &done(&check, verified(0)), 6);
    let mut again = first.state.clone();
    again.items[1].status = ItemStatus::Running;
    let second = decide(&again, &settle(true), 7);
    let check = key_of(&second, |a| matches!(a, Action::RunVerify { .. }));
    let second = decide(&second.state, &done(&check, verified(0)), 8);
    let passed = through_verification(&second.state, Some("fp1"));
    assert_eq!(passed.state.gates.verification, GateStatus::Passed);
}

#[test]
fn a_review_that_cannot_be_read_is_a_rejection() {
    // Approval only in the reply text, nothing in `result.review`.
    let verified = through_verification(&gate_run(true, Some(spec("reviewer"))), Some("fp1"));
    let unread = reviewed(&verified, None, 30);
    assert_ne!(unread.state.mao_phase, Phase::Approved);
    assert_eq!(sends_to(&unread, "lead").len(), 1, "{:?}", unread.actions);
    // An oversized rejection reaches the state and the Lead bounded.
    let flood = Some(WorkResult {
        review: Some(ReviewVerdict {
            outcome: ReviewOutcome::ChangesRequested,
            summary: "x".repeat(100_000),
            issues: (0..500)
                .map(|n| ReviewIssue {
                    severity: "high".into(),
                    file: None,
                    line: None,
                    note: format!("issue {n} {}", "y".repeat(5_000)),
                })
                .collect(),
        }),
        ..Default::default()
    });
    let rejected = reviewed(&verified, flood, 30);
    let kept = rejected.state.gates.verdict.as_ref().expect("verdict");
    assert!(kept.summary.chars().count() <= 1_000);
    assert!(kept.issues.len() <= 16);
    let (text, _) = &sends_to(&rejected, "lead")[0];
    assert!(text.len() < 20_000, "{}", text.len());
}

#[test]
fn a_rejected_review_gets_fix_rounds_then_needs_the_person() {
    let mut state = gate_run(true, Some(spec("reviewer")));
    for round in 0..2u64 {
        let verified = through_verification(&state, Some(&format!("fp{round}")));
        let rejected = reviewed(
            &verified,
            verdict(ReviewOutcome::ChangesRequested),
            30 + round * 10,
        );
        assert_ne!(rejected.state.mao_phase, Phase::Approved);
        if round == 0 {
            assert_eq!(sends_to(&rejected, "lead").len(), 1);
            assert_eq!(code_of(&rejected.state), "working");
        } else {
            assert!(sends_to(&rejected, "lead").is_empty());
            assert_eq!(code_of(&rejected.state), "changes_requested");
        }
        state = rejected.state;
        state.items[0].status = ItemStatus::Running;
    }
}

// --- Fix round 2 ---------------------------------------------------------------

fn pause_after_turn() -> Input {
    Input::Pause {
        mode: PauseMode::AfterTurn,
        fingerprint: None,
    }
}

fn resume() -> Input {
    Input::Resume {
        note: None,
        agent: None,
        workspace_changed: false,
    }
}

fn settled_turn(task_id: &str, state: &str, turn: &str) -> Input {
    Input::TaskSettled {
        task_id: task_id.into(),
        state: state.into(),
        summary: None,
        result: None,
        turn: Some(turn.into()),
        fingerprint: None,
    }
}

fn picked(agent: Option<&str>) -> ActionOutcome {
    ActionOutcome::Picked {
        spec: agent.map(spec),
        resets_at_ms: None,
    }
}

#[test]
fn only_the_current_review_counts() {
    // An older review, known as a Review item, settles while the current
    // review `review` runs.
    let mut state = reviewing();
    state
        .items
        .push(item("r_old", Role::Review, ItemStatus::Running));
    let passed = decide(&state, &review_passes_by("r_old"), 10);
    assert_ne!(passed.state.mao_phase, Phase::Approved);
    assert_eq!(passed.state.gates.review, GateStatus::Running);
    let cancelled = decide(&state, &settled("r_old", "cancelled"), 10);
    assert_ne!(cancelled.state.mao_phase, Phase::Failed);
    assert_eq!(cancelled.state.gates.review, GateStatus::Running);
}

#[test]
fn a_bot_that_is_not_finished_holds_the_gate() {
    // Waiting on a permission prompt, or blocked on its question.
    let question = Input::TaskSettled {
        task_id: "bot".into(),
        state: "waiting".into(),
        summary: None,
        result: Some(WorkResult {
            question: Some("Which file?".into()),
            ..Default::default()
        }),
        turn: None,
        fingerprint: None,
    };
    for waiting in [settled("bot", "waiting"), question] {
        let bot = decide(&running_run(), &waiting, 5);
        let lead = decide(&bot.state, &settled("lead", "done"), 10);
        assert_ne!(lead.state.mao_phase, Phase::Approved);
        assert_eq!(lead.state.gates.verification, GateStatus::Pending);
        // Its turn end comes with no `working` before it: taken, and the
        // Lead's next turn opens the gate.
        let done = decide(&lead.state, &settled("bot", "done"), 20);
        assert_ne!(done.state.mao_phase, Phase::Approved);
        let heard = lead_turn(&done.state, 30);
        assert_eq!(heard.state.mao_phase, Phase::Approved);
    }
    // A Bot that fails while the Lead waits: the Lead hears first.
    for end in ["failed", "cancelled"] {
        let lead = decide(&running_run(), &settled("lead", "done"), 10);
        let bot = decide(&lead.state, &settled("bot", end), 20);
        assert_ne!(bot.state.mao_phase, Phase::Approved, "{end}");
        let heard = lead_turn(&bot.state, 30);
        assert_eq!(heard.state.mao_phase, Phase::Approved, "{end}");
    }
}

#[test]
fn a_repeated_item_created_changes_nothing() {
    let again = Input::ItemCreated {
        task_id: "bot".into(),
        role: Role::Bot,
        title: "bot title".into(),
        spec: WorkSpec::default(),
        agent: None,
    };
    let created = decide(&verifying(), &again, 10);
    assert_eq!(created.state, verifying());
    assert!(created.actions.is_empty());
}

#[test]
fn gate_keys_never_repeat() {
    let fail = |state: &RunState, key: &str, at: u64| decide(state, &done(key, verified(1)), at);
    let first = fail(&verifying(), "verify/final/0", 10);
    let (k1, _) = (key_of(&first, |a| matches!(a, Action::Send { .. })), ());
    // The Lead cannot be reached; the person retries it, and its next turn
    // fails the gate again.
    let mut state = first.state;
    state.items[0].status = ItemStatus::Failed {
        reason: "gone".into(),
    };
    let retried = decide(
        &state,
        &Input::RetryItem {
            task_id: "lead".into(),
            agent: Some(spec("lead-agent")),
        },
        20,
    );
    let ended = decide(&retried.state, &settled("lead", "done"), 30);
    let verify = key_of(&ended, |a| {
        matches!(a, Action::RunVerify { item: None, .. })
    });
    let second = fail(&ended.state, &verify, 40);
    let k2 = key_of(&second, |a| matches!(a, Action::Send { .. }));
    assert_ne!(k1, k2);
}

#[test]
fn quota_holds_are_per_item() {
    let mut state = run_state(vec![
        item("lead", Role::Lead, ItemStatus::Running),
        item("a", Role::Bot, ItemStatus::Between),
        item("b", Role::Bot, ItemStatus::Between),
    ]);
    state.items[1].agent = None;
    state.items[2].agent = None;
    // `a` used up its waits.
    let used = format!("pick/a/{}t1", "w.".repeat(usize::from(MAX_QUOTA_WAITS)));
    let a = decide(&state, &done(&used, picked(None)), 10);
    assert_eq!(code_of(&a.state), "quota_exhausted");
    // `b` waits, then gets a model: `a` still needs the person.
    let b = decide(&a.state, &done("pick/b/t1", picked(None)), 20);
    assert_eq!(code_of(&b.state), "quota_exhausted");
    let b_key = key_of(&b, |a| matches!(a, Action::PickCandidate { .. }));
    let b = decide(&b.state, &done(&b_key, picked(Some("fresh"))), 30);
    assert_eq!(code_of(&b.state), "quota_exhausted");
    // Another item's wait never hides a failed item.
    let mut failed = state.clone();
    failed.items[2].status = ItemStatus::Failed { reason: "x".into() };
    let waiting = decide(&failed, &done("pick/a/t1", picked(None)), 10);
    assert_eq!(code_of(&waiting.state), "item_failed");
}

#[test]
fn nothing_finishes_while_paused() {
    // The review passes while paused, after a requirement was queued.
    let paused = decide(&reviewing(), &pause_after_turn(), 10);
    let asked = decide(
        &paused.state,
        &Input::Requirement {
            text: "Also log it".into(),
            lead_busy: false,
        },
        20,
    );
    let passed = decide(&asked.state, &review_passes(), 30);
    assert_ne!(passed.state.mao_phase, Phase::Approved);
    let resumed = decide(&passed.state, &resume(), 40);
    assert_ne!(resumed.state.mao_phase, Phase::Approved);
    assert_eq!(sends_to(&resumed, "lead").len(), 1);
    assert_ne!(resumed.state.gates.review, GateStatus::Running);
    // With nothing queued, the verdict is applied at resume.
    let passed = decide(&paused.state, &review_passes(), 30);
    assert_ne!(passed.state.mao_phase, Phase::Approved);
    let resumed = decide(&passed.state, &resume(), 40);
    assert_eq!(resumed.state.mao_phase, Phase::Approved);
}

#[test]
fn a_takeover_held_by_a_pause_goes_on_at_resume() {
    // The Lead's turn is over, so the pause is complete at once.
    let mut state = running_run();
    state.items[0].status = ItemStatus::Settled {
        state: "done".into(),
    };
    state.items[1] = with_verify(item("bot", Role::Bot, ItemStatus::Between), "cargo test");
    state.items[1].agent = None;
    let reverify = decide(&state, &done("pick/bot/t1", picked(Some("next"))), 10);
    let check = key_of(&reverify, |a| matches!(a, Action::RunVerify { .. }));
    let paused = decide(&reverify.state, &pause_after_turn(), 20);
    let starts = |d: &Decision| {
        actions(d)
            .iter()
            .filter(|a| matches!(a, Action::StartAttempt { .. }))
            .count()
    };
    // The check answers after the resume.
    let resumed = decide(&paused.state, &resume(), 30);
    let answered = decide(&resumed.state, &done(&check, verified(0)), 40);
    assert_eq!(starts(&answered), 1, "{:?}", answered.actions);
    // The check answers while paused.
    let answered = decide(&paused.state, &done(&check, verified(0)), 25);
    let resumed = decide(&answered.state, &resume(), 30);
    assert_eq!(starts(&resumed), 1, "{:?}", resumed.actions);
}

#[test]
fn a_model_that_wrote_part_of_the_work_never_reviews_it() {
    let mut state = running_run();
    set_review_candidates(&mut state, vec![healthy(spec("bot-agent"))]);
    let ended = decide(
        &state,
        &Input::AttemptEnded {
            task_id: "bot".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let taken = decide(&ended.state, &done(&pick, picked(Some("y"))), 20);
    let bot = decide(&taken.state, &settled("bot", "done"), 30);
    let lead = decide(&bot.state, &settled("lead", "done"), 40);
    let lead = lead_turn(&lead.state, 50);
    assert!(
        actions(&lead)
            .iter()
            .all(|a| !matches!(a, Action::StartReview { .. })),
        "{:?}",
        lead.actions
    );
    assert_eq!(lead.state.gates.review, GateStatus::NotIndependent);
}

#[test]
fn a_turn_end_seen_before_is_a_no_op() {
    let first = decide(&verifying(), &settled_turn("lead", "done", "1.3"), 10);
    assert!(actions(&first)
        .iter()
        .any(|a| matches!(a, Action::RunVerify { .. })));
    let again = decide(&first.state, &settled_turn("lead", "done", "1.3"), 20);
    assert!(again.actions.is_empty(), "{:?}", again.actions);
    assert_eq!(again.state, first.state);
}

#[test]
fn a_review_settled_before_its_start_is_not_lost() {
    let mut state = reviewing();
    state.gates.review_task_id = None;
    let early = review_passes_by("rv");
    let settled = decide(&state, &early, 10);
    assert_ne!(settled.state.mao_phase, Phase::Approved);
    let review = Input::ItemCreated {
        task_id: "rv".into(),
        role: Role::Review,
        title: "Review".into(),
        spec: WorkSpec::default(),
        agent: None,
    };
    let settled = decide(&settled.state, &review, 15);
    let started = decide(
        &settled.state,
        &done(
            "review/run/1.1",
            ActionOutcome::Done {
                detail: serde_json::json!({ "task_id": "rv", "fingerprint": "fp" }),
            },
        ),
        20,
    );
    assert_eq!(started.state.mao_phase, Phase::Approved);
    let review = started.state.items.iter().find(|item| item.task_id == "rv");
    assert_eq!(
        review.map(|item| &item.status),
        Some(&ItemStatus::Settled {
            state: "done".into()
        })
    );
    // An entry nobody claims changes nothing.
    let mut stale = state.clone();
    stale.gates.review = GateStatus::Pending;
    let unclaimed = decide(&stale, &early, 10);
    assert_eq!(unclaimed.state.mao_phase, stale.mao_phase);
    assert!(unclaimed.actions.is_empty());
}

#[test]
fn a_run_without_a_lead_never_sits() {
    // The last Bot settles while paused.
    let mut state = run_state(vec![item("bot", Role::Bot, ItemStatus::Running)]);
    state.lead_task_id = None;
    let paused = decide(&state, &pause_after_turn(), 10);
    let settled = decide(&paused.state, &settled("bot", "done"), 20);
    let resumed = decide(&settled.state, &resume(), 30);
    assert_eq!(code_of(&resumed.state), "failed");
    // The last item is skipped.
    let mut state = run_state(vec![
        item("a", Role::Bot, ItemStatus::Failed { reason: "x".into() }),
        item(
            "b",
            Role::Bot,
            ItemStatus::Settled {
                state: "done".into(),
            },
        ),
    ]);
    state.lead_task_id = None;
    let skipped = decide(
        &state,
        &Input::SkipItem {
            task_id: "a".into(),
        },
        10,
    );
    assert_eq!(code_of(&skipped.state), "failed");
}

#[test]
fn the_lead_ending_its_attempt_completes_a_pause() {
    let pausing = decide(&running_run(), &pause_after_turn(), 10);
    assert_eq!(code_of(&pausing.state), "pausing");
    let ended = decide(
        &pausing.state,
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        20,
    );
    assert_eq!(code_of(&ended.state), "paused");
    let resumed = decide(&ended.state, &resume(), 30);
    assert!(actions(&resumed)
        .iter()
        .any(|a| matches!(a, Action::PickCandidate { task_id, .. } if task_id == "lead")));
}

#[test]
fn commands_passed_on_different_versions_do_not_pass_the_gate() {
    let mut state = gate_run(true, None);
    state.items[0].spec.verify = vec!["cargo clippy".into()];
    let ended = decide(&state, &settled("lead", "done"), 10);
    let keys: Vec<String> = ended
        .actions
        .iter()
        .filter(|p| matches!(p.action, Action::RunVerify { item: None, .. }))
        .map(|p| p.key.clone())
        .collect();
    assert_eq!(keys.len(), 2);
    let mut state = ended.state;
    for (n, key) in keys.iter().enumerate() {
        let answer = ActionOutcome::Verified {
            exit_code: 0,
            fingerprint: Some(format!("fp{n}")),
            changed: false,
            task_id: "t_cmd".into(),
        };
        state = decide(&state, &done(key, answer), 20).state;
    }
    assert_ne!(state.gates.verification, GateStatus::Passed);
}

// --- Fix round 2, part 2 -------------------------------------------------------

/// The final run with pending id `id` answers `exit_code` on `fp`.
fn final_answer(id: usize, exit_code: i32, fp: Option<&str>) -> Input {
    done(
        &format!("verify/final/{id}"),
        ActionOutcome::Verified {
            exit_code,
            fingerprint: fp.map(str::to_owned),
            changed: false,
            task_id: "t_cmd".into(),
        },
    )
}

#[test]
fn a_rejection_is_never_lost() {
    for declared in [true, false] {
        let verified =
            through_verification(&gate_run(declared, Some(spec("reviewer"))), Some("fp1"));
        let rejected = reviewed(&verified, verdict(ReviewOutcome::ChangesRequested), 30);
        assert_eq!(sends_to(&rejected, "lead").len(), 1);
        // The reviewer is gone when the Lead's fix is done.
        let mut state = rejected.state;
        set_review_candidates(&mut state, Vec::new());
        let again = through_verification(&state, Some("fp2"));
        assert_eq!(
            code_of(&again.state),
            "changes_requested",
            "declared {declared}"
        );
        assert!(again.state.gates.verdict.is_some());
    }
}

#[test]
fn a_pass_does_not_survive_a_change_while_paused() {
    let freeze = Input::Pause {
        mode: PauseMode::Freeze,
        fingerprint: Some("fp1".into()),
    };
    let frozen = decide(&verifying(), &freeze, 10);
    let passed = decide(&frozen.state, &final_answer(0, 0, Some("fp1")), 20);
    assert_eq!(passed.state.gates.verification, GateStatus::Passed);
    let resumed = decide(
        &passed.state,
        &Input::Resume {
            note: None,
            agent: None,
            workspace_changed: true,
        },
        30,
    );
    assert_ne!(resumed.state.mao_phase, Phase::Approved);
    assert!(actions(&resumed)
        .iter()
        .any(|a| matches!(a, Action::RunVerify { item: None, .. })));
}

#[test]
fn declared_commands_only_accumulate() {
    // A later copy of the item with other checks does not drop its own.
    let mut state = gate_run(true, None);
    let replaced = decide(
        &state,
        &Input::ItemCreated {
            task_id: "bot".into(),
            role: Role::Bot,
            title: "bot title".into(),
            spec: WorkSpec {
                verify: vec!["cargo check".into()],
                ..Default::default()
            },
            agent: None,
        },
        5,
    );
    let ended = decide(&replaced.state, &settled("lead", "done"), 10);
    assert!(actions(&ended).iter().any(
        |a| matches!(a, Action::RunVerify { item: None, command } if command == "cargo test")
    ));
    // A command that failed stays in the plan after its item is skipped.
    let failed = decide(&verifying(), &final_answer(0, 1, Some("fp1")), 10);
    state = failed.state;
    state.items[1].status = ItemStatus::Failed { reason: "x".into() };
    let skipped = decide(
        &state,
        &Input::SkipItem {
            task_id: "bot".into(),
        },
        20,
    );
    let ended = decide(&skipped.state, &settled("lead", "done"), 30);
    assert!(actions(&ended).iter().any(
        |a| matches!(a, Action::RunVerify { item: None, command } if command == "cargo test")
    ));
}

#[test]
fn nothing_is_dropped_silently() {
    // A failure reported with a command too long to carry still counts.
    let mut state = gate_run(true, None);
    state.items[1].status = ItemStatus::Running;
    let long = format!("cargo test -- {}", "x".repeat(400));
    let bot = decide(
        &state,
        &Input::TaskSettled {
            task_id: "bot".into(),
            state: "done".into(),
            summary: None,
            result: Some(WorkResult {
                verification: vec![VerifyClaim {
                    command: long,
                    passed: Some(false),
                }],
                ..Default::default()
            }),
            turn: None,
            fingerprint: None,
        },
        5,
    );
    let bot_check = key_of(&bot, |a| matches!(a, Action::RunVerify { .. }));
    let bot = decide(&bot.state, &done(&bot_check, verified(0)), 6);
    let done = through_verification(&bot.state, Some("fp1"));
    assert_ne!(done.state.gates.verification, GateStatus::Passed);
    assert_eq!(sends_to(&done, "lead").len(), 1, "{:?}", done.actions);
    // More declared commands than the cap runs.
    let mut state = gate_run(true, None);
    state.items[1].spec.verify = (0..9).map(|n| format!("check-{n}")).collect();
    let done = through_verification(&state, Some("fp1"));
    assert_eq!(done.state.gates.verification, GateStatus::Unverified);
    assert!(done.state.gates.skipped.iter().any(|c| c == "check-8"));
}

#[test]
fn a_failure_stays_until_disproved_on_a_known_version() {
    let failed = decide(&verifying(), &final_answer(0, 1, Some("fp1")), 10);
    assert_eq!(sends_to(&failed, "lead").len(), 1);
    let ended = decide(&failed.state, &settled("lead", "done"), 20);
    let verify = key_of(&ended, |a| {
        matches!(a, Action::RunVerify { item: None, .. })
    });
    let id: usize = verify.rsplit('/').next().unwrap().parse().unwrap();
    // The pass carries no fingerprint: the failure is not disproved.
    let unknown = decide(&ended.state, &final_answer(id, 0, None), 30);
    assert_ne!(unknown.state.mao_phase, Phase::Approved);
    assert_ne!(unknown.state.gates.verification, GateStatus::Unverified);
    assert_eq!(sends_to(&unknown, "lead").len(), 1, "{:?}", unknown.actions);
}

#[test]
fn verify_runs_are_told_apart_by_id_not_by_time() {
    // The gate goes stale and starts again in the same millisecond.
    let asked = requirement_sent(&verifying(), "Also log it", 5);
    let ended = decide(&asked.state, &settled("lead", "done"), 5);
    let verify = key_of(&ended, |a| {
        matches!(a, Action::RunVerify { item: None, .. })
    });
    assert_eq!(verify, "verify/final/1");
    // The current run passes with no fingerprint; the stale one answers
    // last on an older version. That version is not the one checked.
    let current = decide(&ended.state, &final_answer(1, 0, None), 6);
    let stale = decide(&current.state, &final_answer(0, 0, Some("old")), 7);
    assert_eq!(stale.state.gates.verification, GateStatus::Unverified);
    assert_eq!(code_of(&stale.state), "completed_unverified");
}

#[test]
fn a_repeated_final_answer_changes_nothing() {
    let answered = decide(&verifying(), &final_answer(0, 0, Some("fp1")), 10);
    assert_eq!(answered.state.gates.verification, GateStatus::Passed);
    let again = decide(&answered.state, &final_answer(0, 1, Some("fp1")), 20);
    assert_eq!(again.state, answered.state);
    assert!(again.actions.is_empty());
}

// --- Fix round 3 ---------------------------------------------------------------

#[test]
fn the_gate_waits_for_a_lead_turn_that_began_after_the_last_bot_result() {
    // The Bot fails while the Lead's turn is still running.
    let bot = decide(&running_run(), &settled("bot", "failed"), 10);
    let lead = decide(&bot.state, &settled("lead", "done"), 20);
    assert_ne!(lead.state.mao_phase, Phase::Approved);
    // The notice turn starts after the failure; its end opens the gate.
    let notice = decide(&lead.state, &settled("lead", "working"), 30);
    let heard = decide(&notice.state, &settled("lead", "done"), 40);
    assert_eq!(heard.state.mao_phase, Phase::Approved);
}

#[test]
fn waiting_for_the_lead_to_read_bot_results_is_shown_and_has_a_way_out() {
    let bot = decide(&running_run(), &settled("bot", "failed"), 10);
    let lead = decide(&bot.state, &settled("lead", "done"), 20);
    let shown = attention(&as_run(lead.state.clone()), &[]);
    assert_eq!(shown.code, "waiting_lead");
    assert_eq!(shown.params.count, Some(1));
    assert!(shown.actions.contains(&"retry_item"));
    // The person's retry sends the Lead one message with what it missed.
    let retry = Input::RetryItem {
        task_id: "lead".into(),
        agent: None,
    };
    let told = decide(&lead.state, &retry, 30);
    let sends = sends_to(&told, "lead");
    assert_eq!(sends.len(), 1, "{:?}", told.actions);
    assert!(sends[0].0.contains("bot title"));
    assert!(told
        .actions
        .iter()
        .all(|p| !matches!(p.action, Action::StartAttempt { .. })));
    // That turn's end opens the gate.
    let heard = decide(&told.state, &settled("lead", "done"), 40);
    assert_eq!(heard.state.mao_phase, Phase::Approved);
}

#[test]
fn the_gates_own_tasks_are_not_work() {
    // A verify task announced as an item finishes during the verification.
    let mut state = verifying();
    state
        .items
        .push(item("chk", Role::Verify, ItemStatus::Running));
    let checked = decide(&state, &settled("chk", "done"), 10);
    assert_eq!(checked.state.gates.verification, GateStatus::Running);
    assert_eq!(checked.state.gates.settles, state.gates.settles);
    // A review task announced as an item, frozen and resumed: it gets no
    // "continue"; the review is asked for again.
    let mut state = reviewing();
    set_review_candidates(&mut state, vec![healthy(spec("reviewer"))]);
    state
        .items
        .push(item("review", Role::Review, ItemStatus::Running));
    let freeze = Input::Pause {
        mode: PauseMode::Freeze,
        fingerprint: None,
    };
    let frozen = decide(&state, &freeze, 10);
    assert!(frozen
        .state
        .outbox
        .iter()
        .all(|out| out.task_id != "review"));
    let resumed = decide(&frozen.state, &resume(), 20);
    assert!(
        sends_to(&resumed, "review").is_empty(),
        "{:?}",
        resumed.actions
    );
    assert!(actions(&resumed)
        .iter()
        .any(|a| matches!(a, Action::StartReview { .. })));
}

#[test]
fn a_takeover_is_not_lost_to_the_items_own_check() {
    let mut state = running_run();
    state.items[1].spec.verify = vec!["cargo test".into()];
    let bot = decide(&state, &settled("bot", "done"), 10);
    let check = key_of(&bot, |a| matches!(a, Action::RunVerify { .. }));
    let ended = decide(
        &bot.state,
        &Input::AttemptEnded {
            task_id: "bot".into(),
            n: 1,
            end: AttemptEnd::Failed {
                reason: "gone".into(),
            },
        },
        20,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let picked_next = decide(&ended.state, &done(&pick, picked(Some("next"))), 30);
    let reverify = key_of(&picked_next, |a| matches!(a, Action::RunVerify { .. }));
    assert!(
        reverify.starts_with("reverify/bot/"),
        "the takeover was dropped"
    );
    // The item's own check still counts: it passed, so the work is done.
    let answered = decide(&picked_next.state, &done(&check, verified(0)), 40);
    assert_eq!(
        find(&answered.state, "bot").status,
        ItemStatus::Settled {
            state: "done".into()
        }
    );
}

#[test]
fn a_waiting_and_the_done_of_one_turn_are_both_taken() {
    let waiting = decide(&running_run(), &settled_turn("bot", "waiting", "1.1"), 10);
    let done = decide(&waiting.state, &settled_turn("bot", "done", "1.1"), 20);
    assert_eq!(
        find(&done.state, "bot").status,
        ItemStatus::Settled {
            state: "done".into()
        }
    );
    // The same event twice is still one.
    let again = decide(&done.state, &settled_turn("bot", "done", "1.1"), 30);
    assert_eq!(again.state, done.state);
}

#[test]
fn a_requirement_for_a_lead_between_attempts_is_never_lost() {
    // The Lead's attempt ends during the gate.
    let ended = decide(
        &verifying(),
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let asked = decide(
        &ended.state,
        &Input::Requirement {
            text: "Also log it".into(),
            lead_busy: false,
        },
        20,
    );
    let passed = decide(&asked.state, &final_answer(0, 0, Some("fp1")), 30);
    assert_ne!(passed.state.mao_phase, Phase::Approved);
    // The Lead's next attempt gets it.
    let started = decide(&passed.state, &done(&pick, picked(Some("next"))), 40);
    assert!(
        start_note(&started, "lead").is_some_and(|note| note.contains("Also log it")),
        "{:?}",
        started.actions
    );
}

#[test]
fn an_author_whose_model_was_unknown_blocks_independence_for_good() {
    let mut state = running_run();
    set_review_candidates(&mut state, vec![healthy(spec("reviewer"))]);
    let created = decide(
        &state,
        &Input::ItemCreated {
            task_id: "b2".into(),
            role: Role::Bot,
            title: "b2".into(),
            spec: WorkSpec::default(),
            agent: None,
        },
        5,
    );
    let ended = decide(
        &created.state,
        &Input::AttemptEnded {
            task_id: "b2".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let mut state = decide(&ended.state, &done(&pick, picked(Some("y"))), 20).state;
    for input in [
        settled("b2", "done"),
        settled("bot", "done"),
        settled("lead", "done"),
        settled("lead", "working"),
        settled("lead", "done"),
    ] {
        state = decide(&state, &input, 30).state;
    }
    assert_eq!(state.gates.review, GateStatus::NotIndependent);
}

#[test]
fn a_known_failure_is_never_dropped_by_the_cap() {
    let failed_run = |command: &str| VerifyRun {
        command: command.into(),
        task_id: None,
        exit_code: Some(1),
        fingerprint: Some("fp0".into()),
        at_ms: 1,
        item: None,
    };
    // Eight declared commands fill the plan; `lint` failed before.
    let mut state = gate_run(true, None);
    state.items[1].spec.verify = (0..8).map(|n| format!("check-{n}")).collect();
    state.gates.runs.push(failed_run("lint"));
    let ended = decide(&state, &settled("lead", "done"), 10);
    assert!(actions(&ended)
        .iter()
        .any(|a| matches!(a, Action::RunVerify { command, .. } if command == "lint")));
    // More known failures than the plan holds: the gate fails.
    let mut state = gate_run(true, None);
    state.items[1].spec.verify = (0..9).map(|n| format!("check-{n}")).collect();
    for n in 0..9 {
        state.gates.runs.push(failed_run(&format!("check-{n}")));
    }
    let done = through_verification(&state, Some("fp1"));
    assert_ne!(code_of(&done.state), "completed_unverified");
    assert_eq!(sends_to(&done, "lead").len(), 1, "{:?}", done.actions);
}

#[test]
fn a_bot_waiting_for_the_person_outranks_a_quota_wait() {
    let mut state = run_state(vec![
        item("lead", Role::Lead, ItemStatus::Running),
        item("a", Role::Bot, ItemStatus::Between),
        item("b", Role::Bot, ItemStatus::Running),
    ]);
    state.items[1].agent = None;
    let waiting = decide(&state, &settled("b", "waiting"), 10);
    let quota = decide(&waiting.state, &done("pick/a/t1", picked(None)), 20);
    let shown = attention(&as_run(quota.state.clone()), &[]);
    assert_eq!(shown.code, "waiting_answer");
    assert_eq!(shown.params.item.as_deref(), Some("b"));
}

#[test]
fn accepted_native_chat_invalidates_final_review_without_sending_the_message_again() {
    let mut state = running_run();
    state.gates.verification = GateStatus::Passed;
    state.gates.review = GateStatus::Running;
    state.gates.review_task_id = Some("review-old".into());
    let changed = decide(
        &state,
        &Input::LeadPromptAccepted {
            text: "Also verify the empty case".into(),
        },
        25,
    );
    assert_eq!(changed.state.items, state.items);
    assert_eq!(changed.state.requirements.len(), 1);
    assert!(changed.state.requirements[0].delivered);
    assert_eq!(
        changed.state.requirements[0].text,
        "Also verify the empty case"
    );
    assert_eq!(changed.state.gates.review, GateStatus::Pending);
    assert_eq!(changed.state.gates.verification, GateStatus::Pending);
    assert!(sends_to(&changed, "lead").is_empty());
    assert!(!changed.state.accepted);
}

#[test]
fn a_gate_that_keeps_going_stale_needs_the_person() {
    let mut state = gate_run(true, Some(spec("reviewer")));
    let mut last = decide(&state, &settled("lead", "done"), 10);
    for n in 0..=MAX_STALE_RESTARTS {
        let at = 100 * (u64::from(n) + 1);
        let asked = requirement_sent(&last.state, &format!("More {n}"), at);
        last = decide(&asked.state, &settled("lead", "done"), at + 1);
    }
    assert!(last.actions.iter().all(|p| !matches!(
        p.action,
        Action::RunVerify { .. } | Action::StartReview { .. }
    )));
    state = last.state;
    assert_eq!(code_of(&state), "failed");
}

#[test]
fn a_state_stored_before_these_fields_still_loads_and_runs() {
    // A mid-gate state of a run whose Lead heard a Bot result, stored before
    // the fields of the last two rounds existed.
    let mut state = gate_run(false, Some(spec("reviewer")));
    state.items[1].status = ItemStatus::Running;
    let bot = decide(
        &state,
        &Input::TaskSettled {
            task_id: "bot".into(),
            state: "done".into(),
            summary: None,
            result: Some(WorkResult {
                verification: vec![VerifyClaim {
                    command: "cargo test".into(),
                    passed: Some(true),
                }],
                ..Default::default()
            }),
            turn: None,
            fingerprint: None,
        },
        1,
    );
    // The final gate has a check to run: the Lead declared it for the Bot.
    let mut bot_state = bot.state.clone();
    bot_state.items[1].spec.verify = vec!["cargo test".into()];
    let ended = decide(&bot_state, &settled("lead", "done"), 2);
    let check = lead_turn(&ended.state, 3);
    let final_check = key_of(&check, |a| {
        matches!(a, Action::RunVerify { item: None, .. })
    });
    let mut stored = serde_json::to_value(&check.state).unwrap();
    let gates = stored["gates"].as_object_mut().unwrap();
    for field in [
        "generation",
        "settles",
        "heard",
        "authors",
        "unplaced",
        "quota",
        "turns",
        "failed_agents",
        "skipped",
        "rejection",
        "final_batch",
        "turn_from",
        "notes",
        "authors_unknown",
        "reviews",
        "stale",
    ] {
        gates.remove(field);
    }
    for pending in gates["pending"].as_array_mut().unwrap() {
        let pending = pending.as_object_mut().unwrap();
        for field in ["kind", "batch", "failed", "attempt"] {
            pending.remove(field);
        }
    }
    let loaded: RunState = serde_json::from_value(stored).unwrap();
    // It loads, takes the final check's answer, and goes on to the review.
    let answered = decide(&loaded, &done(&final_check, verified(0)), 10);
    assert_ne!(answered.state.gates.verification, GateStatus::Running);
    assert!(actions(&answered)
        .iter()
        .any(|a| matches!(a, Action::StartReview { .. })));
}

#[test]
fn a_lead_turn_that_waited_through_a_bot_result_has_not_heard_it() {
    let lead = decide(&running_run(), &settled("lead", "waiting"), 5);
    let bot = decide(&lead.state, &settled("bot", "failed"), 10);
    // The same turn goes on after its prompt and ends.
    let resumed = decide(&bot.state, &settled("lead", "working"), 20);
    let ended = decide(&resumed.state, &settled("lead", "done"), 30);
    assert_ne!(ended.state.mao_phase, Phase::Approved);
    assert_eq!(ended.cause, "waiting_lead");
}

#[test]
fn a_frozen_final_check_runs_once_more_with_new_keys() {
    let mut state = verifying();
    state
        .items
        .push(item("chk", Role::Verify, ItemStatus::Running));
    let freeze = Input::Pause {
        mode: PauseMode::Freeze,
        fingerprint: None,
    };
    let frozen = decide(&state, &freeze, 10);
    // The cut run answers while frozen: it counts for nothing.
    let cut = decide(&frozen.state, &final_answer(0, 1, Some("fp1")), 15);
    let resumed = decide(&cut.state, &resume(), 20);
    let checks: Vec<String> = resumed
        .actions
        .iter()
        .filter(|p| matches!(p.action, Action::RunVerify { item: None, .. }))
        .map(|p| p.key.clone())
        .collect();
    assert_eq!(checks.len(), 1, "{:?}", resumed.actions);
    assert_ne!(checks[0], "verify/final/0");
    assert_eq!(resumed.state.gates.stale, 0);
    assert!(
        sends_to(&resumed, "lead").is_empty(),
        "{:?}",
        resumed.actions
    );
}

// --- Fix round 4 ---------------------------------------------------------------

fn requirement(text: &str, lead_busy: bool) -> Input {
    Input::Requirement {
        text: text.into(),
        lead_busy,
    }
}

fn start_note(decision: &Decision, task_id: &str) -> Option<String> {
    actions(decision)
        .into_iter()
        .find_map(|action| match action {
            Action::StartAttempt {
                task_id: to, note, ..
            } if to == task_id => Some(note.unwrap_or_default()),
            _ => None,
        })
}

/// The person's requirement, sent to the Lead and answered done.
fn requirement_sent(state: &RunState, text: &str, at: u64) -> Decision {
    let asked = decide(state, &requirement(text, false), at);
    let send = key_of(&asked, |a| matches!(a, Action::Send { .. }));
    decide(&asked.state, &answered_done(&send), at)
}

fn answered_done(key: &str) -> Input {
    done(
        key,
        ActionOutcome::Done {
            detail: serde_json::json!({}),
        },
    )
}

#[test]
fn a_requirement_travels_in_the_message_that_begins_the_leads_turn() {
    // Sequence A: the Lead's attempt ends, a requirement comes, the next
    // attempt starts.
    let ended = decide(
        &running_run_with_bot_done(),
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Quota { resets_at_ms: None },
        },
        10,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let asked = decide(&ended.state, &requirement("Also log it", false), 20);
    let started = decide(&asked.state, &done(&pick, picked(Some("next"))), 30);
    assert!(start_note(&started, "lead").is_some_and(|note| note.contains("Also log it")));
    assert!(
        sends_to(&started, "lead").is_empty(),
        "{:?}",
        started.actions
    );
    // The handoff turn ends before its start is answered: not yet.
    let turn = decide(&started.state, &settled("lead", "done"), 40);
    assert_ne!(turn.state.mao_phase, Phase::Approved);
    // The start was delivered: the turn that ended carried it.
    let start = key_of(&started, |a| matches!(a, Action::StartAttempt { .. }));
    let delivered = decide(&turn.state, &answered_done(&start), 50);
    assert_eq!(delivered.state.mao_phase, Phase::Approved);

    // Sequence B: frozen, a requirement, resume: one turn carries both.
    let frozen = decide(
        &running_run_with_bot_done(),
        &Input::Pause {
            mode: PauseMode::Freeze,
            fingerprint: None,
        },
        10,
    );
    let asked = decide(&frozen.state, &requirement("Also log it", false), 20);
    let resumed = decide(&asked.state, &resume(), 30);
    let sends = sends_to(&resumed, "lead");
    assert_eq!(sends.len(), 1, "{:?}", resumed.actions);
    assert_eq!(sends[0].1, SendMode::Turn);
    assert!(sends[0].0.contains("Also log it"));
    let send = key_of(&resumed, |a| matches!(a, Action::Send { .. }));
    let turn = decide(&resumed.state, &settled("lead", "done"), 40);
    assert_ne!(turn.state.mao_phase, Phase::Approved);
    let delivered = decide(&turn.state, &answered_done(&send), 50);
    assert_eq!(delivered.state.mao_phase, Phase::Approved);
}

#[test]
fn a_lead_turn_decide_begins_is_given_the_results_it_has_not_heard() {
    let bot = decide(&running_run(), &settled("bot", "failed"), 10);
    let lead = decide(&bot.state, &settled("lead", "done"), 20);
    assert_eq!(lead.cause, "waiting_lead");
    // The person's requirement begins the Lead's next turn.
    let asked = decide(&lead.state, &requirement("Also log it", false), 30);
    let sends = sends_to(&asked, "lead");
    assert_eq!(sends.len(), 1, "{:?}", asked.actions);
    assert!(sends[0].0.contains("Also log it") && sends[0].0.contains("bot title"));
    // A new Lead attempt is told too.
    let ended = decide(
        &lead.state,
        &Input::AttemptEnded {
            task_id: "lead".into(),
            n: 1,
            end: AttemptEnd::Failed {
                reason: "gone".into(),
            },
        },
        30,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let started = decide(&ended.state, &done(&pick, picked(Some("next"))), 40);
    assert!(start_note(&started, "lead").is_some_and(|note| note.contains("bot title")));
}

#[test]
fn an_items_check_from_an_ended_attempt_is_not_applied_to_the_next() {
    let mut state = running_run();
    state.items[1].spec.verify = vec!["cargo test".into()];
    let bot = decide(&state, &settled("bot", "done"), 10);
    let old_check = key_of(&bot, |a| matches!(a, Action::RunVerify { .. }));
    let ended = decide(
        &bot.state,
        &Input::AttemptEnded {
            task_id: "bot".into(),
            n: 1,
            end: AttemptEnd::Failed {
                reason: "gone".into(),
            },
        },
        20,
    );
    let pick = key_of(&ended, |a| matches!(a, Action::PickCandidate { .. }));
    let picked_next = decide(&ended.state, &done(&pick, picked(Some("next"))), 30);
    let reverify = key_of(&picked_next, |a| matches!(a, Action::RunVerify { .. }));
    let started = decide(&picked_next.state, &done(&reverify, verified(0)), 40);
    assert_eq!(find(&started.state, "bot").attempt, 2);
    // The old check answers now: it is not the new attempt's.
    let old = decide(&started.state, &done(&old_check, verified(0)), 50);
    assert_eq!(find(&old.state, "bot").status, ItemStatus::Running);
    // The new attempt's done is taken, and its work is checked.
    let new_done = decide(&old.state, &settled("bot", "done"), 60);
    assert!(actions(&new_done)
        .iter()
        .any(|a| matches!(a, Action::RunVerify { item: Some(item), .. } if item == "bot")));
}

#[test]
fn a_failed_requirement_send_is_tried_again_under_a_new_key() {
    let asked = decide(
        &running_run_with_bot_done(),
        &requirement("Also log it", true),
        10,
    );
    let first = key_of(&asked, |a| matches!(a, Action::Send { .. }));
    let failed = decide(
        &asked.state,
        &done(
            &first,
            ActionOutcome::Failed {
                reason: "gone".into(),
            },
        ),
        20,
    );
    assert!(!failed.state.requirements[0].delivered);
    let turn = decide(&failed.state, &settled("lead", "done"), 30);
    let again: Vec<&Planned> = turn
        .actions
        .iter()
        .filter(|p| matches!(&p.action, Action::Send { text, .. } if text.contains("Also log it")))
        .collect();
    assert_eq!(again.len(), 1, "{:?}", turn.actions);
    assert_ne!(again[0].key, first);
    assert!(!turn.state.requirements[0].delivered);
    assert_ne!(turn.state.mao_phase, Phase::Approved);
}

#[test]
fn a_result_the_leads_wait_returned_is_heard() {
    let bot = decide(&running_run(), &settled("bot", "done"), 10);
    let marked = decide(&bot.state, &heard("bot", None, "done"), 20);
    // Heard alone opens nothing; the Lead's turn end does.
    assert_ne!(marked.state.mao_phase, Phase::Approved);
    let lead = decide(&marked.state, &settled("lead", "done"), 30);
    assert_eq!(lead.state.mao_phase, Phase::Approved);
    // One result not reported still waits.
    let mut state = running_run();
    state.items.push(item("b2", Role::Bot, ItemStatus::Running));
    let mut state = decide(&state, &settled("bot", "done"), 10).state;
    state = decide(&state, &settled("b2", "done"), 11).state;
    state = decide(&state, &heard("bot", None, "done"), 12).state;
    let lead = decide(&state, &settled("lead", "done"), 20);
    assert_eq!(lead.cause, "waiting_lead");
    // A Heard before its settle counts for nothing.
    let early = decide(&running_run(), &heard("bot", None, "done"), 5);
    let bot = decide(&early.state, &settled("bot", "done"), 10);
    let lead = decide(&bot.state, &settled("lead", "done"), 20);
    assert_eq!(lead.cause, "waiting_lead");
}

#[test]
fn a_session_waiting_for_the_person_outranks_waiting_for_the_lead() {
    let bot = decide(&running_run(), &settled("bot", "failed"), 10);
    let lead = decide(&bot.state, &settled("lead", "done"), 20);
    let run = as_run(lead.state.clone());
    let shown = attention(&run, &[task_view("t_sub", None, TaskState::Waiting)]);
    assert_eq!(shown.code, "waiting_answer");
}

#[test]
fn a_confirmed_idle_lead_does_not_restart_the_gate() {
    let ended = decide(
        &gate_run(false, Some(spec("reviewer"))),
        &settled("lead", "idle_unconfirmed"),
        10,
    );
    assert_eq!(ended.state.gates.review, GateStatus::Running);
    let confirmed = decide(&ended.state, &settled("lead", "done"), 20);
    assert_eq!(confirmed.state.gates.review, GateStatus::Running);
    assert_eq!(confirmed.state.gates.stale, 0);
    assert!(confirmed.actions.is_empty(), "{:?}", confirmed.actions);
}

#[test]
fn a_retry_naming_a_model_for_a_lead_that_has_results_to_read_is_refused() {
    let bot = decide(&running_run(), &settled("bot", "failed"), 10);
    let lead = decide(&bot.state, &settled("lead", "done"), 20);
    let retry = Input::RetryItem {
        task_id: "lead".into(),
        agent: Some(spec("other")),
    };
    let refused = decide(&lead.state, &retry, 30);
    assert_eq!(refused.refused, Some(LEAD_KEPT));
    assert!(refused.actions.is_empty());
}

#[test]
fn a_working_replayed_after_its_turn_end_is_dropped() {
    let working = decide(
        &running_run_with_bot_done(),
        &settled_turn("lead", "working", "1.1"),
        10,
    );
    let ended = decide(&working.state, &settled_turn("lead", "done", "1.1"), 20);
    let replay = decide(&ended.state, &settled_turn("lead", "working", "1.1"), 30);
    assert_eq!(replay.state, ended.state);
}

#[test]
fn a_waiting_lead_outranks_a_quota_wait() {
    let mut state = run_state(vec![
        item("lead", Role::Lead, ItemStatus::Running),
        item("a", Role::Bot, ItemStatus::Between),
    ]);
    state.items[1].agent = None;
    let waiting = decide(&state, &settled("lead", "waiting"), 10);
    let quota = decide(&waiting.state, &done("pick/a/t1", picked(None)), 20);
    let shown = attention(&as_run(quota.state.clone()), &[]);
    assert_eq!(shown.code, "waiting_answer");
    assert_eq!(shown.params.item.as_deref(), Some("lead"));
}

#[test]
fn a_message_to_a_lead_waiting_on_a_prompt_begins_no_turn() {
    let waiting = decide(&running_run(), &settled("lead", "waiting"), 5);
    let bot = decide(&waiting.state, &settled("bot", "failed"), 10);
    // The person's message goes into the waiting turn.
    let asked = decide(&bot.state, &requirement("Also log it", false), 20);
    let ended = decide(&asked.state, &settled("lead", "done"), 30);
    assert_eq!(ended.cause, "waiting_lead");
}

// --- Fix round 5 ---------------------------------------------------------------

fn heard(task_id: &str, turn: Option<&str>, state: &str) -> Input {
    Input::Heard {
        task_id: task_id.into(),
        turn: turn.map(str::to_owned),
        state: state.into(),
    }
}

fn lead_attempt_ends() -> Input {
    Input::AttemptEnded {
        task_id: "lead".into(),
        n: 1,
        end: AttemptEnd::Failed {
            reason: "gone".into(),
        },
    }
}

#[test]
fn a_requirement_asked_while_paused_goes_with_the_leads_next_attempt() {
    let freeze = Input::Pause {
        mode: PauseMode::Freeze,
        fingerprint: None,
    };
    for attempt_ends_first in [true, false] {
        let mut state = decide(&running_run_with_bot_done(), &freeze, 10).state;
        let mut inputs = vec![lead_attempt_ends(), requirement("Also log it", false)];
        if !attempt_ends_first {
            inputs.reverse();
        }
        for input in inputs {
            state = decide(&state, &input, 20).state;
        }
        let resumed = decide(&state, &resume(), 30);
        let carried = |d: &Decision| {
            actions(d)
                .iter()
                .filter(|a| matches!(a, Action::Send { text, .. } if text.contains("Also log it")))
                .count()
        };
        assert_eq!(carried(&resumed), 0, "{:?}", resumed.actions);
        let pick = key_of(&resumed, |a| matches!(a, Action::PickCandidate { .. }));
        let started = decide(&resumed.state, &done(&pick, picked(Some("next"))), 40);
        let note = start_note(&started, "lead").unwrap_or_default();
        assert_eq!(note.matches("Also log it").count(), 1, "{note}");
        assert_eq!(carried(&started), 0);
    }
}

#[test]
fn a_confirmation_that_brings_something_new_runs_the_gate_again() {
    let reports = |passed: bool| Input::TaskSettled {
        task_id: "lead".into(),
        state: "done".into(),
        summary: None,
        result: Some(WorkResult {
            verification: vec![VerifyClaim {
                command: "cargo test".into(),
                passed: Some(passed),
            }],
            ..Default::default()
        }),
        turn: None,
        fingerprint: None,
    };
    let idle = || {
        decide(
            &gate_run(false, Some(spec("reviewer"))),
            &settled("lead", "idle_unconfirmed"),
            10,
        )
    };
    assert_eq!(idle().state.gates.review, GateStatus::Running);
    // A check reported failing is new: the gate starts again and fails.
    let confirmed = decide(&idle().state, &reports(false), 20);
    assert_eq!(
        sends_to(&confirmed, "lead").len(),
        1,
        "{:?}",
        confirmed.actions
    );
    assert!(!actions(&confirmed)
        .iter()
        .any(|a| matches!(a, Action::RunVerify { .. })));
    // A claimed pass proves nothing new: the review goes on.
    let confirmed = decide(&idle().state, &reports(true), 20);
    assert!(actions(&confirmed).is_empty(), "{:?}", confirmed.actions);
    assert_eq!(confirmed.state.gates.review, GateStatus::Running);
}

#[test]
fn a_working_after_an_unconfirmed_idle_is_a_live_turn() {
    let idle = decide(
        &gate_run(false, Some(spec("reviewer"))),
        &settled_turn("lead", "idle_unconfirmed", "1.1"),
        10,
    );
    assert_eq!(idle.state.gates.review, GateStatus::Running);
    let working = decide(&idle.state, &settled_turn("lead", "working", "1.1"), 20);
    assert_ne!(working.state.gates.review, GateStatus::Running);
}

#[test]
fn a_heard_after_the_leads_turn_ended_leaves_the_way_out() {
    let bot = decide(&running_run(), &settled("bot", "done"), 10);
    let lead = decide(&bot.state, &settled("lead", "done"), 20);
    let late = decide(&lead.state, &heard("bot", None, "done"), 30);
    let shown = attention(&as_run(late.state.clone()), &[]);
    assert_eq!(shown.code, "waiting_lead");
    assert!(shown.actions.contains(&"retry_item"));
}

#[test]
fn a_heard_marks_only_the_result_it_names() {
    let mut state = running_run();
    for (input, at) in [
        (settled_turn("bot", "done", "1.1"), 10),
        (settled_turn("bot", "working", "1.2"), 11),
        (settled_turn("bot", "done", "1.2"), 12),
        // The wait returned the first result; it is committed late, and
        // replayed.
        (heard("bot", Some("1.1"), "done"), 13),
        (heard("bot", Some("1.1"), "done"), 14),
    ] {
        state = decide(&state, &input, at).state;
    }
    let lead = decide(&state, &settled("lead", "done"), 20);
    assert_eq!(lead.cause, "waiting_lead");
    assert_eq!(lead.state.gates.unheard(), 1);
}

#[test]
fn a_bots_newer_result_heard_supersedes_its_older_one() {
    let mut state = running_run();
    for (input, at) in [
        (settled_turn("bot", "idle_unconfirmed", "1.1"), 10),
        (settled_turn("bot", "working", "1.2"), 11),
        (settled_turn("bot", "idle_unconfirmed", "1.2"), 12),
        // The Lead's wait returned the newer result only.
        (heard("bot", Some("1.2"), "idle_unconfirmed"), 13),
    ] {
        state = decide(&state, &input, at).state;
    }
    assert_eq!(state.gates.unheard(), 0);
    let lead = decide(&state, &settled("lead", "done"), 20);
    assert_ne!(lead.cause, "waiting_lead");
    assert_eq!(lead.state.mao_phase, Phase::Approved);
}

#[test]
fn a_requirement_answered_before_the_turn_that_carries_it_is_not_delivered() {
    // Sent as a Turn to a Lead decide holds as busy: the turn that carries
    // it comes after the current one.
    let mut state = running_run_with_bot_done();
    state.items[0].status = ItemStatus::Running;
    let asked = decide(&state, &requirement("Also log it", false), 10);
    let send = key_of(&asked, |a| matches!(a, Action::Send { .. }));
    let early = decide(&asked.state, &answered_done(&send), 20);
    assert!(!early.state.requirements[0].delivered);
    let ended = decide(&early.state, &settled("lead", "done"), 30);
    assert_ne!(ended.state.mao_phase, Phase::Approved);
    // Answered after the carrying turn began: delivered.
    let working = decide(&asked.state, &settled("lead", "working"), 20);
    let ended = decide(&working.state, &settled("lead", "done"), 25);
    let next = decide(&ended.state, &settled("lead", "working"), 30);
    let answered = decide(&next.state, &answered_done(&send), 35);
    assert!(answered.state.requirements[0].delivered);
}

// --- Closing fix -----------------------------------------------------------------

#[test]
fn a_requirement_for_a_lead_between_attempts_stops_a_gate_held_by_a_pause() {
    let paused = decide(&verifying(), &pause_after_turn(), 10);
    let ended = decide(&paused.state, &lead_attempt_ends(), 20);
    let asked = decide(&ended.state, &requirement("Also log it", false), 30);
    let passed = decide(&asked.state, &final_answer(0, 0, Some("fp1")), 40);
    let resumed = decide(&passed.state, &resume(), 50);
    assert_ne!(resumed.state.mao_phase, Phase::Approved);
    let pick = key_of(&resumed, |a| matches!(a, Action::PickCandidate { .. }));
    let started = decide(&resumed.state, &done(&pick, picked(Some("next"))), 60);
    assert!(start_note(&started, "lead").is_some_and(|note| note.contains("Also log it")));
}

#[test]
fn a_failed_lead_start_keeps_requirements_for_the_next_attempt() {
    let paused = decide(&verifying(), &pause_after_turn(), 10);
    let ended = decide(&paused.state, &lead_attempt_ends(), 20);
    let asked = decide(&ended.state, &requirement("Also log it", false), 30);
    let passed = decide(&asked.state, &final_answer(0, 0, Some("fp1")), 35);
    let resumed = decide(&passed.state, &resume(), 40);
    let pick = key_of(&resumed, |a| matches!(a, Action::PickCandidate { .. }));
    let started = decide(&resumed.state, &done(&pick, picked(Some("next"))), 50);
    let start = key_of(&started, |a| matches!(a, Action::StartAttempt { .. }));
    let failed = decide(
        &started.state,
        &done(
            &start,
            ActionOutcome::StartFailed {
                reason: "Native start failed".into(),
                spec: spec("actual"),
            },
        ),
        60,
    );
    assert!(!failed.state.requirements[0].delivered);
    assert!(failed.state.requirements[0].sending.is_none());
    let retry = decide(
        &failed.state,
        &Input::RetryItem {
            task_id: "lead".into(),
            agent: None,
        },
        70,
    );
    let pick = key_of(&retry, |a| matches!(a, Action::PickCandidate { .. }));
    let next = decide(&retry.state, &done(&pick, picked(Some("another"))), 80);
    assert!(start_note(&next, "lead").is_some_and(|note| note.contains("Also log it")));
}

#[test]
fn a_requirement_answered_after_the_leads_turn_ended_is_sent_again() {
    let asked = decide(
        &running_run_with_bot_done(),
        &requirement("Also log it", true),
        10,
    );
    let first = key_of(&asked, |a| matches!(a, Action::Send { .. }));
    let ended = decide(&asked.state, &settled("lead", "done"), 20);
    let late = decide(&ended.state, &answered_done(&first), 30);
    assert!(!late.state.requirements[0].delivered);
    let again: Vec<&Planned> = late
        .actions
        .iter()
        .filter(|p| matches!(&p.action, Action::Send { text, .. } if text.contains("Also log it")))
        .collect();
    assert_eq!(again.len(), 1, "{:?}", late.actions);
    assert_ne!(again[0].key, first);
}

#[test]
fn bot_failing_claim_is_cleared_when_final_gate_or_lead_proves_it_passes_on_integrated_branch() {
    // 1. Bot settles reporting `bun run api:check` failed on its older worktree baseline.
    let mut base = running_run();
    base.items[0].status = ItemStatus::Settled {
        state: "done".into(),
    };
    base.items[1].spec.verify = vec!["bun run api:check".into()];
    let bot_done = decide(
        &base,
        &Input::TaskSettled {
            task_id: "bot".into(),
            state: "done".into(),
            summary: Some("Implemented API client; baseline api:check old".into()),
            result: Some(WorkResult {
                verification: vec![VerifyClaim {
                    command: "bun run api:check".into(),
                    passed: Some(false),
                }],
                ..Default::default()
            }),
            turn: Some("b1".into()),
            fingerprint: None,
        },
        10,
    );
    let bot_check = key_of(&bot_done, |a| matches!(a, Action::RunVerify { .. }));
    let bot_verified = decide(&bot_done.state, &done(&bot_check, verified(0)), 15);
    assert_eq!(bot_verified.state.gates.failing_claims.len(), 1);

    // Case A: Lead takes its post-Bot turn and finishes; the final gate runs
    // `bun run api:check` on `fp-new` with exit_code 0 -> stale Bot claim is cleared!
    let lead_working = decide(&bot_verified.state, &settled("lead", "working"), 18);
    let lead_done = decide(&lead_working.state, &settled("lead", "done"), 20);
    assert_eq!(lead_done.state.gates.verification, GateStatus::Running);
    let final_check = key_of(&lead_done, |a| {
        matches!(a, Action::RunVerify { item: None, .. })
    });
    let gate_passed = decide(
        &lead_done.state,
        &done(
            &final_check,
            ActionOutcome::Verified {
                exit_code: 0,
                fingerprint: Some("fp-new".into()),
                changed: false,
                task_id: "t_cmd".into(),
            },
        ),
        25,
    );
    assert_eq!(gate_passed.state.gates.verification, GateStatus::Passed);
    assert!(
        gate_passed.state.gates.failing_claims.is_empty(),
        "passing final_runs on current fingerprint must clear stale Bot claim"
    );
    assert_eq!(find(&gate_passed.state, "lead").fix_rounds, 0);

    // Case B: Command is not in declared verify, so Lead verifies on the integrated
    // branch and records `passed: Some(true)` in its own `WorkResult`.
    let mut undeclared = running_run();
    undeclared.items[0].status = ItemStatus::Settled {
        state: "done".into(),
    };
    let bot_done_b = decide(
        &undeclared,
        &Input::TaskSettled {
            task_id: "bot".into(),
            state: "done".into(),
            summary: Some("Baseline check failed".into()),
            result: Some(WorkResult {
                verification: vec![VerifyClaim {
                    command: "bun run api:check".into(),
                    passed: Some(false),
                }],
                ..Default::default()
            }),
            turn: Some("b1".into()),
            fingerprint: None,
        },
        10,
    );
    assert_eq!(bot_done_b.state.gates.failing_claims.len(), 1);
    let lead_working_b = decide(&bot_done_b.state, &settled("lead", "working"), 15);
    let lead_verified = decide(
        &lead_working_b.state,
        &Input::TaskSettled {
            task_id: "lead".into(),
            state: "done".into(),
            summary: Some("Integrated onto latest main; api:check passes".into()),
            result: Some(WorkResult {
                verification: vec![VerifyClaim {
                    command: "bun run api:check".into(),
                    passed: Some(true),
                }],
                ..Default::default()
            }),
            turn: Some("l1".into()),
            fingerprint: None,
        },
        20,
    );
    assert!(
        lead_verified.state.gates.failing_claims.is_empty(),
        "Lead's passing verification claim on integrated branch must supersede Bot's failing claim"
    );
    assert_eq!(find(&lead_verified.state, "lead").fix_rounds, 0);
}
