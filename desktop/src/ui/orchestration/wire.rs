//! The gateway's run view (contract C5) as the Desktop reads it.
//!
//! Every type tolerates missing and unknown keys. Kinds, states and statuses
//! stay strings, so a value this Desktop does not know never fails a parse.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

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
    #[serde(deserialize_with = "lenient_list")]
    pub depends_on: Vec<String>,
    pub scope: Option<Vec<String>>,
    #[serde(deserialize_with = "lenient_list")]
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
    #[serde(deserialize_with = "lenient_list")]
    pub files: Vec<String>,
    #[serde(deserialize_with = "lenient_list")]
    pub verification: Vec<MaoVerifyClaim>,
    #[serde(deserialize_with = "lenient_list")]
    pub open_issues: Vec<String>,
    #[serde(deserialize_with = "lenient_opt")]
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
    #[serde(deserialize_with = "lenient_list")]
    pub issues: Vec<MaoReviewIssue>,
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
    #[serde(deserialize_with = "lenient_list")]
    pub files: Vec<String>,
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
    #[serde(deserialize_with = "agent_id")]
    pub agent: Option<String>,
    pub model: Option<String>,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    /// Why the attempt ended (`completed`, `quota`, `failed`, `taken_over`,
    /// `interrupted`, or a newer reason as text); a tagged object is read for
    /// its `kind`.
    #[serde(deserialize_with = "end_kind")]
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
    #[serde(deserialize_with = "lenient")]
    pub status: MaoItemStatus,
    #[serde(deserialize_with = "lenient_opt")]
    pub agent: Option<MaoAgentSpec>,
    pub attempt: u32,
    #[serde(deserialize_with = "lenient_list")]
    pub attempts: Vec<MaoAttempt>,
    #[serde(deserialize_with = "lenient")]
    pub spec: MaoWorkSpec,
    #[serde(deserialize_with = "lenient_opt")]
    pub result: Option<MaoWorkResult>,
    #[serde(deserialize_with = "lenient_opt")]
    pub worktree: Option<MaoWorktree>,
    #[serde(deserialize_with = "lenient_opt")]
    pub merge: Option<MaoMerge>,
    #[serde(deserialize_with = "lenient_opt")]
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
    #[serde(deserialize_with = "lenient_list")]
    pub runs: Vec<MaoVerifyRun>,
    pub review: String,
    #[serde(deserialize_with = "lenient_opt")]
    pub reviewer: Option<MaoAgentSpec>,
    #[serde(deserialize_with = "lenient_opt")]
    pub verdict: Option<MaoVerdict>,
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
        }
    }
}

/// The most elements kept of any list in the view.
pub const LIST_CAP: usize = 200;
/// The most JSON nodes read for one item, requirement, hold or gates value.
const NODE_CAP: usize = 2_000;
/// The deepest nesting read for one such value.
const DEPTH_CAP: usize = 16;

/// Reads the step-2 parts of a run view. Never fails, and does bounded work:
/// - each top-level key, each item and each requirement is read on its own;
/// - `null` is the same as absent; a field of the wrong type falls back to
///   its default without losing its siblings, a bad list element is dropped;
/// - the top-level lists read at most [`LIST_CAP`] elements, and an item,
///   requirement, hold or gates value larger or deeper than the caps is
///   dropped whole, so nested lists stay within the caps too;
/// - a missing hold reads as `none`, a missing gate as `pending`.
pub fn parse_v2(view: &Value) -> MaoV2 {
    let key = |k: &str| view.get(k).filter(|v| !v.is_null() && within_caps(v));
    let mut hold: MaoHold = key("hold").map(|v| salvage(v.clone())).unwrap_or_default();
    if hold.kind.is_empty() {
        hold.kind = "none".into();
    }
    let mut gates: MaoGates = key("gates").map(|v| salvage(v.clone())).unwrap_or_default();
    for status in [&mut gates.verification, &mut gates.review] {
        if status.is_empty() {
            *status = "pending".into();
        }
    }
    let list = |k: &str| -> Vec<Value> {
        view.get(k)
            .and_then(Value::as_array)
            .map(|xs| {
                xs.iter()
                    .take(LIST_CAP)
                    .filter(|x| x.is_object() && within_caps(x))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    MaoV2 {
        hold,
        items: list("items").into_iter().map(salvage).collect(),
        gates,
        requirements: list("requirements").into_iter().map(salvage).collect(),
    }
}

/// `MaoRun.v2` as stored in the runs file: read like a view, so a file
/// written by another version never fails to load.
pub(super) fn lenient_v2<'de, D: Deserializer<'de>>(d: D) -> Result<MaoV2, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(parse_v2(&value))
}

/// Whether `v` stays within [`NODE_CAP`] and [`DEPTH_CAP`]. Stops as soon as
/// a cap is passed, so it never walks more than [`NODE_CAP`] nodes.
fn within_caps(v: &Value) -> bool {
    fn walk(v: &Value, depth: usize, budget: &mut usize) -> bool {
        if depth > DEPTH_CAP || *budget == 0 {
            return false;
        }
        *budget -= 1;
        match v {
            Value::Object(map) => map.values().all(|x| walk(x, depth + 1, budget)),
            Value::Array(xs) => xs.iter().all(|x| walk(x, depth + 1, budget)),
            _ => true,
        }
    }
    let mut budget = NODE_CAP;
    walk(v, 0, &mut budget)
}

/// Reads `T` from an object, one level deep: when the whole does not parse,
/// each field is tried alone and only the fields that parse are kept. Nested
/// structs and lists do the same through their own `deserialize_with`, so
/// every node is read a bounded number of times.
fn salvage<T: DeserializeOwned + Default>(v: Value) -> T {
    if let Ok(t) = T::deserialize(&v) {
        return t;
    }
    let Value::Object(map) = v else {
        return T::default();
    };
    let mut kept = Map::new();
    for (k, x) in map {
        let one = Value::Object(Map::from_iter([(k, x)]));
        if T::deserialize(&one).is_ok() {
            if let Value::Object(one) = one {
                kept.extend(one);
            }
        }
    }
    T::deserialize(&Value::Object(kept)).unwrap_or_default()
}

/// A struct field read with [`salvage`]; anything but an object is the default.
fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(match Value::deserialize(d)? {
        v @ Value::Object(_) => salvage(v),
        _ => T::default(),
    })
}

/// An optional struct field: `None` unless an object was sent.
fn lenient_opt<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    Ok(match Value::deserialize(d)? {
        v @ Value::Object(_) => Some(salvage(v)),
        _ => None,
    })
}

/// A list field: at most [`LIST_CAP`] elements; an element that does not
/// parse is dropped, an object element is salvaged.
fn lenient_list<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let Value::Array(xs) = Value::deserialize(d)? else {
        return Ok(Vec::new());
    };
    Ok(xs
        .into_iter()
        .take(LIST_CAP)
        .filter_map(|x| match x {
            Value::Null => None,
            v @ Value::Object(_) => Some(salvage(v)),
            v => T::deserialize(&v).ok(),
        })
        .collect())
}

/// A string, or the string `field` of an object.
fn text_or_field<'de, D: Deserializer<'de>>(d: D, field: &str) -> Result<Option<String>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::String(s)) => Some(s),
        Some(Value::Object(map)) => map.get(field).and_then(Value::as_str).map(str::to_string),
        _ => None,
    })
}

fn agent_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    text_or_field(d, "agent")
}

fn end_kind<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    text_or_field(d, "kind")
}
