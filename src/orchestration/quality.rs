//! The quality gates: who reviews, how a review reads, and whether the
//! verification commands passed on the current tree. Stubs until the
//! `quality` track; they never let a gate pass.
#![allow(dead_code)]

use super::candidates::CandidateStatus;
use super::kernel::types::{
    GateStatus, Item, Requirement, ReviewOutcome, ReviewVerdict, ReviewerPick, VerifyRun,
    WorkResult,
};
use super::ReviewerSpec;

pub(crate) fn pick_reviewer(
    _pool: &[ReviewerSpec],
    _authors: &[ReviewerSpec],
    _health: &[CandidateStatus],
) -> ReviewerPick {
    ReviewerPick::NotIndependent
}

pub(crate) fn parse_review(_result: Option<&WorkResult>, _reply: &str) -> ReviewVerdict {
    ReviewVerdict {
        outcome: ReviewOutcome::ChangesRequested,
        summary: String::new(),
        issues: Vec::new(),
    }
}

pub(crate) fn review_prompt(_goal: &str, _requirements: &[Requirement], _evidence: &str) -> String {
    String::new()
}

pub(crate) fn verification_gate(
    _runs: &[VerifyRun],
    _current_fingerprint: Option<&str>,
    _commands: &[String],
) -> GateStatus {
    GateStatus::Unverified
}

pub(crate) fn final_commands(_items: &[Item], _results: &[WorkResult]) -> Vec<String> {
    Vec::new()
}
