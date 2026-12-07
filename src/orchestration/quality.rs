//! The quality gates: who reviews, how a review reads, and whether the
//! verification commands passed on the current tree.
//!
//! Everything here is pure. A reviewer's reply is model text and is read
//! defensively: whatever cannot be read ends in `ChangesRequested`, never in a
//! pass, and everything kept from it is bounded before it reaches the view.
#![allow(dead_code)]

use serde_json::Value;

use super::candidates::CandidateStatus;
use super::kernel::types::{
    GateStatus, Item, Requirement, ReviewIssue, ReviewOutcome, ReviewVerdict, ReviewerPick,
    VerifyRun, WorkResult,
};
use super::{concise_excerpt, parse_findings, parse_verdict, ReviewerSpec};

/// At most this many commands make up the final verification.
const MAX_FINAL_COMMANDS: usize = 8;
/// Only the last this-many bytes of a review reply are read; the verdict is
/// asked for at the end.
const MAX_REPLY_BYTES: usize = 64 * 1024;
/// At most this many `{` positions are tried as the start of a JSON verdict.
const MAX_JSON_ATTEMPTS: usize = 256;
const MAX_SUMMARY_CHARS: usize = 800;
const MAX_ISSUES: usize = 16;
const MAX_NOTE_CHARS: usize = 400;
const MAX_FILE_CHARS: usize = 260;
const MAX_GOAL_CHARS: usize = 4_000;
const MAX_REQUIREMENTS: usize = 20;
const MAX_REQUIREMENT_CHARS: usize = 1_000;
const MAX_EVIDENCE_CHARS: usize = 12_000;
const UNREADABLE: &str = "The review verdict could not be read.";

/// The first usable pool entry that is independent of every author: its
/// (agent, model) differs from each author's. The same agent on the same
/// model shares an account and its quota, whatever the variant or machine.
pub(crate) fn pick_reviewer(
    pool: &[ReviewerSpec],
    authors: &[ReviewerSpec],
    health: &[CandidateStatus],
) -> ReviewerPick {
    pick_from(pool, authors, |spec| {
        health
            .iter()
            .find(|status| same_candidate(&status.spec, spec))
            .is_some_and(usable)
    })
}

fn pick_from(
    pool: &[ReviewerSpec],
    authors: &[ReviewerSpec],
    usable: impl Fn(&ReviewerSpec) -> bool,
) -> ReviewerPick {
    pool.iter()
        .find(|spec| usable(spec) && authors.iter().all(|author| independent(spec, author)))
        .map(|spec| ReviewerPick::Independent(spec.clone()))
        .unwrap_or(ReviewerPick::NotIndependent)
}

/// The one place that reads candidate health. A status this build does not
/// know is not usable.
fn usable(status: &CandidateStatus) -> bool {
    matches!(status.health.as_str(), "healthy" | "ok" | "low")
}

fn same_candidate(a: &ReviewerSpec, b: &ReviewerSpec) -> bool {
    super::candidate_key(a) == super::candidate_key(b)
}

fn norm_agent(spec: &ReviewerSpec) -> String {
    spec.agent.trim().to_ascii_lowercase()
}

/// A model name without its provider prefix (`provider/model`).
fn norm_model(spec: &ReviewerSpec) -> Option<String> {
    let model = spec.model.as_deref()?.trim();
    let model = model.rsplit('/').next().unwrap_or(model).trim();
    (!model.is_empty()).then(|| model.to_ascii_lowercase())
}

/// Two candidates are independent when their (agent, model) pairs differ.
/// An unnamed model on the same agent may be the same one, so it is not.
fn independent(candidate: &ReviewerSpec, author: &ReviewerSpec) -> bool {
    if norm_agent(candidate) != norm_agent(author) {
        return true;
    }
    match (norm_model(candidate), norm_model(author)) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    }
}

/// The reviewer's verdict: `result.review` from `tasks.complete` first, then
/// the last JSON object with a known `outcome` in the reply (fenced or in
/// prose), then the old `MAO_VERDICT:` markers. Anything else is
/// `ChangesRequested` with a summary saying it could not be read.
pub(crate) fn parse_review(result: Option<&WorkResult>, reply: &str) -> ReviewVerdict {
    if let Some(review) = result.and_then(|r| r.review.as_ref()) {
        return clamp(review.clone());
    }
    let reply = tail(reply, MAX_REPLY_BYTES);
    if let Some(verdict) = json_verdict(reply) {
        return verdict;
    }
    if let Some(verdict) = marker_verdict(reply) {
        return verdict;
    }
    ReviewVerdict {
        outcome: ReviewOutcome::ChangesRequested,
        summary: UNREADABLE.into(),
        issues: Vec::new(),
    }
}

/// The last `max` bytes of `text`, cut on a char boundary.
fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn json_verdict(reply: &str) -> Option<ReviewVerdict> {
    reply
        .match_indices('{')
        .rev()
        .take(MAX_JSON_ATTEMPTS)
        .find_map(|(at, _)| {
            let value = serde_json::Deserializer::from_str(&reply[at..])
                .into_iter::<Value>()
                .next()?
                .ok()?;
            verdict_from_value(&value)
        })
}

fn verdict_from_value(value: &Value) -> Option<ReviewVerdict> {
    let object = value.as_object()?;
    let outcome = outcome_from(object.get("outcome")?.as_str()?)?;
    let summary = object
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let issues = object
        .get("issues")
        .and_then(Value::as_array)
        .map(|issues| issues.iter().filter_map(issue_from_value).collect())
        .unwrap_or_default();
    Some(clamp(ReviewVerdict {
        outcome,
        summary,
        issues,
    }))
}

fn outcome_from(text: &str) -> Option<ReviewOutcome> {
    match text.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "pass" | "passed" | "approved" => Some(ReviewOutcome::Pass),
        "changes_requested" | "request_changes" | "rejected" | "fail" | "failed" => {
            Some(ReviewOutcome::ChangesRequested)
        }
        _ => None,
    }
}

fn issue_from_value(value: &Value) -> Option<ReviewIssue> {
    let object = value.as_object()?;
    let text = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let note = text("note").or_else(|| text("message"))?;
    Some(ReviewIssue {
        severity: text("severity").unwrap_or_default().to_string(),
        file: text("file").map(str::to_string),
        line: object
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|line| u32::try_from(line).ok()),
        note: note.to_string(),
    })
}

/// `high`, `medium` or `low`; anything unknown is `medium`.
fn severity(text: &str) -> &'static str {
    match text.trim().to_ascii_lowercase().as_str() {
        "high" | "critical" | "blocker" | "major" => "high",
        "low" | "minor" | "nit" | "info" => "low",
        _ => "medium",
    }
}

/// Bounds every model-written part of a verdict before it is stored.
fn clamp(verdict: ReviewVerdict) -> ReviewVerdict {
    ReviewVerdict {
        outcome: verdict.outcome,
        summary: concise_excerpt(&verdict.summary, MAX_SUMMARY_CHARS),
        issues: verdict
            .issues
            .into_iter()
            .filter(|issue| !issue.note.trim().is_empty())
            .take(MAX_ISSUES)
            .map(|issue| ReviewIssue {
                severity: severity(&issue.severity).into(),
                file: issue
                    .file
                    .map(|file| concise_excerpt(&file, MAX_FILE_CHARS))
                    .filter(|file| !file.is_empty()),
                line: issue.line,
                note: concise_excerpt(&issue.note, MAX_NOTE_CHARS),
            })
            .collect(),
    }
}

/// The old text markers, read only when the reply carries an explicit
/// `MAO_VERDICT:` the old parser recognises; without one the old parser
/// approves by default, which a quality gate must not.
fn marker_verdict(reply: &str) -> Option<ReviewVerdict> {
    let explicit = reply.lines().any(|line| {
        let upper = line.trim().to_ascii_uppercase();
        upper.find("MAO_VERDICT:").is_some_and(|at| {
            let tail = upper[at + "MAO_VERDICT:".len()..].trim_start();
            [
                "CHANGES_REQUESTED",
                "REQUEST_CHANGES",
                "REJECTED",
                "APPROVED",
                "PASS",
            ]
            .iter()
            .any(|word| tail.starts_with(word))
        })
    });
    if !explicit {
        return None;
    }
    let (verdict, summary) = parse_verdict(reply);
    let outcome = if verdict == "approved" {
        ReviewOutcome::Pass
    } else {
        ReviewOutcome::ChangesRequested
    };
    let issues = parse_findings(reply)
        .into_iter()
        .map(|finding| {
            let (file, line) = split_location(&finding.location);
            ReviewIssue {
                severity: finding.severity,
                file,
                line,
                note: finding.message,
            }
        })
        .collect();
    Some(clamp(ReviewVerdict {
        outcome,
        summary,
        issues,
    }))
}

/// `path:line` into its parts; the old parser's `workspace` means no file.
fn split_location(location: &str) -> (Option<String>, Option<u32>) {
    let location = location.trim();
    if location.is_empty() || location.eq_ignore_ascii_case("workspace") {
        return (None, None);
    }
    if let Some((path, line)) = location.rsplit_once(':') {
        if let Ok(line) = line.trim().parse::<u32>() {
            return (Some(path.trim().to_string()), Some(line));
        }
    }
    (Some(location.to_string()), None)
}

/// The prompt for a read-only review of the run's result. It shows the
/// verdict's shape in prose only, so an echo of the prompt never parses as a
/// verdict.
pub(crate) fn review_prompt(goal: &str, requirements: &[Requirement], evidence: &str) -> String {
    let mut prompt = String::from(
        "You are the independent reviewer of finished work. Review it read-only: \
         read files, diffs and logs, and run read-only commands if useful, but do not \
         edit, create or delete files, do not commit, and do not delegate.\n\n",
    );
    prompt.push_str("## Goal\n");
    prompt.push_str(&concise_excerpt(goal, MAX_GOAL_CHARS));
    prompt.push_str("\n\n");
    let skip = requirements.len().saturating_sub(MAX_REQUIREMENTS);
    if requirements.len() > skip {
        prompt.push_str("## Requirements added while the work ran\n");
        for requirement in &requirements[skip..] {
            prompt.push_str("- ");
            prompt.push_str(&concise_excerpt(&requirement.text, MAX_REQUIREMENT_CHARS));
            prompt.push('\n');
        }
        prompt.push('\n');
    }
    let evidence = evidence.trim();
    if !evidence.is_empty() {
        prompt.push_str("## Evidence\n");
        prompt.push_str(&concise_excerpt(evidence, MAX_EVIDENCE_CHARS));
        prompt.push_str("\n\n");
    }
    prompt.push_str(
        "## Your verdict\n\
         Check the work against the goal and every requirement. Then finish by calling \
         tasks.complete with `result.review`, an object with these fields:\n\
         - `outcome`: the string `pass` or the string `changes_requested`;\n\
         - `summary`: a few sentences on what you checked and what you found;\n\
         - `issues`: a list, one entry per problem, each with `severity` (`high`, `medium` \
         or `low`), `file` (path, or null), `line` (number, or null) and `note` (what is \
         wrong and what to change).\n\
         Use `changes_requested` only for problems that must be fixed; list minor points \
         with severity `low`. If tasks.complete is not available, end your reply with the \
         same object as a fenced json block.\n",
    );
    prompt
}

/// The verification gate on the current tree:
/// - `Unverified` with no commands, or with no fingerprint of the current
///   tree (nothing can be tied to it);
/// - `Failed` when a run of one of the commands exited non-zero and was not
///   provably on an older tree;
/// - `Passed` when every command has a run with exit 0 on the current
///   fingerprint;
/// - otherwise `Pending`: a (re-)run is needed.
pub(crate) fn verification_gate(
    runs: &[VerifyRun],
    current_fingerprint: Option<&str>,
    commands: &[String],
) -> GateStatus {
    let commands: Vec<&str> = commands
        .iter()
        .map(|c| c.trim())
        .filter(|c| !c.is_empty())
        .collect();
    if commands.is_empty() {
        return GateStatus::Unverified;
    }
    let on_older_tree = |run: &VerifyRun| match (run.fingerprint.as_deref(), current_fingerprint) {
        (Some(ran), Some(current)) => ran != current,
        _ => false,
    };
    let failed = commands.iter().any(|command| {
        runs_of(runs, command)
            .any(|run| matches!(run.exit_code, Some(code) if code != 0) && !on_older_tree(run))
    });
    if failed {
        return GateStatus::Failed;
    }
    let Some(current) = current_fingerprint else {
        return GateStatus::Unverified;
    };
    let passed = commands.iter().all(|command| {
        runs_of(runs, command)
            .any(|run| run.exit_code == Some(0) && run.fingerprint.as_deref() == Some(current))
    });
    if passed {
        GateStatus::Passed
    } else {
        GateStatus::Pending
    }
}

fn runs_of<'a>(runs: &'a [VerifyRun], command: &'a str) -> impl Iterator<Item = &'a VerifyRun> {
    runs.iter().filter(move |run| run.command.trim() == command)
}

/// Every item's `spec.verify`, then every command the Lead or a Bot reported
/// in `result.verification`, trimmed, de-duplicated in first-seen order, at
/// most 8. Commands are never shortened: that would change what runs.
pub(crate) fn final_commands(items: &[Item], results: &[WorkResult]) -> Vec<String> {
    let declared = items.iter().flat_map(|item| item.spec.verify.iter());
    let reported = results
        .iter()
        .flat_map(|result| result.verification.iter().map(|claim| &claim.command));
    let mut commands: Vec<String> = Vec::new();
    for command in declared.chain(reported) {
        let command = command.trim();
        if command.is_empty() || commands.iter().any(|seen| seen == command) {
            continue;
        }
        commands.push(command.to_string());
        if commands.len() == MAX_FINAL_COMMANDS {
            break;
        }
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::kernel::types::{ItemStatus, Role, VerifyClaim, WorkSpec};

    fn spec(agent: &str, model: &str) -> ReviewerSpec {
        ReviewerSpec {
            agent: agent.into(),
            model: Some(model.into()),
            variant: None,
            machine: None,
        }
    }

    fn status(spec: &ReviewerSpec, health: &str) -> CandidateStatus {
        CandidateStatus {
            spec: spec.clone(),
            health: health.into(),
            reason: None,
            remaining_pct: None,
            resets_at_ms: None,
        }
    }

    fn healthy(pool: &[ReviewerSpec]) -> Vec<CandidateStatus> {
        pool.iter().map(|s| status(s, "healthy")).collect()
    }

    fn run(command: &str, exit_code: Option<i32>, fingerprint: &str) -> VerifyRun {
        VerifyRun {
            command: command.into(),
            task_id: Some("verify-task".into()),
            exit_code,
            fingerprint: Some(fingerprint.into()),
            at_ms: 1,
            item: None,
        }
    }

    fn item(task_id: &str, verify: &[&str]) -> Item {
        Item {
            task_id: task_id.into(),
            role: Role::Bot,
            title: task_id.into(),
            spec: WorkSpec {
                verify: verify.iter().map(|c| c.to_string()).collect(),
                ..WorkSpec::default()
            },
            status: ItemStatus::Running,
            attempt: 1,
            takeovers: 0,
            fix_rounds: 0,
            agent: None,
            worktree: None,
            merge: None,
        }
    }

    fn reported(commands: &[&str]) -> WorkResult {
        WorkResult {
            verification: commands
                .iter()
                .map(|c| VerifyClaim {
                    command: c.to_string(),
                    passed: Some(true),
                })
                .collect(),
            ..WorkResult::default()
        }
    }

    #[test]
    fn the_author_never_reviews_its_own_work() {
        let author = spec("a", "m1");
        let other = spec("b", "m2");
        let pool = vec![author.clone(), other.clone()];

        assert_eq!(
            pick_reviewer(&pool, std::slice::from_ref(&author), &healthy(&pool)),
            ReviewerPick::Independent(other.clone())
        );

        // The only other candidate is out of quota: nobody independent is left.
        let health = vec![status(&author, "healthy"), status(&other, "exhausted")];
        assert_eq!(
            pick_reviewer(&pool, std::slice::from_ref(&author), &health),
            ReviewerPick::NotIndependent
        );
    }

    #[test]
    fn one_strong_model_is_not_independent() {
        let author = spec("a", "m1");
        let pool = vec![author.clone()];
        assert_eq!(
            pick_reviewer(&pool, std::slice::from_ref(&author), &healthy(&pool)),
            ReviewerPick::NotIndependent
        );
    }

    #[test]
    fn the_same_agent_and_model_on_another_variant_or_machine_is_not_independent() {
        let author = spec("a", "m1");
        let mut other_variant = spec("A", " M1 ");
        other_variant.variant = Some("high".into());
        let mut other_machine = spec("a", "m1");
        other_machine.machine = Some("laptop".into());
        let mut default_model = spec("a", "m1");
        default_model.model = None;
        let pool = vec![other_variant, other_machine, default_model];
        assert_eq!(
            pick_reviewer(&pool, std::slice::from_ref(&author), &healthy(&pool)),
            ReviewerPick::NotIndependent
        );
    }

    #[test]
    fn structured_result_wins_over_text_and_markers_are_the_last_resort() {
        let markers = "Looked at it.\nMAO_ISSUE: [HIGH] src/lib.rs:10 | panics on empty input\nMAO_VERDICT: CHANGES_REQUESTED\n";
        let structured = WorkResult {
            review: Some(ReviewVerdict {
                outcome: ReviewOutcome::Pass,
                summary: "fine".into(),
                issues: Vec::new(),
            }),
            ..WorkResult::default()
        };

        // `result.review` beats both the markers and a fenced block.
        let reply = format!(
            "{markers}\n```json\n{{\"outcome\":\"changes_requested\",\"summary\":\"no\"}}\n```\n"
        );
        let verdict = parse_review(Some(&structured), &reply);
        assert_eq!(verdict.outcome, ReviewOutcome::Pass);

        // Without it, the fenced block beats the markers, and its issues are read.
        let reply = format!(
            "{markers}\nFinal answer:\n```json\n{{\"outcome\":\"pass\",\"summary\":\"ok\",\"extra\":1,\"issues\":[{{\"severity\":\"low\",\"file\":\"a.rs\",\"line\":3,\"note\":\"nit\"}}]}}\n```\n"
        );
        let verdict = parse_review(None, &reply);
        assert_eq!(verdict.outcome, ReviewOutcome::Pass);
        assert_eq!(verdict.issues.len(), 1);
        assert_eq!(verdict.issues[0].line, Some(3));

        // Only markers: they decide.
        let verdict = parse_review(Some(&WorkResult::default()), markers);
        assert_eq!(verdict.outcome, ReviewOutcome::ChangesRequested);
        assert_eq!(verdict.issues.len(), 1);
        let verdict = parse_review(None, "All good.\nMAO_VERDICT: APPROVED");
        assert_eq!(verdict.outcome, ReviewOutcome::Pass);
    }

    #[test]
    fn a_verdict_that_cannot_be_read_is_never_a_pass() {
        let huge = format!("MAO_VERDICT: APPROVED\n{}", "{".repeat(200_000));
        let unreadable = [
            "",
            "Looks good to me, ship it.",
            "```json\n{\"outcome\":\"lgtm\",\"summary\":\"x\"}\n```",
            "```json\n{\"summary\":\"no outcome\"}\n```",
            "```json\n{\"outcome\":\"pass\",\"summary\":\n```",
            // An oversized reply: only its end is read, and the marker is not there.
            huge.as_str(),
        ];
        for reply in unreadable {
            let verdict = parse_review(None, reply);
            assert_eq!(verdict.outcome, ReviewOutcome::ChangesRequested);
            assert!(!verdict.summary.is_empty());
        }

        // A verdict wrapped in prose, without a fence and with fields of the
        // wrong type, still reads; its issue keeps what is usable.
        let reply = "I reviewed it. {\"outcome\": \"PASS\", \"summary\": 7, \"issues\": [{\"line\": -1, \"note\": \"x\"}]} Thanks.";
        let verdict = parse_review(None, reply);
        assert_eq!(verdict.outcome, ReviewOutcome::Pass);
        assert_eq!(verdict.issues.len(), 1);
        assert_eq!(verdict.issues[0].line, None);
    }

    #[test]
    fn a_run_on_an_older_fingerprint_does_not_pass() {
        let commands = vec!["cargo test".to_string()];
        let runs = vec![run("cargo test", Some(0), "f1")];
        assert_eq!(
            verification_gate(&runs, Some("f2"), &commands),
            GateStatus::Pending
        );
        assert_eq!(
            verification_gate(&runs, Some("f1"), &commands),
            GateStatus::Passed
        );

        // A failure on the current tree fails the gate even after a pass on it;
        // a failure on an older tree only asks for a re-run.
        let mut runs = runs;
        runs.push(run("cargo test", Some(0), "f2"));
        runs.push(run("cargo test", Some(1), "f2"));
        assert_eq!(
            verification_gate(&runs, Some("f2"), &commands),
            GateStatus::Failed
        );
        assert_eq!(
            verification_gate(&runs, Some("f3"), &commands),
            GateStatus::Pending
        );

        // Every command needs its own pass.
        let two = vec!["cargo test".to_string(), "cargo clippy".to_string()];
        let runs = vec![run("cargo test", Some(0), "f2")];
        assert_eq!(
            verification_gate(&runs, Some("f2"), &two),
            GateStatus::Pending
        );
    }

    #[test]
    fn no_commands_is_unverified_not_passed() {
        let runs = vec![run("cargo test", Some(0), "f1")];
        assert_eq!(
            verification_gate(&runs, Some("f1"), &[]),
            GateStatus::Unverified
        );
        // Without a fingerprint of the current tree nothing can be tied to it.
        let commands = vec!["cargo test".to_string()];
        assert_eq!(
            verification_gate(&runs, None, &commands),
            GateStatus::Unverified
        );
    }

    #[test]
    fn final_commands_are_deduplicated_and_capped() {
        let items = vec![
            item("t1", &["cargo test", " ", "cargo clippy"]),
            item("t2", &["cargo test ", "c3", "c4"]),
        ];
        let results = vec![
            reported(&["cargo clippy", "c5", "c6"]),
            reported(&["c7", "c8", "c9", "c10"]),
        ];
        assert_eq!(
            final_commands(&items, &results),
            [
                "cargo test",
                "cargo clippy",
                "c3",
                "c4",
                "c5",
                "c6",
                "c7",
                "c8"
            ]
        );
    }
}
