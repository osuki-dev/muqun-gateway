//! Goal-driven coordination over the existing task runtime. The coordinator
//! chooses its own work; execution observations never imply accepted quality.
pub(crate) mod admission;
pub(crate) mod attention;
pub(crate) mod bots;
pub(crate) mod candidates;
pub(crate) mod events;
pub(crate) mod handoff;
pub(crate) mod intake;
pub(crate) mod kernel;
mod locks;
mod pools;
pub(crate) mod quality;
pub mod router;
mod routes;
pub(crate) mod schedule;
pub(crate) mod scheduling;
pub(crate) mod settings;
pub(crate) mod store;
#[cfg(test)]
mod tests;
pub(crate) mod workspace;

use kernel::types::{Gates, Hold, Item, Outgoing, Requirement};
pub(crate) use routes::{mount, spawn_reconciler};
pub(crate) use store::{all_session_parents, record_session_parent, MIGRATION};
pub(crate) const CAPABILITY: &str = "agent_orchestration_preview_v1";
pub(crate) const POOL_CAPABILITY: &str = "agent_orchestration_pool_v1";
pub(crate) const ROUTER_CAPABILITY: &str = "agent_orchestration_router_v1";
pub(crate) const MODEL_LED_CAPABILITY: &str = "agent_orchestration_model_led_v1";
pub(crate) const SHEPHERD_V2_CAPABILITY: &str = "shepherd_orchestration_v2";
/// Any paired device may act on any run, and each committed change carries a
/// revision (`rev`).
pub(crate) const SHARED_CONTROL_CAPABILITY: &str = "agent_orchestration_shared_control_v1";
/// `subscribe_orchestrations` on the event socket: one `orchestration` frame
/// per committed change.
pub(crate) const EVENTS_CAPABILITY: &str = "agent_orchestration_events_v1";
/// Runs carry `attention`, the gateway's one-line status for them.
pub(crate) const ATTENTION_CAPABILITY: &str = "agent_orchestration_attention_v1";
/// `GET`/`PUT /api/orchestrations/settings` and the `orchestration.settings`
/// frame.
pub(crate) const SCOPED_POOLS_CAPABILITY: &str = "agent_orchestration_scoped_pools_v1";
pub(crate) const SETTINGS_CAPABILITY: &str = "agent_orchestration_settings_v1";
/// A start without `coordinator` is routed by the gateway (`routed`), and
/// `POST /api/orchestrations/{id}/requirement` hands a running run more work.
pub(crate) const INTAKE_CAPABILITY: &str = "agent_orchestration_intake_v1";
/// `GET`/`PUT /api/orchestrations/sessions/{asid}` and the
/// `orchestration.settings` frame that names a session.
pub(crate) const SESSION_SWITCH_CAPABILITY: &str = "agent_orchestration_session_switch_v1";
/// Pause, resume and the items' retry and skip; every command route honours
/// `client_ref`; `attention.actions` offers the step-2 actions.
pub(crate) const CONTROL_V2_CAPABILITY: &str = "agent_orchestration_control_v2";
/// The run view carries `hold`, `items`, `gates` and `requirements`.
pub(crate) const ITEMS_CAPABILITY: &str = "agent_orchestration_items_v1";

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewerSpec {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Start {
    client_ref: String,
    goal: String,
    cwd: String,
    coordinator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preferred_coordinator: Option<String>,
    model: Option<String>,
    variant: Option<String>,
    #[serde(default)]
    asid: Option<String>,
    #[serde(default)]
    attachments: Vec<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer: Option<ReviewerSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_review_rounds: Option<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) computer_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) mentions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) machine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auto_approve: Option<bool>,
    /// Ordered Strong Shepherd pool (Lead Architect + Reviewer tier) for same-tier quota rotation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) shepherd_pool: Vec<ReviewerSpec>,
    /// Ordered Fast / High-Quota Bot pool for delegated execution and Bot-tier quota rotation.
    #[serde(default, alias = "worker_pool", skip_serializing_if = "Vec::is_empty")]
    pub(crate) agent_pool: Vec<ReviewerSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auto_failover: Option<bool>,
    /// When explicitly `false`, the Lead Model orchestrates freely via MCP tools
    /// without Gateway forcing an automatic cold-start Reviewer after every turn.
    /// Defaults to `reviewer.is_some()` for backward compatibility with older Apps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auto_review: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub additions: usize,
    pub deletions: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineStep {
    pub kind: String,
    pub round: u8,
    pub title: String,
    pub detail: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub time_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityGateView {
    pub id: String,
    pub status: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFinding {
    pub severity: String,
    pub location: String,
    pub message: String,
}

/// Where a run stands, as `RunState.mao_phase` names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    #[default]
    Coding,
    Reviewing,
    ChangesRequested,
    Approved,
    Failed,
    Cancelled,
}

impl Phase {
    /// The phase named `name`; `None` for a name this build does not know.
    pub(crate) fn named(name: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(name.to_owned())).ok()
    }

    /// A stored phase, read leniently: one this build does not know reads as
    /// `Failed` -- over, so its sessions get no tools and the person decides
    /// -- rather than making the whole run unreadable.
    fn stored<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        Ok(Self::named(&name).unwrap_or(Self::Failed))
    }

    /// Whether a run in this phase is over: finished, failed or stopped.
    /// The one answer for the credentials of its sessions and for whether
    /// it is finished; every other phase is in progress.
    pub(crate) fn is_over(self) -> bool {
        match self {
            Self::Approved | Self::Failed | Self::Cancelled => true,
            Self::Coding | Self::Reviewing | Self::ChangesRequested => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunState {
    pub round: u8,
    pub max_rounds: u8,
    #[serde(deserialize_with = "Phase::stored")]
    pub(crate) mao_phase: Phase,
    pub accepted: bool,
    pub coder_asid: Option<String>,
    pub reviewer_asid: Option<String>,
    pub reviewer_task_id: Option<String>,
    pub base_commit: Option<String>,
    pub base_commits: std::collections::BTreeMap<String, String>,
    pub files: Vec<ChangedFile>,
    pub coder_summary: Option<String>,
    pub review_summary: Option<String>,
    pub verdict: Option<String>,
    pub findings: Vec<ReviewFinding>,
    pub steps: Vec<PipelineStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_coder: Option<ReviewerSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_reviewer: Option<ReviewerSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exhausted_candidates: Vec<String>,
    #[serde(default)]
    pub failover_count: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_coder_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_decision: Option<router::RouteDecision>,
    #[serde(default)]
    pub(crate) pool_settings_rev: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worker_statuses: Vec<router::CandidateStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_asid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor_summary: Option<String>,
    #[serde(default)]
    pub skip_review: bool,
    /// The `attention` as of the last commit. Only compared, never served:
    /// a pass that finds it changed commits, which publishes the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<AttentionMark>,
    // Step 2 on. Each is left out while empty or default, so a run stored
    // before reads back, and is written back, unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) items: Vec<Item>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub(crate) hold: Hold,
    #[serde(default, skip_serializing_if = "is_default")]
    pub(crate) gates: Gates,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) requirements: Vec<Requirement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) outbox: Vec<Outgoing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) lead_task_id: Option<String>,
    /// A run stored before runs filed their tasks, whose Lead task the
    /// start-up could not find: nothing drives it, the person stops it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) lead_lost: bool,
    /// When the run last ended (finished, approved, failed or stopped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ended_ms: Option<u64>,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// What of a run's `attention` a client shows: a change in either is a
/// change the run commits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionMark {
    pub state: String,
    pub line: String,
}

impl Default for RunState {
    fn default() -> Self {
        Self {
            round: 1,
            max_rounds: 2,
            mao_phase: Phase::Coding,
            accepted: false,
            coder_asid: None,
            reviewer_asid: None,
            reviewer_task_id: None,
            base_commit: None,
            base_commits: std::collections::BTreeMap::new(),
            files: Vec::new(),
            coder_summary: None,
            review_summary: None,
            verdict: None,
            findings: Vec::new(),
            steps: Vec::new(),
            active_coder: None,
            active_reviewer: None,
            exhausted_candidates: Vec::new(),
            failover_count: 0,
            original_coder_title: None,
            route_decision: None,
            pool_settings_rev: 0,
            worker_statuses: Vec::new(),
            advisor_agent: None,
            advisor_asid: None,
            advisor_task_id: None,
            advisor_summary: None,
            skip_review: false,
            attention: None,
            items: Vec::new(),
            hold: Hold::None,
            gates: Gates::default(),
            requirements: Vec::new(),
            outbox: Vec::new(),
            lead_task_id: None,
            lead_lost: false,
            ended_ms: None,
        }
    }
}

pub fn candidate_key(spec: &ReviewerSpec) -> String {
    format!(
        "{}|{}|{}|{}",
        spec.agent.trim().to_ascii_lowercase(),
        spec.model
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
        spec.variant
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
        spec.machine
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
    )
}

fn contains_http_429_token(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    (0..bytes.len().saturating_sub(2)).any(|at| {
        &bytes[at..at + 3] == b"429"
            && (at == 0 || (!bytes[at - 1].is_ascii_digit() && bytes[at - 1] != b':'))
            && bytes.get(at + 3).is_none_or(|next| !next.is_ascii_digit())
    })
}

pub fn candidate_display(spec: &ReviewerSpec) -> String {
    let mut out = spec.agent.clone();
    if let Some(model) = spec.model.as_deref().filter(|m| !m.trim().is_empty()) {
        out.push_str(" (");
        out.push_str(model.trim());
        if let Some(variant) = spec.variant.as_deref().filter(|v| !v.trim().is_empty()) {
            out.push_str(" · ");
            out.push_str(variant.trim());
        }
        out.push(')');
    }
    if let Some(machine) = spec.machine.as_deref().filter(|m| !m.trim().is_empty()) {
        out.push_str(" @ ");
        out.push_str(machine.trim());
    }
    out
}

pub fn is_quota_or_capacity_error(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if contains_http_429_token(&lower) {
        return true;
    }
    const PATTERNS: &[&str] = &[
        "rate limit",
        "rate_limit",
        "ratelimit",
        "too many requests",
        "http 429",
        "status 429",
        "error 429",
        "429 ",
        "quota",
        "insufficient_quota",
        "usage limit",
        "limit reached",
        "out of credits",
        "no credits",
        "credit balance",
        "credits exhausted",
        "exhausted",
        "spend limit",
        "spend control",
        "billing limit",
        "overloaded",
        "capacity exceeded",
        "at capacity",
        "try again later",
        "cooldown",
        "unknown model key model_placeholder_",
        "额度",
        "配额",
        "限流",
        "达到上限",
        "用量已满",
        "余额不足",
        "次數上限",
        "額度",
        "配額",
    ];
    PATTERNS
        .iter()
        .any(|needle| lower.contains(needle) || trimmed.contains(needle))
}

fn bare_model_name(model: &str) -> &str {
    model
        .rsplit_once('/')
        .map(|(_, tail)| tail)
        .unwrap_or(model)
        .trim()
}

fn provider_scoped_bucket(id: &str) -> Option<&'static str> {
    if id == "opencode-go" {
        Some("opencode-go")
    } else if id == "pi-deepseek" || id.starts_with("pi-deepseek-") {
        Some("deepseek")
    } else if id == "pi-openrouter" {
        Some("openrouter")
    } else if id == "pi-github-copilot" {
        Some("github-copilot")
    } else if id == "pi-openai-codex" {
        Some("openai-codex")
    } else if id == "pi-openai-chatgpt" {
        Some("openai-chatgpt")
    } else {
        None
    }
}

fn antigravity_bucket_group(id: &str) -> Option<&'static str> {
    if id == "antigravity-gemini" || id.starts_with("antigravity-gemini-") {
        Some("gemini")
    } else if id == "antigravity-3p"
        || id.starts_with("antigravity-3p-")
        || id.starts_with("antigravity-claude")
    {
        Some("3p")
    } else {
        None
    }
}

fn antigravity_model_group(model: &str) -> Option<&'static str> {
    let bare = bare_model_name(model).to_ascii_lowercase();
    if bare.starts_with("gemini") || bare.starts_with("orchestrator") {
        Some("gemini")
    } else if bare.starts_with("claude") || bare.starts_with("gpt") {
        Some("3p")
    } else {
        None
    }
}

pub(crate) fn grok_window_applies(window_id: &str, target_model: Option<&str>) -> bool {
    let wid = window_id.trim().to_ascii_lowercase();
    if !matches!(
        wid.as_str(),
        "grok-api" | "grok-auto" | "cursor-api" | "cursor-auto"
    ) {
        return true;
    }
    let Some(raw) = target_model.map(bare_model_name).filter(|m| !m.is_empty()) else {
        return true;
    };
    let bare = raw.to_ascii_lowercase();
    let is_auto = bare == "auto"
        || bare == "default"
        || bare.starts_with("auto[")
        || bare.starts_with("composer");
    if wid == "grok-auto" || wid == "cursor-auto" {
        is_auto
    } else {
        !is_auto
    }
}

pub(crate) fn is_grok_limit_bucket(id: &str) -> bool {
    id.eq_ignore_ascii_case("grok") || id.eq_ignore_ascii_case("cursor")
}

fn bucket_exhausted_reason(
    limit: &crate::agents::domain::account_limits::AccountLimit,
) -> Option<String> {
    bucket_exhausted_reason_for_model(limit, None)
}

fn bucket_exhausted_reason_for_model(
    limit: &crate::agents::domain::account_limits::AccountLimit,
    target_model: Option<&str>,
) -> Option<String> {
    if limit.spend_control_reached == Some(true) {
        return Some(
            limit
                .limit_reached_reason
                .clone()
                .unwrap_or_else(|| "spend control limit reached".into()),
        );
    }
    if let Some(reason) = limit
        .limit_reached_reason
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        return Some(reason.to_string());
    }
    if limit
        .individual_limit
        .as_ref()
        .and_then(|il| il.remaining_percent)
        .is_some_and(|pct| pct <= 0.5)
    {
        return Some("individual quota exhausted".into());
    }
    // Only treat missing extra credits as exhausted when the provider reports no
    // included rate windows at all (subscription accounts routinely have
    // `has_credits: false` for optional overage credits while included windows
    // still have remaining capacity).
    if limit.windows.is_empty()
        && limit
            .credits
            .as_ref()
            .is_some_and(|c| c.has_credits == Some(false) && c.unlimited != Some(true))
    {
        return Some("account credits exhausted".into());
    }
    let is_grok_bucket = is_grok_limit_bucket(&limit.id);
    for w in &limit.windows {
        if is_grok_bucket && !grok_window_applies(&w.id, target_model) {
            continue;
        }
        let label = w.label.as_deref().unwrap_or(&w.id);
        if w.remaining.is_some_and(|r| r <= 0.0) {
            return Some(format!("rate window `{label}` exhausted"));
        }
        if let (Some(used), Some(cap)) = (w.used, w.limit) {
            if cap > 0.0 && used >= cap {
                return Some(format!("rate window `{label}` reached 100%"));
            }
        }
        if w.unit.eq_ignore_ascii_case("percent") && w.used.is_some_and(|u| u >= 99.5) {
            return Some(format!("rate window `{label}` reached 100%"));
        }
    }
    None
}

/// Minimum remaining percentage `[0.0, 100.0]` across relevant rate windows for `target_model`.
/// Used during zero-config auto-discovery and fallback sorting so nearly-exhausted agents
/// (e.g. <= 5% left) are preserved rather than chosen ahead of healthy agents.
pub fn account_limits_min_remaining_pct(
    limits: &crate::agents::domain::account_limits::AccountLimits,
    target_model: Option<&str>,
) -> Option<f64> {
    if limits.status != "available" {
        return None;
    }
    let all_provider_scoped = !limits.limits.is_empty()
        && limits
            .limits
            .iter()
            .all(|l| provider_scoped_bucket(&l.id).is_some());
    let target_provider = target_model
        .and_then(|m| m.split_once('/'))
        .map(|(p, _)| p.trim())
        .filter(|p| !p.is_empty());
    if all_provider_scoped {
        let mut bucket_pcts = Vec::new();
        for limit in &limits.limits {
            if let Some(provider) = target_provider {
                if !provider_scoped_bucket(&limit.id)
                    .is_some_and(|p| p.eq_ignore_ascii_case(provider))
                {
                    continue;
                }
            }
            let mut bucket_min: Option<f64> = None;
            let mut observe_bucket = |pct: f64| {
                let clamped = pct.clamp(0.0, 100.0);
                bucket_min = Some(match bucket_min {
                    Some(cur) => cur.min(clamped),
                    None => clamped,
                });
            };
            if let Some(pct) = limit
                .individual_limit
                .as_ref()
                .and_then(|il| il.remaining_percent)
            {
                observe_bucket(pct);
            }
            for w in &limit.windows {
                if w.unit.eq_ignore_ascii_case("percent") {
                    if let Some(rem) = w.remaining {
                        observe_bucket(rem);
                    } else if let Some(used) = w.used {
                        observe_bucket(100.0 - used);
                    }
                } else if let (Some(rem), Some(cap)) = (w.remaining, w.limit) {
                    if cap > 0.0 {
                        observe_bucket((rem / cap) * 100.0);
                    }
                } else if let (Some(used), Some(cap)) = (w.used, w.limit) {
                    if cap > 0.0 {
                        observe_bucket(((cap - used) / cap) * 100.0);
                    }
                }
            }
            if let Some(pct) = bucket_min {
                bucket_pcts.push(pct);
            }
        }
        if bucket_pcts.is_empty() {
            return None;
        }
        let pct = if target_provider.is_none() {
            bucket_pcts.into_iter().reduce(f64::max)?
        } else {
            bucket_pcts.into_iter().reduce(f64::min)?
        };
        if target_provider.is_none() && pct <= 0.0 && limits.ordinary_usage_allowed == Some(true) {
            return None;
        }
        return Some(pct);
    }
    if limits.ordinary_usage_allowed == Some(false) {
        return Some(0.0);
    }
    let mut min_pct: Option<f64> = None;
    let mut observe = |pct: f64| {
        let clamped = pct.clamp(0.0, 100.0);
        min_pct = Some(match min_pct {
            Some(cur) => cur.min(clamped),
            None => clamped,
        });
    };
    for limit in &limits.limits {
        if let Some(group) = target_model.and_then(antigravity_model_group) {
            if let Some(bg) = antigravity_bucket_group(&limit.id) {
                if bg != group {
                    continue;
                }
            }
        }
        if let Some(pct) = limit
            .individual_limit
            .as_ref()
            .and_then(|il| il.remaining_percent)
        {
            observe(pct);
        }
        let is_grok_bucket = is_grok_limit_bucket(&limit.id);
        for w in &limit.windows {
            if is_grok_bucket && !grok_window_applies(&w.id, target_model) {
                continue;
            }
            if w.unit.eq_ignore_ascii_case("percent") {
                if let Some(rem) = w.remaining {
                    observe(rem);
                } else if let Some(used) = w.used {
                    observe(100.0 - used);
                }
            } else if let (Some(rem), Some(cap)) = (w.remaining, w.limit) {
                if cap > 0.0 {
                    observe((rem / cap) * 100.0);
                }
            } else if let (Some(used), Some(cap)) = (w.used, w.limit) {
                if cap > 0.0 {
                    observe(((cap - used) / cap) * 100.0);
                }
            }
        }
    }
    min_pct
}

pub fn is_account_limits_exhausted(
    limits: &crate::agents::domain::account_limits::AccountLimits,
    target_model: Option<&str>,
) -> Option<(String, bool)> {
    if limits.status != "available" {
        return None;
    }
    if !limits.limits.is_empty()
        && limits
            .limits
            .iter()
            .all(|l| provider_scoped_bucket(&l.id).is_some())
    {
        let target_provider = target_model
            .and_then(|m| m.split_once('/'))
            .map(|(p, _)| p.trim())
            .filter(|p| !p.is_empty());
        if let Some(provider) = target_provider {
            let matching: Vec<_> = limits
                .limits
                .iter()
                .filter(|l| {
                    provider_scoped_bucket(&l.id).is_some_and(|p| p.eq_ignore_ascii_case(provider))
                })
                .collect();
            if matching.is_empty() {
                return None;
            }
            let reasons: Vec<_> = matching
                .iter()
                .filter_map(|b| bucket_exhausted_reason(b))
                .collect();
            return (reasons.len() == matching.len())
                .then(|| reasons.into_iter().next())
                .flatten()
                .map(|first_reason| (first_reason, false));
        }
        if limits.ordinary_usage_allowed == Some(true) {
            return None;
        }
        let reasons: Vec<_> = limits
            .limits
            .iter()
            .filter_map(bucket_exhausted_reason)
            .collect();
        return (reasons.len() == limits.limits.len())
            .then(|| reasons.into_iter().next())
            .flatten()
            .map(|first_reason| (first_reason, true));
    }
    if limits.ordinary_usage_allowed == Some(false) {
        return Some(("account usage limit reached".into(), true));
    }
    if !limits.limits.is_empty()
        && limits
            .limits
            .iter()
            .all(|l| antigravity_bucket_group(&l.id).is_some())
    {
        if let Some(group) = target_model.and_then(antigravity_model_group) {
            let matching: Vec<_> = limits
                .limits
                .iter()
                .filter(|l| antigravity_bucket_group(&l.id) == Some(group))
                .collect();
            if matching.is_empty() {
                return None;
            }
            let reasons: Vec<_> = matching
                .iter()
                .filter_map(|b| bucket_exhausted_reason(b))
                .collect();
            return (reasons.len() == matching.len())
                .then(|| reasons.into_iter().next())
                .flatten()
                .map(|first_reason| (first_reason, false));
        }
        let reasons: Vec<_> = limits
            .limits
            .iter()
            .filter_map(bucket_exhausted_reason)
            .collect();
        return (reasons.len() == limits.limits.len())
            .then(|| reasons.into_iter().next())
            .flatten()
            .map(|first_reason| (first_reason, true));
    }
    let target_bare = target_model
        .map(bare_model_name)
        .filter(|m| !m.is_empty())
        .map(str::to_ascii_lowercase);
    for limit in &limits.limits {
        let model_scoped = limit
            .model_id
            .as_deref()
            .map(bare_model_name)
            .filter(|m| !m.is_empty());
        if let (Some(limit_model), Some(target)) = (model_scoped, target_bare.as_deref()) {
            let lm = limit_model.to_ascii_lowercase();
            if lm != target && !lm.contains(target) && !target.contains(&lm) {
                continue;
            }
        }
        let is_grok_split = is_grok_limit_bucket(&limit.id) && target_model.is_some();
        let agent_wide = model_scoped.is_none() && !is_grok_split;
        if let Some(reason) = bucket_exhausted_reason_for_model(limit, target_model) {
            return Some((reason, agent_wide));
        }
    }
    None
}

fn resolve_repo_root(
    dir: &std::path::Path,
    deadline: std::time::Instant,
) -> Option<std::path::PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    if dir.join(".git").exists() {
        return dir.canonicalize().ok().or_else(|| Some(dir.to_path_buf()));
    }
    let root = run_git_until(dir, &["rev-parse", "--show-toplevel"], deadline)?;
    let p = std::path::PathBuf::from(root.trim());
    p.is_dir().then(|| p.canonicalize().ok().unwrap_or(p))
}

fn push_unique_repo(repos: &mut Vec<std::path::PathBuf>, candidate: std::path::PathBuf) {
    if repos.len() < 8 && !repos.iter().any(|existing| existing == &candidate) {
        repos.push(candidate);
    }
}

/// The repositories `cwd` and the paths `goal` names are in, as `git` finds
/// them by `deadline`.
fn discover_git_repos(
    cwd: &str,
    goal: &str,
    deadline: std::time::Instant,
) -> Vec<std::path::PathBuf> {
    let mut repos = Vec::new();
    let trimmed = cwd.trim();
    if !trimmed.is_empty() {
        let base_dir = std::path::Path::new(trimmed);
        if let Some(root) = resolve_repo_root(base_dir, deadline) {
            push_unique_repo(&mut repos, root);
        }
        if base_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(base_dir) {
                let mut subdirs: Vec<std::path::PathBuf> = entries
                    .flatten()
                    .filter_map(|entry| {
                        let name = entry.file_name();
                        let name = name.to_str()?;
                        if name.starts_with('.') || matches!(name, "target" | "node_modules") {
                            return None;
                        }
                        let path = entry.path();
                        (path.is_dir() && path.join(".git").exists()).then_some(path)
                    })
                    .collect();
                subdirs.sort();
                for sub in subdirs.into_iter().take(24) {
                    if let Some(root) = resolve_repo_root(&sub, deadline) {
                        push_unique_repo(&mut repos, root);
                    }
                }
            }
        }
    }

    for token in goal.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '`'
            )
    }) {
        let cleaned = token.trim_end_matches(['.', ':', '!']);
        if cleaned.starts_with('/') && cleaned.len() > 1 {
            let p = std::path::Path::new(cleaned);
            if p.exists() {
                let target_dir = if p.is_file() {
                    p.parent().unwrap_or(p)
                } else {
                    p
                };
                if let Some(root) = resolve_repo_root(target_dir, deadline) {
                    push_unique_repo(&mut repos, root);
                }
            }
        }
    }

    repos
}

/// The run task `task` leads (its root task) and whether that run has
/// finished; `None` when it leads no run.
pub(crate) async fn run_led_by(
    state: &crate::AppState,
    task: &crate::tasks::domain::TaskId,
) -> Option<(String, bool)> {
    let run_id = state.tasks.run_of(task).await.ok()??;
    let run = store::read(&state.db, run_id).await.ok()??;
    (run.task_id.as_deref() == Some(task.0.as_str()))
        .then(|| (run.id.clone(), attention::finished(&run)))
}

/// How long one reading of a workspace's version may take before it counts
/// as unknown.
pub(crate) const FINGERPRINT_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// `git` in `dir` with `args`, its output if it succeeded by `deadline`; at
/// the deadline the child is killed and waited for, and the answer is none.
/// Neither the workspace's configuration nor the environment can run a
/// command through it or change what it prints: no hooks, no fsmonitor, no
/// system configuration, no inherited `GIT_*` setting (callers pass
/// `--no-ext-diff --no-textconv` to a diff). Its output is never waited for
/// past `deadline`, even when something it started keeps it open.
fn run_git_until(
    dir: &std::path::Path,
    args: &[&str],
    deadline: std::time::Instant,
) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    if std::time::Instant::now() >= deadline {
        return None;
    }
    let mut command = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    let mut child = command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-C",
        ])
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let (sent, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = sent.send(stdout.read_to_end(&mut out).map(|_| out));
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let left = deadline.saturating_duration_since(std::time::Instant::now());
    let out = output.recv_timeout(left).ok()?.ok()?;
    status?
        .success()
        .then(|| String::from_utf8_lossy(&out).into_owned())
}

/// How many nested repositories (submodules and repositories inside the
/// work) one fingerprint reads.
const FINGERPRINT_NESTED: usize = 32;

/// The version of the work in `repo_dir`: its commit, its staged and
/// unstaged changes, the content of its untracked files, and the same of
/// each repository nested in it one level deep (a submodule or a repository
/// inside the work). `None` (unknown, which equals nothing) when `repo_dir`
/// is not in a repository, any git call fails, a nested repository cannot
/// be read or has one nested in it again, or the reading is not done by
/// `deadline` (checked between files and between read chunks; the git
/// children are killed at it). A repository with no commit yet reads as
/// unborn.
pub fn repo_worktree_fingerprint(
    repo_dir: &std::path::Path,
    deadline: std::time::Instant,
) -> Option<String> {
    worktree_fingerprint(repo_dir, deadline, true)
}

fn worktree_fingerprint(
    repo_dir: &std::path::Path,
    deadline: std::time::Instant,
    outer: bool,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    let git = |args: &[&str]| run_git_until(repo_dir, args, deadline);
    let root = git(&["rev-parse", "--show-toplevel"])?;
    let root = std::path::PathBuf::from(root.trim());
    let head = match git(&["rev-parse", "--verify", "-q", "HEAD"]) {
        Some(head) => head,
        None if git(&["rev-list", "-n", "1", "--all"])?.trim().is_empty() => "unborn".into(),
        None => return None,
    };
    let status = git(&["status", "--porcelain"])?;
    let diff = git(&["diff", "--no-color", "--no-ext-diff", "--no-textconv"])?;
    let cached = git(&[
        "diff",
        "--cached",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
    ])?;
    let untracked = git(&[
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
        "--full-name",
    ])?;
    let index = git(&["ls-files", "-s", "-z", "--full-name"])?;
    // Submodules, and repositories inside the work (listed as `dir/`).
    let mut nested: Vec<&str> = index
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("160000 "))
        .filter_map(|entry| entry.split_once('\t').map(|(_, path)| path))
        .collect();
    nested.extend(
        untracked
            .split('\0')
            .filter(|name| name.ends_with('/'))
            .map(|name| name.trim_end_matches('/')),
    );
    if !nested.is_empty() && (!outer || nested.len() > FINGERPRINT_NESTED) {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(head.trim().as_bytes());
    hasher.update(b"\n--status--\n");
    hasher.update(status.as_bytes());
    hasher.update(b"\n--diff--\n");
    hasher.update(diff.as_bytes());
    hasher.update(b"\n--cached--\n");
    hasher.update(cached.as_bytes());
    hasher.update(b"\n--untracked--\n");
    let mut budget = FINGERPRINT_TOTAL_BYTES;
    for name in untracked
        .split('\0')
        .filter(|name| !name.is_empty() && !name.ends_with('/'))
    {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(untracked_entry(&root.join(name), &mut budget, deadline)?);
    }
    hasher.update(b"\n--nested--\n");
    for path in nested {
        let dir = root.join(path);
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        // A submodule never checked out has nothing to read; reading it
        // would read the outer repository instead.
        match std::fs::symlink_metadata(dir.join(".git")) {
            Err(_) => hasher.update(b"absent"),
            Ok(_) => hasher.update(worktree_fingerprint(&dir, deadline, false)?.as_bytes()),
        }
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// The most of one untracked file's content a fingerprint reads.
const FINGERPRINT_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// The most untracked content one fingerprint reads in all.
const FINGERPRINT_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
/// How much of a stamped file's head and of its tail is read.
const FINGERPRINT_STAMP_EDGE: u64 = 64 * 1024;
/// The least a stamped file uses of the budget, whatever was read of it.
const FINGERPRINT_STAMP_COST: u64 = 2 * FINGERPRINT_STAMP_EDGE;
/// The size of one read.
const FINGERPRINT_CHUNK: usize = 64 * 1024;

/// What an untracked path adds to a fingerprint, never following it nor
/// blocking on it: a regular file's content while it fits the budget,
/// else a stamp of it (see [`file_stamp`]); a symlink's link text; anything
/// else (a FIFO, a socket, a device, a directory) its type. `budget`
/// shrinks by what was read, and by at least a fixed amount per stamp.
/// `None` (unknown) past `deadline`, or where no stamp can be taken.
fn untracked_entry(
    path: &std::path::Path,
    budget: &mut u64,
    deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Some(b"gone".to_vec());
    };
    let kind = meta.file_type();
    if kind.is_symlink() {
        let target = std::fs::read_link(path).unwrap_or_default();
        return Some([b"link:".as_slice(), target.as_os_str().as_encoded_bytes()].concat());
    }
    if !kind.is_file() {
        return Some(format!("special:{}", type_name(&kind)).into_bytes());
    }
    let Some(mut file) = open_untracked(path) else {
        return file_stamp("unreadable", &meta, None, budget, deadline);
    };
    let meta = match file.metadata() {
        Ok(opened) if opened.is_file() => opened,
        // Replaced by something else since it was looked at.
        Ok(opened) => {
            return Some(format!("special:{}", type_name(&opened.file_type())).into_bytes())
        }
        Err(_) => return file_stamp("unreadable", &meta, None, budget, deadline),
    };
    if meta.len() > FINGERPRINT_FILE_BYTES || meta.len() > *budget {
        // With the budget spent nothing more is read: the stamp alone.
        let file = (*budget >= FINGERPRINT_STAMP_COST).then_some(&mut file);
        return file_stamp("large", &meta, file, budget, deadline);
    }
    let mut hasher = Sha256::new();
    match read_hashed(&mut file, FINGERPRINT_FILE_BYTES, &mut hasher, deadline)? {
        Ok(read) => {
            *budget = budget.saturating_sub(read);
            Some(hasher.finalize().to_vec())
        }
        Err(()) => file_stamp("unreadable", &meta, None, budget, deadline),
    }
}

/// The name of a type of file that is neither a regular file nor a
/// symlink.
fn type_name(kind: &std::fs::FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if kind.is_fifo() {
            return "fifo";
        }
        if kind.is_socket() {
            return "socket";
        }
        if kind.is_block_device() || kind.is_char_device() {
            return "device";
        }
    }
    if kind.is_dir() {
        "dir"
    } else {
        "other"
    }
}

/// The untracked file at `path` opened for reading without following a
/// symlink and without blocking on a FIFO put there meanwhile.
fn open_untracked(path: &std::path::Path) -> Option<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    options.open(path).ok()
}

/// Up to `limit` bytes of `file` from where it stands into `hasher`, in
/// chunks; how many were read, or `Err` on a read error. `None` past
/// `deadline`.
fn read_hashed(
    file: &mut std::fs::File,
    limit: u64,
    hasher: &mut sha2::Sha256,
    deadline: std::time::Instant,
) -> Option<Result<u64, ()>> {
    use sha2::Digest;
    use std::io::Read;
    let mut chunk = vec![0u8; FINGERPRINT_CHUNK];
    let mut read = 0u64;
    while read < limit {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        let want = (limit - read).min(FINGERPRINT_CHUNK as u64) as usize;
        match file.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&chunk[..n]);
                read += n as u64;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Some(Err(())),
        }
    }
    Some(Ok(read))
}

/// A file a fingerprint does not read whole, in a form its writer cannot
/// put back: its inode and change time (which moves on every content or
/// metadata change and cannot be set), its length and modification time,
/// and the hash of its first and last [`FINGERPRINT_STAMP_EDGE`] bytes
/// where it can be read. Uses up what it read of the budget, at least
/// [`FINGERPRINT_STAMP_COST`]. Without a change time (not unix) it is
/// unknown.
#[cfg(unix)]
fn file_stamp(
    marker: &str,
    meta: &std::fs::Metadata,
    file: Option<&mut std::fs::File>,
    budget: &mut u64,
    deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    use sha2::{Digest, Sha256};
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt;
    let mut stamp = format!(
        "{marker}:{}:{}:{}.{}:{}.{}",
        meta.ino(),
        meta.len(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.mtime(),
        meta.mtime_nsec()
    )
    .into_bytes();
    let mut hashed = 0;
    if let Some(file) = file {
        let mut hasher = Sha256::new();
        let tail = meta.len().saturating_sub(FINGERPRINT_STAMP_EDGE);
        let head = read_hashed(file, FINGERPRINT_STAMP_EDGE, &mut hasher, deadline)?;
        let tail = match file.seek(SeekFrom::Start(tail)) {
            Ok(_) => read_hashed(file, FINGERPRINT_STAMP_EDGE, &mut hasher, deadline)?,
            Err(_) => Err(()),
        };
        if let (Ok(head), Ok(tail)) = (head, tail) {
            hashed = head + tail;
            stamp.extend_from_slice(b":");
            stamp.extend_from_slice(&hasher.finalize());
        }
    }
    *budget = budget.saturating_sub(hashed.max(FINGERPRINT_STAMP_COST));
    Some(stamp)
}

#[cfg(not(unix))]
fn file_stamp(
    _marker: &str,
    _meta: &std::fs::Metadata,
    _file: Option<&mut std::fs::File>,
    _budget: &mut u64,
    _deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    None
}

/// The commits a run's work starts from: each repository's `HEAD`, and the
/// one of the repository `cwd` is in (else the first found).
#[derive(Clone, Debug, Default)]
pub(crate) struct Base {
    pub commits: std::collections::BTreeMap<String, String>,
    pub commit: Option<String>,
}

/// How long a start reads its workspace's base before it is left unknown.
#[cfg(not(test))]
const BASE_BOUND: std::time::Duration = FINGERPRINT_BOUND;
#[cfg(test)]
const BASE_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// [`Base`] of a start in `cwd`, read off the store's thread as a
/// fingerprint is (one reading per workspace, bounded): a reading that runs
/// out leaves the base unknown, and the run still starts.
pub(crate) async fn base_of(cwd: &str, goal: &str) -> Base {
    let Some(turn) = kernel::feed::workspace_turn(cwd, BASE_BOUND).await else {
        return Base::default();
    };
    let (cwd, goal) = (cwd.to_owned(), goal.to_owned());
    let deadline = std::time::Instant::now() + BASE_BOUND;
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        read_base(&cwd, &goal, deadline)
    })
    .await
    .unwrap_or_default()
}

fn read_base(cwd: &str, goal: &str, deadline: std::time::Instant) -> Base {
    let mut commits = std::collections::BTreeMap::new();
    for repo in discover_git_repos(cwd, goal, deadline) {
        if let Some(sha) = run_git_until(&repo, &["rev-parse", "--verify", "HEAD"], deadline) {
            let sha = sha.trim().to_string();
            if !sha.is_empty() {
                commits.insert(repo.to_string_lossy().into_owned(), sha);
            }
        }
    }
    let commit = resolve_repo_root(std::path::Path::new(cwd), deadline)
        .and_then(|root| commits.get(&root.display().to_string()).cloned())
        .or_else(|| commits.values().next().cloned());
    Base { commits, commit }
}

pub fn extract_timeline_evidence<'a, I>(parts: I) -> (Vec<ChangedFile>, String)
where
    I: IntoIterator<Item = &'a crate::agents::domain::timeline::AgentPart>,
{
    use crate::agents::domain::{AgentPart, ToolCallStatus};
    use std::collections::BTreeMap;

    let mut files_map: BTreeMap<String, ChangedFile> = BTreeMap::new();
    let mut tool_lines: Vec<String> = Vec::new();
    let mut diff_snippets: Vec<String> = Vec::new();
    let mut snippet_bytes = 0usize;

    for part in parts {
        match part {
            AgentPart::Tool(tc) => {
                if let Some(meta_files) = tc
                    .metadata
                    .as_ref()
                    .and_then(|m| m.get("files"))
                    .and_then(|v| v.as_array())
                {
                    for item in meta_files {
                        let Some(path) = item
                            .get("path")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let additions =
                            item.get("additions").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let deletions =
                            item.get("deletions").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let entry =
                            files_map
                                .entry(path.to_string())
                                .or_insert_with(|| ChangedFile {
                                    path: path.to_string(),
                                    additions: 0,
                                    deletions: 0,
                                });
                        entry.additions = entry.additions.max(additions);
                        entry.deletions = entry.deletions.max(deletions);

                        if snippet_bytes < 5000 {
                            if let Some(diff) = item.get("diff").and_then(|v| v.as_str()) {
                                let trimmed = diff.trim();
                                if !trimmed.is_empty() {
                                    let excerpt = concise_excerpt(trimmed, 1200);
                                    snippet_bytes += excerpt.len();
                                    diff_snippets.push(format!("--- {path}\n{excerpt}"));
                                }
                            }
                        }
                    }
                }

                if matches!(tc.state, ToolCallStatus::Completed | ToolCallStatus::Failed)
                    && tool_lines.len() < 24
                {
                    let status_label = match tc.state {
                        ToolCallStatus::Completed => "ok",
                        ToolCallStatus::Failed => "failed",
                        _ => "pending",
                    };
                    let cmd_or_title = tc
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("command").and_then(|v| v.as_str()))
                        .or_else(|| tc.input.get("command").and_then(|v| v.as_str()))
                        .or_else(|| tc.input.get("goal").and_then(|v| v.as_str()))
                        .or(tc.title.as_deref())
                        .unwrap_or("");
                    let exit_note = tc
                        .metadata
                        .as_ref()
                        .and_then(|m| m.get("exitCode").or_else(|| m.get("exit")))
                        .and_then(|v| v.as_i64())
                        .map(|code| format!(" exit={code}"))
                        .unwrap_or_default();
                    let out_str = tc
                        .output
                        .as_ref()
                        .and_then(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .or_else(|| Some(v.to_string()))
                        })
                        .unwrap_or_default();
                    let detail = concise_excerpt(cmd_or_title, 140);
                    let out_excerpt = if out_str.trim().is_empty() {
                        String::new()
                    } else {
                        format!(" => {}", concise_excerpt(out_str.trim(), 180))
                    };
                    tool_lines.push(format!(
                        "- {} [{}{}]{}{}",
                        tc.name,
                        status_label,
                        exit_note,
                        if detail.is_empty() {
                            String::new()
                        } else {
                            format!(": {detail}")
                        },
                        out_excerpt
                    ));
                }
            }
            AgentPart::Diff { file, diff } => {
                let file_clean = file.trim();
                if file_clean.is_empty() {
                    if diff_snippets.is_empty() && snippet_bytes < 5000 && !diff.trim().is_empty() {
                        let excerpt = concise_excerpt(diff.trim(), 1200);
                        snippet_bytes += excerpt.len();
                        diff_snippets.push(excerpt);
                    }
                    continue;
                }
                let mut additions = 0usize;
                let mut deletions = 0usize;
                for line in diff.lines() {
                    if line.starts_with("+++") || line.starts_with("---") {
                        continue;
                    }
                    if line.starts_with('+') {
                        additions += 1;
                    } else if line.starts_with('-') {
                        deletions += 1;
                    }
                }
                let entry =
                    files_map
                        .entry(file_clean.to_string())
                        .or_insert_with(|| ChangedFile {
                            path: file_clean.to_string(),
                            additions: 0,
                            deletions: 0,
                        });
                entry.additions = entry.additions.max(additions);
                entry.deletions = entry.deletions.max(deletions);
                if snippet_bytes < 5000 && !diff.trim().is_empty() {
                    let excerpt = concise_excerpt(diff.trim(), 1200);
                    snippet_bytes += excerpt.len();
                    diff_snippets.push(format!("--- {file_clean}\n{excerpt}"));
                }
            }
            AgentPart::Shell {
                command,
                status,
                exit,
                output,
                ..
            } if tool_lines.len() < 24 => {
                let exit_note = exit
                    .map(|code| format!(" exit={}", code as i64))
                    .unwrap_or_default();
                let out_excerpt = output
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" => {}", concise_excerpt(s, 180)))
                    .unwrap_or_default();
                tool_lines.push(format!(
                    "- shell [{}{}]: {}{}",
                    status,
                    exit_note,
                    concise_excerpt(command, 140),
                    out_excerpt
                ));
            }
            _ => {}
        }
    }

    let mut summary = String::new();
    if !tool_lines.is_empty() || !diff_snippets.is_empty() {
        summary.push_str("=== Session Tool & MCP Execution Evidence ===\n");
        if !tool_lines.is_empty() {
            summary.push_str(&tool_lines.join("\n"));
            summary.push('\n');
        }
        if !diff_snippets.is_empty() {
            summary.push_str("\nTool Diff Excerpt:\n");
            summary.push_str(&diff_snippets.join("\n"));
            summary.push('\n');
        }
    }
    let files: Vec<ChangedFile> = files_map.into_values().take(48).collect();
    (files, summary)
}

pub fn normalize_changed_path(cwd: &str, path: &str) -> String {
    let mut clean = path.trim().trim_start_matches("./");
    let base = cwd.trim().trim_end_matches(['/', '\\']);
    if !base.is_empty() {
        if let Some(rest) = clean.strip_prefix(base) {
            let stripped = rest.trim_start_matches(['/', '\\']);
            if !stripped.is_empty() {
                clean = stripped;
            }
        }
    }
    clean.trim_start_matches("./").to_string()
}

pub fn is_ephemeral_scratch_path(cwd: &str, raw_path: &str) -> bool {
    let norm = normalize_changed_path(cwd, raw_path);
    if norm.is_empty() {
        return true;
    }
    // Relative paths inside `cwd` are real workspace files even if `cwd` itself is under `/tmp`.
    if !norm.starts_with('/') && !norm.starts_with("~/") {
        return false;
    }
    let lower = norm.to_ascii_lowercase();
    const SCRATCH_PATTERNS: &[&str] = &[
        "/.gemini/",
        "/.claude/",
        "/.codex/",
        "/.cursor/",
        "/.opencode/",
        "/.cache/",
        "/.local/share/muqun-",
    ];
    if SCRATCH_PATTERNS.iter().any(|pat| lower.contains(pat)) {
        return true;
    }
    lower.starts_with("/tmp/")
        || lower.starts_with("/var/tmp/")
        || lower.starts_with("/private/tmp/")
}

pub fn merge_changed_files(cwd: &str, target: &mut Vec<ChangedFile>, incoming: Vec<ChangedFile>) {
    for item in incoming {
        if is_ephemeral_scratch_path(cwd, &item.path) {
            continue;
        }
        let norm = normalize_changed_path(cwd, &item.path);
        if norm.is_empty() {
            continue;
        }
        if let Some(existing) = target
            .iter_mut()
            .find(|f| normalize_changed_path(cwd, &f.path) == norm)
        {
            existing.additions = existing.additions.max(item.additions);
            existing.deletions = existing.deletions.max(item.deletions);
        } else {
            target.push(ChangedFile {
                path: norm,
                additions: item.additions,
                deletions: item.deletions,
            });
        }
    }
}

impl RunState {
    fn for_request(request: &Start, base: Base) -> Self {
        let now = crate::tasks::domain::now_ms();
        let Base {
            commits: base_commits,
            commit: base_commit,
        } = base;
        let active_coder = Some(ReviewerSpec {
            agent: request.coordinator.clone(),
            model: request.model.clone(),
            variant: request.variant.clone(),
            machine: request.machine.clone(),
        });
        let active_reviewer = request.reviewer.clone();
        let initial_step = PipelineStep {
            kind: "coding".into(),
            round: 1,
            title: format!("Coding #1 · {}", request.coordinator),
            detail: concise_excerpt(&request.goal, 180),
            status: "running".into(),
            asid: request.asid.clone(),
            task_id: None,
            time_ms: now,
        };
        Self {
            round: 1,
            max_rounds: request.max_review_rounds.unwrap_or(2).clamp(1, 5),
            mao_phase: Phase::Coding,
            accepted: false,
            coder_asid: request.asid.clone(),
            reviewer_asid: None,
            reviewer_task_id: None,
            base_commit,
            base_commits,
            files: Vec::new(),
            coder_summary: None,
            review_summary: None,
            verdict: None,
            findings: Vec::new(),
            steps: vec![initial_step],
            active_coder,
            active_reviewer,
            exhausted_candidates: Vec::new(),
            failover_count: 0,
            original_coder_title: None,
            ..Default::default()
        }
    }

    pub fn quality_gates(&self) -> Vec<QualityGateView> {
        let total_add: usize = self.files.iter().map(|f| f.additions).sum();
        let total_del: usize = self.files.iter().map(|f| f.deletions).sum();

        let coding = match self.mao_phase {
            Phase::Coding => QualityGateView {
                id: "coding".into(),
                status: "running".into(),
                detail: format!("Round #{}", self.round),
            },
            Phase::Failed => QualityGateView {
                id: "coding".into(),
                status: "failed".into(),
                detail: "Failed".into(),
            },
            Phase::Cancelled => QualityGateView {
                id: "coding".into(),
                status: "idle".into(),
                detail: "Cancelled".into(),
            },
            _ => QualityGateView {
                id: "coding".into(),
                status: "completed".into(),
                detail: "Completed".into(),
            },
        };

        let diff = if !self.files.is_empty() {
            QualityGateView {
                id: "changeset".into(),
                status: "completed".into(),
                detail: format!(
                    "{} file(s) (+{} -{})",
                    self.files.len(),
                    total_add,
                    total_del
                ),
            }
        } else if matches!(self.mao_phase, Phase::Reviewing | Phase::Approved) {
            QualityGateView {
                id: "changeset".into(),
                status: "completed".into(),
                detail: "Captured".into(),
            }
        } else {
            QualityGateView {
                id: "changeset".into(),
                status: "idle".into(),
                detail: "Pending".into(),
            }
        };

        let review = match self.mao_phase {
            Phase::Reviewing => QualityGateView {
                id: "review".into(),
                status: "running".into(),
                detail: format!("Round {}/{}", self.round, self.max_rounds),
            },
            Phase::Approved => QualityGateView {
                id: "review".into(),
                status: "completed".into(),
                detail: if self.verdict.as_deref() == Some("model_led") {
                    "Model-led".into()
                } else {
                    format!("Approved #{}", self.round)
                },
            },
            Phase::ChangesRequested => QualityGateView {
                id: "review".into(),
                status: "warning".into(),
                detail: format!("Changes requested #{}", self.round),
            },
            Phase::Coding if self.round > 1 => QualityGateView {
                id: "review".into(),
                status: "warning".into(),
                detail: format!("Rework #{}", self.round),
            },
            _ => QualityGateView {
                id: "review".into(),
                status: "idle".into(),
                detail: "Pending".into(),
            },
        };

        let quality = match self.mao_phase {
            Phase::Approved => QualityGateView {
                id: "quality".into(),
                status: "completed".into(),
                detail: "Passed".into(),
            },
            Phase::ChangesRequested => QualityGateView {
                id: "quality".into(),
                status: "warning".into(),
                detail: "Needs rework".into(),
            },
            Phase::Failed => QualityGateView {
                id: "quality".into(),
                status: "failed".into(),
                detail: "Failed".into(),
            },
            Phase::Cancelled => QualityGateView {
                id: "quality".into(),
                status: "idle".into(),
                detail: "Cancelled".into(),
            },
            _ => QualityGateView {
                id: "quality".into(),
                status: "idle".into(),
                detail: "Pending".into(),
            },
        };

        vec![coding, diff, review, quality]
    }
}

pub(crate) fn concise_excerpt(text: &str, max_chars: usize) -> String {
    let clean = text.trim();
    match clean.char_indices().nth(max_chars) {
        Some((idx, _)) => format!("{}…", clean[..idx].trim_end()),
        None => clean.to_string(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Run {
    pub(crate) id: String,
    pub(crate) owner: String,
    pub(crate) request: Start,
    pub(crate) created_ms: u64,
    pub(crate) task_id: Option<String>,
    #[serde(default)]
    pub(crate) state: RunState,
    /// Bumped by every committed change; orders what clients see.
    #[serde(default)]
    pub(crate) rev: u64,
}

/// A run committed a new revision. Called after its lock is released. Never
/// fails the write: with nobody listening it does nothing, and a send that
/// finds nobody is dropped.
async fn changed(state: &crate::AppState, run: &Run) {
    if state.orchestration_events.receiver_count() == 0 {
        return;
    }
    let view = routes::observe(state, run).await;
    let _ = state
        .orchestration_events
        .send(events::OrchestrationEvent::Updated(
            events::OrchestrationUpdated {
                run_id: run.id.clone(),
                rev: run.rev,
                view,
            },
        ));
}

/// Whether a session the run opens for itself (its Lead, every attempt of
/// its Lead, its review) stops asking for permission: the start's choice,
/// yes when it made none. With [`bot_auto_approve`], the one place the
/// sessions of a run take their permission from.
fn run_auto_approve(request: &Start) -> bool {
    request.auto_approve.unwrap_or(true)
}

/// Whether a Bot's session (one an agent delegates, every attempt of it
/// included) stops asking for permission: the gateway's setting for
/// sessions agents open.
pub(crate) fn bot_auto_approve(state: &crate::AppState) -> bool {
    state.config.allow_remote_auto_approve
}

impl Run {
    fn task_ref(&self) -> String {
        format!("orchestration:{}", self.id)
    }

    fn effective_coder(&self) -> ReviewerSpec {
        self.state
            .active_coder
            .clone()
            .unwrap_or_else(|| ReviewerSpec {
                agent: self.request.coordinator.clone(),
                model: self.request.model.clone(),
                variant: self.request.variant.clone(),
                machine: self.request.machine.clone(),
            })
    }

    fn effective_reviewer(&self) -> Option<ReviewerSpec> {
        self.state
            .active_reviewer
            .clone()
            .or_else(|| self.request.reviewer.clone())
    }

    fn lead_failover_pool(&self) -> &[ReviewerSpec] {
        if !self.request.shepherd_pool.is_empty() {
            &self.request.shepherd_pool
        } else {
            &self.request.agent_pool
        }
    }

    fn auto_failover_enabled(&self) -> bool {
        self.request.auto_failover.unwrap_or(
            !self.request.shepherd_pool.is_empty() || !self.request.agent_pool.is_empty(),
        )
    }

    fn auto_review_enabled(&self) -> bool {
        self.request
            .auto_review
            .unwrap_or(self.request.reviewer.is_some())
            && self.effective_reviewer().is_some()
    }

    fn coding_prompt(&self) -> String {
        self.request.goal.trim().to_string()
    }
}
