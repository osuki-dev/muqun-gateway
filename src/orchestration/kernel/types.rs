//! The run kernel's shared types: what a run holds beyond step 1, what goes
//! into `decide`, and what comes out of it.
#![allow(dead_code)]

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
    pub depends_on: Vec<String>,
    pub scope: Option<Vec<String>>,
    pub verify: Vec<String>,
    pub tier: Option<Tier>,
    pub acceptance: Option<String>,
    pub isolation: Isolation,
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
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Gates {
    pub verification: GateStatus,
    pub runs: Vec<VerifyRun>,
    pub review: GateStatus,
    pub reviewer: Option<ReviewerSpec>,
    pub review_task_id: Option<String>,
    pub verdict: Option<ReviewVerdict>,
    pub review_rounds: u8,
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
    pub delivered: bool,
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
    Approve,
    Rework {
        feedback: Option<String>,
    },
    Cancel,
    RetryItem {
        task_id: String,
        agent: Option<ReviewerSpec>,
    },
    SkipItem {
        task_id: String,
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
    Verified {
        exit_code: i32,
        fingerprint: Option<String>,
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
        note: Option<String>,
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
