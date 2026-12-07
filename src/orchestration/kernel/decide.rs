//! The kernel's pure step: a run's state and one input in, the next state and
//! the actions to run out. Stub until the `decide` track: nothing changes.
#![allow(dead_code)]

use super::super::RunState;
use super::types::{Decision, Input};

pub(crate) fn decide(state: &RunState, _input: &Input, _now_ms: u64) -> Decision {
    Decision {
        state: state.clone(),
        actions: Vec::new(),
        cause: "noop",
        refused: None,
    }
}
