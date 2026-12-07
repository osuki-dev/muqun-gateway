//! The track record per project and model (stub; the `d-schedule` track fills it in).
#![allow(dead_code)]

use super::*;

/// Mirrors the `GET /api/orchestrations/track-record` answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaoTrackRecord {
    pub min_samples: u32,
    pub projects: Vec<MaoProjectRecord>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaoProjectRecord {}

pub fn parse_track_record(_body: &serde_json::Value) -> MaoTrackRecord {
    MaoTrackRecord::default()
}

/// The project whose path prefixes `current_cwd` is drawn first; display order only.
pub(super) fn panel(
    _s: &UiState,
    _k: &Kit,
    _record: &MaoTrackRecord,
    _current_cwd: Option<&str>,
) -> El {
    el()
}
