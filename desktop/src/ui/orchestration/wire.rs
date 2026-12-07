//! The gateway's run view (contract C5) as the Desktop reads it.
//!
//! Every type tolerates missing and unknown keys. Kinds, states and statuses
//! stay strings, so a value this Desktop does not know never fails a parse.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};

/// Why a run is held: `kind` is `none`, `paused` or `waiting_quota`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoHold {
    pub kind: String,
    /// `after_turn` or `freeze` (`paused`).
    pub mode: Option<String>,
    pub at_ms: Option<u64>,
    pub settled: bool,
    /// `waiting_quota`; `None` when the reset time is unknown.
    pub until_ms: Option<u64>,
}

/// An agent choice, as the gateway's reviewer spec.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoAgentSpec {
    pub agent: String,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub machine: Option<String>,
}

/// Where an item stands: `kind` is `held`, `running`, `between`, `settled`,
/// `failed` or `skipped`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoItemStatus {
    pub kind: String,
    /// The task's end state (`settled`).
    pub state: Option<String>,
    /// `failed`.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoWorkSpec {
    pub depends_on: Vec<String>,
    pub scope: Option<Vec<String>>,
    pub verify: Vec<String>,
    /// `fast` or `strong`.
    pub tier: Option<String>,
    pub acceptance: Option<String>,
    /// `auto`, `shared` or `worktree`.
    pub isolation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoVerifyClaim {
    pub command: String,
    pub passed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoWorkResult {
    pub files: Vec<String>,
    pub verification: Vec<MaoVerifyClaim>,
    pub open_issues: Vec<String>,
    pub review: Option<MaoVerdict>,
    pub question: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoReviewIssue {
    pub severity: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub note: String,
}

/// A review's verdict: `outcome` is `pass` or `changes_requested`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoVerdict {
    pub outcome: String,
    pub summary: String,
    pub issues: Vec<MaoReviewIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoWorktree {
    pub dir: String,
    pub branch: String,
    pub base: String,
}

/// A worktree's merge: `kind` is `pending`, `merged`, `conflict` or `kept`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoMerge {
    pub kind: String,
    /// The conflicting files (`conflict`).
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoChanges {
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoAttempt {
    pub n: u32,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub end_reason: Option<String>,
}

/// One unit of work in a run: `role` is `lead`, `bot`, `review` or `verify`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoItem {
    pub task_id: String,
    pub role: String,
    pub title: String,
    /// The task's state.
    pub state: String,
    pub status: MaoItemStatus,
    pub agent: Option<MaoAgentSpec>,
    pub attempt: u32,
    pub attempts: Vec<MaoAttempt>,
    pub spec: MaoWorkSpec,
    pub result: Option<MaoWorkResult>,
    pub worktree: Option<MaoWorktree>,
    pub merge: Option<MaoMerge>,
    pub changes: Option<MaoChanges>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoVerifyRun {
    pub command: String,
    pub task_id: Option<String>,
    pub exit_code: Option<i32>,
    pub fingerprint: Option<String>,
    pub at_ms: u64,
    /// `None`: the final gate.
    pub item: Option<String>,
}

/// The run's quality gates. `verification` is `pending`, `running`,
/// `passed`, `failed` or `unverified`; `review` is `pending`, `running`,
/// `passed`, `changes_requested` or `not_independent`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoGates {
    pub verification: String,
    pub runs: Vec<MaoVerifyRun>,
    pub review: String,
    pub reviewer: Option<MaoAgentSpec>,
    pub verdict: Option<MaoVerdict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoRequirement {
    pub text: String,
    pub at_ms: u64,
    pub delivered: bool,
}

/// What a run's view adds over the step-1 fields.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoV2 {
    pub hold: MaoHold,
    pub items: Vec<MaoItem>,
    pub gates: MaoGates,
    pub requirements: Vec<MaoRequirement>,
}

/// Reads the step-2 parts of a run view.
pub fn parse_v2(_view: &serde_json::Value) -> MaoV2 {
    MaoV2::default()
}
