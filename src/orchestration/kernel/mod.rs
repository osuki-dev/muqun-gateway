//! The run kernel: every change to a run goes in as an `Input`, `decide`
//! turns it into the next state and planned actions, and the executor runs
//! them. Inert stubs until the `kernel` track.
#![allow(dead_code)]

pub(crate) mod decide;

mod executor;
mod run_loop;
pub(crate) mod store;
pub(crate) mod types;

use futures::future::BoxFuture;

/// `kernel::decide(state, input, now_ms)`, as the contract names it.
#[allow(unused_imports)]
pub(crate) use decide::decide;

use types::{Action, ActionOutcome, Input};

use super::Run;
use crate::AppState;

/// The kernel's live part: per-run input senders and the executor wake-up.
/// Empty until the `kernel` track.
#[derive(Clone, Debug, Default)]
pub(crate) struct Handle {}

#[derive(Debug)]
pub(crate) enum KernelError {
    NotFound,
    Refused(&'static str),
    Unavailable,
    Store(anyhow::Error),
}

/// A committed input: the run as committed, and whether `client_ref` had
/// been taken before (the earlier answer is repeated).
pub(crate) struct Submitted {
    pub run: Run,
    pub repeated: bool,
}

/// Submit `input` to run `run_id` and wait (at most 10 s) for its commit.
pub(crate) async fn submit(
    _state: &AppState,
    _run_id: &str,
    _input: Input,
    _client_ref: Option<String>,
) -> Result<Submitted, KernelError> {
    Err(KernelError::Unavailable)
}

/// Submit `input` from the task layer without waiting. Never blocks.
pub(crate) fn submit_later(_state: &AppState, _run_id: &str, _input: Input) {}

/// Whether `lead_asid` is the Lead session of a paused or frozen run, whose
/// wake-ups are held.
pub(crate) async fn holds_wakes(_state: &AppState, _lead_asid: &str) -> bool {
    false
}

/// Start the run loops and the executor.
pub(crate) fn spawn(_state: AppState) {}

/// What running an action does to the world.
pub(crate) trait Effects: Send + Sync {
    fn run<'a>(
        &'a self,
        state: &'a AppState,
        run: &'a Run,
        action: &'a Action,
    ) -> BoxFuture<'a, ActionOutcome>;
}
