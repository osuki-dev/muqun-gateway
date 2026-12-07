//! Candidate order from the track record (stub; the `record` track fills it in).
#![allow(dead_code)]

use super::TrackRow;
use crate::orchestration::ReviewerSpec;

pub(crate) fn wilson_lower(_first_pass: u32, _samples: u32) -> f64 {
    0.0
}

pub(crate) fn order(pool: &[ReviewerSpec], _rows: &[TrackRow]) -> Vec<ReviewerSpec> {
    pool.to_vec()
}

/// `"<machine or self>:<root>"`.
pub(crate) fn project_key(_machine: Option<&str>, _repo_root: &str) -> String {
    String::new()
}
