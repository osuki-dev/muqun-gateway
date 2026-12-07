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
    pub role: String,
    pub title: String,
    /// The task's state.
    pub state: String,
    pub status: MaoItemStatus,
    pub agent: Option<MaoAgentSpec>,
    pub attempt: u32,
    pub attempts: Vec<MaoAttempt>,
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

/// Reads the step-2 parts of a run view. Never fails: each top-level key,
/// each item and each requirement is read on its own, `null` is the same as
/// absent, and a field of the wrong type falls back to its default without
/// losing its siblings. A missing hold reads as `none`, a missing gate as
/// `pending`.
pub fn parse_v2(view: &Value) -> MaoV2 {
    let key = |k: &str| view.get(k).filter(|v| !v.is_null());
    let mut hold: MaoHold = key("hold").map(salvage).unwrap_or_default();
    if hold.kind.is_empty() {
        hold.kind = "none".into();
    }
    let mut gates: MaoGates = key("gates").map(salvage).unwrap_or_default();
    for status in [&mut gates.verification, &mut gates.review] {
        if status.is_empty() {
            *status = "pending".into();
        }
    }
    MaoV2 {
        hold,
        items: list(key("items")),
        gates,
        requirements: list(key("requirements")),
    }
}

/// `MaoRun.v2` as stored in the runs file: read like a view, so a file
/// written by another version never fails to load.
pub(super) fn lenient_v2<'de, D: Deserializer<'de>>(d: D) -> Result<MaoV2, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(parse_v2(&value))
}

fn list<T: DeserializeOwned + Default>(v: Option<&Value>) -> Vec<T> {
    v.and_then(Value::as_array)
        .map(|xs| xs.iter().filter(|x| x.is_object()).map(salvage).collect())
        .unwrap_or_default()
}

/// Reads `T` from `v`, dropping only the parts that do not fit.
fn salvage<T: DeserializeOwned + Default>(v: &Value) -> T {
    let v = strip_nulls(v);
    if let Ok(t) = T::deserialize(&v) {
        return t;
    }
    let fits = |c: &Value| T::deserialize(c).is_ok();
    prune(v, &|x| x, &fits)
        .and_then(|kept| T::deserialize(&kept).ok())
        .unwrap_or_default()
}

/// Keeps the largest part of `v` that still parses once `wrap` puts it back
/// at its place in a minimal value: an object loses its bad keys, an array
/// its bad elements, a bad scalar is dropped. Every view type defaults its
/// missing fields, so a minimal value parses.
fn prune(v: Value, wrap: &dyn Fn(Value) -> Value, fits: &dyn Fn(&Value) -> bool) -> Option<Value> {
    if fits(&wrap(v.clone())) {
        return Some(v);
    }
    let kept = match v {
        Value::Object(map) => {
            let mut kept = Map::new();
            for (k, x) in map {
                let at = |y: Value| wrap(Value::Object(Map::from_iter([(k.clone(), y)])));
                if let Some(y) = prune(x, &at, fits) {
                    kept.insert(k, y);
                }
            }
            Value::Object(kept)
        }
        Value::Array(xs) => Value::Array(
            xs.into_iter()
                .filter_map(|x| prune(x, &|y| wrap(Value::Array(vec![y])), fits))
                .collect(),
        ),
        _ => return None,
    };
    fits(&wrap(kept.clone())).then_some(kept)
}

fn strip_nulls(v: &Value) -> Value {
    match v {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(_, x)| !x.is_null())
                .map(|(k, x)| (k.clone(), strip_nulls(x)))
                .collect(),
        ),
        Value::Array(xs) => Value::Array(
            xs.iter()
                .filter(|x| !x.is_null())
                .map(strip_nulls)
                .collect(),
        ),
        other => other.clone(),
    }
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
