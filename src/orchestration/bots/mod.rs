#![allow(dead_code)]
//! Named Bots: agent profiles the person defines (a name, a role, a model
//! and fallback models) and keeps in the gateway, so every paired device
//! sees and edits the same list. A Bot's identity is its id; everything
//! that belongs to a model (quota, exclusion, reviewer independence) stays
//! keyed by `candidate_key` of its spec.
//!
//! Role text is the person's data: it is stored and sent to agents, never
//! logged.

pub(crate) mod runtime;
pub(crate) mod store;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

use super::candidates::CandidateStatus;
use super::handoff::Pools;
use super::kernel::types::Tier;
use super::{candidate_display, candidate_key, ReviewerSpec};

pub const BOTS_CAPABILITY: &str = "agent_orchestration_bots_v1";
pub const BOT_SESSIONS_CAPABILITY: &str = "agent_orchestration_bot_sessions_v1";
pub(crate) const MAX_BOTS: usize = 32;
pub(crate) const MAX_NAME_CHARS: usize = 40;
pub(crate) const MAX_ROLE_CHARS: usize = 2000;
pub(crate) const MAX_FALLBACK: usize = 4;
/// Starts the one paragraph that tells an agent which Bot it is. The served
/// transcript cuts it again (`tasks::transcript`).
pub(crate) const BOT_ROLE_PREFIX: &str = "Bot role — ";
/// Starts the one paragraph that lists the named Bots to a Lead. The served
/// transcript cuts it again (`tasks::transcript`).
pub(crate) const BOT_LIST_PREFIX: &str = "Named Bots — ";
/// The key of the per-session instruction that carries a Bot's role.
pub(crate) const BOT_INSTRUCTION_KEY: &str = "muqun-bot";
/// The longest role line a briefing shows per Bot, in characters.
const ROLE_LINE_CHARS: usize = 80;

/// One Bot as a Lead's briefing shows it: its own name and role, the quota
/// of the model it runs on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BotEntry {
    pub name: String,
    pub role_line: String,
    pub spec: ReviewerSpec,
    /// The model's `CandidateStatus.health`, or `"unknown"` when unprobed.
    pub health: String,
    pub remaining_pct: Option<u8>,
}

/// A Bot as clients see it (no `updated_by`, like the settings).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Bot {
    pub id: String,
    pub name: String,
    pub role: String,
    pub spec: ReviewerSpec,
    pub fallback: Vec<ReviewerSpec>,
    pub rev: u64,
    pub updated_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_asid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backing_asids: Vec<String>,
}

/// What a piece of work records about the Bot doing it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct BotRef {
    pub id: String,
    pub name: String,
}

/// A `POST /api/orchestrations/bots` body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewBot {
    pub name: String,
    #[serde(default)]
    pub role: String,
    pub spec: ReviewerSpec,
    #[serde(default)]
    pub fallback: Vec<ReviewerSpec>,
}

/// A `PUT /api/orchestrations/bots/{id}` body: an absent field is left as
/// stored. With `base_rev` the write applies only to that revision.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BotPatch {
    pub name: Option<String>,
    pub role: Option<String>,
    pub spec: Option<ReviewerSpec>,
    pub fallback: Option<Vec<ReviewerSpec>>,
    pub base_rev: Option<u64>,
}

/// A `POST /api/orchestrations/bots/{id}/delete` body.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeleteBody {
    pub base_rev: Option<u64>,
}

/// Which rule a body broke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Invalid {
    Name,
    NameReserved,
    Role,
    Spec,
    Fallback,
}

impl Invalid {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Invalid::Name => "invalid_name",
            Invalid::NameReserved => "name_reserved",
            Invalid::Role => "invalid_role",
            Invalid::Spec => "invalid_spec",
            Invalid::Fallback => "invalid_fallback",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Invalid::Name => "A Bot's name has 1 to 40 characters and no control characters",
            Invalid::NameReserved => "That name is reserved for anonymous Bots",
            Invalid::Role => "A Bot's role has at most 2000 characters",
            Invalid::Spec => {
                "A Bot's model names an agent and only agent, model, variant and machine"
            }
            Invalid::Fallback => "A Bot has at most 4 fallback models, each naming an agent",
        }
    }
}

impl Bot {
    pub(crate) fn as_ref(&self) -> BotRef {
        BotRef {
            id: self.id.clone(),
            name: self.name.clone(),
        }
    }
}

/// The key two names are the same Bot by: trimmed, Unicode lowercase (no
/// normalization form is applied, so a precomposed and a decomposed accent
/// are two names).
pub(crate) fn name_key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Whether `key` has the shape of a Bot id: `b_` and 32 lowercase hex.
fn is_id_shaped(key: &str) -> bool {
    key.strip_prefix("b_").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn normalize_name(name: &str) -> Result<String, Invalid> {
    let name = name.trim();
    let chars = name.chars().count();
    if chars == 0 || chars > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return Err(Invalid::Name);
    }
    let key = name_key(name);
    if key == "bot" {
        return Err(Invalid::NameReserved);
    }
    // Compared in lowercase so that `resolve` (an id first, then a name)
    // can never meet a name that reads as an id.
    if is_id_shaped(&key) {
        return Err(Invalid::Name);
    }
    Ok(name.to_owned())
}

fn normalize_role(role: &str) -> Result<String, Invalid> {
    let role = role.trim();
    if role.chars().count() > MAX_ROLE_CHARS
        || role
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err(Invalid::Role);
    }
    Ok(role.to_owned())
}

/// Every field passes the check a start request's pools pass.
fn valid_spec(spec: &ReviewerSpec) -> bool {
    use crate::tasks::service::valid_name;
    valid_name(&spec.agent)
        && spec.model.as_deref().is_none_or(valid_name)
        && spec.variant.as_deref().is_none_or(valid_name)
        && spec.machine.as_deref().is_none_or(valid_name)
}

/// `fallback` without the entries that repeat `spec`'s model or an earlier
/// entry's (by `candidate_key`).
pub(super) fn distinct_fallback(
    spec: &ReviewerSpec,
    fallback: Vec<ReviewerSpec>,
) -> Vec<ReviewerSpec> {
    let mut seen = vec![candidate_key(spec)];
    fallback
        .into_iter()
        .filter(|entry| {
            let key = candidate_key(entry);
            let new = !seen.contains(&key);
            if new {
                seen.push(key);
            }
            new
        })
        .collect()
}

/// Each entry valid; at most [`MAX_FALLBACK`] once repeats are dropped.
fn normalize_fallback(
    spec: Option<&ReviewerSpec>,
    fallback: Vec<ReviewerSpec>,
) -> Result<Vec<ReviewerSpec>, Invalid> {
    if !fallback.iter().all(valid_spec) {
        return Err(Invalid::Fallback);
    }
    let fallback = match spec {
        Some(spec) => distinct_fallback(spec, fallback),
        None => fallback,
    };
    // Without the spec (a patch that keeps the stored one) repeats among the
    // entries still count once.
    let distinct = {
        let mut keys: Vec<String> = fallback.iter().map(candidate_key).collect();
        keys.sort();
        keys.dedup();
        keys.len()
    };
    if distinct > MAX_FALLBACK {
        return Err(Invalid::Fallback);
    }
    Ok(fallback)
}

/// `new` trimmed and checked by the validation rules; repeated fallback
/// models are dropped.
pub(crate) fn normalize_new(new: NewBot) -> Result<NewBot, Invalid> {
    let name = normalize_name(&new.name)?;
    let role = normalize_role(&new.role)?;
    if !valid_spec(&new.spec) {
        return Err(Invalid::Spec);
    }
    let fallback = normalize_fallback(Some(&new.spec), new.fallback)?;
    Ok(NewBot {
        name,
        role,
        spec: new.spec,
        fallback,
    })
}

/// Each field `patch` sets, trimmed and checked as [`normalize_new`] checks
/// it. Fallback repeats of a stored spec are dropped by the store.
pub(crate) fn normalize_patch(patch: BotPatch) -> Result<BotPatch, Invalid> {
    let name = patch.name.as_deref().map(normalize_name).transpose()?;
    let role = patch.role.as_deref().map(normalize_role).transpose()?;
    if patch.spec.as_ref().is_some_and(|spec| !valid_spec(spec)) {
        return Err(Invalid::Spec);
    }
    let fallback = patch
        .fallback
        .map(|fallback| normalize_fallback(patch.spec.as_ref(), fallback))
        .transpose()?;
    Ok(BotPatch {
        name,
        role,
        spec: patch.spec,
        fallback,
        base_rev: patch.base_rev,
    })
}

/// The one paragraph (no `\n`) that tells an agent it is the Bot `name`:
/// its role with every run of whitespace collapsed to one space.
pub(crate) fn role_block(name: &str, role: &str) -> String {
    let name = one_line(name);
    let role = role.split_whitespace().collect::<Vec<_>>().join(" ");
    if role.is_empty() {
        format!("{BOT_ROLE_PREFIX}you are {name}.")
    } else {
        format!("{BOT_ROLE_PREFIX}you are {name}. {role}")
    }
}

/// `text` with every control character a space, so it stays on one line.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The first line of `role`, at most [`ROLE_LINE_CHARS`] characters.
fn role_line(role: &str) -> String {
    let first = role.lines().map(str::trim).find(|line| !line.is_empty());
    let line: String = first
        .unwrap_or_default()
        .chars()
        .take(ROLE_LINE_CHARS)
        .collect();
    one_line(line.trim_end())
}

/// One entry per Bot, each joined to its model's status by `candidate_key`
/// (many Bots to one status); `"unknown"` when its model was not probed.
pub(crate) fn bot_entries(bots: &[Bot], health: &[CandidateStatus]) -> Vec<BotEntry> {
    bots.iter()
        .map(|bot| {
            let key = candidate_key(&bot.spec);
            let status = health.iter().find(|s| candidate_key(&s.spec) == key);
            BotEntry {
                name: bot.name.clone(),
                role_line: role_line(&bot.role),
                spec: bot.spec.clone(),
                health: status.map_or_else(|| "unknown".to_owned(), |s| s.health.clone()),
                remaining_pct: status.and_then(|s| s.remaining_pct),
            }
        })
        .collect()
}

/// The one paragraph (no `\n`) that tells a Lead which named Bots it may
/// hand work to; `""` when there are none.
pub(crate) fn briefing_lines(bots: &[Bot], health: &[CandidateStatus]) -> String {
    if bots.is_empty() {
        return String::new();
    }
    let entries: Vec<String> = bot_entries(bots, health)
        .iter()
        .map(|entry| {
            let mut line = one_line(&entry.name);
            if !entry.role_line.is_empty() {
                line.push_str(" — ");
                line.push_str(&entry.role_line);
            }
            line.push_str(" · ");
            line.push_str(&one_line(&candidate_display(&entry.spec)));
            match (entry.health.as_str(), entry.remaining_pct) {
                ("exhausted", _) => line.push_str(" [exhausted]"),
                ("unavailable", _) => line.push_str(" [unavailable]"),
                (_, Some(pct)) => line.push_str(&format!(" [{pct}%]")),
                _ => {}
            }
            line
        })
        .collect();
    format!(
        "{BOT_LIST_PREFIX}call tasks.delegate with bot=<name>; your pools are for anonymous Bots: {}",
        entries.join("; ")
    )
}

/// The run's pools for a named Bot's takeover: `own` (`[bot.spec] ++
/// bot.fallback`) first in `tier`'s list, then that list, each model once
/// (by `candidate_key`); the other tier's list is unchanged. A caller with no
/// run passes the pools it would start one with, or `Pools::default()`.
pub(crate) fn takeover_pools(own: &[ReviewerSpec], run: &Pools, tier: Tier) -> Pools {
    let mut pools = run.clone();
    let list = match tier {
        Tier::Fast => &mut pools.fast,
        Tier::Strong => &mut pools.strong,
    };
    let mut seen: Vec<String> = Vec::new();
    *list = own
        .iter()
        .chain(list.iter())
        .filter(|spec| {
            let key = candidate_key(spec);
            let new = !seen.contains(&key);
            if new {
                seen.push(key);
            }
            new
        })
        .cloned()
        .collect();
    pools
}

/// The distinct agent ids (trimmed, ASCII lowercase, as `candidate_key`
/// compares them) of every Bot's model and fallback models, in list order.
pub(crate) fn allowed_agents(bots: &[Bot]) -> Vec<String> {
    let mut agents: Vec<String> = Vec::new();
    for spec in bots
        .iter()
        .flat_map(|bot| std::iter::once(&bot.spec).chain(&bot.fallback))
    {
        let agent = spec.agent.trim().to_ascii_lowercase();
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    agents
}

/// One stored change to the Bots, as the `orchestration.bots` frame carries
/// it: `{"change":"upsert","bot":{…}}` or `{"change":"deleted","id","rev"}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BotsChange {
    Upsert(Box<Bot>),
    Deleted { id: String, rev: u64 },
}

impl BotsChange {
    /// The Bot's revision after this change.
    pub(crate) fn rev(&self) -> u64 {
        match self {
            BotsChange::Upsert(bot) => bot.rev,
            BotsChange::Deleted { rev, .. } => *rev,
        }
    }
}

impl Serialize for BotsChange {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(tag = "change", rename_all = "snake_case")]
        enum Wire<'a> {
            Upsert { bot: &'a Bot },
            Deleted { id: &'a str, rev: u64 },
        }
        match self {
            BotsChange::Upsert(bot) => Wire::Upsert { bot },
            BotsChange::Deleted { id, rev } => Wire::Deleted { id, rev: *rev },
        }
        .serialize(serializer)
    }
}

/// The live frame of one stored change: `seq` is the Bot's revision after
/// it. A client keeps it only when that is higher than the one it holds.
pub(crate) fn orchestration_bots_frame(change: &BotsChange) -> String {
    format!(
        r#"{{"t":"orchestration","seq":{},"event":"orchestration.bots","data":{}}}"#,
        change.rev(),
        serde_json::to_string(change).unwrap_or_else(|_| String::from("null"))
    )
}

/// A Bot for a test: id `b_<name lowercase>`, rev 1, no role, no fallback.
#[cfg(test)]
pub(crate) fn bot_for_test(name: &str, agent: &str) -> Bot {
    Bot {
        id: format!("b_{}", name.to_lowercase()),
        name: name.to_owned(),
        role: String::new(),
        spec: ReviewerSpec {
            agent: agent.to_owned(),
            model: None,
            variant: None,
            machine: None,
        },
        fallback: Vec::new(),
        rev: 1,
        updated_ms: 0,
        active_asid: None,
        active_agent: None,
        backing_asids: Vec::new(),
    }
}
