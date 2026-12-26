//! The kernel's pure step: a run's state and one input in, the next state and
//! the actions to run out (design 6.2, 6.6-6.8). No I/O and no clock but
//! `now_ms`: everything it needs arrives in its arguments.
//!
//! Action keys are `{kind}/{target}/{tag}`: `target` is a task id (or `run`,
//! or `final` for the final gate), and `tag` makes the key unique within the
//! run. `ActionDone` carries the key back, which is how an outcome finds what
//! it answers. The kernel stores the key verbatim and runs one action per
//! key, so an action that must run again gets a new tag, and planning a key
//! again is harmless.
//!
//! Inputs from the task layer may arrive twice; a repeat plans nothing new
//! and uses up no round or cap.

use super::super::attention::{self, BOT_QUESTION, MAX_REVIEW_ROUNDS};
use super::super::candidates::{mark_candidate_exhausted, CandidateStatus};
use super::super::{candidate_key, quality, ReviewerSpec, RunState};
use super::types::{
    Action, ActionOutcome, AttemptEnd, Decision, FailedAgent, FailingClaim, GateStatus, Hold,
    Input, Item, ItemStatus, Outgoing, PauseMode, PendingRun, Planned, QuotaWait, Requirement,
    ReviewOutcome, ReviewSettle, ReviewVerdict, ReviewerPick, Role, SeenTurn, SendMode, SettleNote,
    Tier, Told, VerifyRun, WorkPurpose, WorkResult, WorkSpec,
};
use crate::orchestration::Phase;

/// Takeovers one item may have before the person decides (row 13).
pub(crate) const MAX_TAKEOVERS: u8 = 3;
/// Times a failed verification goes back to its author before it goes up.
pub(crate) const MAX_FIX_ROUNDS: u8 = 2;
/// Times a run's final gate may start again because the work changed during
/// it, before the person decides.
pub(crate) const MAX_STALE_RESTARTS: u8 = 5;
/// Waits for a quota reset on one task, with no attempt in between, before
/// the person decides.
pub(crate) const MAX_QUOTA_WAITS: u8 = 8;
/// How long to wait when no usable reset time is known.
pub(crate) const QUOTA_RETRY_MS: u64 = 15 * 60 * 1000;
/// A reset further ahead than this is treated as unknown.
const MAX_RESET_AHEAD_MS: u64 = 31 * 24 * 60 * 60 * 1000;
/// What a refused command answers (C4).
pub(crate) const REFUSED: &str = "action_unavailable";
/// What a retry naming a model answers while the Lead only has Bot results
/// to read: the Lead is not replaced.
pub(crate) const LEAD_KEPT: &str = "lead_not_replaced";
/// What an approval answers while a Lead works on another computer.
pub(crate) const LEAD_ELSEWHERE: &str = "lead_working_elsewhere";
/// Bounds on the verification commands kept from results.
const MAX_REPORTED: usize = 32;
const MAX_REPORTED_CHARS: usize = 300;
/// How much of a Bot's summary a list of unread results quotes.
const MAX_NOTE_SUMMARY: usize = 300;
/// Review settles kept until they can be placed.
const MAX_UNPLACED: usize = 4;
/// Turn identities kept for the whole run, and the longest one taken.
const MAX_TURNS: usize = 64;
const MAX_TURN_CHARS: usize = 128;
/// Authors and failed agents kept for the run.
const MAX_AUTHORS: usize = 32;
const MAX_FAILED_AGENTS: usize = 32;
/// Bot turn ends kept for the Lead's reminder.
const MAX_NOTES: usize = 32;

/// What a frozen item is sent at resume; stands in the outbox until then.
const CONTINUE: &str = "Continue where you left off.";
const WORKSPACE_CHANGED: &str = "The workspace changed while paused; look at `git status` first.";

pub(crate) fn decide(state: &RunState, input: &Input, now_ms: u64) -> Decision {
    if let Some(action) = command_action(input) {
        let refused = if lead_kept(state, input) {
            Some(LEAD_KEPT)
        } else if lead_working_elsewhere(state, input) {
            Some(LEAD_ELSEWHERE)
        } else {
            (!offered(state, input, action)).then_some(REFUSED)
        };
        if refused.is_some() {
            return Decision {
                state: state.clone(),
                actions: Vec::new(),
                cause: "refused",
                refused,
            };
        }
    }
    let mut step = Step {
        state: state.clone(),
        actions: Vec::new(),
        now: now_ms,
        turn: None,
        fingerprint: None,
        listed: Vec::new(),
    };
    let cause = step.apply(input);
    step.sync_hold();
    Decision {
        state: step.state,
        actions: step.actions,
        cause,
        refused: None,
    }
}

/// The `attention` action a command input needs; `None` for the inputs the
/// gateway itself submits.
fn command_action(input: &Input) -> Option<&'static str> {
    Some(match input {
        Input::Pause {
            mode: PauseMode::AfterTurn,
            ..
        } => "pause",
        Input::Pause {
            mode: PauseMode::Freeze,
            ..
        } => "freeze",
        Input::Resume { .. } => "resume",
        Input::Requirement { .. } => "requirement",
        Input::Approve { .. } => "approve",
        Input::Rework { .. } => "rework",
        Input::Cancel => "cancel",
        Input::RetryItem { .. } => "retry_item",
        Input::SkipItem { .. } => "skip_item",
        _ => return None,
    })
}

/// Whether the run offers `action` for `input` now: exactly when its
/// attention row offers it. `cancel` on a finished run is let through and
/// changes nothing (D4).
fn offered(state: &RunState, input: &Input, action: &str) -> bool {
    if matches!(input, Input::Cancel) && attention::finished_state(state) {
        return true;
    }
    let shown = attention::of_state(state, false, 0);
    if !shown.actions.contains(&action) {
        return false;
    }
    let failed = |task_id: &String| {
        state.items.iter().any(|item| {
            &item.task_id == task_id && matches!(item.status, ItemStatus::Failed { .. })
        })
    };
    match input {
        // The Lead that has Bot results to read is reminded of them.
        Input::RetryItem { task_id, agent } => {
            failed(task_id)
                || (agent.is_none()
                    && shown.code == "waiting_lead"
                    && shown.params.item.as_ref() == Some(task_id))
        }
        // The Lead cannot be skipped: nothing would be left to finish the run.
        Input::SkipItem { task_id } => {
            failed(task_id)
                && state
                    .items
                    .iter()
                    .any(|item| &item.task_id == task_id && item.role != Role::Lead)
                && state.lead_task_id.as_ref() != Some(task_id)
        }
        _ => true,
    }
}

/// A retry that names a model for a Lead that only has Bot results to
/// read: refused, so the person is not led to think the Lead was replaced.
fn lead_kept(state: &RunState, input: &Input) -> bool {
    let Input::RetryItem {
        task_id,
        agent: Some(_),
    } = input
    else {
        return false;
    };
    let shown = attention::of_state(state, false, 0);
    shown.code == "waiting_lead" && shown.params.item.as_ref() == Some(task_id)
}

/// An approval while a Lead of the run is in a turn (or has one sent) on
/// another computer: nothing here can stop that turn, which would go on
/// editing a finished run's workspace. Judged under the run's lock.
fn lead_working_elsewhere(state: &RunState, input: &Input) -> bool {
    let Input::Approve { leads_elsewhere } = input else {
        return false;
    };
    state.items.iter().any(|item| {
        item.role == Role::Lead
            && item.status == ItemStatus::Running
            && leads_elsewhere.contains(&item.task_id)
    })
}

fn key(kind: &str, target: &str, tag: impl std::fmt::Display) -> String {
    format!("{kind}/{target}/{tag}")
}

/// `(kind, target, tag)` of an action key.
fn parse_key(key: &str) -> Option<(&str, &str, &str)> {
    let mut parts = key.splitn(3, '/');
    Some((parts.next()?, parts.next()?, parts.next()?))
}

/// How many quota waits a pick tag stands for: each wait answers a pick and
/// plans the next under `w.{answered tag}`.
fn waits_in(tag: &str) -> u8 {
    let mut waits = 0;
    let mut rest = tag;
    while let Some(next) = rest.strip_prefix("w.") {
        waits += 1;
        rest = next;
    }
    waits
}

fn is_open(item: &Item) -> bool {
    matches!(
        item.status,
        ItemStatus::Held | ItemStatus::Running | ItemStatus::Between
    )
}

/// Whether a Bot item keeps the gate shut: open, or waiting on a person or
/// on its own question.
fn holds_gate(item: &Item) -> bool {
    item.role == Role::Bot && (is_open(item) || settled_as(item, &["waiting", BOT_QUESTION]))
}

fn is_turn_end(task_state: &str) -> bool {
    !matches!(task_state, "queued" | "dispatching" | "working")
}

fn settled_as(item: &Item, states: &[&str]) -> bool {
    matches!(&item.status, ItemStatus::Settled { state } if states.contains(&state.as_str()))
}

fn writes(item: &Item) -> bool {
    item.role == Role::Lead || (item.role == Role::Bot && item.spec.purpose != WorkPurpose::Review)
}

fn tier_of(item: &Item) -> Tier {
    if item.spec.purpose == WorkPurpose::Review {
        return Tier::Strong;
    }
    item.spec.tier.unwrap_or(match item.role {
        Role::Lead | Role::Review => Tier::Strong,
        Role::Bot | Role::Verify => Tier::Fast,
    })
}

fn new_item(
    task_id: &str,
    role: Role,
    title: &str,
    spec: WorkSpec,
    agent: Option<ReviewerSpec>,
) -> Item {
    Item {
        task_id: task_id.into(),
        role,
        title: title.into(),
        spec,
        status: ItemStatus::Running,
        attempt: 1,
        takeovers: 0,
        fix_rounds: 0,
        agent,
        worktree: None,
        merge: None,
    }
}

// --- Calls into the quality module ------------------------------------------
// The only place `decide` asks it anything, so its API can change here alone.

/// What the final gate runs: every item's `spec.verify` (a skipped or failed
/// item's checks do not count), and every command of the gate that failed
/// before (`failing`) and can run again. What a Lead or a Bot reported is a
/// claim and is never run. A gate whose commands were cut by the cap never
/// passes. A command known to fail takes a place in the plan before any
/// other.
fn final_plan(items: &[Item], skipped: &[String], failing: &[String]) -> quality::FinalCommands {
    let mut kept: Vec<Item> = Vec::with_capacity(items.len() + 1);
    // Known failures first: the cap never cuts them before another.
    if !failing.is_empty() {
        let mut known = new_item("", Role::Verify, "", WorkSpec::default(), None);
        known.spec.verify = failing.to_vec();
        kept.push(known);
    }
    kept.extend(
        items
            .iter()
            .filter(|item| !matches!(item.status, ItemStatus::Skipped | ItemStatus::Failed { .. }))
            .cloned(),
    );
    let mut plan = quality::final_plan(&kept);
    // What decide could not carry is cut too: the gate cannot pass.
    for command in skipped {
        if !plan.dropped.contains(command) {
            plan.dropped.push(command.clone());
        }
    }
    plan
}

/// The commands of a plan, to run.
fn plan_commands(plan: &quality::FinalCommands) -> Vec<String> {
    plan.commands().map(str::to_owned).collect()
}

/// The quality module's word on the finished final runs, at the fingerprint
/// of the version they checked.
fn final_status(
    runs: &[VerifyRun],
    current: Option<&str>,
    plan: &quality::FinalCommands,
) -> GateStatus {
    quality::final_gate(runs, current, plan)
}

/// A reviewer whose model differs from every author's, if any is usable.
fn reviewer_for(
    pool: &[ReviewerSpec],
    authors: &[ReviewerSpec],
    health: &[CandidateStatus],
) -> ReviewerPick {
    quality::pick_reviewer(pool, authors, health)
}

/// The review's issues as the findings the person reads and picks from
/// for a rework, in the verdict's order.
fn findings_of(verdict: &ReviewVerdict) -> Vec<crate::orchestration::ReviewFinding> {
    verdict
        .issues
        .iter()
        .map(|issue| crate::orchestration::ReviewFinding {
            severity: issue.severity.clone(),
            location: match (&issue.file, issue.line) {
                (Some(file), Some(line)) => format!("{file}:{line}"),
                (Some(file), None) => file.clone(),
                _ => String::new(),
            },
            message: issue.note.clone(),
        })
        .collect()
}

struct Step {
    state: RunState,
    actions: Vec<Planned>,
    now: u64,
    /// The turn identity of the `TaskSettled` being applied.
    turn: Option<String>,
    /// The workspace version the `TaskSettled` being applied carries.
    fingerprint: Option<String>,
    /// The Bot results the Lead's next message lists, for its effect to
    /// mark told.
    listed: Vec<Told>,
}

impl Step {
    fn apply(&mut self, input: &Input) -> &'static str {
        match input {
            Input::Pause { mode, fingerprint } => self.pause(*mode, fingerprint.clone()),
            Input::Resume {
                note,
                agent,
                workspace_changed,
            } => self.resume(note.as_deref(), agent.as_ref(), *workspace_changed),
            Input::Requirement { text, lead_busy } => self.requirement(text, *lead_busy),
            Input::LeadPromptAccepted { text } => {
                if attention::finished_state(&self.state) {
                    return "ignored";
                }
                self.state.requirements.push(Requirement {
                    text: text.clone(),
                    at_ms: self.now,
                    delivered: true,
                    tries: 0,
                    sending: None,
                    carrier: self.state.gates.lead_turns,
                    into_turn: true,
                });
                self.invalidate_gate();
                "lead_prompt_accepted"
            }
            Input::Approve { .. } => {
                self.state.gates.rejection = None;
                self.state.mao_phase = Phase::Approved;
                self.state.accepted = true;
                self.state.verdict = Some("approved".into());
                self.state.hold = Hold::None;
                self.close();
                "approved"
            }
            Input::Rework { feedback, chosen } => self.rework(feedback.as_deref(), *chosen),
            Input::Cancel => self.cancel(),
            Input::RetryItem { task_id, agent } => self.retry(task_id, agent.as_ref()),
            Input::SkipItem { task_id } => self.skip(task_id),
            Input::ItemCreated {
                task_id,
                role,
                title,
                spec,
                agent,
            } => self.item_created(task_id, *role, title, spec, agent.as_ref()),
            Input::TaskSettled {
                task_id,
                state,
                summary,
                result,
                turn,
                fingerprint,
            } => {
                if self.seen_turn(task_id, state, turn.as_deref()) {
                    return "recorded";
                }
                self.turn = turn.clone();
                self.fingerprint = fingerprint.clone();
                self.task_settled(task_id, state, summary.as_deref(), result.as_ref())
            }
            Input::AttemptEnded { task_id, n, end } => self.attempt_ended(task_id, *n, end),
            Input::ActionDone { key, outcome } => self.action_done(key, outcome),
            // Quota waits are delayed picks the kernel runs on time; a tick
            // has nothing left to do.
            Input::Heard {
                task_id,
                turn,
                state,
            } => self.heard(task_id, turn.as_deref(), state),
            Input::LeadLost {} => {
                // A Lead the run has an item for drives it; a stored id
                // whose task is gone does not.
                if self.finished()
                    || self
                        .lead_id()
                        .is_some_and(|lead| self.item(&lead).is_some())
                {
                    return "ignored";
                }
                self.state.lead_lost = true;
                "lead_lost"
            }
            Input::Tick => "noop",
        }
    }

    // --- helpers -------------------------------------------------------

    fn plan(&mut self, key: String, action: Action) {
        let now = self.now;
        self.plan_at(key, action, now);
    }

    fn plan_at(&mut self, key: String, action: Action, not_before_ms: u64) {
        self.actions.push(Planned {
            key,
            action,
            not_before_ms,
        });
    }

    fn paused(&self) -> bool {
        matches!(self.state.hold, Hold::Paused { .. })
    }

    fn finished(&self) -> bool {
        attention::finished_state(&self.state)
    }

    fn lead_id(&self) -> Option<String> {
        self.state.lead_task_id.clone().or_else(|| {
            self.state
                .items
                .iter()
                .find(|item| item.role == Role::Lead)
                .map(|item| item.task_id.clone())
        })
    }

    fn item_mut(&mut self, task_id: &str) -> Option<&mut Item> {
        self.state
            .items
            .iter_mut()
            .find(|item| item.task_id == task_id)
    }

    fn item(&self, task_id: &str) -> Option<&Item> {
        self.state.items.iter().find(|item| item.task_id == task_id)
    }

    /// The items between attempts.
    fn between(&self) -> Vec<String> {
        self.state
            .items
            .iter()
            .filter(|item| item.status == ItemStatus::Between)
            .map(|item| item.task_id.clone())
            .collect()
    }

    /// Whether a check of one of `kinds` on `task_id` still waits for an
    /// answer. A run stored before kinds were kept matches every kind.
    fn checking(&self, task_id: &str, kinds: &[&str]) -> bool {
        self.state.gates.pending.iter().any(|run| {
            run.item.as_deref() == Some(task_id)
                && (run.kind.is_empty() || kinds.contains(&run.kind.as_str()))
        })
    }

    /// Whether the item's own check (after its turn, or after the Lead's)
    /// is out.
    fn own_check(&self, task_id: &str) -> bool {
        self.checking(task_id, &["verify", "recheck"])
    }

    /// Whether the check before the item's handover is out.
    fn handover_check(&self, task_id: &str) -> bool {
        self.checking(task_id, &["reverify"])
    }

    /// Every final-gate command that ever failed and may run again. A later
    /// pass does not take one off: the gate judges whether it was
    /// disproved. One that was only ever claimed (a run stored before
    /// claims stopped being run) is never run again.
    fn known_failures(&self) -> Vec<String> {
        let gates = &self.state.gates;
        let declared = |command: &str| {
            self.state
                .items
                .iter()
                .any(|item| item.spec.verify.iter().any(|c| c.trim() == command))
        };
        let mut failing: Vec<String> = Vec::new();
        for run in gates.runs.iter().filter(|run| run.item.is_none()) {
            let command = run.command.trim().to_owned();
            let claimed_only =
                gates.reported.iter().any(|c| c.trim() == command) && !declared(&command);
            if run.exit_code != Some(0) && !claimed_only && !failing.contains(&command) {
                failing.push(command);
            }
        }
        failing
    }

    /// The final plan as the gate runs it now.
    fn current_plan(&self) -> quality::FinalCommands {
        final_plan(
            &self.state.items,
            &self.state.gates.skipped,
            &self.known_failures(),
        )
    }

    /// What the failing claims of working items say, if any stand: checks
    /// their latest results reported failing. A skipped or failed item's
    /// claims do not count.
    fn claimed_failure(&self) -> Option<String> {
        let quoted: Vec<String> = self
            .state
            .gates
            .failing_claims
            .iter()
            .filter(|claim| self.claim_counts(claim))
            .filter_map(|claim| {
                let item = self.item(&claim.task_id)?;
                Some(format!(
                    "Verification failed: {} reported that `{}` did not pass (if it passes on the integrated branch, record `{}` with `passed: true` in `tasks.complete`).",
                    item.title.trim(),
                    claim.command.trim(),
                    claim.command.trim()
                ))
            })
            .collect();
        (!quoted.is_empty()).then(|| quoted.join(" "))
    }

    /// Whether `claim` counts: it has not been answered yet, and its item
    /// works on (is not skipped or failed).
    fn claim_counts(&self, claim: &FailingClaim) -> bool {
        !claim.answered
            && self.item(&claim.task_id).is_some_and(|item| {
                !matches!(item.status, ItemStatus::Skipped | ItemStatus::Failed { .. })
            })
    }

    /// Whether `task_id` waits frozen for its "continue".
    fn frozen(&self, task_id: &str) -> bool {
        self.state
            .outbox
            .iter()
            .any(|out| out.task_id == task_id && out.text == CONTINUE)
    }

    /// The Lead's item, made when the run has a Lead but no item for it yet
    /// (a step-1 run).
    fn lead_item(&mut self) -> Option<&mut Item> {
        let lead = self.lead_id()?;
        if self.item(&lead).is_none() {
            let agent = self.state.active_coder.clone();
            self.state.items.insert(
                0,
                new_item(&lead, Role::Lead, "Lead", WorkSpec::default(), agent),
            );
        }
        if self.state.lead_task_id.is_none() {
            self.state.lead_task_id = Some(lead.clone());
        }
        self.item_mut(&lead)
    }

    /// Whether the Lead's task settled at the end of a turn (not between
    /// attempts, not waiting, not failed).
    fn lead_turn_over(&self) -> bool {
        self.lead_id()
            .and_then(|lead| self.item(&lead))
            .is_some_and(|lead| settled_as(lead, &["done", "idle_unconfirmed"]))
    }

    /// Keep the checks result of `task_id` reports, bounded: claims, never
    /// run. A new result replaces the task's failing claims; a passing claim
    /// reported by the Lead on the integrated branch supersedes older Bot
    /// failing claims for the same command.
    fn record_reported(&mut self, task_id: &str, result: Option<&WorkResult>) {
        let Some(result) = result else {
            return;
        };
        let is_lead = self.lead_id().as_deref() == Some(task_id);
        let gates = &mut self.state.gates;
        gates
            .failing_claims
            .retain(|claim| claim.task_id != task_id);
        for claim in &result.verification {
            let command = claim.command.trim();
            if command.is_empty() {
                continue;
            }
            if is_lead && claim.passed == Some(true) {
                gates
                    .failing_claims
                    .retain(|existing| !claim_command_matches(&existing.command, command));
            }
            // A failure counts whatever its length: it is kept shortened.
            if claim.passed == Some(false) && gates.failing_claims.len() < MAX_REPORTED {
                let shown = shortened_claim_command(command);
                gates.failing_claims.push(FailingClaim {
                    task_id: task_id.into(),
                    command: shown,
                    answered: false,
                });
            }
            if command.chars().count() <= MAX_REPORTED_CHARS
                && !gates.reported.iter().any(|seen| seen == command)
                && gates.reported.len() < MAX_REPORTED
            {
                gates.reported.push(command.to_owned());
            }
        }
    }

    fn skip_command(&mut self, command: String) {
        let skipped = &mut self.state.gates.skipped;
        if !skipped.contains(&command) && skipped.len() < MAX_REPORTED {
            skipped.push(command);
        }
    }

    /// Whether this turn end of `task_id` was taken before; remembers it
    /// if not. Without an identity nothing is dropped.
    fn seen_turn(&mut self, task_id: &str, task_state: &str, turn: Option<&str>) -> bool {
        let Some(turn) = turn
            .map(str::trim)
            .filter(|turn| !turn.is_empty() && turn.chars().count() <= MAX_TURN_CHARS)
        else {
            return false;
        };
        // A `working` of a turn whose end was taken is a replay.
        if !is_turn_end(task_state) {
            return self.state.gates.turns.iter().any(|seen| {
                seen.task_id == task_id
                    && seen.turn == turn
                    && !matches!(seen.state.as_str(), "waiting" | "idle_unconfirmed")
            });
        }
        let known = self.lead_id().as_deref() == Some(task_id) || self.item(task_id).is_some();
        if !known {
            return false;
        }
        let turns = &mut self.state.gates.turns;
        if turns
            .iter()
            .any(|seen| seen.task_id == task_id && seen.turn == turn && seen.state == task_state)
        {
            return true;
        }
        if turns.len() >= MAX_TURNS {
            turns.remove(0);
        }
        turns.push(SeenTurn {
            task_id: task_id.into(),
            turn: turn.into(),
            state: task_state.into(),
        });
        false
    }

    /// The Lead's agent the start recorded without a model runs `spec`'s:
    /// the run's current Lead, an author, is that model.
    fn learn_lead_model(&mut self, role: Role, spec: &ReviewerSpec) {
        if role != Role::Lead || spec.model.is_none() {
            return;
        }
        if let Some(coder) = self.state.active_coder.as_mut() {
            if coder.agent == spec.agent && coder.model.is_none() {
                coder.model = spec.model.clone();
            }
        }
    }

    /// Remember a model that held a coding attempt: it never reviews the run.
    /// One that cannot be kept (past the most it remembers, or one whose
    /// attempt ended with its model never known) makes the authors unknown
    /// for good.
    fn add_author(&mut self, spec: &ReviewerSpec) {
        let gates = &mut self.state.gates;
        if gates.authors.contains(spec) {
            return;
        }
        if gates.authors.len() >= MAX_AUTHORS || spec.model.is_none() {
            gates.authors_unknown = true;
        }
        if gates.authors.len() < MAX_AUTHORS {
            gates.authors.push(spec.clone());
        }
    }

    /// A Bot turn ended: the Lead has one more result to hear of.
    fn note_settle(&mut self, task_id: &str, task_state: &str, summary: Option<&str>) {
        let summary = summary
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|text| !text.is_empty())
            .map(|text| match text.char_indices().nth(MAX_NOTE_SUMMARY) {
                Some((at, _)) => format!("{}...", &text[..at]),
                None => text,
            });
        let gates = &mut self.state.gates;
        gates.settles = gates.settles.saturating_add(1);
        if gates.notes.len() >= MAX_NOTES {
            gates.notes.remove(0);
        }
        gates.notes.push(SettleNote {
            seq: gates.settles,
            task_id: task_id.into(),
            state: task_state.into(),
            read: false,
            turn: self.turn.clone(),
            summary,
        });
    }

    /// The Lead's own wait returned `task_id`'s `state` of turn `turn`:
    /// that result is heard. With no turn identity, the oldest unread one of
    /// that state is. A later result is not, nothing opens here, and one
    /// that comes after the Lead's turn ended is ignored: `waiting_lead`
    /// and its retry stay.
    fn heard(&mut self, task_id: &str, turn: Option<&str>, task_state: &str) -> &'static str {
        if self.lead_turn_over() {
            return "recorded";
        }
        let gates = &mut self.state.gates;
        // Not one the current turn already counts as heard.
        let heard = gates.heard.max(gates.turn_from);
        let note = gates.notes.iter_mut().find(|note| {
            note.task_id == task_id
                && note.state == task_state
                && note.seq > heard
                && !note.read
                && turn.is_none_or(|turn| note.turn.as_deref() == Some(turn))
        });
        let Some(note) = note else {
            return "recorded";
        };
        note.read = true;
        // A Bot's newer result supersedes its older ones: those are heard
        // with it.
        let seq = note.seq;
        for older in gates
            .notes
            .iter_mut()
            .filter(|older| older.task_id == task_id && older.seq < seq)
        {
            older.read = true;
        }
        "heard"
    }

    /// A Lead turn begins now: its end hears of every Bot turn end so far.
    fn lead_turn_begins(&mut self) {
        let gates = &mut self.state.gates;
        gates.turn_from = gates.settles;
        gates.lead_turns = gates.lead_turns.saturating_add(1);
        // A failing claim is answered once: by the fix turn it was quoted to.
        gates.failing_claims.retain(|claim| !claim.answered);
    }

    /// Mark the requirements carried by `key` as going in Lead turn
    /// `carrier`.
    fn carried_by(&mut self, key: &str, carrier: u32, into_turn: bool) {
        for req in &mut self.state.requirements {
            if req.sending.as_deref() == Some(key) {
                req.carrier = carrier;
                req.into_turn = into_turn;
            }
        }
    }

    /// The agents whose attempt on `task_id` failed.
    fn failed_for(&self, task_id: &str) -> Vec<String> {
        self.state
            .gates
            .failed_agents
            .iter()
            .filter(|failed| failed.task_id == task_id)
            .map(|failed| failed.agent.clone())
            .collect()
    }

    fn add_failed(&mut self, task_id: &str, spec: &ReviewerSpec) {
        let agent = candidate_key(spec);
        let failed = &mut self.state.gates.failed_agents;
        if failed
            .iter()
            .any(|seen| seen.task_id == task_id && seen.agent == agent)
        {
            return;
        }
        if failed.len() >= MAX_FAILED_AGENTS {
            failed.remove(0);
        }
        failed.push(FailedAgent {
            task_id: task_id.into(),
            agent,
        });
    }

    // --- quota waits, per item -------------------------------------------

    fn quota_of(&self, task_id: &str) -> Option<&QuotaWait> {
        self.state
            .gates
            .quota
            .iter()
            .find(|wait| wait.task_id == task_id)
    }

    fn set_quota(&mut self, task_id: &str, until_ms: Option<u64>, waits: u8) {
        self.clear_quota(task_id);
        self.state.gates.quota.push(QuotaWait {
            task_id: task_id.into(),
            until_ms,
            waits,
        });
    }

    fn clear_quota(&mut self, task_id: &str) {
        self.state
            .gates
            .quota
            .retain(|wait| wait.task_id != task_id);
    }

    /// The run's quota hold, from its items: "needs the person" while any
    /// item used up its waits, else the earliest reset any item waits for.
    /// A pause is never overwritten.
    fn sync_hold(&mut self) {
        if self.paused() || self.finished() {
            return;
        }
        let between: Vec<String> = self.between();
        self.state
            .gates
            .quota
            .retain(|wait| between.contains(&wait.task_id));
        let quota = &self.state.gates.quota;
        let waits = quota
            .iter()
            .map(|wait| wait.waits)
            .max()
            .unwrap_or_default();
        self.state.hold = if quota.iter().any(|wait| wait.until_ms.is_none()) {
            Hold::WaitingQuota {
                until_ms: None,
                resumes: waits,
            }
        } else if let Some(until) = quota.iter().filter_map(|wait| wait.until_ms).min() {
            Hold::WaitingQuota {
                until_ms: Some(until),
                resumes: waits,
            }
        } else {
            Hold::None
        };
    }

    // --- the gate --------------------------------------------------------

    /// Whether a final gate is under way: verifying, reviewing, or with its
    /// review held back by a pause.
    fn gate_active(&self) -> bool {
        let gates = &self.state.gates;
        !self.finished()
            && (gates.verification == GateStatus::Running
                || gates.review == GateStatus::Running
                || (matches!(
                    gates.verification,
                    GateStatus::Passed | GateStatus::Unverified
                ) && gates.review == GateStatus::Pending))
    }

    /// An agent turn started or ended during the gate: what it checked is no
    /// longer the current version. Its answers are dropped and its review
    /// task is stopped; a stale review does not use up a round (the next
    /// gate has a new generation, so its keys are new). Answers whether it
    /// was stale.
    fn invalidate_gate(&mut self) -> bool {
        self.drop_gate(true)
    }

    /// Drop the gate under way; `changed` says the work changed, which
    /// counts towards `MAX_STALE_RESTARTS` (a restart after a pause does not).
    fn drop_gate(&mut self, changed: bool) -> bool {
        if !self.gate_active() {
            return false;
        }
        let gates = &mut self.state.gates;
        if gates.review == GateStatus::Running {
            gates.review_rounds = gates.review_rounds.saturating_sub(1);
        }
        if changed {
            gates.stale = gates.stale.saturating_add(1);
        }
        gates.verification = GateStatus::Pending;
        gates.review = GateStatus::Pending;
        gates.reviewer = None;
        gates.verdict = None;
        if let Some(task_id) = gates.review_task_id.take() {
            self.stop_stale_review(task_id);
        }
        self.state.findings.clear();
        true
    }

    fn stop_stale_review(&mut self, task_id: String) {
        self.plan(
            key("cancel", &task_id, "stale"),
            Action::CancelTasks {
                task_ids: vec![task_id],
            },
        );
    }

    /// Whether work is settled and the run moves on: after the Lead's turn,
    /// what its turn end does; with no Lead at all, the run fails visibly.
    fn work_settled(&mut self) {
        if self.paused() || self.finished() {
            return;
        }
        if self.lead_turn_over() {
            self.lead_turn_ended();
        } else if self.lead_id().is_none() && !self.state.items.iter().any(holds_gate) {
            self.fail_run("The run has no Lead session to finish it".into());
        }
    }

    fn fail_run(&mut self, reason: String) -> &'static str {
        self.state.mao_phase = Phase::Failed;
        self.state.review_summary = Some(reason);
        self.state.hold = Hold::None;
        self.close();
        "failed"
    }

    /// The run is over for now (finished, approved or failed): close it.
    /// A rework opens the Lead again with a new attempt.
    fn close(&mut self) {
        let tag = format!("{}.{}", self.state.round, self.now);
        let ended_ms = Some(self.now);
        self.state.ended_ms = ended_ms;
        self.plan(key("close", "run", tag), Action::CloseRun { ended_ms });
    }

    /// Send `text` to `task_id`, or keep it in the outbox while paused. A
    /// turn on an agent makes a running gate stale. Answers the key planned.
    fn send(
        &mut self,
        task_id: &str,
        tag: impl std::fmt::Display,
        mut text: String,
        mode: SendMode,
    ) -> Option<String> {
        if self.paused() {
            self.state.outbox.push(Outgoing {
                task_id: task_id.into(),
                text,
            });
            return None;
        }
        self.invalidate_gate();
        let is_lead = self.lead_id().as_deref() == Some(task_id);
        // A message to a Lead waiting on a prompt goes into its turn.
        let begins = is_lead
            && mode != SendMode::Steer
            && self.item(task_id).is_some_and(|item| {
                matches!(item.status, ItemStatus::Settled { .. }) && !settled_as(item, &["waiting"])
            });
        // A turn on a Lead that was not in one begins after every Bot turn
        // end so far: it is given the ones it has not heard of.
        // Into the Lead's live turn: a steer, or a message to a Lead waiting
        // on a prompt. Otherwise one that does not begin a turn goes in the
        // next one.
        let into_turn = is_lead
            && !begins
            && (mode == SendMode::Steer
                || self
                    .item(task_id)
                    .is_some_and(|item| settled_as(item, &["waiting"])));
        if begins {
            self.with_unheard(&mut text);
            self.lead_turn_begins();
        }
        let key = key("send", task_id, tag);
        let turns = self.state.gates.lead_turns;
        let carrier = if begins || into_turn {
            turns
        } else {
            turns + 1
        };
        self.carried_by(&key, carrier, into_turn);
        let told = std::mem::take(&mut self.listed);
        self.plan(
            key.clone(),
            Action::Send {
                task_id: task_id.into(),
                text,
                mode,
                told,
            },
        );
        if let Some(item) = self.item_mut(task_id) {
            if matches!(item.status, ItemStatus::Settled { .. }) {
                item.status = ItemStatus::Running;
            }
        }
        Some(key)
    }

    /// Append the Bot results the Lead has not heard of to `text`.
    fn with_unheard(&mut self, text: &mut String) {
        let gates = &self.state.gates;
        let unheard = gates.unheard();
        if unheard == 0 {
            return;
        }
        let mut listed = 0;
        let mut told = Vec::new();
        let mut list = String::from("Bot results you have not read yet:");
        for note in gates
            .notes
            .iter()
            .filter(|note| note.seq > gates.heard && !note.read)
        {
            let title = self
                .item(&note.task_id)
                .map(|item| item.title.clone())
                .unwrap_or_else(|| note.task_id.clone());
            list.push_str(&format!("\n- \"{title}\" ended as {}", note.state));
            if let Some(summary) = &note.summary {
                list.push_str(&format!(": {summary}"));
            }
            listed += 1;
            told.push(Told {
                task_id: note.task_id.clone(),
                state: note.state.clone(),
                turn: note.turn.clone(),
            });
        }
        self.listed.extend(told);
        if unheard > listed {
            list.push_str(&format!(
                "\n- and {} earlier result(s) not listed here; read them with tasks.read",
                unheard - listed
            ));
        }
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&list);
    }

    /// The requirements not delivered and not on their way, with their
    /// text. Each is marked as carried by `key` (one more try).
    fn carry_requirements(&mut self, key: &str) -> Option<String> {
        let mut texts: Vec<String> = Vec::new();
        for req in &mut self.state.requirements {
            if !req.delivered && req.sending.is_none() {
                req.tries = req.tries.saturating_add(1);
                req.sending = Some(key.to_owned());
                texts.push(requirement_text(&req.text));
            }
        }
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// The tag of the next requirement send: its index, the Lead's attempt
    /// and the try, so no try reuses a key.
    fn requirement_tag(&self, index: usize) -> String {
        let attempt = self
            .lead_id()
            .and_then(|lead| self.item(&lead))
            .map(|item| item.attempt)
            .unwrap_or_default();
        let tries = self.state.requirements[index].tries + 1;
        format!("q{index}.{attempt}.{tries}")
    }

    /// Ask for the next agent for an item between attempts. Held while
    /// paused: the resume asks again.
    fn pick(&mut self, task_id: &str, tag: impl std::fmt::Display, exclude: Vec<String>) {
        let now = self.now;
        self.pick_at(task_id, tag, exclude, now);
    }

    fn pick_at(
        &mut self,
        task_id: &str,
        tag: impl std::fmt::Display,
        exclude: Vec<String>,
        not_before_ms: u64,
    ) {
        if self.paused() {
            return;
        }
        let Some(item) = self.item(task_id) else {
            return;
        };
        let tier = tier_of(item);
        self.plan_at(
            key("pick", task_id, tag),
            Action::PickCandidate {
                task_id: task_id.into(),
                tier,
                exclude,
            },
            not_before_ms,
        );
    }

    /// Start the next attempt of an item. Held while paused.
    fn start_attempt(
        &mut self,
        task_id: &str,
        spec: &ReviewerSpec,
        takeover: bool,
        explicit: bool,
        note: Option<String>,
    ) {
        let paused = self.paused();
        if !paused {
            self.invalidate_gate();
        }
        self.clear_quota(task_id);
        let Some(item) = self.item_mut(task_id) else {
            return;
        };
        item.agent = Some(spec.clone());
        if paused {
            item.status = ItemStatus::Between;
            return;
        }
        item.attempt += 1;
        item.status = ItemStatus::Running;
        let attempt = item.attempt;
        // The start acknowledgement records the model that actually ran.
        // Selection can change with settings before the effect reserves it.
        let key = key("start", task_id, attempt);
        let mut note = note;
        if self.lead_id().as_deref() == Some(task_id) {
            // The attempt's first turn carries what the person asked while
            // the Lead was between attempts, and the results it has not
            // heard of.
            let mut text = note.unwrap_or_default();
            if let Some(asked) = self.carry_requirements(&key) {
                if !text.is_empty() {
                    text.push_str("\n\n");
                }
                text.push_str(&asked);
            }
            self.with_unheard(&mut text);
            note = (!text.is_empty()).then_some(text);
            self.lead_turn_begins();
            let turns = self.state.gates.lead_turns;
            self.carried_by(&key, turns, false);
        }
        let told = std::mem::take(&mut self.listed);
        self.plan(
            key,
            Action::StartAttempt {
                task_id: task_id.into(),
                spec: spec.clone(),
                takeover,
                explicit,
                note,
                told,
            },
        );
    }

    /// Send the Lead, in one message, every requirement not delivered and
    /// not on its way. Answers whether there was one.
    fn send_requirements(&mut self, lead: &str) -> bool {
        let Some(first) = self
            .state
            .requirements
            .iter()
            .position(|req| !req.delivered && req.sending.is_none())
        else {
            return false;
        };
        if self.paused() {
            return false;
        }
        let tag = self.requirement_tag(first);
        let send_key = key("send", lead, &tag);
        if let Some(text) = self.carry_requirements(&send_key) {
            self.send(lead, tag, text, SendMode::Turn);
        }
        true
    }

    /// The answer to an action that carried requirements: done delivers
    /// them, a failure leaves them to be sent again. Answers whether one
    /// was delivered.
    /// A done answer counts only once the Lead turn carrying it began (and,
    /// for one going into a live turn, while that turn still runs); an
    /// earlier one leaves it to be sent again. Answers whether one was
    /// answered done, delivered or not: the turn-end step then runs, and
    /// sends it again at once if the Lead's turn is over.
    fn requirements_answered(&mut self, key: &str, outcome: &ActionOutcome) -> bool {
        let turns = self.state.gates.lead_turns;
        let in_turn = self
            .lead_id()
            .and_then(|lead| self.item(&lead))
            .is_some_and(|lead| {
                lead.status == ItemStatus::Running || settled_as(lead, &["waiting"])
            });
        let mut answered = false;
        for req in &mut self.state.requirements {
            if req.sending.as_deref() != Some(key) {
                continue;
            }
            req.sending = None;
            let begun = if req.into_turn {
                turns > req.carrier || (turns == req.carrier && in_turn)
            } else {
                turns >= req.carrier
            };
            if !matches!(
                outcome,
                ActionOutcome::Failed { .. }
                    | ActionOutcome::StartFailed { .. }
                    | ActionOutcome::BetweenAttempts {}
            ) {
                req.delivered = begun;
                answered = true;
            }
        }
        answered
    }

    /// Plan one verification run per command. It waits in `pending` until
    /// its answer; the tag is its id, which never repeats: every pending run
    /// moves to `runs` when answered, so their count only grows.
    fn verify(&mut self, kind: &str, item: Option<&str>, commands: &[String]) {
        let mut batch = None;
        let attempt = item
            .and_then(|task_id| self.item(task_id))
            .map(|item| item.attempt)
            .unwrap_or_default();
        for command in commands {
            let gates = &mut self.state.gates;
            let id = gates
                .pending
                .iter()
                .map(|run| run.id + 1)
                .max()
                .unwrap_or_default()
                .max(gates.runs.len() + gates.pending.len());
            let batch = *batch.get_or_insert(id);
            if item.is_none() && kind == "verify" {
                gates.final_batch = batch;
            }
            gates.pending.push(PendingRun {
                id,
                command: command.clone(),
                at_ms: self.now,
                item: item.map(str::to_owned),
                kind: kind.into(),
                batch,
                failed: None,
                attempt,
            });
            self.plan(
                key(kind, item.unwrap_or("final"), id),
                Action::RunVerify {
                    item: item.map(str::to_owned),
                    command: command.clone(),
                },
            );
        }
    }

    fn finish(&mut self) -> &'static str {
        self.state.mao_phase = Phase::Approved;
        self.state.hold = Hold::None;
        self.close();
        "completed"
    }

    // --- commands --------------------------------------------------------

    fn pause(&mut self, mode: PauseMode, fingerprint: Option<String>) -> &'static str {
        let fingerprint = match &self.state.hold {
            Hold::Paused {
                fingerprint: Some(earlier),
                ..
            } => Some(earlier.clone()),
            _ => fingerprint,
        };
        // An item between attempts asks for its agent again at resume,
        // unless the check before its handover is out: that takeover goes
        // on at resume.
        for task_id in self.between() {
            if !self.handover_check(&task_id) {
                if let Some(item) = self.item_mut(&task_id) {
                    item.agent = None;
                }
            }
        }
        match mode {
            PauseMode::AfterTurn => {
                let lead_running = self
                    .lead_id()
                    .and_then(|lead| self.item(&lead))
                    .is_some_and(|lead| lead.status == ItemStatus::Running);
                self.state.hold = Hold::Paused {
                    mode,
                    at_ms: self.now,
                    fingerprint,
                    settled: !lead_running,
                };
                "pause"
            }
            PauseMode::Freeze => {
                let now = self.now;
                // An item `Running` only while its own check runs has no
                // live turn to stop.
                let running: Vec<(String, Role)> = self
                    .state
                    .items
                    .iter()
                    .filter(|item| item.status == ItemStatus::Running)
                    .map(|item| (item.task_id.clone(), item.role))
                    .filter(|(task_id, _)| !self.own_check(task_id))
                    .collect();
                for (task_id, role) in &running {
                    self.plan(
                        key("interrupt", task_id, now),
                        Action::Interrupt {
                            task_id: task_id.clone(),
                            end: None,
                        },
                    );
                    if matches!(role, Role::Review | Role::Verify) {
                        // The gate's own task is not continued: its step is
                        // planned again at resume.
                        self.gate_task_frozen(task_id, *role);
                        continue;
                    }
                    if let Some(item) = self.item_mut(task_id) {
                        item.status = ItemStatus::Between;
                    }
                    // The continuation waits in the outbox, ahead of what
                    // arrives while frozen.
                    self.state.outbox.push(Outgoing {
                        task_id: task_id.clone(),
                        text: CONTINUE.into(),
                    });
                }
                self.state.hold = Hold::Paused {
                    mode,
                    at_ms: now,
                    fingerprint,
                    settled: true,
                };
                "freeze"
            }
        }
    }

    fn resume(
        &mut self,
        note: Option<&str>,
        agent: Option<&ReviewerSpec>,
        workspace_changed: bool,
    ) -> &'static str {
        match std::mem::take(&mut self.state.hold) {
            Hold::Paused { at_ms, .. } => {
                // What happened to the Lead while paused is handled now, as
                // it would have been then.
                let lead_state =
                    self.lead_id()
                        .and_then(|lead| self.item(&lead))
                        .and_then(|lead| match &lead.status {
                            ItemStatus::Settled { state } => Some(state.clone()),
                            _ => None,
                        });
                match lead_state.as_deref() {
                    Some("failed") => {
                        self.state.outbox.clear();
                        let reason = self
                            .state
                            .review_summary
                            .clone()
                            .unwrap_or_else(|| "The Lead's task failed".into());
                        return self.fail_run(reason);
                    }
                    Some("cancelled") => {
                        self.state.outbox.clear();
                        return self.cancel();
                    }
                    _ => {}
                }
                // What was checked before the change is not the current
                // version: the gate runs again on it.
                if workspace_changed {
                    self.invalidate_gate();
                }
                let continued = self.flush_outbox(at_ms, note, workspace_changed);
                // An item whose attempt ended while paused gets a new agent;
                // one whose takeover was held starts it; one that used up
                // its quota waits still needs the person.
                for task_id in self.between() {
                    if self.handover_check(&task_id)
                        || self
                            .quota_of(&task_id)
                            .is_some_and(|wait| wait.until_ms.is_none())
                    {
                        continue;
                    }
                    match self.item(&task_id).and_then(|item| item.agent.clone()) {
                        Some(spec) => self.start_attempt(&task_id, &spec, true, false, None),
                        None => {
                            let mut exclude = self.state.exhausted_candidates.clone();
                            exclude.extend(self.failed_for(&task_id));
                            self.pick(&task_id, format!("p{at_ms}"), exclude);
                        }
                    }
                }
                let lead = self.lead_id();
                if lead.as_ref().is_some_and(|lead| !continued.contains(lead)) {
                    if self.claim_review() {
                        return "resume";
                    }
                    let gates = &self.state.gates;
                    let review_held = gates.review == GateStatus::Pending
                        && matches!(
                            gates.verification,
                            GateStatus::Passed | GateStatus::Unverified
                        );
                    if review_held {
                        self.review_step();
                    } else if self.lead_turn_over() {
                        self.lead_turn_ended();
                    }
                } else if lead.is_none() {
                    self.work_settled();
                }
                "resume"
            }
            Hold::WaitingQuota { .. } => {
                // The person acts on every item waiting for quota.
                let now = self.now;
                for task_id in self.between() {
                    if self.handover_check(&task_id) {
                        continue;
                    }
                    self.clear_quota(&task_id);
                    match agent {
                        Some(spec) => {
                            self.start_attempt(&task_id, spec, true, true, note.map(str::to_owned))
                        }
                        None => {
                            let exclude = self.failed_for(&task_id);
                            self.pick(&task_id, format!("m{now}"), exclude)
                        }
                    }
                }
                "resume"
            }
            Hold::None => "noop",
        }
    }

    /// Send what waited in the outbox, one `Turn` message per task; answers
    /// the tasks that got one.
    fn flush_outbox(
        &mut self,
        at_ms: u64,
        note: Option<&str>,
        workspace_changed: bool,
    ) -> Vec<String> {
        let outbox = std::mem::take(&mut self.state.outbox);
        let mut continued: Vec<String> = Vec::new();
        for (index, out) in outbox.iter().enumerate() {
            if continued.contains(&out.task_id) {
                continue;
            }
            let task_id = out.task_id.clone();
            let is_lead = self.lead_id().as_deref() == Some(task_id.as_str());
            let tag = format!("o{at_ms}.{index}");
            let send_key = key("send", &task_id, &tag);
            let mut parts: Vec<String> = Vec::new();
            let mut resumes = false;
            // A Lead between attempts with no turn to continue: what the
            // person asked goes in its next attempt's start note.
            let for_start = is_lead
                && self
                    .item(&task_id)
                    .is_some_and(|item| item.status == ItemStatus::Between)
                && !outbox
                    .iter()
                    .any(|out| out.task_id == task_id && out.text == CONTINUE);
            for out in outbox.iter().filter(|out| out.task_id == task_id) {
                if out.text == CONTINUE {
                    // Only an item still frozen continues.
                    let Some(item) = self.item_mut(&task_id) else {
                        continue;
                    };
                    if item.status != ItemStatus::Between {
                        continue;
                    }
                    item.status = ItemStatus::Running;
                    resumes = true;
                    let mut text = String::from(CONTINUE);
                    if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
                        text.push_str("\n\n");
                        text.push_str(note);
                    }
                    if workspace_changed {
                        text.push_str("\n\n");
                        text.push_str(WORKSPACE_CHANGED);
                    }
                    parts.push(text);
                } else {
                    let asked = self
                        .state
                        .requirements
                        .iter()
                        .any(|req| !req.delivered && requirement_text(&req.text) == out.text);
                    if for_start && asked {
                        continue;
                    }
                    if let Some(req) = self.state.requirements.iter_mut().find(|req| {
                        !req.delivered
                            && req.sending.is_none()
                            && requirement_text(&req.text) == out.text
                    }) {
                        req.tries = req.tries.saturating_add(1);
                        req.sending = Some(send_key.clone());
                    }
                    parts.push(out.text.clone());
                }
            }
            if parts.is_empty() {
                continue;
            }
            let mut text = parts.join("\n\n");
            // A frozen Lead's turn begins again here.
            if is_lead && resumes {
                self.with_unheard(&mut text);
                self.lead_turn_begins();
            }
            self.send(&task_id, tag, text, SendMode::Turn);
            if is_lead && resumes {
                let turns = self.state.gates.lead_turns;
                self.carried_by(&send_key, turns, false);
            }
            continued.push(task_id);
        }
        continued
    }

    /// A task of the gate was frozen: it is over, and the step it belonged
    /// to is planned again at resume (a review under the same generation, a
    /// verification as the gate's next start).
    fn gate_task_frozen(&mut self, task_id: &str, role: Role) {
        if let Some(item) = self.item_mut(task_id) {
            item.status = ItemStatus::Settled {
                state: "interrupted".into(),
            };
        }
        let gates = &mut self.state.gates;
        match role {
            Role::Review if gates.review == GateStatus::Running => {
                // The round it used is given back.
                gates.review_rounds = gates.review_rounds.saturating_sub(1);
                gates.review = GateStatus::Pending;
                gates.reviewer = None;
                if let Some(review) = gates.review_task_id.take() {
                    self.stop_stale_review(review);
                }
            }
            // The verification it was part of is cut: its answers count for
            // nothing, and resume runs the gate step again with new keys.
            Role::Verify if gates.verification == GateStatus::Running => {
                gates.verification = GateStatus::Pending;
            }
            _ => {}
        }
    }

    fn requirement(&mut self, text: &str, lead_busy: bool) -> &'static str {
        let index = self.state.requirements.len();
        self.state.requirements.push(Requirement {
            text: text.into(),
            at_ms: self.now,
            delivered: false,
            tries: 0,
            sending: None,
            carrier: 0,
            into_turn: false,
        });
        let Some(lead) = self.lead_id() else {
            return "requirement";
        };
        // A Lead between attempts gets it when its next attempt starts; the
        // gate under way no longer checks everything asked, paused or not.
        if self
            .item(&lead)
            .is_some_and(|item| item.status == ItemStatus::Between)
        {
            self.invalidate_gate();
            if !self.paused() {
                return "requirement";
            }
        }
        let mode = if lead_busy {
            SendMode::Steer
        } else {
            SendMode::Turn
        };
        let tag = self.requirement_tag(index);
        // Marked before the send, which records the turn that carries it.
        if !self.paused() {
            let req = &mut self.state.requirements[index];
            req.tries = req.tries.saturating_add(1);
            req.sending = Some(key("send", &lead, &tag));
        }
        self.send(&lead, tag, requirement_text(text), mode);
        "requirement"
    }

    fn rework(&mut self, feedback: Option<&str>, chosen: bool) -> &'static str {
        let mut text = String::from("The person asked for rework.");
        if let Some(feedback) = feedback.map(str::trim).filter(|f| !f.is_empty()) {
            text.push_str("\n\n");
            text.push_str(feedback);
        }
        // A failed run was closed: its Lead's attempt ended with it.
        let closed = self.state.mao_phase == Phase::Failed;
        let gates = &mut self.state.gates;
        if gates.verification == GateStatus::Failed {
            if let Some(command) = attention::failing_command(&gates.runs) {
                text.push_str(&format!("\n\nVerification failed: `{command}`."));
            }
        }
        let verdict = gates.verdict.take().or_else(|| gates.rejection.clone());
        self.state.findings.clear();
        // Only a request for changes is quoted: a pass the person reworks
        // (its version unread) asked for nothing.
        if let Some(verdict) =
            verdict.filter(|verdict| !chosen && verdict.outcome != ReviewOutcome::Pass)
        {
            text.push_str("\n\n");
            text.push_str(&quality::fix_request(&verdict));
        }
        gates.stale = 0;
        gates.verification = GateStatus::Pending;
        gates.review = GateStatus::Pending;
        gates.review_rounds = 0;
        gates.review_task_id = None;
        // The person decided on the rejection.
        gates.rejection = None;
        self.state.round = self.state.round.saturating_add(1);
        self.state.mao_phase = Phase::Coding;
        self.state.accepted = false;
        self.state.verdict = None;
        let (round, now) = (self.state.round, self.now);
        let Some(lead) = self.lead_item() else {
            return self.fail_run("There is no Lead session to send the rework to".into());
        };
        lead.fix_rounds = 0;
        let (lead, agent) = (lead.task_id.clone(), lead.agent.clone());
        if let Some(spec) = agent.filter(|_| closed) {
            self.start_attempt(&lead, &spec, true, false, Some(text));
            return "rework";
        }
        // `round` stops at 255; the time keeps the key new.
        self.send(&lead, format!("w{round}.{now}"), text, SendMode::Turn);
        "rework"
    }

    fn cancel(&mut self) -> &'static str {
        // A failed run may still have open work: it can be stopped.
        if self.finished() && self.state.mao_phase != Phase::Failed {
            return "already_finished";
        }
        let mut task_ids: Vec<String> = self.lead_id().into_iter().collect();
        for item in &self.state.items {
            if !task_ids.contains(&item.task_id) {
                task_ids.push(item.task_id.clone());
            }
        }
        if let Some(review) = &self.state.gates.review_task_id {
            if !task_ids.contains(review) {
                task_ids.push(review.clone());
            }
        }
        self.state.mao_phase = Phase::Cancelled;
        self.state.hold = Hold::None;
        self.state.outbox.clear();
        let now = self.now;
        self.state.ended_ms = Some(now);
        self.plan(key("cancel", "run", now), Action::CancelTasks { task_ids });
        "cancelled"
    }

    fn retry(&mut self, task_id: &str, agent: Option<&ReviewerSpec>) -> &'static str {
        let lead_unaware = self.lead_id().as_deref() == Some(task_id)
            && self.lead_turn_over()
            && self.state.gates.unheard() > 0;
        if lead_unaware {
            return self.remind_lead(task_id);
        }
        let Some(item) = self.item_mut(task_id) else {
            return "noop";
        };
        item.takeovers = 0;
        item.fix_rounds = 0;
        item.status = ItemStatus::Between;
        let attempt = item.attempt;
        let failed = self.failed_for(task_id);
        // A retry is a new selection from current settings. An explicitly
        // named candidate is still checked at the actual start boundary.
        let now = self.now;
        match agent.cloned() {
            Some(spec) => self.start_attempt(
                task_id,
                &spec,
                true,
                true,
                Some("The person asked to try this again.".into()),
            ),
            None => self.pick(task_id, format!("r{attempt}.{now}"), failed),
        }
        "retry_item"
    }

    /// The Lead's turn ended before it heard of every Bot result: one turn
    /// lists them. Its key is the generation and the settle count, so a
    /// repeat plans nothing and a later reminder is new.
    fn remind_lead(&mut self, lead: &str) -> &'static str {
        let gates = &self.state.gates;
        let tag = format!("n{}.{}", gates.generation, gates.settles);
        // The send adds the list: the turn it begins has not heard of them.
        let text = String::from(
            "Read the Bot results below and carry on; the final check starts when your turn ends.",
        );
        self.send(lead, tag, text, SendMode::Turn);
        "remind_lead"
    }

    fn skip(&mut self, task_id: &str) -> &'static str {
        let Some(item) = self.item_mut(task_id) else {
            return "noop";
        };
        item.status = ItemStatus::Skipped;
        self.work_settled();
        "skip_item"
    }

    // --- what the gateway reports ----------------------------------------

    fn item_created(
        &mut self,
        task_id: &str,
        role: Role,
        title: &str,
        spec: &WorkSpec,
        agent: Option<&ReviewerSpec>,
    ) -> &'static str {
        // A repeat (or a late copy) changes nothing, but the agent and
        // model of an author that have become known, or that its session
        // now reports another model: it is an author from then on. Until
        // then the item itself says its author is unknown (see
        // `review_step`).
        if let Some(item) = self.item_mut(task_id) {
            let learned = agent.filter(|spec| {
                spec.model.is_some()
                    && item
                        .agent
                        .as_ref()
                        .is_none_or(|had| had.agent == spec.agent && had.model != spec.model)
            });
            if let Some(spec) = learned {
                item.agent = Some(spec.clone());
                if writes(item) {
                    self.add_author(spec);
                }
                self.learn_lead_model(role, spec);
                return "item_updated";
            }
            return "recorded";
        }
        if let Some(spec) = agent {
            self.learn_lead_model(role, spec);
        }
        if role == Role::Lead && self.state.lead_task_id.is_none() {
            self.state.lead_task_id = Some(task_id.into());
        }
        if role == Role::Bot {
            // New work during the gate: the version it checks is not the last.
            self.invalidate_gate();
        }
        // One whose model is not known yet is no author yet: its item says
        // so for as long as it is unknown.
        if role == Role::Lead || (role == Role::Bot && spec.purpose != WorkPurpose::Review) {
            if let Some(agent @ ReviewerSpec { model: Some(_), .. }) = agent {
                self.add_author(agent);
            }
        }
        let mut item = new_item(task_id, role, title, spec.clone(), agent.cloned());
        // A review whose end came before its item reads that end.
        if let Some(kept) = self
            .state
            .gates
            .unplaced
            .iter()
            .find(|kept| kept.task_id == task_id)
        {
            item.status = ItemStatus::Settled {
                state: kept.state.clone(),
            };
        }
        self.state.items.push(item);
        "item_created"
    }

    fn task_settled(
        &mut self,
        task_id: &str,
        task_state: &str,
        summary: Option<&str>,
        result: Option<&WorkResult>,
    ) -> &'static str {
        // Only the review of the current gate counts.
        if self.state.gates.review_task_id.as_deref() == Some(task_id) {
            // Its item reads what its task did, whatever the gate makes of it.
            if let Some(item) = self.item_mut(task_id).filter(|_| is_turn_end(task_state)) {
                item.status = ItemStatus::Settled {
                    state: task_state.into(),
                };
            }
            return self.review_settled(task_id, task_state, result);
        }
        let is_lead = self.lead_id().as_deref() == Some(task_id);
        let review_item = self
            .item(task_id)
            .is_some_and(|item| item.role == Role::Review);
        // A review whose start answer has not come yet may be this task.
        let unplaced = !is_lead
            && self.item(task_id).is_none()
            && self.state.gates.review == GateStatus::Running
            && self.state.gates.review_task_id.is_none();
        if review_item || unplaced {
            self.keep_review_settle(task_id, task_state, result);
            if let Some(item) = self.item_mut(task_id).filter(|_| is_turn_end(task_state)) {
                item.status = ItemStatus::Settled {
                    state: task_state.into(),
                };
            }
            return "recorded";
        }
        if is_lead {
            return self.lead_settled(task_state, summary, result);
        }
        match self.item(task_id).map(|item| item.role) {
            Some(Role::Bot) => self.bot_settled(task_id, task_state, summary, result),
            // A task of the gate: not work, so its turn never changes what
            // the gate checks. Its answer comes through the gate's actions.
            Some(_) => {
                if let Some(item) = self.item_mut(task_id) {
                    if is_turn_end(task_state) {
                        item.status = ItemStatus::Settled {
                            state: task_state.into(),
                        };
                    }
                }
                "recorded"
            }
            None => "ignored",
        }
    }

    fn lead_settled(
        &mut self,
        task_state: &str,
        summary: Option<&str>,
        result: Option<&WorkResult>,
    ) -> &'static str {
        let Some(lead) = self.lead_item() else {
            return "ignored";
        };
        if matches!(task_state, "queued" | "dispatching" | "working") {
            // A turn decide did not start (the task layer's notice, the
            // person's message) begins now.
            // A Lead waiting on a prompt goes on with the same turn.
            let begins = !matches!(lead.status, ItemStatus::Running | ItemStatus::Between)
                && !settled_as(lead, &["waiting"]);
            if lead.status != ItemStatus::Between {
                lead.status = ItemStatus::Running;
            }
            if begins {
                self.lead_turn_begins();
            }
            self.invalidate_gate();
            return "lead_working";
        }
        // A `done` that confirms an idle turn is the same turn end: it
        // restarts nothing unless it reports something new.
        if task_state == "done" && settled_as(lead, &["idle_unconfirmed"]) {
            lead.status = ItemStatus::Settled {
                state: task_state.into(),
            };
            let lead = lead.task_id.clone();
            // Only a failure it reports changes what the gate decides.
            let before = self.state.gates.failing_claims.clone();
            self.record_reported(&lead, result);
            if self.state.gates.failing_claims == before {
                return "recorded";
            }
            // Dropped while paused too: resume must not go on to a held
            // review of a gate that misses it.
            self.drop_gate(false);
            if self.paused() {
                return "recorded";
            }
            return self.lead_turn_ended();
        }
        lead.status = ItemStatus::Settled {
            state: task_state.into(),
        };
        // The Lead has heard of every Bot turn end before this turn began
        // (not those during it), and its turn makes a gate under way stale
        // (while paused too).
        let gates = &mut self.state.gates;
        gates.heard = gates.heard.max(gates.turn_from);
        let heard = gates.heard;
        gates.notes.retain(|note| note.seq > heard);
        self.invalidate_gate();
        if let Some(lead) = self.lead_id() {
            self.record_reported(&lead, result);
        }
        if task_state == "failed" {
            self.state.review_summary = Some(
                summary
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("The Lead's task failed: {s}"))
                    .unwrap_or_else(|| "The Lead's task failed".into()),
            );
        }
        if let Hold::Paused {
            mode: PauseMode::AfterTurn,
            settled,
            ..
        } = &mut self.state.hold
        {
            *settled = true;
            return "paused_settled";
        }
        if self.paused() || self.finished() {
            return "recorded";
        }
        match task_state {
            "done" | "idle_unconfirmed" => self.lead_turn_ended(),
            "failed" => {
                self.state.mao_phase = Phase::Failed;
                self.close();
                "lead_failed"
            }
            "cancelled" => self.cancel(),
            _ => {
                self.invalidate_gate();
                "recorded"
            }
        }
    }

    /// The Lead's turn has ended: check again what it chose to fix itself,
    /// wait for open work, else run the quality gate (again, if a gate was
    /// under way: the turn changed what it checks).
    fn lead_turn_ended(&mut self) -> &'static str {
        if self.finished() || self.paused() || !self.lead_turn_over() {
            return "recorded";
        }
        // A change already counted when it came; what is left here is a
        // gate held over a pause.
        self.drop_gate(false);
        let rechecks: Vec<(String, Vec<String>)> = self
            .state
            .items
            .iter()
            .filter(|item| settled_as(item, &["verify_failed"]))
            .map(|item| (item.task_id.clone(), item.spec.verify.clone()))
            .collect();
        for (task_id, commands) in rechecks {
            let Some(item) = self.item_mut(&task_id) else {
                continue;
            };
            if commands.is_empty() {
                // Nothing to check it with: the person decides.
                item.status = ItemStatus::Failed {
                    reason: "Its verification failed and it has no command to check it again."
                        .into(),
                };
                continue;
            }
            item.status = ItemStatus::Running;
            self.verify("recheck", Some(&task_id), &commands);
        }
        let items = &self.state.items;
        if items
            .iter()
            .any(|item| matches!(item.status, ItemStatus::Failed { .. }))
        {
            return "item_failed";
        }
        if items.iter().any(holds_gate) {
            return "waiting_children";
        }
        // A Bot's turn ended after the Lead's began: the Lead hears of it
        // first (the task layer's notice gives it a turn).
        if self.state.gates.unheard() > 0 {
            return "waiting_lead";
        }
        // Nothing the person asked is left out of the work checked: one not
        // sent yet is sent, one on its way is waited for.
        if let Some(lead) = self.lead_id() {
            if self.send_requirements(&lead) {
                return "requirement";
            }
        }
        if self.state.requirements.iter().any(|req| !req.delivered) {
            return "requirement";
        }
        self.start_gate()
    }

    /// Step 1 of the gate (design 6.7): the final verification commands,
    /// the declared ones and those that failed before.
    fn start_gate(&mut self) -> &'static str {
        let stale = self.state.gates.stale;
        if stale > MAX_STALE_RESTARTS {
            return self.fail_run(format!(
                "The work kept changing during the final check ({stale} times); decide what to do."
            ));
        }
        // A command that ever failed in the final gate stays in the plan,
        // whatever happens to the item that declared it.
        let plan = self.current_plan();
        for command in plan.dropped.clone() {
            self.skip_command(command);
        }
        let commands = plan_commands(&plan);
        let gates = &mut self.state.gates;
        gates.generation = gates.generation.saturating_add(1);
        gates.review = GateStatus::Pending;
        gates.verdict = None;
        gates.verified = None;
        if commands.is_empty() {
            if let Some(what) = self.claimed_failure() {
                return self.verification_failed(what, true);
            }
            self.state.gates.verification = GateStatus::Unverified;
            return self.review_step();
        }
        gates.verification = GateStatus::Running;
        self.verify("verify", None, &commands);
        "verifying"
    }

    /// Step 3 of the gate: a reviewer whose model is not an author's, or the
    /// Lead's own acceptance when there is none.
    fn review_step(&mut self) -> &'static str {
        if self.paused() {
            return "recorded";
        }
        if self.state.skip_review && self.state.gates.rejection.is_none() {
            return self.finish();
        }
        let mut health: Vec<CandidateStatus> = Vec::new();
        let known = self
            .state
            .route_decision
            .iter()
            .flat_map(|decision| decision.candidates.iter());
        for status in known {
            if !health
                .iter()
                .any(|seen| candidate_key(&seen.spec) == candidate_key(&status.spec))
            {
                health.push(status.clone());
            }
        }
        let pool: Vec<ReviewerSpec> = health.iter().map(|status| status.spec.clone()).collect();
        // Everyone who held a coding attempt of the run, not only the
        // current agents.
        let mut authors: Vec<ReviewerSpec> = self.state.gates.authors.clone();
        let current = self
            .state
            .items
            .iter()
            .filter(|item| writes(item))
            .filter_map(|item| item.agent.clone())
            .chain(self.state.active_coder.clone());
        for spec in current {
            if !authors.contains(&spec) {
                authors.push(spec);
            }
        }
        // An author whose model is unknown may be anyone: nobody is
        // independent of it.
        if self.state.gates.authors_unknown
            || self.state.items.iter().any(|item| {
                writes(item)
                    && item
                        .agent
                        .as_ref()
                        .is_none_or(|agent| agent.model.is_none())
            })
        {
            authors.push(ReviewerSpec {
                agent: String::new(),
                model: None,
                variant: None,
                machine: None,
            });
        }
        match reviewer_for(&pool, &authors, &health) {
            ReviewerPick::NotIndependent => {
                // A rejection no review has approved since stays: the
                // person decides, and sees the fix was not reviewed.
                if let Some(rejection) = self.state.gates.rejection.clone() {
                    self.state.findings = findings_of(&rejection);
                    let gates = &mut self.state.gates;
                    gates.review = GateStatus::ChangesRequested;
                    gates.reviewer = None;
                    gates.verdict = Some(rejection);
                    return "changes_requested";
                }
                self.state.gates.review = GateStatus::NotIndependent;
                self.finish()
            }
            ReviewerPick::Independent(reviewer) => {
                let gates = &mut self.state.gates;
                gates.review_rounds = gates.review_rounds.saturating_add(1);
                gates.reviews = (gates.reviews + 1).max(u32::from(gates.review_rounds));
                gates.review = GateStatus::Running;
                gates.reviewer = Some(reviewer.clone());
                gates.review_task_id = None;
                let tag = review_tag(gates);
                self.plan(key("review", "run", tag), Action::StartReview { reviewer });
                "reviewing"
            }
        }
    }

    /// The review could not be had: the person decides (row 7 offers
    /// `rework` and `approve`).
    fn review_failed(&mut self, why: &str) -> &'static str {
        self.state.gates.review = GateStatus::Pending;
        self.state.gates.review_task_id = None;
        self.fail_run(format!("The review could not be completed: {why}"))
    }

    /// The current review task settled. While paused it waits: its
    /// verdict is applied at resume, unless the run changed by then.
    fn review_settled(
        &mut self,
        task_id: &str,
        task_state: &str,
        result: Option<&WorkResult>,
    ) -> &'static str {
        if self.state.gates.review != GateStatus::Running || self.finished() {
            return "recorded";
        }
        if !matches!(
            task_state,
            "done" | "idle_unconfirmed" | "failed" | "cancelled"
        ) {
            return "recorded";
        }
        if self.paused() {
            self.keep_review_settle(task_id, task_state, result);
            return "recorded";
        }
        let verdict = quality::parse_review(result);
        self.apply_review(task_state, verdict)
    }

    /// Keep a review settle that cannot be placed now (bounded; the oldest
    /// goes first). One nobody claims changes nothing.
    fn keep_review_settle(&mut self, task_id: &str, task_state: &str, result: Option<&WorkResult>) {
        if !matches!(
            task_state,
            "done" | "idle_unconfirmed" | "failed" | "cancelled"
        ) {
            return;
        }
        let verdict = quality::parse_review(result);
        let unplaced = &mut self.state.gates.unplaced;
        unplaced.retain(|kept| kept.task_id != task_id);
        if unplaced.len() >= MAX_UNPLACED {
            unplaced.remove(0);
        }
        unplaced.push(ReviewSettle {
            task_id: task_id.into(),
            state: task_state.into(),
            verdict: Some(verdict),
            fingerprint: self.fingerprint.clone(),
        });
    }

    /// Apply a kept settle of the current review, if there is one. Answers
    /// whether it did.
    fn claim_review(&mut self) -> bool {
        let gates = &mut self.state.gates;
        if gates.review != GateStatus::Running {
            return false;
        }
        let Some(task_id) = gates.review_task_id.clone() else {
            return false;
        };
        let Some(at) = gates
            .unplaced
            .iter()
            .position(|kept| kept.task_id == task_id)
        else {
            return false;
        };
        let kept = gates.unplaced.remove(at);
        if let Some(item) = self.item_mut(&kept.task_id) {
            item.status = ItemStatus::Settled {
                state: kept.state.clone(),
            };
        }
        self.fingerprint = kept.fingerprint.clone();
        // A kept verdict was read when it came; none means unreadable.
        let verdict = kept.verdict.unwrap_or_else(|| quality::parse_review(None));
        self.apply_review(&kept.state, verdict);
        true
    }

    fn apply_review(&mut self, task_state: &str, verdict: ReviewVerdict) -> &'static str {
        if matches!(task_state, "failed" | "cancelled") {
            return self.review_failed(&format!("the review task was {task_state}"));
        }
        if verdict.outcome == ReviewOutcome::Pass {
            // A pass counts for one known version: the one the review
            // started on, ended on and, when it passed, the final
            // verification passed on. A version that could not be read is
            // not a change: the person checks. A known change (whoever made
            // it) runs the gate again.
            let gates = &self.state.gates;
            let (started, settled) = (gates.review_fingerprint.clone(), self.fingerprint.clone());
            let (Some(started), Some(settled)) = (started, settled) else {
                self.state.findings = findings_of(&verdict);
                let gates = &mut self.state.gates;
                gates.verdict = Some(verdict);
                gates.review = GateStatus::Unconfirmed;
                gates.review_task_id = None;
                return "review_unconfirmed";
            };
            let verified = gates.verified.as_deref();
            if started != settled
                || (gates.verification == GateStatus::Passed && verified != Some(started.as_str()))
            {
                self.drop_gate(true);
                return self.start_gate();
            }
        }
        self.state.findings = findings_of(&verdict);
        self.state.gates.verdict = Some(verdict.clone());
        if verdict.outcome == ReviewOutcome::Pass {
            self.state.gates.review = GateStatus::Passed;
            self.state.gates.rejection = None;
            return self.finish();
        }
        self.state.gates.rejection = Some(verdict.clone());
        // The review task is over; nothing of it is left to stop.
        self.state.gates.review_task_id = None;
        let lead = self.lead_item().map(|lead| lead.task_id.clone());
        match lead {
            Some(lead) if self.state.gates.review_rounds < MAX_REVIEW_ROUNDS => {
                let gates = &mut self.state.gates;
                gates.review = GateStatus::Pending;
                gates.verification = GateStatus::Pending;
                let tag = format!("r{}", review_tag(gates));
                let text = format!(
                    "{}The gate runs again when you finish.",
                    quality::fix_request(&verdict)
                );
                self.send(&lead, tag, text, SendMode::Turn);
                "review_changes"
            }
            _ => {
                self.state.gates.review = GateStatus::ChangesRequested;
                "changes_requested"
            }
        }
    }

    fn bot_settled(
        &mut self,
        task_id: &str,
        task_state: &str,
        summary: Option<&str>,
        result: Option<&WorkResult>,
    ) -> &'static str {
        let quiet = self.paused() || self.finished();
        let verifying = self.own_check(task_id);
        let Some(item) = self.item_mut(task_id) else {
            return "ignored";
        };
        // A late report does not bring back what the person settled.
        if matches!(item.status, ItemStatus::Skipped | ItemStatus::Failed { .. }) {
            return "recorded";
        }
        match task_state {
            "queued" | "dispatching" | "working" => {
                if item.status != ItemStatus::Between {
                    item.status = ItemStatus::Running;
                }
                self.invalidate_gate();
                "item_working"
            }
            "done" | "idle_unconfirmed" => {
                // A repeat: the item already settled, or its check is out. A
                // Bot that waited may finish with no `working` before it.
                let open = matches!(item.status, ItemStatus::Running | ItemStatus::Between)
                    || settled_as(item, &["waiting", BOT_QUESTION]);
                if !open || verifying {
                    return "recorded";
                }
                let commands = item.spec.verify.clone();
                let settles = commands.is_empty() || quiet;
                item.status = if settles {
                    // While paused the final gate verifies it.
                    ItemStatus::Settled {
                        state: task_state.into(),
                    }
                } else {
                    ItemStatus::Running
                };
                self.note_settle(task_id, task_state, summary);
                self.record_reported(task_id, result);
                self.invalidate_gate();
                if settles {
                    self.work_settled();
                    return "item_settled";
                }
                self.verify("verify", Some(task_id), &commands);
                "item_verifying"
            }
            other => {
                let state = if other == "waiting"
                    && result.is_some_and(|result| result.question.is_some())
                {
                    BOT_QUESTION
                } else {
                    other
                };
                // A repeat, or the end of an attempt that is being replaced
                // (a cancel still stops it).
                if settled_as(item, &[state])
                    || (item.status == ItemStatus::Between && other != "cancelled")
                {
                    return "recorded";
                }
                item.status = ItemStatus::Settled {
                    state: state.into(),
                };
                self.note_settle(task_id, other, summary);
                self.invalidate_gate();
                if other != "waiting" {
                    self.work_settled();
                }
                "item_settled"
            }
        }
    }

    fn attempt_ended(&mut self, task_id: &str, n: u32, end: &AttemptEnd) -> &'static str {
        if self.finished() {
            return "recorded";
        }
        let frozen = self.frozen(task_id);
        let Some(item) = self.item_mut(task_id) else {
            return "ignored";
        };
        // The gate's own tasks have no takeover: their step is planned again.
        if !matches!(item.role, Role::Lead | Role::Bot) {
            return "recorded";
        }
        if n < item.attempt
            || matches!(item.status, ItemStatus::Failed { .. } | ItemStatus::Skipped)
            // A repeat: the item already waits for its next agent.
            || (item.status == ItemStatus::Between && !frozen)
            || !matches!(end, AttemptEnd::Quota { .. } | AttemptEnd::Failed { .. })
        {
            return "recorded";
        }
        item.takeovers = item.takeovers.saturating_add(1);
        let authored = writes(item);
        let ended = item.agent.take();
        let failed = item.takeovers > MAX_TAKEOVERS;
        item.status = if failed {
            ItemStatus::Failed {
                reason: format!("No model finished it after {MAX_TAKEOVERS} takeovers"),
            }
        } else {
            ItemStatus::Between
        };
        // A frozen item whose attempt ended needs a new agent, not "continue".
        self.state
            .outbox
            .retain(|out| !(out.task_id == task_id && out.text == CONTINUE));
        if authored {
            match &ended {
                Some(spec) => self.add_author(spec),
                None => self.state.gates.authors_unknown = true,
            }
        }
        match (&ended, end) {
            (Some(spec), AttemptEnd::Quota { .. }) => {
                mark_candidate_exhausted(&mut self.state.exhausted_candidates, spec, false)
            }
            (Some(spec), _) => self.add_failed(task_id, spec),
            _ => {}
        }
        // The Lead has no live attempt: a pause after its turn is complete.
        if self.lead_id().as_deref() == Some(task_id) {
            if let Hold::Paused {
                mode: PauseMode::AfterTurn,
                settled,
                ..
            } = &mut self.state.hold
            {
                *settled = true;
            }
        }
        if failed {
            return "item_failed";
        }
        let mut exclude = self.state.exhausted_candidates.clone();
        for agent in self.failed_for(task_id) {
            if !exclude.contains(&agent) {
                exclude.push(agent);
            }
        }
        if let Some(key) = ended.as_ref().map(candidate_key) {
            if !exclude.contains(&key) {
                exclude.push(key);
            }
        }
        // No word to the Lead: the gateway finds the next agent.
        self.pick(task_id, format!("t{n}"), exclude);
        "takeover"
    }

    fn action_done(&mut self, key: &str, outcome: &ActionOutcome) -> &'static str {
        let Some((kind, target, tag)) = parse_key(key) else {
            return "recorded";
        };
        if self.finished() {
            return "recorded";
        }
        if self.requirements_answered(key, outcome) && !self.paused() {
            // The Lead's turn that carried it may be over already; one not
            // delivered is sent again then.
            self.work_settled();
        }
        match (kind, outcome) {
            ("pick", _) => self.picked(target, tag, outcome),
            ("verify" | "reverify" | "recheck", _) => match tag.parse::<usize>() {
                Ok(index) => self.verified(kind, target, index, outcome),
                Err(_) => "recorded",
            },
            ("review", outcome) => self.review_started(tag, outcome),
            // The Lead's new attempt runs in a new session: the run's Lead
            // session is that one.
            ("start", ActionOutcome::Done { detail }) => {
                let Some(attempt) = tag.parse::<u32>().ok().filter(|attempt| {
                    self.item(target)
                        .is_some_and(|item| item.attempt == *attempt)
                }) else {
                    return "recorded";
                };
                let actual: Option<ReviewerSpec> = detail
                    .get("spec")
                    .and_then(|value| serde_json::from_value(value.clone()).ok());
                if let Some(actual) =
                    actual.filter(|_| detail["attempt"].as_u64() == Some(u64::from(attempt)))
                {
                    let item = self.item_mut(target).expect("attempt checked");
                    item.agent = Some(actual.clone());
                    let role = item.role;
                    if writes(item) {
                        self.add_author(&actual);
                    }
                    match role {
                        Role::Lead => self.state.active_coder = Some(actual),
                        Role::Review => {
                            self.state.gates.reviewer = Some(actual.clone());
                            self.state.active_reviewer = Some(actual);
                        }
                        _ => {}
                    }
                }
                let asid = detail.get("asid").and_then(|v| v.as_str());
                if let Some(asid) = asid.filter(|_| self.lead_id().as_deref() == Some(target)) {
                    self.state.coder_asid = Some(asid.to_owned());
                }
                "recorded"
            }
            (
                "start",
                ActionOutcome::Failed { reason } | ActionOutcome::StartFailed { reason, .. },
            ) => {
                if tag.parse::<u32>().ok().is_none_or(|attempt| {
                    self.item(target).is_none_or(|item| item.attempt != attempt)
                }) {
                    return "recorded";
                }
                if let ActionOutcome::StartFailed { spec, .. } = outcome {
                    self.item_mut(target).expect("attempt checked").agent = Some(spec.clone());
                    self.add_failed(target, spec);
                }
                self.unreachable(target, format!("Could not start: {reason}"))
            }
            // Not taken: what it carried goes with the next attempt.
            ("send", ActionOutcome::BetweenAttempts {}) => "recorded",
            ("send", ActionOutcome::Failed { reason }) => {
                self.unreachable(target, format!("Could not reach its session: {reason}"))
            }
            _ => "recorded",
        }
    }

    /// The review task started, or could not be. A review the gate no
    /// longer waits for is stopped.
    fn review_started(&mut self, tag: &str, outcome: &ActionOutcome) -> &'static str {
        let gates = &self.state.gates;
        let current = gates.review == GateStatus::Running && tag == review_tag(gates);
        let task_id = match outcome {
            ActionOutcome::Done { detail } => detail
                .get("task_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned),
            _ => None,
        };
        if !current {
            if let Some(task_id) = task_id {
                self.stop_stale_review(task_id);
            }
            return "recorded";
        }
        match (outcome, task_id) {
            (_, Some(task_id)) => {
                // What a client shows of the review under way, each round.
                self.state.reviewer_task_id = Some(task_id.clone());
                self.state.reviewer_asid = match outcome {
                    ActionOutcome::Done { detail } => detail
                        .get("asid")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                    _ => None,
                };
                let actual = match outcome {
                    ActionOutcome::Done { detail } => detail
                        .get("reviewer")
                        .and_then(|value| serde_json::from_value(value.clone()).ok()),
                    _ => None,
                };
                if let Some(reviewer) = actual.or_else(|| self.state.gates.reviewer.clone()) {
                    self.state.gates.reviewer = Some(reviewer.clone());
                    self.state.active_reviewer = Some(reviewer);
                }
                self.state.gates.review_task_id = Some(task_id);
                self.state.gates.review_fingerprint = match outcome {
                    ActionOutcome::Done { detail } => detail
                        .get("fingerprint")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                    _ => None,
                };
                // Its settle may have come first; while paused it waits.
                if !self.paused() && self.claim_review() {
                    return "review_settled";
                }
                "review_started"
            }
            // While paused the review is held and asked for again at resume
            // (as a new round, so under a new key).
            _ if self.paused() => {
                let gates = &mut self.state.gates;
                gates.review = GateStatus::Pending;
                gates.review_rounds = gates.review_rounds.saturating_sub(1);
                "recorded"
            }
            (ActionOutcome::Failed { reason }, None) => self.review_failed(reason),
            (_, None) => self.review_failed("no review task was started"),
        }
    }

    /// An item (the Lead's included) cannot be reached: it fails, so the
    /// person sees it (row 13) and can retry it.
    fn unreachable(&mut self, task_id: &str, reason: String) -> &'static str {
        let is_lead = self.lead_id().as_deref() == Some(task_id);
        let item = if is_lead {
            self.lead_item()
        } else {
            self.item_mut(task_id)
        };
        let Some(item) = item else {
            return "recorded";
        };
        if matches!(item.status, ItemStatus::Failed { .. } | ItemStatus::Skipped) {
            return "recorded";
        }
        item.status = ItemStatus::Failed { reason };
        "item_failed"
    }

    fn picked(&mut self, task_id: &str, tag: &str, outcome: &ActionOutcome) -> &'static str {
        if self.paused()
            || !self
                .item(task_id)
                .is_some_and(|item| item.status == ItemStatus::Between)
        {
            return "recorded";
        }
        match outcome {
            ActionOutcome::Picked {
                spec: Some(spec), ..
            } => {
                // A repeat: the check before the handover is already out.
                if self.handover_check(task_id) {
                    return "recorded";
                }
                self.clear_quota(task_id);
                let commands = self
                    .item(task_id)
                    .map(|item| item.spec.verify.clone())
                    .unwrap_or_default();
                if commands.is_empty() {
                    self.start_attempt(task_id, spec, true, false, None);
                    return "takeover_started";
                }
                // Confirm where the work stands before handing it over
                // (design 6.6).
                if let Some(item) = self.item_mut(task_id) {
                    item.agent = Some(spec.clone());
                }
                self.verify("reverify", Some(task_id), &commands);
                "reverifying"
            }
            ActionOutcome::Picked {
                spec: None,
                resets_at_ms,
            } => self.wait_quota(task_id, tag, *resets_at_ms),
            // Nobody here may take it: the person decides at once.
            ActionOutcome::Elsewhere {} => {
                self.set_quota(task_id, None, waits_in(tag));
                "quota_exhausted"
            }
            _ => self.wait_quota(task_id, tag, None),
        }
    }

    /// No agent can take the item now: pick again at the reset (in 15 min
    /// when no usable reset is known), at most `MAX_QUOTA_WAITS` times in a
    /// row, then ask the person. The next pick's key is made from the key it
    /// answers, so a repeat of this answer plans the same action.
    fn wait_quota(
        &mut self,
        task_id: &str,
        answered: &str,
        resets_at_ms: Option<u64>,
    ) -> &'static str {
        let waits = waits_in(answered);
        if waits >= MAX_QUOTA_WAITS {
            self.set_quota(task_id, None, waits);
            return "quota_exhausted";
        }
        let now = self.now;
        let until = match self.quota_of(task_id) {
            // A repeat of this answer keeps the reset already planned.
            Some(QuotaWait {
                until_ms: Some(until),
                waits: kept,
                ..
            }) if *kept == waits + 1 => *until,
            _ => match resets_at_ms {
                Some(at) if at > now && at - now <= MAX_RESET_AHEAD_MS => at,
                _ => now + QUOTA_RETRY_MS,
            },
        };
        self.set_quota(task_id, Some(until), waits + 1);
        // At the reset the exhausted models are the ones expected back; an
        // agent that failed on this item is not.
        let exclude = self.failed_for(task_id);
        self.pick_at(task_id, format!("w.{answered}"), exclude, until);
        "waiting_quota"
    }

    fn verified(
        &mut self,
        kind: &str,
        target: &str,
        id: usize,
        outcome: &ActionOutcome,
    ) -> &'static str {
        let gates = &mut self.state.gates;
        // Not pending: a repeat of an answer already taken. Another kind or
        // target: not an answer for this run.
        let Some(at) = gates.pending.iter().position(|run| {
            run.id == id
                && run.item.as_deref().unwrap_or("final") == target
                && (run.kind.is_empty() || run.kind == kind)
        }) else {
            return "recorded";
        };
        let pending = gates.pending.remove(at);
        let mut run = VerifyRun {
            command: pending.command,
            task_id: None,
            // The command could not be run at all: it did not pass.
            exit_code: Some(-1),
            fingerprint: None,
            at_ms: pending.at_ms,
            item: pending.item,
        };
        if let ActionOutcome::Verified {
            exit_code,
            fingerprint,
            task_id,
            ..
        } = outcome
        {
            run.exit_code = Some(*exit_code);
            run.fingerprint = fingerprint.clone();
            run.task_id = Some(task_id.clone());
        }
        gates.runs.push(run.clone());
        // The final check ran while the work changed under it: what it
        // found belongs to no version, and the gate checks again.
        if matches!(outcome, ActionOutcome::Verified { changed: true, .. })
            && kind == "verify"
            && run.item.is_none()
            && gates.verification == GateStatus::Running
            && pending.batch == gates.final_batch
        {
            self.drop_gate(true);
            return self.start_gate();
        }
        let index = gates.runs.len() - 1;
        let failure = pending
            .failed
            .or((run.exit_code != Some(0)).then_some(index));
        let mut open = false;
        for other in gates
            .pending
            .iter_mut()
            .filter(|other| other.batch == pending.batch)
        {
            other.failed = failure;
            open = true;
        }
        if open {
            return "verifying";
        }
        let failed = failure.and_then(|index| gates.runs.get(index)).cloned();
        let batch = pending.batch;
        match (kind, run.item.as_deref()) {
            ("reverify", Some(task_id)) => {
                // Whatever it found goes into the handoff; the takeover goes on.
                let Some(spec) = self
                    .item(task_id)
                    .filter(|item| item.status == ItemStatus::Between)
                    .and_then(|item| item.agent.clone())
                else {
                    return "recorded";
                };
                if self.paused() {
                    return "recorded";
                }
                self.start_attempt(task_id, &spec, true, false, None);
                "takeover_started"
            }
            // A check of an attempt that is over is not the current one's.
            (_, Some(task_id))
                if self
                    .item(task_id)
                    .is_some_and(|item| item.attempt != pending.attempt) =>
            {
                "recorded"
            }
            ("verify", Some(task_id)) => self.item_verified(task_id, failed.as_ref()),
            ("recheck", Some(task_id)) => self.rechecked(task_id, failed.as_ref()),
            ("verify", None) => self.final_verified(failed.as_ref(), &run, batch),
            _ => "recorded",
        }
    }

    /// After an item settles on a check, the run moves on.
    fn item_checked(&mut self, cause: &'static str) -> &'static str {
        self.work_settled();
        cause
    }

    /// A Bot's own verification came back: done, back to the Bot, or up to
    /// the Lead. Other items keep running either way.
    fn item_verified(&mut self, task_id: &str, failed: Option<&VerifyRun>) -> &'static str {
        let lead = self.lead_id();
        let Some(item) = self.item_mut(task_id) else {
            return "recorded";
        };
        // Its attempt ended while the check ran: a pass still settles it (the
        // takeover is dropped); a failure goes with the takeover's handoff.
        if item.status == ItemStatus::Between {
            if failed.is_some() {
                return "recorded";
            }
            item.status = ItemStatus::Settled {
                state: "done".into(),
            };
            self.clear_quota(task_id);
            return self.item_checked("item_verified");
        }
        if item.status != ItemStatus::Running {
            return "recorded";
        }
        let Some(failed) = failed else {
            item.status = ItemStatus::Settled {
                state: "done".into(),
            };
            return self.item_checked("item_verified");
        };
        let what = failure_text(failed);
        if item.fix_rounds < MAX_FIX_ROUNDS {
            item.fix_rounds += 1;
            let tag = format!("f{}.{}", item.attempt, item.fix_rounds);
            let text = format!("{what} Fix it and finish again.");
            self.send(task_id, tag, text, SendMode::Turn);
            return "item_fix";
        }
        let Some(lead) = lead else {
            item.status = ItemStatus::Failed {
                reason: format!("{what} There is no Lead to decide what to do."),
            };
            return "item_failed";
        };
        item.status = ItemStatus::Settled {
            state: "verify_failed".into(),
        };
        let text = format!(
            "Item \"{}\" failed verification. {what} Decide: send it again, choose a strong model, or fix it yourself.",
            item.title
        );
        let index = self
            .state
            .gates
            .runs
            .iter()
            .rposition(|run| run == failed)
            .unwrap_or_default();
        self.send(&lead, format!("v{index}"), text, SendMode::Turn);
        "item_escalated"
    }

    /// The item the Lead chose to fix itself was checked again.
    fn rechecked(&mut self, task_id: &str, failed: Option<&VerifyRun>) -> &'static str {
        let Some(item) = self.item_mut(task_id) else {
            return "recorded";
        };
        if item.status != ItemStatus::Running {
            return "recorded";
        }
        item.status = match failed {
            None => ItemStatus::Settled {
                state: "done".into(),
            },
            Some(failed) => ItemStatus::Failed {
                reason: format!("{} The Lead's turn did not fix it.", failure_text(failed)),
            },
        };
        self.item_checked("item_rechecked")
    }

    /// The final verification came back: step 2 of the gate. The quality
    /// module judges the finished runs at the fingerprint of the latest
    /// answer; a run without a fingerprint never matches, and a command not
    /// passed on that version leaves the gate unverified.
    fn final_verified(
        &mut self,
        failed: Option<&VerifyRun>,
        last: &VerifyRun,
        batch: usize,
    ) -> &'static str {
        let gates = &self.state.gates;
        if gates.verification != GateStatus::Running || batch != gates.final_batch {
            // An answer for a gate that went stale.
            return "recorded";
        }
        let plan = self.current_plan();
        let gates = &self.state.gates;
        let final_runs: Vec<VerifyRun> = gates
            .runs
            .iter()
            .filter(|run| run.item.is_none())
            .cloned()
            .collect();
        let current = last.fingerprint.as_deref();
        // A failure stays until a later pass on the current, known version
        // disproves it.
        let mut checked = plan_commands(&plan);
        checked.extend(self.known_failures());
        let unproved = checked.iter().any(|command| {
            let Some(fail) = final_runs
                .iter()
                .rposition(|run| run.command.trim() == command && run.exit_code != Some(0))
            else {
                return false;
            };
            !final_runs[fail + 1..].iter().any(|run| {
                run.command.trim() == command
                    && run.exit_code == Some(0)
                    && current.is_some()
                    && run.fingerprint.as_deref() == current
            })
        });
        let status = match (failed, final_status(&final_runs, current, &plan)) {
            (Some(_), _) | (None, GateStatus::Failed) => GateStatus::Failed,
            _ if unproved => GateStatus::Failed,
            (None, GateStatus::Passed) => GateStatus::Passed,
            _ => GateStatus::Unverified,
        };
        if let Some(curr) = current {
            self.state.gates.failing_claims.retain(|claim| {
                let Some(last_run) = final_runs
                    .iter()
                    .rfind(|run| claim_command_matches(&claim.command, &run.command))
                else {
                    return true;
                };
                !(last_run.exit_code == Some(0) && last_run.fingerprint.as_deref() == Some(curr))
            });
        }
        let claimed = self.claimed_failure();
        if status != GateStatus::Failed && claimed.is_none() {
            self.state.gates.verified = (status == GateStatus::Passed)
                .then(|| current.map(str::to_owned))
                .flatten();
            self.state.gates.verification = status;
            return self.review_step();
        }
        let quotes_claims = claimed.is_some();
        let what = [failed.map(failure_text), claimed]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let what = Some(what)
            .filter(|what| !what.is_empty())
            .unwrap_or_else(|| "The verification did not pass on the current files.".into());
        self.verification_failed(what, quotes_claims)
    }

    /// The final verification failed for `what`: the Lead is asked to fix
    /// it, at most `MAX_FIX_ROUNDS` times, then the person decides. With
    /// `quotes_claims`, `what` quotes the failing claims that stand: each is
    /// answered by that fix turn, and a later one counts again.
    fn verification_failed(&mut self, what: String, quotes_claims: bool) -> &'static str {
        let Some(lead) = self.lead_item() else {
            self.state.gates.verification = GateStatus::Failed;
            return "verify_failed";
        };
        if lead.fix_rounds >= MAX_FIX_ROUNDS {
            self.state.gates.verification = GateStatus::Failed;
            return "verify_failed";
        }
        lead.fix_rounds += 1;
        let (lead, rounds) = (lead.task_id.clone(), lead.fix_rounds);
        if quotes_claims {
            let quoted: Vec<bool> = self
                .state
                .gates
                .failing_claims
                .iter()
                .map(|claim| self.claim_counts(claim))
                .collect();
            let claims = self.state.gates.failing_claims.iter_mut();
            for (claim, quoted) in claims.zip(quoted) {
                claim.answered |= quoted;
            }
        }
        self.state.gates.verification = GateStatus::Pending;
        let tag = format!("g{}.{rounds}", self.state.gates.generation);
        let text = format!("{what} Fix it; the gate runs again when you finish.");
        self.send(&lead, tag, text, SendMode::Turn);
        "verify_retry"
    }
}

/// The tag of the gate's current review: its generation and the run's count
/// of reviews started, which only grows (a given-back round is not reused).
fn review_tag(gates: &super::types::Gates) -> String {
    format!("{}.{}", gates.generation, gates.reviews)
}

fn shortened_claim_command(command: &str) -> String {
    match command.char_indices().nth(MAX_REPORTED_CHARS) {
        Some((at, _)) => format!("{}...", &command[..at]),
        None => command.to_owned(),
    }
}

fn claim_command_matches(stored: &str, command: &str) -> bool {
    let command = command.trim();
    let stored = stored.trim();
    stored == command || stored == shortened_claim_command(command)
}

fn requirement_text(text: &str) -> String {
    text.to_owned()
}

fn failure_text(run: &VerifyRun) -> String {
    if run.exit_code == Some(super::effects::TIMED_OUT) {
        return format!(
            "Verification failed: `{}` timed out and was stopped.",
            run.command
        );
    }
    let code = run
        .exit_code
        .map(|code| code.to_string())
        .unwrap_or_else(|| "none".into());
    let output = run
        .task_id
        .as_deref()
        .map(|task| format!(" Its output is in task {task}."))
        .unwrap_or_default();
    format!(
        "Verification failed: `{}` exited with code {code}.{output}",
        run.command
    )
}
