//! Step-4 scheduling rules: early handoff on quota, review strength, surviving
//! issues and the per-project track record. Pure types and named constants here;
//! each rule is a pure function in a submodule.
#![allow(dead_code)]

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::ReviewerSpec;

pub(crate) mod issues;
pub(crate) mod quota;
pub(crate) mod record;
pub(crate) mod record_store;
pub(crate) mod remote_git;
pub(crate) mod strength;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Scheduling {
    pub quota: BTreeMap<String /*task_id*/, QuotaReading>,
    pub handoffs: Vec<EarlyHandoff>,
    pub left: Vec<LeftModel>,
    pub strength: Option<ReviewStrength>,
    pub rounds: Vec<ReviewRound>,
    pub recorded: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QuotaReading {
    pub agent: String,
    pub model: Option<String>,
    pub n: u32, /*attempt*/
    pub remaining_pct: Option<u8>,
    pub observed_at_ms: u64,
    pub resets_at_ms: Option<u64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EarlyHandoff {
    pub task_id: String,
    pub at_ms: u64,
    pub from: ReviewerSpec,
    pub to: Option<ReviewerSpec>,
    pub reason: HandoffReason,
    pub remaining_pct: Option<u8>,
    pub resets_at_ms: Option<u64>,
    pub state: HandoffState,
    #[serde(default)]
    pub pending_text: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HandoffReason {
    EarlyQuota,
    SameIssue,
    NoNewChanges,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum HandoffState {
    Planned,
    Done,
    Dropped { why: String },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LeftModel {
    pub key: String, /*candidate_key*/
    pub until_ms: u64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReviewLevel {
    Skip,
    #[default]
    Standard,
    Strict,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StrictReason {
    Permissions,
    Migrations,
    Money,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ReviewStrength {
    pub level: ReviewLevel,
    pub reasons: Vec<StrictReason>,
    pub paths: Vec<String>, /*<= 5*/
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChangedPath {
    pub path: String,
    pub old_path: Option<String>,
    pub additions: Option<u32>, /*None: binary*/
    pub deletions: Option<u32>,
    pub schema_sql: bool,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IssueRef {
    pub file: Option<String>,
    pub note: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewRound {
    pub n: u8,
    pub changes_requested: bool,
    pub issues: Vec<IssueRef>,
    pub fingerprint: Option<String>,
    pub surviving: u8,
    pub model_changed: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelChange {
    SameIssue,
    NoNewChanges,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EarlyCall {
    Stay,
    HandOver {
        remaining_pct: u8,
        resets_at_ms: Option<u64>,
    },
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Outcome {
    pub project: String,
    pub agent: String,
    pub model: Option<String>,
    pub run_id: String,
    pub task_id: String,
    pub role: String, /*lead|bot*/
    pub first_pass: bool,
    pub rework_rounds: u8,
    pub handed_over: bool,
    pub at_ms: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct TrackRow {
    pub agent: String,
    pub model: Option<String>,
    pub samples: u32,
    pub first_pass: u32,
    pub rework_rounds: u32, /*sum*/
    pub last_ms: u64,
}

/// Hand over when the floored remaining share is below this.
pub(crate) const EARLY_HANDOFF_BELOW_PCT: u8 = 10;
/// A successor needs at least this; an unknown share does not qualify.
pub(crate) const SUCCESSOR_MIN_PCT: u8 = 25;
/// An older reading is stale; the executor forces a refresh past it.
pub(crate) const QUOTA_READING_MAX_AGE_MS: u64 = 120_000;
/// A reading further in the future than this is stale (clock skew).
pub(crate) const QUOTA_READING_MAX_FUTURE_MS: u64 = 60_000;
/// A reset further ahead than this is unknown.
pub(crate) const QUOTA_RESET_MAX_AHEAD_MS: u64 = 31 * 24 * 3_600_000;
/// How long a left model is excluded when its reset is unknown.
pub(crate) const EARLY_LEAVE_COOLDOWN_MS: u64 = 1_800_000;
/// Early handoffs per item. Each also counts toward the step-2 takeover cap of 3.
pub(crate) const MAX_EARLY_HANDOFFS_PER_ITEM: u8 = 2;
/// Changes of model for a surviving issue; after that, the person decides.
pub(crate) const MODEL_CHANGES_PER_RUN: u8 = 1;
/// Review rounds added to the step-2 cap of 2 when the model changes.
pub(crate) const EXTRA_REVIEW_ROUNDS_AFTER_CHANGE: u8 = 1;
/// Two issue notes are the same issue at or above this word-set similarity.
pub(crate) const ISSUE_SAME_JACCARD: f64 = 0.6;
/// Removed before comparing. Words shorter than 3 characters are also dropped.
pub(crate) const ISSUE_STOPWORDS: &[&str] = &[
    "the", "a", "an", "is", "are", "on", "in", "of", "to", "and", "or", "for", "with", "this",
    "that", "be", "it", "as", "at", "by", "not", "no",
];
/// Below this, a model is not scored.
pub(crate) const TRACK_RECORD_MIN_SAMPLES: u32 = 5;
/// The most recent outcomes per (project, agent, model).
pub(crate) const TRACK_RECORD_WINDOW: u32 = 30;
/// Older outcomes are ignored.
pub(crate) const TRACK_RECORD_MAX_AGE_MS: u64 = 60 * 86_400_000;
/// Lower bound of the first-pass rate; clamped to `0.0..=1.0`, bucketed by `floor(x * 10)`.
pub(crate) const WILSON_Z: f64 = 1.96;
/// Paths kept in `ReviewStrength.paths`.
pub(crate) const REVIEW_STRENGTH_PATHS: usize = 5;
/// Diff text scanned for schema statements; past it, `schema_sql = true` for the
/// unscanned files (fail closed).
pub(crate) const CHANGE_SCAN_MAX_BYTES: usize = 2 * 1024 * 1024;
