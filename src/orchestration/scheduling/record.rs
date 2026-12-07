//! Candidate order from the track record: a model that clearly passes review
//! first time more often than another moves ahead of it in the pool, but only
//! once it has enough samples for the difference to mean something.
#![allow(dead_code)]

use super::{TrackRow, TRACK_RECORD_MIN_SAMPLES, WILSON_Z};
use crate::orchestration::ReviewerSpec;

/// Wilson score lower bound of the first-pass rate, in `0.0..=1.0`. Never
/// `NaN`: no samples is `0.0`, and a corrupt `first_pass > samples` counts as
/// every sample passing.
pub(crate) fn wilson_lower(first_pass: u32, samples: u32) -> f64 {
    if samples == 0 || first_pass == 0 {
        return 0.0;
    }
    let n = f64::from(samples);
    let p = f64::from(first_pass.min(samples)) / n;
    let z2 = WILSON_Z * WILSON_Z;
    // n >= 1 and p in 0..=1, so the radicand is non-negative and every term finite.
    let spread = WILSON_Z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    ((p + z2 / (2.0 * n) - spread) / (1.0 + z2 / n)).clamp(0.0, 1.0)
}

/// The first row of `rows` for this entry: agent case-insensitive, model exact
/// (`None` matches only `None`).
fn row_for<'a>(spec: &ReviewerSpec, rows: &'a [TrackRow]) -> Option<&'a TrackRow> {
    rows.iter()
        .find(|r| r.agent.eq_ignore_ascii_case(&spec.agent) && r.model == spec.model)
}

/// Reorder `pool` by track record. An entry is scored when its row has at
/// least `TRACK_RECORD_MIN_SAMPLES` samples; unscored entries keep their slots,
/// and the slots of scored entries are refilled by them, sorted by
/// `floor(wilson * 10)` descending, then configured index.
pub(crate) fn order(pool: &[ReviewerSpec], rows: &[TrackRow]) -> Vec<ReviewerSpec> {
    let mut scored: Vec<(u8, usize)> = pool
        .iter()
        .enumerate()
        .filter_map(|(i, spec)| {
            let row = row_for(spec, rows).filter(|r| r.samples >= TRACK_RECORD_MIN_SAMPLES)?;
            // In 0..=10: wilson_lower is clamped and never NaN.
            let bucket = (wilson_lower(row.first_pass, row.samples) * 10.0).floor() as u8;
            Some((bucket, i))
        })
        .collect();
    let slots: Vec<usize> = scored.iter().map(|&(_, i)| i).collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut out = pool.to_vec();
    for (slot, (_, from)) in slots.into_iter().zip(scored) {
        out[slot] = pool[from].clone();
    }
    out
}

/// `"<machine or self>:<root>"`. A missing or empty machine is `self`. Trailing
/// slashes of the root are dropped so one repository is one project (`/` stays
/// `/`); nothing else is normalized, and an empty root stays empty.
pub(crate) fn project_key(machine: Option<&str>, repo_root: &str) -> String {
    let machine = machine.filter(|m| !m.is_empty()).unwrap_or("self");
    let trimmed = repo_root.trim_end_matches('/');
    let root = if trimmed.is_empty() && !repo_root.is_empty() {
        "/"
    } else {
        trimmed
    };
    format!("{machine}:{root}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(a: &str, n: u32, f: u32) -> TrackRow {
        TrackRow {
            agent: a.into(),
            model: None,
            samples: n,
            first_pass: f,
            rework_rounds: 0,
            last_ms: 0,
        }
    }
    fn spec(a: &str) -> ReviewerSpec {
        ReviewerSpec {
            agent: a.into(),
            model: None,
            variant: None,
            machine: None,
        }
    }
    fn agents(got: &[ReviewerSpec]) -> Vec<&str> {
        got.iter().map(|s| s.agent.as_str()).collect()
    }

    #[test]
    fn a_clearly_better_record_moves_a_model_ahead() {
        assert!((wilson_lower(5, 5) - 0.5655).abs() < 1e-3);
        assert_eq!(wilson_lower(0, 5), 0.0);
        let got = order(
            &[spec("a"), spec("b"), spec("c")],
            &[row("a", 10, 2), row("b", 10, 10), row("c", 3, 3)],
        );
        assert_eq!(agents(&got), ["b", "a", "c"]);
    }

    #[test]
    fn fewer_than_five_samples_never_move_a_model() {
        let got = order(&[spec("a"), spec("b")], &[row("a", 5, 0), row("b", 4, 4)]);
        assert_eq!(agents(&got), ["a", "b"]);
        // 17/20 (0.6396) and 18/20 (0.699) share bucket 6: configured order stays
        let got = order(
            &[spec("b"), spec("a")],
            &[row("a", 20, 18), row("b", 20, 17)],
        );
        assert_eq!(agents(&got), ["b", "a"]);
    }

    #[test]
    fn unscored_entries_keep_their_slots_and_scored_ones_swap_around_them() {
        // a and c are scored (c clearly better), b has no row: b stays in the middle.
        let got = order(
            &[spec("a"), spec("b"), spec("c")],
            &[row("a", 10, 1), row("c", 10, 10)],
        );
        assert_eq!(agents(&got), ["c", "b", "a"]);
    }

    #[test]
    fn a_corrupt_or_empty_row_never_breaks_the_order() {
        assert_eq!(wilson_lower(0, 0), 0.0);
        assert_eq!(wilson_lower(7, 0), 0.0);
        // first_pass > samples reads as all passing, never NaN or above 1.
        assert_eq!(wilson_lower(9, 5), wilson_lower(5, 5));
        let got = order(&[spec("a"), spec("b")], &[row("a", 5, 0), row("b", 5, 99)]);
        assert_eq!(agents(&got), ["b", "a"]);
    }

    #[test]
    fn an_entry_listed_twice_keeps_both_slots() {
        let got = order(
            &[spec("a"), spec("b"), spec("a")],
            &[row("a", 10, 1), row("b", 10, 10)],
        );
        assert_eq!(agents(&got), ["b", "a", "a"]);
    }

    #[test]
    fn rows_match_agent_case_insensitively_and_model_exactly() {
        let with_model = |a: &str, m: Option<&str>| ReviewerSpec {
            model: m.map(str::to_string),
            ..spec(a)
        };
        let good = |a: &str, m: Option<&str>| TrackRow {
            model: m.map(str::to_string),
            ..row(a, 10, 10)
        };
        // The row is for "A" / no model: it scores "a" with no model only.
        let pool = [
            with_model("x", None),
            with_model("a", Some("m1")),
            with_model("a", None),
        ];
        let rows = [row("x", 10, 1), good("A", None)];
        let got = order(&pool, &rows);
        assert_eq!(got, [pool[2].clone(), pool[1].clone(), pool[0].clone()]);
        // A row for model "m1" does not score the entry without a model.
        let rows = [row("x", 10, 1), good("a", Some("M1"))];
        assert_eq!(order(&pool, &rows), pool);
    }

    #[test]
    fn one_repository_is_one_project() {
        assert_eq!(project_key(None, "/home/u/repo/"), "self:/home/u/repo");
        assert_eq!(project_key(Some(""), "/home/u/repo"), "self:/home/u/repo");
        assert_eq!(
            project_key(Some("mac"), "/home/u/repo//"),
            "mac:/home/u/repo"
        );
        assert_eq!(project_key(Some("mac"), "/"), "mac:/");
        assert_eq!(project_key(None, ""), "self:");
    }
}
