//! The run's scheduling part: early handoffs, review strength and review rounds
//! (stub; the `d-schedule` track fills it in).
#![allow(dead_code)]

use super::*;

/// Mirrors the run view's `scheduling` key.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaoScheduling {
    pub handoffs: Vec<MaoHandoff>,
    pub review_strength: Option<MaoReviewStrength>,
    pub review_rounds: Vec<MaoReviewRound>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaoHandoff {}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaoReviewStrength {}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaoReviewRound {}

pub fn parse_scheduling(_view: &serde_json::Value) -> MaoScheduling {
    MaoScheduling::default()
}

pub(super) fn handoff_rows(
    _s: &UiState,
    _k: &Kit,
    _sch: &MaoScheduling,
    _task_id: &str,
) -> Vec<El> {
    Vec::new()
}

pub(super) fn strength_chip(_s: &UiState, _k: &Kit, _sch: &MaoScheduling) -> Option<El> {
    None
}
