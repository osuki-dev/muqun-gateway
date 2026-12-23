use serde::{Deserialize, Serialize};

use super::{candidate_key, is_account_limits_exhausted, ReviewerSpec, Start};
use crate::tasks::domain::now_ms;
use crate::AppState;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateStatus {
    pub spec: ReviewerSpec,
    /// On the wire: `"healthy"`, `"exhausted"`, or `"unavailable"`. Read it
    /// through [`CandidateStatus::standing`], which also knows "low".
    pub health: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Live minimum remaining quota percentage `[0, 100]` when reported by `account_limits`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_pct: Option<u8>,
    /// When an exhausted candidate's quota window resets, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_ms: Option<u64>,
}

/// How usable a candidate is, best first.
///
/// The wire keeps the three strings every client knows (`"healthy"`,
/// `"exhausted"`, `"unavailable"`); `Low` is derived from a healthy entry's
/// remaining quota and is never written, so no client has to learn it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Health {
    Ok,
    Low,
    Exhausted,
    Unavailable,
}

/// Below this remaining quota a healthy candidate counts as low: still
/// usable, but taken after every candidate that is not.
pub(crate) const LOW_REMAINING_PCT: u8 = 5;

impl Health {
    pub(crate) fn is_usable(self) -> bool {
        matches!(self, Health::Ok | Health::Low)
    }
}

impl CandidateStatus {
    /// The candidate's health. Accepts the plan's `ok`/`low` words as well as
    /// the wire's; an unknown word fails closed (`Unavailable`).
    pub(crate) fn standing(&self) -> Health {
        match self.health.trim().to_ascii_lowercase().as_str() {
            "healthy" | "ok" => {
                if self
                    .remaining_pct
                    .is_some_and(|pct| pct < LOW_REMAINING_PCT)
                {
                    Health::Low
                } else {
                    Health::Ok
                }
            }
            "low" => Health::Low,
            "exhausted" => Health::Exhausted,
            _ => Health::Unavailable,
        }
    }

    pub(crate) fn is_usable(&self) -> bool {
        self.standing().is_usable()
    }
}

/// The status that speaks for `spec`: its own, else one probed for the
/// whole agent on the same computer (no model, no variant).
pub(crate) fn status_of<'h>(
    spec: &ReviewerSpec,
    health: &'h [CandidateStatus],
) -> Option<&'h CandidateStatus> {
    let key = candidate_key(spec);
    health
        .iter()
        .find(|c| candidate_key(&c.spec) == key)
        .or_else(|| {
            let agent_key = candidate_agent_key(spec);
            health.iter().find(|c| {
                c.spec.model.is_none()
                    && c.spec.variant.is_none()
                    && candidate_agent_key(&c.spec) == agent_key
            })
        })
}

/// Whether `exclude` names `spec`: by its candidate key, or by its bare agent
/// id (which leaves out every model of that agent).
pub(crate) fn is_excluded(spec: &ReviewerSpec, exclude: &[String]) -> bool {
    let key = candidate_key(spec);
    let agent = spec.agent.trim();
    exclude.iter().any(|e| {
        let e = e.trim();
        e.eq_ignore_ascii_case(&key) || e.eq_ignore_ascii_case(agent)
    })
}

/// The entries of `pool` that may be picked now, best first: every `Ok` entry
/// before every `Low` one, each group in pool order (the owner's order).
/// Excluded, exhausted and unavailable entries are left out, and so is an
/// entry no probe has reported on: missing health is never read as healthy.
/// Duplicates keep their first place.
///
/// Pure: everything it reads is an argument, so reviewer choice and named
/// Bots can order their own pools with it.
pub(crate) fn usable_in_order<'p>(
    pool: &'p [ReviewerSpec],
    health: &[CandidateStatus],
    exclude: &[String],
) -> Vec<&'p ReviewerSpec> {
    let mut seen: Vec<String> = Vec::new();
    let mut ranked: Vec<(Health, &'p ReviewerSpec)> = Vec::new();
    for spec in pool {
        if spec.agent.trim().is_empty() || is_excluded(spec, exclude) {
            continue;
        }
        let key = candidate_key(spec);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let Some(standing) = status_of(spec, health).map(CandidateStatus::standing) else {
            continue;
        };
        if standing.is_usable() {
            ranked.push((standing, spec));
        }
    }
    // Stable: pool order holds within each health class.
    ranked.sort_by_key(|(standing, _)| *standing);
    ranked.into_iter().map(|(_, spec)| spec).collect()
}

/// Ends the refusal reason of an agent with a remembered sign-in failure.
pub(crate) const NOT_SIGNED_IN: &str = "is not signed in on this computer";

/// The earliest known quota reset among the exhausted entries of `pool`.
pub(crate) fn earliest_reset(pool: &[ReviewerSpec], health: &[CandidateStatus]) -> Option<u64> {
    pool.iter()
        .filter_map(|spec| status_of(spec, health))
        .filter(|c| c.standing() == Health::Exhausted)
        .filter_map(|c| c.resets_at_ms)
        .min()
}

fn candidate_agent_key(spec: &ReviewerSpec) -> String {
    format!(
        "agent:{}|{}",
        spec.agent.trim().to_ascii_lowercase(),
        spec.machine
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    )
}

pub(super) fn mark_candidate_exhausted(
    exhausted: &mut Vec<String>,
    spec: &ReviewerSpec,
    agent_wide: bool,
) {
    let key = candidate_key(spec);
    if !exhausted.contains(&key) {
        exhausted.push(key);
    }
    if agent_wide || spec.model.is_none() {
        let akey = candidate_agent_key(spec);
        if !exhausted.contains(&akey) {
            exhausted.push(akey);
        }
    }
}

pub(super) fn is_candidate_exhausted(exhausted: &[String], spec: &ReviewerSpec) -> bool {
    let key = candidate_key(spec);
    let akey = candidate_agent_key(spec);
    if exhausted.contains(&key) || exhausted.contains(&akey) {
        return true;
    }
    if spec.model.is_none() {
        let agent_prefix = format!("{}|", spec.agent.trim().to_ascii_lowercase());
        let machine_suffix = format!(
            "|{}",
            spec.machine
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        );
        if exhausted
            .iter()
            .any(|e| e.starts_with(&agent_prefix) && e.ends_with(&machine_suffix))
        {
            return true;
        }
    }
    false
}

pub(super) fn is_self_machine(state: &AppState, machine: Option<&str>) -> bool {
    crate::fleet::manifest::is_self(
        machine,
        &state.config.server_id,
        &state.config.label,
        &state.peers.selectors(),
    )
}

pub(super) fn dispatch_cwd_for_machine(
    state: &AppState,
    local_cwd: &str,
    machine: Option<&str>,
    review_only: bool,
) -> Option<String> {
    if is_self_machine(state, machine) {
        return Some(local_cwd.to_string());
    }
    if review_only {
        // Remote Reviewer receives full diff/evidence in its prompt; let the peer
        // open in its own default/home directory so cross-OS paths never fail.
        return None;
    }
    if local_cwd.starts_with('~') {
        return Some(local_cwd.to_string());
    }
    if let Some(home) = dirs::home_dir().and_then(|h| h.canonicalize().ok()) {
        let canonical = std::path::Path::new(local_cwd)
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from(local_cwd));
        if let Ok(rel) = canonical.strip_prefix(&home) {
            let rel_str = rel.to_string_lossy();
            return Some(if rel_str.is_empty() {
                "~".to_string()
            } else {
                format!("~/{rel_str}")
            });
        }
    }
    None
}

fn peer_supports_isolated_session(agent: &str, manifest: Option<&serde_json::Value>) -> bool {
    if let Some(supported) = manifest
        .and_then(|m| m["agents"].as_array())
        .and_then(|agents| {
            agents.iter().find(|a| {
                a["id"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(agent))
            })
        })
        .and_then(|a| a["scopedSessionCredentials"].as_bool())
    {
        return supported;
    }
    // Older peers did not declare this capability. Preserve only their known
    // isolated-session adapters; newer adapters must advertise support.
    matches!(
        agent.trim().to_ascii_lowercase().as_str(),
        "claude" | "grok" | "cursor" | "antigravity" | "copilot" | "qoder" | "fx"
    )
}

/// Returns `Err((reason, agent_wide))` if the candidate is disconnected, missing
/// required MCP tools, or has exhausted its account/model rate window.
pub(super) async fn check_candidate_quota(
    state: &AppState,
    spec: &ReviewerSpec,
    require_mcp: bool,
) -> Result<(), (String, bool)> {
    if let Some(ref machine) = spec.machine {
        if !is_self_machine(state, Some(machine.as_str())) {
            let Some(peer) = state.peers.resolve(machine).await else {
                return Err((format!("computer `{machine}` is not linked"), true));
            };
            match state.peers.reachability(&peer, now_ms()) {
                Some(false) => {
                    return Err((format!("computer `{machine}` is unreachable"), true));
                }
                None => {
                    state.peers.refresh_later(state, peer.clone());
                }
                Some(true) => {}
            }
            let manifest = state.peers.manifest_of(&peer).await;
            if !peer_supports_isolated_session(&spec.agent, manifest.as_ref()) {
                return Err((
                    format!(
                        "agent `{}` cannot run isolated sessions on remote computer `{machine}`",
                        spec.agent
                    ),
                    true,
                ));
            }
            if let Some(manifest) = manifest {
                if let Some(agents) = manifest.get("agents").and_then(|v| v.as_array()) {
                    if !agents.is_empty()
                        && !agents.iter().any(|a| {
                            let id_ok = a
                                .get("id")
                                .and_then(|v| v.as_str())
                                .is_some_and(|id| id.eq_ignore_ascii_case(&spec.agent));
                            let status_ok = a
                                .get("status")
                                .and_then(|v| v.as_str())
                                .is_none_or(|st| matches!(st, "connected" | "reachable"));
                            id_ok && status_ok
                        })
                    {
                        return Err((
                            format!("agent `{}` is not available on `{machine}`", spec.agent),
                            true,
                        ));
                    }
                }
            }
            return Ok(());
        }
    }
    let Some(manager) = state
        .agent_runtime
        .request_manager_for_agent(&spec.agent)
        .await
    else {
        return Err((format!("agent `{}` is not connected", spec.agent), true));
    };
    if manager.agent().signin_failure().is_some() {
        // Skipped, and stays skipped: only a successful open or the person's
        // re-check (`POST /api/agents/{kind}/signin-check`) clears it.
        return Err((format!("{} {NOT_SIGNED_IN}", spec.agent), true));
    }
    if require_mcp
        && (!crate::mcp::inject::enabled(&state.config)
            || !manager.agent().supports_run_mcp_servers())
    {
        return Err((
            format!("agent `{}` has no Muqun MCP tools", spec.agent),
            true,
        ));
    }
    if let Ok(limits) = manager.account_limits(false).await {
        if let Some((reason, agent_wide)) =
            is_account_limits_exhausted(&limits, spec.model.as_deref())
        {
            return Err((reason, agent_wide));
        }
    }
    Ok(())
}

pub(super) fn fallback_preference_rank(agent: &str) -> u8 {
    match agent.to_ascii_lowercase().as_str() {
        "codex" => 0,
        "opencode" => 1,
        "antigravity" => 2,
        "claude" => 3,
        "grok" | "cursor" => 4,
        "copilot" => 5,
        "fx" => 6,
        "deepseek" => 7,
        "pi" => 8,
        "qoder" => 9,
        _ => 10,
    }
}

pub(super) async fn select_fallback_candidate(
    state: &AppState,
    pool: &[ReviewerSpec],
    exhausted: &[String],
    avoid_agent: Option<&str>,
    require_mcp: bool,
) -> Option<ReviewerSpec> {
    let dynamic_pool: Vec<ReviewerSpec>;
    let candidates: &[ReviewerSpec] = if !pool.is_empty() {
        pool
    } else {
        let mut ranked: Vec<(u8, u8, ReviewerSpec)> = Vec::new();
        for mgr in state.agent_runtime.all_managers().await {
            let kind = mgr.agent().kind().to_string();
            let low_quota_tier = match mgr.account_limits(false).await {
                Ok(limits) => match super::account_limits_min_remaining_pct(&limits, None) {
                    Some(pct) if pct < 5.0 => 1,
                    _ => 0,
                },
                Err(_) => 0,
            };
            ranked.push((
                low_quota_tier,
                fallback_preference_rank(&kind),
                ReviewerSpec {
                    agent: kind,
                    model: None,
                    variant: None,
                    machine: None,
                },
            ));
        }
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        dynamic_pool = ranked.into_iter().map(|(_, _, spec)| spec).collect();
        &dynamic_pool
    };

    for prefer_different in [true, false] {
        for candidate in candidates {
            let same_as_avoided =
                avoid_agent.is_some_and(|a| a.eq_ignore_ascii_case(candidate.agent.as_str()));
            if prefer_different && same_as_avoided {
                continue;
            }
            if !prefer_different && !same_as_avoided {
                continue;
            }
            if is_candidate_exhausted(exhausted, candidate) {
                continue;
            }
            if check_candidate_quota(state, candidate, require_mcp)
                .await
                .is_ok()
            {
                return Some(candidate.clone());
            }
        }
    }
    None
}

async fn candidate_remaining_pct(state: &AppState, spec: &ReviewerSpec) -> Option<u8> {
    if spec
        .machine
        .as_deref()
        .is_some_and(|m| !super::routes::is_self_machine(state, Some(m)))
    {
        return None;
    }
    let mgr = state
        .agent_runtime
        .request_manager_for_agent(&spec.agent)
        .await?;
    let limits = mgr.account_limits(false).await.ok()?;
    super::account_limits_min_remaining_pct(&limits, spec.model.as_deref())
        .map(|pct| pct.round().clamp(0.0, 100.0) as u8)
}

pub(super) async fn probe_specs(
    state: &AppState,
    specs: Vec<ReviewerSpec>,
    require_mcp: bool,
) -> Vec<CandidateStatus> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let remaining_pct = candidate_remaining_pct(state, &spec).await;
        match check_candidate_quota(state, &spec, require_mcp).await {
            Ok(()) => out.push(CandidateStatus {
                spec,
                health: "healthy".into(),
                reason: None,
                remaining_pct,
                resets_at_ms: None,
            }),
            Err((reason, _)) => {
                let health = if reason.contains("not connected")
                    || reason.contains("no Muqun MCP")
                    || reason.contains(NOT_SIGNED_IN)
                {
                    "unavailable"
                } else {
                    "exhausted"
                };
                out.push(CandidateStatus {
                    spec,
                    health: health.into(),
                    reason: Some(reason),
                    remaining_pct,
                    resets_at_ms: None,
                });
            }
        }
    }
    out
}

/// Probe live health and real-time account quotas for the Lead Shepherd tier
/// (`shepherd_pool` when configured, else `agent_pool` / auto-discovered connected agents).
pub(super) async fn probe_pool(
    state: &AppState,
    request: &Start,
    require_mcp: bool,
) -> Vec<CandidateStatus> {
    let mut specs: Vec<ReviewerSpec> = Vec::new();
    let mut push_unique = |spec: ReviewerSpec| {
        let key = candidate_key(&spec);
        if !specs.iter().any(|s| candidate_key(s) == key) {
            specs.push(spec);
        }
    };

    let configured_lead_pool = if !request.shepherd_pool.is_empty() {
        &request.shepherd_pool
    } else {
        &request.agent_pool
    };
    for item in configured_lead_pool {
        if !item.agent.trim().is_empty() {
            push_unique(item.clone());
        }
    }
    if configured_lead_pool.is_empty() {
        push_unique(ReviewerSpec {
            agent: request.coordinator.clone(),
            model: request.model.clone(),
            variant: request.variant.clone(),
            machine: request.machine.clone(),
        });
    }
    if request.shepherd_pool.is_empty() {
        if let Some(ref rev) = request.reviewer {
            push_unique(rev.clone());
        }
    }
    if configured_lead_pool.is_empty() {
        let mut discovered: Vec<(u8, u8, String)> = Vec::new();
        for mgr in state.agent_runtime.all_managers().await {
            let kind = mgr.agent().kind().to_string();
            let low_quota_tier = match mgr.account_limits(false).await {
                Ok(limits) => match super::account_limits_min_remaining_pct(&limits, None) {
                    Some(pct) if pct < 5.0 => 1,
                    _ => 0,
                },
                Err(_) => 0,
            };
            let rank = super::routes::fallback_preference_rank(&kind);
            discovered.push((low_quota_tier, rank, kind));
        }
        discovered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, kind) in discovered {
            push_unique(ReviewerSpec {
                agent: kind,
                model: None,
                variant: None,
                machine: None,
            });
        }
    }
    let agents_with_concrete_model: std::collections::HashSet<String> = specs
        .iter()
        .filter(|s| s.model.is_some() || s.variant.is_some())
        .map(|s| s.agent.to_ascii_lowercase())
        .collect();
    specs.retain(|s| {
        s.model.is_some()
            || s.variant.is_some()
            || s.machine.is_some()
            || !agents_with_concrete_model.contains(&s.agent.to_ascii_lowercase())
    });

    probe_specs(state, specs, require_mcp).await
}

/// Probe live health and remaining quota % for the fast Bot pool
/// (`request.agent_pool` when configured, else the connected agents found).
pub(super) async fn probe_worker_pool(state: &AppState, request: &Start) -> Vec<CandidateStatus> {
    fn push_unique(specs: &mut Vec<ReviewerSpec>, spec: ReviewerSpec) {
        let key = candidate_key(&spec);
        if !specs.iter().any(|s| candidate_key(s) == key) {
            specs.push(spec);
        }
    }
    let mut specs: Vec<ReviewerSpec> = Vec::new();
    for item in &request.agent_pool {
        if !item.agent.trim().is_empty() {
            push_unique(&mut specs, item.clone());
        }
    }
    if specs.is_empty() {
        let mut discovered: Vec<(u8, u8, String)> = Vec::new();
        for mgr in state.agent_runtime.all_managers().await {
            let kind = mgr.agent().kind().to_string();
            let low_quota_tier = match mgr.account_limits(false).await {
                Ok(limits) => match super::account_limits_min_remaining_pct(&limits, None) {
                    Some(pct) if pct < 5.0 => 1,
                    _ => 0,
                },
                Err(_) => 0,
            };
            let rank = super::routes::fallback_preference_rank(&kind);
            discovered.push((low_quota_tier, rank, kind));
        }
        discovered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, _, kind) in discovered {
            push_unique(
                &mut specs,
                ReviewerSpec {
                    agent: kind,
                    model: None,
                    variant: None,
                    machine: None,
                },
            );
        }
    }
    // A Bot does not need Muqun MCP tools unless it delegates further.
    probe_specs(state, specs, false).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn remote_candidates_follow_declared_isolation_and_preserve_legacy_peers() {
        use crate::fleet::peers::Peer;
        use serde_json::json;
        for (agent, capability, status, allowed) in [
            ("pi", Some(true), "connected", true),
            ("new-provider", Some(true), "reachable", true),
            ("fx", Some(false), "connected", false),
            ("pi", Some(true), "offline", false),
            ("fx", None, "reachable", true),
            ("pi", None, "connected", false),
        ] {
            let state = crate::test_state("synthetic-admin", Vec::new());
            let now = now_ms();
            let mut entry = json!({"id": agent, "status": status, "features": {}});
            if let Some(capability) = capability {
                entry["features"]["scopedSessionCredentials"] = capability.into();
            }
            // Exercise the same capability projection cached from /fleet/self.
            let manifest = crate::fleet::manifest::compact_json(json!({"agents": [entry]}));
            state
                .peers
                .store_for_test(Peer {
                    peer_id: "p_isolation".into(),
                    server_id: "remote-isolation".into(),
                    name: "remote-isolation".into(),
                    url: "http://127.0.0.1:1".into(),
                    token: "synthetic-peer".into(),
                    device_id: "synthetic-device".into(),
                    transport_key: None,
                    transport_min_version: 1,
                    added_ms: now,
                    last_seen_ms: Some(now),
                    capabilities: vec![],
                    manifest: Some(manifest),
                    unauthorized: false,
                })
                .await;
            let spec = ReviewerSpec {
                agent: agent.into(),
                model: None,
                variant: None,
                machine: Some("remote-isolation".into()),
            };
            assert_eq!(
                check_candidate_quota(&state, &spec, true).await.is_ok(),
                allowed,
                "{agent} {capability:?} {status}"
            );
        }
    }
    use crate::agents::domain::{
        AgentCatalog, AgentProject, AgentSessionInfo, FormRequest, ModelRef, PermissionDecision,
        PermissionRequest, SessionQuery, TimelineItem,
    };
    use crate::agents::ports::agent::{AgentFuture, AgentPort, FileDiffItem};
    use crate::test_support::{test_state, FakeAgent};

    /// A [`FakeAgent`] that remembers a failed sign-in, as an adapter does,
    /// and counts how often it was told to forget it.
    struct SignedOut(FakeAgent, Arc<SignIn>);

    #[derive(Default)]
    struct SignIn {
        failure: std::sync::Mutex<Option<u64>>,
        forgets: std::sync::atomic::AtomicUsize,
    }

    impl AgentPort for SignedOut {
        fn kind(&self) -> &'static str {
            self.0.kind()
        }
        fn signin_failure(&self) -> Option<u64> {
            *self.1.failure.lock().unwrap()
        }
        fn forget_signin_failure(&self) {
            self.1
                .forgets
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self.1.failure.lock().unwrap() = None;
        }
        fn probe(&self) -> AgentFuture<'_, bool> {
            self.0.probe()
        }
        fn list_projects(&self) -> AgentFuture<'_, Vec<AgentProject>> {
            self.0.list_projects()
        }
        fn list_sessions<'a>(
            &'a self,
            query: &'a SessionQuery,
        ) -> AgentFuture<'a, Vec<AgentSessionInfo>> {
            self.0.list_sessions(query)
        }
        fn create_session<'a>(
            &'a self,
            directory: Option<&'a str>,
            model: Option<&'a ModelRef>,
            mode: Option<&'a str>,
        ) -> AgentFuture<'a, AgentSessionInfo> {
            self.0.create_session(directory, model, mode)
        }
        fn get_session<'a>(&'a self, id: &'a str) -> AgentFuture<'a, AgentSessionInfo> {
            self.0.get_session(id)
        }
        fn send_prompt<'a>(
            &'a self,
            id: &'a str,
            text: &'a str,
            attachments: &'a [String],
            delivery: Option<&'a str>,
        ) -> AgentFuture<'a, ()> {
            self.0.send_prompt(id, text, attachments, delivery)
        }
        fn revert_session<'a>(&'a self, id: &'a str, message: &'a str) -> AgentFuture<'a, ()> {
            self.0.revert_session(id, message)
        }
        fn interrupt<'a>(&'a self, id: &'a str) -> AgentFuture<'a, ()> {
            self.0.interrupt(id)
        }
        fn switch_model<'a>(&'a self, id: &'a str, model: &'a ModelRef) -> AgentFuture<'a, ()> {
            self.0.switch_model(id, model)
        }
        fn switch_mode<'a>(&'a self, id: &'a str, mode: &'a str) -> AgentFuture<'a, ()> {
            self.0.switch_mode(id, mode)
        }
        fn find_files<'a>(
            &'a self,
            query: &'a str,
            limit: usize,
            directory: Option<&'a str>,
        ) -> AgentFuture<'a, Vec<serde_json::Value>> {
            self.0.find_files(query, limit, directory)
        }
        fn reply_permission<'a>(
            &'a self,
            id: &'a str,
            request: &'a str,
            decision: PermissionDecision,
            message: Option<&'a str>,
        ) -> AgentFuture<'a, ()> {
            self.0.reply_permission(id, request, decision, message)
        }
        fn reply_form<'a>(
            &'a self,
            id: &'a str,
            form: &'a str,
            answers: serde_json::Value,
        ) -> AgentFuture<'a, ()> {
            self.0.reply_form(id, form, answers)
        }
        fn get_catalog<'a>(&'a self, directory: Option<&'a str>) -> AgentFuture<'a, AgentCatalog> {
            self.0.get_catalog(directory)
        }
        fn get_vcs_diff<'a>(
            &'a self,
            id: &'a str,
            mode: &'a str,
        ) -> AgentFuture<'a, Vec<FileDiffItem>> {
            self.0.get_vcs_diff(id, mode)
        }
        fn get_pending_permissions<'a>(
            &'a self,
            id: &'a str,
        ) -> AgentFuture<'a, Vec<PermissionRequest>> {
            self.0.get_pending_permissions(id)
        }
        fn get_pending_forms<'a>(&'a self, id: &'a str) -> AgentFuture<'a, Vec<FormRequest>> {
            self.0.get_pending_forms(id)
        }
        fn get_timeline<'a>(
            &'a self,
            id: &'a str,
            limit: usize,
        ) -> AgentFuture<'a, Vec<TimelineItem>> {
            self.0.get_timeline(id, limit)
        }
    }

    #[tokio::test]
    async fn an_agent_that_is_not_signed_in_is_not_healthy() {
        let state = test_state("admin", vec![]);
        let signin = Arc::new(SignIn::default());
        *signin.failure.lock().unwrap() = Some(1);
        let agent = SignedOut(FakeAgent::new("claude"), signin.clone());
        let manager = crate::agents::manager::AgentManager::for_test(Arc::new(agent));
        state.agent_runtime.attach_for_test(Arc::new(manager)).await;
        let pool = vec![ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        }];
        let pools = crate::orchestration::handoff::Pools {
            strong: pool.clone(),
            fast: vec![],
        };
        for _ in 0..2 {
            let health = probe_specs(&state, pool.clone(), false).await;
            assert_eq!(health[0].health, "unavailable");
            assert_eq!(
                crate::orchestration::handoff::next_candidate(
                    &pools,
                    &health,
                    crate::orchestration::kernel::types::Tier::Strong,
                    &[]
                ),
                crate::orchestration::kernel::types::Choice::NeedsPerson
            );
        }
        // Probing and choosing never clear the remembered failure.
        assert_eq!(signin.forgets.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(*signin.failure.lock().unwrap(), Some(1));
    }
}
