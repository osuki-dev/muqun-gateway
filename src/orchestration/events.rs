//! What a run tells listeners after every change it commits.

use serde::Serialize;

/// The broadcast channel's capacity; a listener that falls further behind is
/// told to read the runs again.
pub(crate) const CAPACITY: usize = 64;

/// What the orchestration subscription carries.
#[derive(Clone, Debug)]
pub(crate) enum OrchestrationEvent {
    /// A run committed a revision.
    Updated(OrchestrationUpdated),
    /// The settings were stored as a new revision.
    Settings(super::settings::Settings),
    /// A Bot was created, changed or deleted.
    Bots(super::bots::BotsChange),
    /// A session's orchestration switch was set to a new value.
    SessionSwitch { asid: String, enabled: bool },
}

/// A run committed revision `rev`. `view` is the run as
/// `GET /api/orchestrations/{id}` shows it at that revision.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct OrchestrationUpdated {
    pub run_id: String,
    pub rev: u64,
    pub view: serde_json::Value,
}
