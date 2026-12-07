//! Early handoff on quota (stub; the `foresight` track fills it in).
#![allow(dead_code)]

use super::{EarlyCall, LeftModel, QuotaReading};
use crate::agents::domain::account_limits::AccountLimits;

pub(crate) fn reading_from_limits(
    limits: &AccountLimits,
    agent: &str,
    model: Option<&str>,
    n: u32,
) -> QuotaReading {
    QuotaReading {
        agent: agent.to_owned(),
        model: model.map(str::to_owned),
        n,
        remaining_pct: None,
        observed_at_ms: limits.observed_at_ms,
        resets_at_ms: None,
    }
}

pub(crate) fn valid_reset(_resets_at_ms: Option<u64>, _now_ms: u64) -> Option<u64> {
    None
}

pub(crate) fn early_call(_reading: Option<&QuotaReading>, _now_ms: u64) -> EarlyCall {
    EarlyCall::Stay
}

pub(crate) fn may_succeed(_reading: Option<&QuotaReading>, _now_ms: u64) -> bool {
    false
}

pub(crate) fn leave_until(_reading: &QuotaReading, now_ms: u64) -> u64 {
    now_ms
}

pub(crate) fn excluded(_left: &[LeftModel], _now_ms: u64) -> Vec<String> {
    Vec::new()
}
