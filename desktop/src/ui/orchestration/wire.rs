//! The gateway's run view (contract C5) as the Desktop reads it.
//!
//! Every type tolerates missing and unknown keys. Kinds, states and statuses
//! stay strings, so a value this Desktop does not know never fails a parse.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Why a run is held: `kind` is `none`, `paused` or `waiting_quota`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoHold {
    pub kind: String,
    /// `after_turn` or `freeze` (`paused`).
    pub mode: Option<String>,
    pub at_ms: Option<u64>,
    pub settled: bool,
    /// `waiting_quota`; `None` when the reset time is unknown.
    pub until_ms: Option<u64>,
}

/// An agent choice, as the gateway's reviewer spec.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoAgentSpec {
    pub agent: String,
    pub model: Option<String>,
    pub variant: Option<String>,
    pub machine: Option<String>,
}

/// Where an item stands: `kind` is `held`, `running`, `between`, `settled`,
/// `failed` or `skipped`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoItemStatus {
    pub kind: String,
    /// The task's end state (`settled`).
    pub state: Option<String>,
    /// `failed`.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoWorkSpec {
    pub purpose: String,
    pub depends_on: Vec<String>,
    pub scope: Option<Vec<String>>,
    pub verify: Vec<String>,
    /// `fast` or `strong`.
    pub tier: Option<String>,
    pub acceptance: Option<String>,
    /// `auto`, `shared` or `worktree`.
    pub isolation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoVerifyClaim {
    pub command: String,
    pub passed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoWorkResult {
    pub files: Vec<String>,
    /// How many files past [`LIST_CAP`] were left out.
    pub files_truncated: u64,
    pub verification: Vec<MaoVerifyClaim>,
    pub open_issues: Vec<String>,
    pub review: Option<MaoVerdict>,
    pub question: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoReviewIssue {
    pub severity: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub note: String,
}

/// A review's verdict: `outcome` is `pass` or `changes_requested`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoVerdict {
    pub outcome: String,
    pub summary: String,
    pub issues: Vec<MaoReviewIssue>,
    /// How many issues past [`LIST_CAP`] were left out.
    pub issues_truncated: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoWorktree {
    pub dir: String,
    pub branch: String,
    pub base: String,
}

/// A worktree's merge: `kind` is `pending`, `merged`, `conflict` or `kept`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoMerge {
    pub kind: String,
    /// The conflicting files (`conflict`).
    pub files: Vec<String>,
    /// How many files past [`LIST_CAP`] were left out.
    pub files_truncated: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoChanges {
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoAttempt {
    pub n: u32,
    /// The agent session this attempt ran in.
    pub asid: Option<String>,
    /// The agent id; a spec object in the view is read for its `agent`.
    pub agent: Option<String>,
    pub model: Option<String>,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    /// Why the attempt ended (`completed`, `quota`, `failed`, `taken_over`,
    /// `interrupted`, or a newer reason as text); a tagged object is read for
    /// its `kind`.
    pub end_reason: Option<String>,
}

/// One unit of work in a run: `role` is `lead`, `bot`, `review` or `verify`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoItem {
    pub task_id: String,
    /// The agent session of the live or last attempt.
    pub asid: Option<String>,
    pub role: String,
    pub title: String,
    /// The task's state.
    pub state: String,
    pub status: MaoItemStatus,
    pub agent: Option<MaoAgentSpec>,
    pub machine: Option<String>,
    pub progress: Option<String>,
    pub summary: Option<String>,
    pub attempt: u32,
    pub attempts: Vec<MaoAttempt>,
    /// How many attempts past [`LIST_CAP`] were left out.
    pub attempts_truncated: u64,
    pub spec: MaoWorkSpec,
    pub result: Option<MaoWorkResult>,
    pub worktree: Option<MaoWorktree>,
    pub merge: Option<MaoMerge>,
    pub changes: Option<MaoChanges>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoVerifyRun {
    pub command: String,
    pub task_id: Option<String>,
    pub exit_code: Option<i32>,
    pub fingerprint: Option<String>,
    pub at_ms: u64,
    /// `None`: the final gate.
    pub item: Option<String>,
}

/// The run's quality gates. `verification` is `pending`, `running`,
/// `passed`, `failed` or `unverified`; `review` is `pending`, `running`,
/// `passed`, `changes_requested` or `not_independent`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoGates {
    pub verification: String,
    pub runs: Vec<MaoVerifyRun>,
    pub review: String,
    pub reviewer: Option<MaoAgentSpec>,
    pub verdict: Option<MaoVerdict>,
    /// How many older runs were left out (only the newest are kept).
    pub runs_truncated: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoRequirement {
    pub text: String,
    pub at_ms: u64,
    pub delivered: bool,
}

/// What a run's view adds over the step-1 fields.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MaoV2 {
    pub hold: MaoHold,
    pub items: Vec<MaoItem>,
    pub gates: MaoGates,
    pub requirements: Vec<MaoRequirement>,
    /// How many items past [`LIST_CAP`] were left out.
    pub items_truncated: u64,
    /// How many requirements past [`LIST_CAP`] were left out.
    pub requirements_truncated: u64,
}

impl Default for MaoHold {
    fn default() -> Self {
        Self {
            kind: "none".into(),
            mode: None,
            at_ms: None,
            settled: false,
            until_ms: None,
        }
    }
}

impl Default for MaoGates {
    fn default() -> Self {
        Self {
            verification: "pending".into(),
            runs: Vec::new(),
            review: "pending".into(),
            reviewer: None,
            verdict: None,
            runs_truncated: 0,
        }
    }
}

/// The most elements kept of any list in the view.
pub const LIST_CAP: usize = 200;
/// The most bytes kept of any string in the view.
const TEXT_CAP: usize = 4096;

/// Reads the step-2 parts of a run view. Never fails, and reads only the
/// keys it knows, each once, so a large or deep view costs no more than the
/// capped parts it keeps:
/// - `null`, a missing key and a value of the wrong type all read as absent;
///   a non-object element of a list of objects and a non-string element of a
///   list of strings are skipped;
/// - every list keeps at most [`LIST_CAP`] elements (the newest for verify
///   runs) and counts what it left out for items, requirements and runs;
/// - every string keeps at most [`TEXT_CAP`] bytes;
/// - a missing hold reads as `none`, a missing gate as `pending`.
pub fn parse_v2(view: &Value) -> MaoV2 {
    let (items, items_cut) = objects(view, "items", Keep::First);
    let (requirements, req_cut) = objects(view, "requirements", Keep::First);
    MaoV2 {
        hold: view.get("hold").map(hold).unwrap_or_default(),
        items: items.map(item).collect(),
        gates: view.get("gates").map(gates).unwrap_or_default(),
        requirements: requirements
            .map(|r| MaoRequirement {
                text: text(r, "text"),
                at_ms: num(r, "at_ms").unwrap_or(0),
                delivered: flag(r, "delivered"),
            })
            .collect(),
        items_truncated: items_cut,
        requirements_truncated: req_cut,
    }
}

/// `MaoRun.v2` as stored in the runs file: read like a view, so a file
/// written by another version never fails to load.
pub(super) fn lenient_v2<'de, D: Deserializer<'de>>(d: D) -> Result<MaoV2, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(parse_v2(&value))
}

fn hold(v: &Value) -> MaoHold {
    MaoHold {
        kind: kind_or(v, "none"),
        mode: opt_text(v, "mode"),
        at_ms: num(v, "at_ms"),
        settled: flag(v, "settled"),
        until_ms: num(v, "until_ms"),
    }
}

fn gates(v: &Value) -> MaoGates {
    let (runs, runs_cut) = objects(v, "runs", Keep::Last);
    MaoGates {
        verification: opt_text(v, "verification")
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "pending".into()),
        runs: runs
            .map(|r| MaoVerifyRun {
                command: text(r, "command"),
                task_id: opt_text(r, "task_id"),
                exit_code: r
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok()),
                fingerprint: opt_text(r, "fingerprint"),
                at_ms: num(r, "at_ms").unwrap_or(0),
                item: opt_text(r, "item"),
            })
            .collect(),
        review: opt_text(v, "review")
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "pending".into()),
        reviewer: v.get("reviewer").and_then(agent_spec),
        verdict: v.get("verdict").and_then(verdict),
        runs_truncated: runs_cut,
    }
}

fn item(v: &Value) -> MaoItem {
    let (attempts, attempts_truncated) = objects(v, "attempts", Keep::First);
    MaoItem {
        task_id: text(v, "task_id"),
        asid: opt_text(v, "asid"),
        role: text(v, "role"),
        title: text(v, "title"),
        state: text(v, "state"),
        status: match v.get("status") {
            Some(Value::String(kind)) => MaoItemStatus {
                kind: capped(kind),
                ..Default::default()
            },
            Some(st) => MaoItemStatus {
                kind: text(st, "kind"),
                state: opt_text(st, "state"),
                reason: opt_text(st, "reason"),
            },
            None => MaoItemStatus::default(),
        },
        agent: v.get("agent").and_then(agent_spec),
        machine: opt_text(v, "machine")
            .or_else(|| v.get("agent").and_then(|a| opt_text(a, "machine"))),
        progress: opt_text(v, "progress"),
        summary: opt_text(v, "summary"),
        attempt: num(v, "attempt")
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0),
        attempts_truncated,
        attempts: attempts
            .map(|a| MaoAttempt {
                n: num(a, "n").and_then(|n| u32::try_from(n).ok()).unwrap_or(0),
                asid: opt_text(a, "asid"),
                agent: text_or_field(a.get("agent"), "agent"),
                model: opt_text(a, "model"),
                started_ms: num(a, "started_ms"),
                ended_ms: num(a, "ended_ms"),
                end_reason: text_or_field(a.get("end_reason"), "kind"),
            })
            .collect(),
        spec: v
            .get("spec")
            .filter(|s| s.is_object())
            .map(|s| MaoWorkSpec {
                purpose: text(s, "purpose"),
                depends_on: strings(s, "depends_on"),
                scope: s
                    .get("scope")
                    .filter(|x| x.is_array())
                    .map(|_| strings(s, "scope")),
                verify: strings(s, "verify"),
                tier: opt_text(s, "tier"),
                acceptance: opt_text(s, "acceptance"),
                isolation: text(s, "isolation"),
            })
            .unwrap_or_default(),
        result: v
            .get("result")
            .filter(|r| r.is_object())
            .map(|r| MaoWorkResult {
                files: strings(r, "files"),
                files_truncated: cut_count(r, "files", Value::is_string),
                verification: objects(r, "verification", Keep::First)
                    .0
                    .map(|c| MaoVerifyClaim {
                        command: text(c, "command"),
                        passed: c.get("passed").and_then(Value::as_bool),
                    })
                    .collect(),
                open_issues: strings(r, "open_issues"),
                review: r.get("review").and_then(verdict),
                question: opt_text(r, "question"),
            }),
        worktree: v
            .get("worktree")
            .filter(|w| w.is_object())
            .map(|w| MaoWorktree {
                dir: text(w, "dir"),
                branch: text(w, "branch"),
                base: text(w, "base"),
            }),
        merge: v.get("merge").filter(|m| m.is_object()).map(|m| MaoMerge {
            kind: text(m, "kind"),
            files: strings(m, "files"),
            files_truncated: cut_count(m, "files", Value::is_string),
        }),
        changes: v
            .get("changes")
            .filter(|c| c.is_object())
            .map(|c| MaoChanges {
                files: num(c, "files").unwrap_or(0),
                additions: num(c, "additions").unwrap_or(0),
                deletions: num(c, "deletions").unwrap_or(0),
            }),
    }
}

fn agent_spec(v: &Value) -> Option<MaoAgentSpec> {
    v.is_object().then(|| MaoAgentSpec {
        agent: text(v, "agent"),
        model: opt_text(v, "model"),
        variant: opt_text(v, "variant"),
        machine: opt_text(v, "machine"),
    })
}

fn verdict(v: &Value) -> Option<MaoVerdict> {
    v.is_object().then(|| MaoVerdict {
        outcome: text(v, "outcome"),
        summary: text(v, "summary"),
        issues_truncated: objects(v, "issues", Keep::First).1,
        issues: objects(v, "issues", Keep::First)
            .0
            .map(|i| MaoReviewIssue {
                severity: text(i, "severity"),
                file: opt_text(i, "file"),
                line: num(i, "line").and_then(|n| u32::try_from(n).ok()),
                note: text(i, "note"),
            })
            .collect(),
    })
}

#[derive(Clone, Copy)]
enum Keep {
    First,
    /// The newest, for lists that grow at the end.
    Last,
}

/// The object elements of the list at `key`, at most [`LIST_CAP`] of them,
/// and how many object elements were left out. Other elements are skipped
/// before the cap, so they never shadow real ones.
fn objects<'a>(v: &'a Value, key: &str, keep: Keep) -> (impl Iterator<Item = &'a Value>, u64) {
    let xs: &[Value] = v
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let total = xs.iter().filter(|x| x.is_object()).count();
    let cut = total.saturating_sub(LIST_CAP);
    let skip = match keep {
        Keep::First => 0,
        Keep::Last => cut,
    };
    let kept = xs
        .iter()
        .filter(|x| x.is_object())
        .skip(skip)
        .take(LIST_CAP);
    (kept, cut as u64)
}

/// How many elements of the list at `key` that pass `keep` are past
/// [`LIST_CAP`].
fn cut_count(v: &Value, key: &str, keep: fn(&Value) -> bool) -> u64 {
    let total = v
        .get(key)
        .and_then(Value::as_array)
        .map_or(0, |xs| xs.iter().filter(|x| keep(x)).count());
    total.saturating_sub(LIST_CAP) as u64
}

/// The string elements of the list at `key`, at most [`LIST_CAP`] of them.
fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|xs| {
            xs.iter()
                .filter_map(Value::as_str)
                .take(LIST_CAP)
                .map(capped)
                .collect()
        })
        .unwrap_or_default()
}

fn capped(s: &str) -> String {
    if s.len() <= TEXT_CAP {
        return s.to_string();
    }
    let mut end = TEXT_CAP;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn opt_text(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(capped)
}

fn text(v: &Value, key: &str) -> String {
    opt_text(v, key).unwrap_or_default()
}

/// The object's `kind`, or `fallback` when it is missing or empty.
fn kind_or(v: &Value, fallback: &str) -> String {
    opt_text(v, "kind")
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| fallback.into())
}

fn num(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// A string, or the string `field` of an object.
fn text_or_field(v: Option<&Value>, field: &str) -> Option<String> {
    match v? {
        Value::String(s) => Some(capped(s)),
        obj @ Value::Object(_) => opt_text(obj, field),
        _ => None,
    }
}
