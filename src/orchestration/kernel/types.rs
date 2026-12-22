//! The run kernel's shared types: what a run holds beyond step 1, what goes
//! into `decide`, and what comes out of it.

use rmcp::schemars;
use serde::{Deserialize, Serialize};

use super::super::ReviewerSpec;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PauseMode {
    AfterTurn,
    Freeze,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    Lead,
    Bot,
    Review,
    Verify,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tier {
    #[default]
    Fast,
    Strong,
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkPurpose {
    #[default]
    Work,
    Review,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Isolation {
    #[default]
    Auto,
    Shared,
    Worktree,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum AttemptEnd {
    Completed,
    Quota { resets_at_ms: Option<u64> },
    Failed { reason: String },
    TakenOver,
    Interrupted,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WorkSpec {
    pub purpose: WorkPurpose,
    pub depends_on: Vec<String>,
    pub scope: Option<Vec<String>>,
    pub verify: Vec<String>,
    pub tier: Option<Tier>,
    pub acceptance: Option<String>,
    pub isolation: Isolation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_escalation: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct WorkResult {
    pub files: Vec<String>,
    pub verification: Vec<VerifyClaim>,
    pub open_issues: Vec<String>,
    pub review: Option<ReviewVerdict>,
    pub question: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifyClaim {
    pub command: String,
    #[serde(default)]
    pub passed: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReviewOutcome {
    Pass,
    ChangesRequested,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewIssue {
    pub severity: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewVerdict {
    pub outcome: ReviewOutcome,
    pub summary: String,
    #[serde(default)]
    pub issues: Vec<ReviewIssue>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifyRun {
    pub command: String,
    pub task_id: Option<String>,
    pub exit_code: Option<i32>,
    pub fingerprint: Option<String>,
    pub at_ms: u64,
    /// `None`: the final gate.
    pub item: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GateStatus {
    #[default]
    Pending,
    Running,
    Passed,
    Failed,
    Unverified,
    NotIndependent,
    ChangesRequested,
    /// The review passed, but the workspace's version could not be read
    /// when it started or ended: the person checks and decides.
    Unconfirmed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Gates {
    pub verification: GateStatus,
    pub runs: Vec<VerifyRun>,
    pub review: GateStatus,
    pub reviewer: Option<ReviewerSpec>,
    pub review_task_id: Option<String>,
    /// The workspace's version when the current review started; its pass
    /// counts only for that version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_fingerprint: Option<String>,
    /// The version the final verification passed on; a review pass counts
    /// only for that version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified: Option<String>,
    pub verdict: Option<ReviewVerdict>,
    pub review_rounds: u8,
    /// Verification commands the Lead and the Bots reported in their
    /// results: claims, kept as evidence and never run. Bounded in `decide`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reported: Vec<String>,
    /// The checks each item's latest result reported failing (bounded): while
    /// one stands the final verification cannot pass.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failing_claims: Vec<FailingClaim>,
    /// Verification runs planned but not answered yet. `runs` holds finished
    /// runs only: a run without an exit code reads as a failure there.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<PendingRun>,
    /// Raised each time the final gate starts; only grows. Every gate key
    /// (review, review and gate-failure sends) is built from it.
    #[serde(skip_serializing_if = "is_zero")]
    pub generation: u32,
    /// Bot turn ends so far, and how many of them the Lead had heard of at
    /// its last turn end. The gate opens only when the two are equal.
    #[serde(skip_serializing_if = "is_zero")]
    pub settles: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub heard: u32,
    /// Every model that held a coding attempt of the run (the Lead and every
    /// Bot, across takeovers); none of them can review it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<ReviewerSpec>,
    /// Review settles that could not be placed yet (bounded): a settle that
    /// came before its start answer, or one that came while paused.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unplaced: Vec<ReviewSettle>,
    /// Items waiting for a quota reset, or that used up their waits.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quota: Vec<QuotaWait>,
    /// Turn identities already taken, per task (bounded).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub turns: Vec<SeenTurn>,
    /// Agents (candidate keys) whose attempt on an item failed: not picked
    /// for that item again.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_agents: Vec<FailedAgent>,
    /// Commands the gate was asked to run but did not: past the cap, or
    /// too long to carry. While any are listed the gate cannot pass, and
    /// the person sees which.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// A rejection a reviewer gave that no later review has approved; only
    /// such a review, or the person, clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<ReviewVerdict>,
    /// The batch of the final gate under way.
    #[serde(skip_serializing_if = "is_zero_usize")]
    pub final_batch: usize,
    /// `settles` when the Lead's current turn began; its end makes this the
    /// new `heard`.
    #[serde(skip_serializing_if = "is_zero")]
    pub turn_from: u32,
    /// The Bot turn ends the Lead has not heard of yet (bounded).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<SettleNote>,
    /// Set for good once an author's model was unknown or the author list
    /// was full: from then on no reviewer is independent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub authors_unknown: bool,
    /// Reviews started in the run; only grows. Part of every review key.
    #[serde(skip_serializing_if = "is_zero")]
    pub reviews: u32,
    /// Times the gate went stale; bounded by `MAX_STALE_RESTARTS`.
    #[serde(skip_serializing_if = "is_zero_u8")]
    pub stale: u8,
    /// Lead turns begun in the run; only grows.
    #[serde(skip_serializing_if = "is_zero")]
    pub lead_turns: u32,
}

impl Gates {
    /// The Bot turn ends the Lead has not heard of: neither before a turn of
    /// its that began after them, nor through its own wait. A note dropped
    /// by the bound counts as not heard.
    pub(crate) fn unheard(&self) -> u32 {
        // Read, or followed by a read result of the same task (a newer
        // result supersedes it).
        let read = self
            .notes
            .iter()
            .filter(|note| note.seq > self.heard)
            .filter(|note| {
                note.read
                    || self.notes.iter().any(|later| {
                        later.task_id == note.task_id && later.seq > note.seq && later.read
                    })
            })
            .count() as u32;
        self.settles.saturating_sub(self.heard).saturating_sub(read)
    }
}

fn is_zero_u8(n: &u8) -> bool {
    *n == 0
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A review task's settle, its verdict already read and bounded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewSettle {
    pub task_id: String,
    pub state: String,
    #[serde(default)]
    pub verdict: Option<ReviewVerdict>,
    /// The workspace's version when it settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

/// One item's quota wait. `until_ms: None`: it used up its waits and needs
/// the person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QuotaWait {
    pub task_id: String,
    pub until_ms: Option<u64>,
    pub waits: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SeenTurn {
    pub task_id: String,
    pub turn: String,
    /// The settled state: one turn may wait and then end.
    #[serde(default)]
    pub state: String,
}

/// A Bot result a message to the Lead lists: that Bot's own notice of it is
/// not sent again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Told {
    pub task_id: String,
    pub state: String,
    /// The turn of that result, as in `SettleNote.turn`: a later turn in the
    /// same state is not this result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
}

/// A Bot turn end the Lead has not had a turn since: `seq` is its place in
/// `Gates.settles`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SettleNote {
    pub seq: u32,
    pub task_id: String,
    pub state: String,
    /// The Lead's own wait returned it (`Input::Heard`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read: bool,
    /// The identity of the turn that ended, as in `TaskSettled.turn`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// The start of the Bot's summary, for a list of unread results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// A check task `task_id`'s latest result reported failing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FailingClaim {
    pub task_id: String,
    pub command: String,
    /// The Lead was sent back with it quoted; it is dropped when that fix
    /// turn begins.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub answered: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FailedAgent {
    pub task_id: String,
    pub agent: String,
}

/// A verification run waiting for its answer; `id` is the tag of its key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingRun {
    pub id: usize,
    pub command: String,
    pub at_ms: u64,
    /// `None`: the final gate.
    pub item: Option<String>,
    /// The action kind (`verify`, `reverify`, `recheck`); an answer under
    /// another kind is not for this run.
    #[serde(default)]
    pub kind: String,
    /// The id of the first run of its batch: runs planned together are
    /// judged together.
    #[serde(default)]
    pub batch: usize,
    /// Index in `runs` of the first failure in its batch so far.
    #[serde(default)]
    pub failed: Option<usize>,
    /// The item's attempt it checks; an answer for an attempt that is over
    /// is not applied. `0` matches no attempt.
    #[serde(default)]
    pub attempt: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ItemStatus {
    Held,
    Running,
    Between,
    Settled { state: String },
    Failed { reason: String },
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorktreeRef {
    pub dir: String,
    pub branch: String,
    pub base: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum MergeState {
    Pending,
    Merged,
    Conflict { files: Vec<String> },
    Kept,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Item {
    pub task_id: String,
    pub role: Role,
    pub title: String,
    #[serde(default)]
    pub spec: WorkSpec,
    pub status: ItemStatus,
    pub attempt: u32,
    #[serde(default)]
    pub takeovers: u8,
    #[serde(default)]
    pub fix_rounds: u8,
    #[serde(default)]
    pub agent: Option<ReviewerSpec>,
    #[serde(default)]
    pub worktree: Option<WorktreeRef>,
    #[serde(default)]
    pub merge: Option<MergeState>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Hold {
    #[default]
    None,
    Paused {
        mode: PauseMode,
        at_ms: u64,
        fingerprint: Option<String>,
        settled: bool,
    },
    WaitingQuota {
        until_ms: Option<u64>,
        resumes: u8,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Requirement {
    pub text: String,
    pub at_ms: u64,
    /// Set only when the message carrying it was answered done.
    pub delivered: bool,
    /// Sends tried so far; part of every send key, so no try reuses one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tries: u32,
    /// The key of the action carrying it now, until that is answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sending: Option<String>,
    /// The Lead turn (`Gates.lead_turns`) that carries it: a done answer
    /// before that turn began does not deliver it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub carrier: u32,
    /// It goes into the carrier turn already running (a `Steer`, or a
    /// message to a Lead waiting on a prompt), so that turn must still be
    /// live when the answer comes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub into_turn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Outgoing {
    pub task_id: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Input {
    Pause {
        mode: PauseMode,
        fingerprint: Option<String>,
    },
    Resume {
        note: Option<String>,
        agent: Option<ReviewerSpec>,
        workspace_changed: bool,
    },
    Requirement {
        text: String,
        lead_busy: bool,
    },
    /// A normal user prompt already accepted by the Lead's native adapter.
    /// Record its scope and invalidate old gates, never deliver it again.
    LeadPromptAccepted {
        text: String,
    },
    Approve {
        /// The Lead tasks of the run that work on another computer, where
        /// nothing here can stop their turn: bound to one, or pinned to a
        /// computer that is not this one. Judged by the route, which knows
        /// this computer's names.
        #[serde(default)]
        leads_elsewhere: Vec<String>,
    },
    Rework {
        feedback: Option<String>,
        /// The person picked which of the review's findings go (they are in
        /// `feedback`): the review's whole list is not added again.
        #[serde(default)]
        chosen: bool,
    },
    Cancel,
    RetryItem {
        task_id: String,
        agent: Option<ReviewerSpec>,
    },
    SkipItem {
        task_id: String,
        #[serde(default)]
        quiet: bool,
    },
    ItemCreated {
        task_id: String,
        role: Role,
        title: String,
        spec: WorkSpec,
        agent: Option<ReviewerSpec>,
    },
    TaskSettled {
        task_id: String,
        state: String,
        summary: Option<String>,
        result: Option<WorkResult>,
        /// The identity of the turn that ended (opaque, from the task layer,
        /// for example `{attempt}.{turn}`). A turn end already seen for the
        /// task is a no-op; without one, nothing is dropped.
        #[serde(default)]
        turn: Option<String>,
        /// The workspace's version when a review's turn ended (`None` for
        /// any other task, or when it cannot be read).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fingerprint: Option<String>,
    },
    AttemptEnded {
        task_id: String,
        n: u32,
        end: AttemptEnd,
    },
    ActionDone {
        key: String,
        outcome: ActionOutcome,
    },
    /// The Lead's own `tasks.wait` returned the settled `state` of Bot task
    /// `task_id`, of the turn `turn` (the identity its `TaskSettled` had):
    /// that result is heard.
    Heard {
        task_id: String,
        #[serde(default)]
        turn: Option<String>,
        state: String,
    },
    /// The start-up found no Lead task for this run, stored before runs
    /// filed their tasks.
    LeadLost {},
    Tick,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ActionOutcome {
    Done {
        detail: serde_json::Value,
    },
    Failed {
        reason: String,
    },
    StartFailed {
        reason: String,
        spec: ReviewerSpec,
    },
    Verified {
        exit_code: i32,
        /// The version it ran on: read the same before and after it, else
        /// none.
        fingerprint: Option<String>,
        /// The two readings differed: the result belongs to no version.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        changed: bool,
        task_id: String,
    },
    Picked {
        spec: Option<ReviewerSpec>,
        resets_at_ms: Option<u64>,
    },
    Merged {
        files: Vec<String>,
    },
    Conflict {
        files: Vec<String>,
    },
    /// A message found its task between two attempts: it was not taken, and
    /// goes with the next attempt.
    BetweenAttempts {},
    /// The run's Lead works on another computer: no agent on this one may
    /// take its work over (until worktrees exist there).
    Elsewhere {},
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SendMode {
    Steer,
    Queue,
    Turn,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Action {
    PickCandidate {
        task_id: String,
        tier: Tier,
        exclude: Vec<String>,
    },
    StartAttempt {
        task_id: String,
        spec: ReviewerSpec,
        takeover: bool,
        #[serde(default)]
        explicit: bool,
        note: Option<String>,
        /// The Bot results `note` lists: told once it is delivered.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        told: Vec<Told>,
    },
    /// `end: None` = freeze: the attempt stays live.
    Interrupt {
        task_id: String,
        end: Option<AttemptEnd>,
    },
    Send {
        task_id: String,
        text: String,
        mode: SendMode,
        /// The Bot results `text` lists: told once it is delivered.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        told: Vec<Told>,
    },
    RunVerify {
        item: Option<String>,
        command: String,
    },
    StartReview {
        reviewer: ReviewerSpec,
    },
    CancelTasks {
        task_ids: Vec<String>,
    },
    /// A finished, approved or failed run is closed: its Bots, review and
    /// checks are stopped, its attempts ended, its credentials revoked; the
    /// Lead's own named commands are left running, and a Lead turn begun by
    /// `ended_ms` (when the run ended) is interrupted. Planned before that
    /// was kept: none, and no Lead turn is stopped.
    CloseRun {
        #[serde(default)]
        ended_ms: Option<u64>,
    },
    StartHeld {
        task_id: String,
    },
    PrepareWorktree {
        task_id: String,
    },
    Merge {
        task_id: String,
    },
    RemoveWorktree {
        task_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Planned {
    /// The action's name within its run, unique there and stable across
    /// tries: the executor's row is keyed by it, everything the effect
    /// creates carries it (`store::effect_ref`), and its answer is matched
    /// to its plan by it.
    pub key: String,
    pub action: Action,
    pub not_before_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Decision {
    pub state: super::super::RunState,
    pub actions: Vec<Planned>,
    pub cause: &'static str,
    pub refused: Option<&'static str>,
}

/// The next agent for a piece of work (`handoff::next_candidate`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Choice {
    Next(ReviewerSpec),
    Escalate(ReviewerSpec),
    WaitQuota { resets_at_ms: Option<u64> },
    NeedsPerson,
}

/// The reviewer for a run (`quality::pick_reviewer`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReviewerPick {
    Independent(ReviewerSpec),
    NotIndependent,
}
