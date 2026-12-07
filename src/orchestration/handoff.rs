//! What one agent hands the next: the facts of a run as text, and the next
//! candidate from the run's pools. Stubs until the `handoff` track.
#![allow(dead_code)]

use super::candidates::CandidateStatus;
use super::kernel::types::{Choice, Item, Requirement, Tier, VerifyRun};
use super::{ReviewerSpec, Run};
use crate::AppState;

/// What a successor needs to know about a run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    pub goal: String,
    pub requirements: Vec<Requirement>,
    pub items: Vec<Item>,
    pub status: String,
    pub diff_stat: String,
    pub verify: Vec<VerifyRun>,
    pub last_text: Option<String>,
}

/// A run's two pools.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pools {
    /// `shepherd_pool`
    pub strong: Vec<ReviewerSpec>,
    /// `agent_pool`
    pub fast: Vec<ReviewerSpec>,
}

pub(crate) async fn gather(_state: &AppState, _run: &Run, _task_id: &str) -> Facts {
    Facts::default()
}

pub(crate) fn render(_facts: &Facts, _budget_chars: usize) -> String {
    String::new()
}

pub(crate) async fn run_summary(_state: &AppState, _run_id: &str) -> anyhow::Result<String> {
    Ok(String::new())
}

pub(crate) fn next_candidate(
    _pools: &Pools,
    _health: &[CandidateStatus],
    _tier: Tier,
    _exclude: &[String],
) -> Choice {
    Choice::NeedsPerson
}

/// How many characters of handoff text fit an agent's context.
pub(crate) fn budget_for(_context_tokens: Option<u64>) -> usize {
    0
}
