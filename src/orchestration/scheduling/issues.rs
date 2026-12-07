//! Issues that survive review rounds (stub; the `strength` track fills it in).
#![allow(dead_code)]

use super::{IssueRef, ModelChange, ReviewRound};

pub(crate) fn same_issue(_a: &IssueRef, _b: &IssueRef) -> bool {
    false
}

pub(crate) fn surviving(_prev: &[IssueRef], _now: &[IssueRef]) -> u8 {
    0
}

pub(crate) fn should_change_model(_rounds: &[ReviewRound]) -> Option<ModelChange> {
    None
}
