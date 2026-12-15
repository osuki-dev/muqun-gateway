//! Early handoff on quota: decide from one quota reading and the current time,
//! without I/O, whether an agent's work moves to another model before its
//! quota runs out, and which models may take it over.
#![allow(dead_code)]

use super::{
    EarlyCall, LeftModel, QuotaReading, EARLY_HANDOFF_BELOW_PCT, EARLY_LEAVE_COOLDOWN_MS,
    QUOTA_READING_MAX_AGE_MS, QUOTA_READING_MAX_FUTURE_MS, QUOTA_RESET_MAX_AHEAD_MS,
    SUCCESSOR_MIN_PCT,
};
use crate::agents::domain::account_limits::AccountLimits;
use crate::orchestration::{
    account_limits_min_remaining_pct, antigravity_bucket_group, antigravity_model_group,
};

/// Builds a reading from the provider's account limits. The share is the floored
/// minimum remaining percentage; the reset belongs to the window or individual limit
/// holding that minimum; the time is the provider's observation, never a clock read.
pub(crate) fn reading_from_limits(
    limits: &AccountLimits,
    agent: &str,
    model: Option<&str>,
    n: u32,
) -> QuotaReading {
    let min = account_limits_min_remaining_pct(limits, model).filter(|p| p.is_finite());
    QuotaReading {
        agent: agent.to_owned(),
        model: model.map(str::to_owned),
        n,
        // `as` saturates, and the value is already clamped to 0..=100.
        remaining_pct: min.map(|p| p.clamp(0.0, 100.0).floor() as u8),
        observed_at_ms: limits.observed_at_ms,
        resets_at_ms: min.and_then(|p| reset_of_minimum(limits, model, p)),
    }
}

/// Reset of the entries whose share equals `min`, computed exactly as
/// `account_limits_min_remaining_pct` computes it. On a tie the earliest reset after
/// the observation wins; when no tied reset lies after it, the earliest reported one
/// is kept so that `early_call` treats the reading as already refilled.
fn reset_of_minimum(limits: &AccountLimits, model: Option<&str>, min: f64) -> Option<u64> {
    let mut tied: Vec<u64> = Vec::new();
    let mut consider = |pct: f64, reset: Option<u64>| {
        if pct.clamp(0.0, 100.0) == min {
            tied.extend(reset);
        }
    };
    for limit in &limits.limits {
        if let (Some(group), Some(bucket)) = (
            model.and_then(antigravity_model_group),
            antigravity_bucket_group(&limit.id),
        ) {
            if bucket != group {
                continue;
            }
        }
        if let Some(il) = &limit.individual_limit {
            if let Some(pct) = il.remaining_percent {
                consider(pct, il.resets_at_ms);
            }
        }
        let is_grok_bucket = crate::orchestration::is_grok_limit_bucket(&limit.id);
        for w in &limit.windows {
            if is_grok_bucket && !crate::orchestration::grok_window_applies(&w.id, model) {
                continue;
            }
            let pct = if w.unit.eq_ignore_ascii_case("percent") {
                w.remaining.or(w.used.map(|used| 100.0 - used))
            } else {
                match (w.remaining, w.used, w.limit) {
                    (Some(rem), _, Some(cap)) if cap > 0.0 => Some((rem / cap) * 100.0),
                    (None, Some(used), Some(cap)) if cap > 0.0 => {
                        Some(((cap - used) / cap) * 100.0)
                    }
                    _ => None,
                }
            };
            if let Some(pct) = pct {
                consider(pct, w.resets_at_ms);
            }
        }
    }
    let after_observation = tied
        .iter()
        .copied()
        .filter(|&r| r > limits.observed_at_ms)
        .min();
    after_observation.or_else(|| tied.into_iter().min())
}

/// The reset time only when it lies strictly ahead of `now_ms` and at most
/// `QUOTA_RESET_MAX_AHEAD_MS` ahead; otherwise it is unknown.
pub(crate) fn valid_reset(resets_at_ms: Option<u64>, now_ms: u64) -> Option<u64> {
    resets_at_ms.filter(|&r| now_ms < r && r <= now_ms.saturating_add(QUOTA_RESET_MAX_AHEAD_MS))
}

/// A reading is fresh when it was observed at most `QUOTA_READING_MAX_AGE_MS` before
/// `now_ms` and at most `QUOTA_READING_MAX_FUTURE_MS` after it (clock skew).
fn fresh(reading: &QuotaReading, now_ms: u64) -> bool {
    now_ms.saturating_sub(reading.observed_at_ms) <= QUOTA_READING_MAX_AGE_MS
        && reading.observed_at_ms <= now_ms.saturating_add(QUOTA_READING_MAX_FUTURE_MS)
}

/// Hands over only on a fresh reading below `EARLY_HANDOFF_BELOW_PCT` whose window has
/// not refilled yet (a reset at or before `now_ms` means it has). Anything unknown or
/// stale keeps the agent working.
pub(crate) fn early_call(reading: Option<&QuotaReading>, now_ms: u64) -> EarlyCall {
    let Some(reading) = reading else {
        return EarlyCall::Stay;
    };
    match reading.remaining_pct {
        Some(p)
            if p < EARLY_HANDOFF_BELOW_PCT
                && fresh(reading, now_ms)
                && !reading.resets_at_ms.is_some_and(|r| r <= now_ms) =>
        {
            EarlyCall::HandOver {
                remaining_pct: p,
                // A reset absurdly far ahead is reported as unknown.
                resets_at_ms: valid_reset(reading.resets_at_ms, now_ms),
            }
        }
        _ => EarlyCall::Stay,
    }
}

/// A successor needs a fresh reading with at least `SUCCESSOR_MIN_PCT` left; an
/// unknown share never qualifies.
pub(crate) fn may_succeed(reading: Option<&QuotaReading>, now_ms: u64) -> bool {
    reading.is_some_and(|r| {
        fresh(r, now_ms) && r.remaining_pct.is_some_and(|p| p >= SUCCESSOR_MIN_PCT)
    })
}

/// Until when the model just left stays excluded: its valid reset, else a cooldown.
pub(crate) fn leave_until(reading: &QuotaReading, now_ms: u64) -> u64 {
    valid_reset(reading.resets_at_ms, now_ms)
        .unwrap_or_else(|| now_ms.saturating_add(EARLY_LEAVE_COOLDOWN_MS))
}

/// Candidate keys still excluded at `now_ms`.
pub(crate) fn excluded(left: &[LeftModel], now_ms: u64) -> Vec<String> {
    left.iter()
        .filter(|l| l.until_ms > now_ms)
        .map(|l| l.key.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::account_limits::{
        AccountLimit, AccountLimitWindow, IndividualLimit,
    };

    const NOW: u64 = 10_000_000;

    fn r(p: u8) -> QuotaReading {
        QuotaReading {
            agent: "a".into(),
            model: None,
            n: 1,
            remaining_pct: Some(p),
            observed_at_ms: NOW - 1_000,
            resets_at_ms: Some(NOW + 3_600_000),
        }
    }

    fn limits(status: &'static str, observed_at_ms: u64, windows: &[(f64, u64)]) -> AccountLimits {
        AccountLimits {
            status,
            reason: None,
            observed_at_ms,
            ordinary_usage_allowed: None,
            reset_credits: None,
            limits: vec![AccountLimit {
                id: "main".into(),
                name: None,
                plan_type: None,
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: None,
                windows: windows
                    .iter()
                    .enumerate()
                    .map(|(i, &(remaining, resets_at_ms))| AccountLimitWindow {
                        id: format!("w{i}"),
                        label: None,
                        unit: "percent".into(),
                        used: None,
                        limit: None,
                        remaining: Some(remaining),
                        window_duration_minutes: None,
                        resets_at_ms: Some(resets_at_ms),
                    })
                    .collect(),
            }],
        }
    }

    #[test]
    fn hands_over_below_the_threshold_and_stays_at_it() {
        let now = NOW;
        assert_eq!(
            early_call(Some(&r(9)), now),
            EarlyCall::HandOver {
                remaining_pct: 9,
                resets_at_ms: Some(now + 3_600_000)
            }
        );
        assert_eq!(early_call(Some(&r(10)), now), EarlyCall::Stay);
        assert_eq!(early_call(None, now), EarlyCall::Stay);
        assert_eq!(
            early_call(
                Some(&QuotaReading {
                    remaining_pct: None,
                    ..r(0)
                }),
                now
            ),
            EarlyCall::Stay
        );
    }

    #[test]
    fn a_successor_must_be_well_above_the_threshold_and_never_the_model_just_left() {
        let now = NOW;
        assert!(!may_succeed(Some(&r(24)), now));
        assert!(may_succeed(Some(&r(25)), now));
        assert!(!may_succeed(None, now));
        let left = [LeftModel {
            key: "a|m1||".into(),
            until_ms: now + 10,
        }];
        assert_eq!(excluded(&left, now), vec!["a|m1||".to_string()]);
        assert!(excluded(&left, now + 10).is_empty());
    }

    #[test]
    fn a_stale_or_future_reading_never_triggers_an_early_handoff() {
        let now = NOW;
        assert_eq!(
            early_call(
                Some(&QuotaReading {
                    observed_at_ms: now - 120_001,
                    ..r(3)
                }),
                now
            ),
            EarlyCall::Stay
        );
        assert!(matches!(
            early_call(
                Some(&QuotaReading {
                    observed_at_ms: now - 120_000,
                    ..r(3)
                }),
                now
            ),
            EarlyCall::HandOver { .. }
        ));
        assert_eq!(
            early_call(
                Some(&QuotaReading {
                    observed_at_ms: now + 60_001,
                    ..r(3)
                }),
                now
            ),
            EarlyCall::Stay
        );
        // The window already refilled.
        assert_eq!(
            early_call(
                Some(&QuotaReading {
                    resets_at_ms: Some(now),
                    ..r(3)
                }),
                now
            ),
            EarlyCall::Stay
        );
    }

    #[test]
    fn a_reset_time_in_the_past_or_absurdly_far_is_unknown() {
        let now = NOW;
        assert_eq!(valid_reset(Some(now - 1), now), None);
        assert_eq!(valid_reset(Some(now + 31 * 24 * 3_600_000 + 1), now), None);
        assert_eq!(
            valid_reset(Some(now + 3_600_000), now),
            Some(now + 3_600_000)
        );
        assert_eq!(
            leave_until(
                &QuotaReading {
                    resets_at_ms: Some(now - 5),
                    ..r(3)
                },
                now
            ),
            now + 1_800_000
        );
        // A handoff still happens, but carries the absurd reset as unknown.
        assert_eq!(
            early_call(
                Some(&QuotaReading {
                    resets_at_ms: Some(now + 32 * 24 * 3_600_000),
                    ..r(3)
                }),
                now
            ),
            EarlyCall::HandOver {
                remaining_pct: 3,
                resets_at_ms: None
            }
        );
    }

    #[test]
    fn the_reading_keeps_the_time_it_was_observed() {
        let now = NOW;
        let got = reading_from_limits(
            &limits(
                "available",
                42,
                &[(40.0, now + 7_200_000), (9.99, now + 600_000)],
            ),
            "a",
            None,
            1,
        );
        assert_eq!(
            (got.remaining_pct, got.resets_at_ms, got.observed_at_ms),
            (Some(9), Some(now + 600_000), 42)
        );
        assert_eq!(
            reading_from_limits(&limits("unavailable", 42, &[]), "a", None, 1).remaining_pct,
            None
        );
    }

    #[test]
    fn a_tied_minimum_takes_the_earliest_reset_after_the_observation() {
        let now = NOW;
        let observed = now - 1_000;
        // Windows at 5% (reset before the observation) and 30% (earliest reset of all).
        let mut l = limits(
            "available",
            observed,
            &[(5.0, observed), (30.0, now + 60_000)],
        );
        l.limits[0].individual_limit = Some(IndividualLimit {
            used: None,
            limit: None,
            remaining_percent: Some(5.0),
            resets_at_ms: Some(now + 900_000),
        });
        let got = reading_from_limits(&l, "a", None, 1);
        assert_eq!(
            (got.remaining_pct, got.resets_at_ms),
            (Some(5), Some(now + 900_000))
        );
    }

    #[test]
    fn clock_extremes_neither_panic_nor_wrap() {
        // The clock behind the observation: a reading from the near future is fresh.
        let ahead = QuotaReading {
            observed_at_ms: 1_000,
            resets_at_ms: None,
            ..r(3)
        };
        assert!(matches!(
            early_call(Some(&ahead), 0),
            EarlyCall::HandOver { .. }
        ));
        // Near the top of the range nothing wraps into the past.
        let top = QuotaReading {
            observed_at_ms: u64::MAX,
            resets_at_ms: Some(u64::MAX),
            ..r(3)
        };
        assert!(matches!(
            early_call(Some(&top), u64::MAX - 1),
            EarlyCall::HandOver { .. }
        ));
        assert_eq!(valid_reset(Some(u64::MAX), u64::MAX - 1), Some(u64::MAX));
        assert_eq!(leave_until(&r(3), u64::MAX), u64::MAX);
    }
}
