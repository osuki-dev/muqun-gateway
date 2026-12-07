//! Sidebar identity is independent of which session a pane is viewing.
//!
//! Child snapshots belong in the metadata inventory for tools and inspectors,
//! but a detail/open/split must not promote them into top-level conversations.

use std::collections::{HashMap, HashSet};

use muqun_gateway::agents::{AgentPart, AgentSessionInfo, TimelineItem};

use super::orchestration::{MaoPhase, MaoRun};
use super::UiState;
use crate::config::{ConfigEdit, SubagentContext};

/// One session a Shepherd run gave work to: a Bot, the review or a
/// verification, the live attempt of an item or an earlier one it replaced.
pub(super) struct RunMember<'a> {
    pub(super) child: &'a str,
    /// The run's Lead session, the main session the child sits under.
    pub(super) lead: &'a str,
    /// The run's computer as the run names it (may be empty on old runs).
    pub(super) computer: &'a str,
    pub(super) role: Option<&'static str>,
    /// The item failed while the run still goes on: the person is needed.
    pub(super) needs_you: bool,
}

/// A run's Lead session: the session it was started from, or else the
/// session of its `lead` item.
fn run_lead(run: &MaoRun) -> Option<&str> {
    let real = |id: &&str| !id.is_empty() && !id.starts_with("new-");
    Some(run.coder_asid.as_str()).filter(real).or_else(|| {
        run.v2
            .items
            .iter()
            .find(|item| item.role == "lead")
            .and_then(|item| item.asid.as_deref())
            .filter(real)
    })
}

/// Every session of every run's items and of their earlier attempts, other
/// than the Lead's own, with the Lead it belongs to. Callers drop the
/// members that lead a run themselves ([`leads_a_run`]): a Lead is never
/// anyone's child.
fn run_members(runs: &[MaoRun]) -> impl Iterator<Item = RunMember<'_>> {
    runs.iter()
        .filter_map(|run| run_lead(run).map(|lead| (run, lead)))
        .flat_map(|(run, lead)| {
            let open = !matches!(run.phase, MaoPhase::Approved { .. } | MaoPhase::Cancelled);
            run.v2.items.iter().flat_map(move |item| {
                let role = match item.role.as_str() {
                    "bot" => Some("Bot"),
                    "review" => Some("Review"),
                    "verify" => Some("Verification"),
                    _ => None,
                };
                let failed = open && item.status.kind == "failed";
                item.asid
                    .as_deref()
                    .map(|id| (id, failed))
                    .into_iter()
                    .chain(
                        item.attempts
                            .iter()
                            .filter_map(|a| a.asid.as_deref())
                            .map(|id| (id, false)),
                    )
                    .filter(move |(id, _)| !id.is_empty() && *id != lead)
                    .map(move |(child, needs_you)| RunMember {
                        child,
                        lead,
                        computer: run.computer.as_str(),
                        role,
                        needs_you,
                    })
            })
        })
}

/// Whether `asid` is the Lead of some run.
fn leads_a_run(runs: &[MaoRun], asid: &str) -> bool {
    runs.iter().any(|run| run_lead(run) == Some(asid))
}

/// A run's computer in the sidebar's terms; `None` when the run names none.
fn run_computer(raw: &str) -> Option<&str> {
    match raw.trim() {
        "" | "all" => None,
        "self" | "local" => Some("local"),
        _ => Some(raw),
    }
}

/// Single-pass $O(N)$ session and lineage lookup built once per sidebar frame.
pub(super) struct LineageIndex<'a> {
    s: &'a UiState,
    curr: &'a str,
    curr_sessions: HashMap<&'a str, &'a AgentSessionInfo>,
    comp_sessions: HashMap<&'a str, HashMap<&'a str, &'a AgentSessionInfo>>,
    first_any_comp: HashMap<&'a str, &'a str>,
    first_live_comp: HashMap<&'a str, &'a AgentSessionInfo>,
    tile_comp: HashMap<&'a str, &'a str>,
    ctx_exact: HashMap<(&'a str, &'a str, &'a str), &'a SubagentContext>,
    ctx_any: HashMap<(&'a str, &'a str), &'a SubagentContext>,
    mao_internal: HashSet<&'a str>,
    mao_parent: HashMap<&'a str, &'a str>,
    mao_role: HashMap<&'a str, &'static str>,
    /// Run members: child session -> its Lead.
    run_child: HashMap<&'a str, &'a str>,
    /// Run Leads: Lead session -> the run's computer as the run names it.
    run_lead_comp: HashMap<&'a str, &'a str>,
    /// Run members whose item failed while the run goes on.
    needs_you: HashSet<&'a str>,
    /// The first computer not forgotten that lists a session.
    live_cid: HashMap<&'a str, &'a str>,
}

impl<'a> LineageIndex<'a> {
    pub(super) fn new(s: &'a UiState) -> Self {
        let curr = s.current_computer();
        let mut curr_sessions = HashMap::with_capacity(s.sessions.len());
        for info in &s.sessions {
            curr_sessions.entry(info.asid.0.as_str()).or_insert(info);
        }

        let mut comp_sessions = HashMap::with_capacity(s.computer_data.len());
        let mut first_any_comp = HashMap::new();
        let mut first_live_comp = HashMap::new();
        let mut live_cid = HashMap::new();
        for (cid, data) in &s.computer_data {
            if cid == "all" {
                continue;
            }
            let forgotten = s.forgotten_computers.contains(cid);
            let mut map = HashMap::with_capacity(data.sessions.len());
            for info in &data.sessions {
                let asid = info.asid.0.as_str();
                map.entry(asid).or_insert(info);
                first_any_comp.entry(asid).or_insert(cid.as_str());
                if !forgotten {
                    first_live_comp.entry(asid).or_insert(info);
                    live_cid.entry(asid).or_insert(cid.as_str());
                }
            }
            comp_sessions.insert(cid.as_str(), map);
        }

        let mut tile_comp = HashMap::with_capacity(s.tiles.len());
        for tile in &s.tiles {
            if let (Some(asid), Some(comp)) = (tile.asid.as_deref(), tile.computer.as_deref()) {
                tile_comp.entry(asid).or_insert(comp);
            }
        }

        let mut ctx_exact = HashMap::with_capacity(s.cfg.ui.subagent_contexts.len());
        let mut ctx_any = HashMap::with_capacity(s.cfg.ui.subagent_contexts.len());
        for ctx in &s.cfg.ui.subagent_contexts {
            ctx_exact.insert(
                (ctx.computer.as_str(), ctx.asid.as_str(), ctx.agent.as_str()),
                ctx,
            );
            ctx_any.insert((ctx.computer.as_str(), ctx.asid.as_str()), ctx);
        }

        let coders: HashSet<&str> = s
            .orchestration
            .runs
            .iter()
            .filter(|r| !r.coder_asid.is_empty())
            .map(|r| r.coder_asid.as_str())
            .collect();
        let mut mao_internal = HashSet::new();
        let mut mao_parent = HashMap::new();
        let mut mao_role: HashMap<&str, &'static str> = HashMap::new();
        for r in &s.orchestration.runs {
            let valid_coder = !r.coder_asid.is_empty() && !r.coder_asid.starts_with("new-");
            let mut mark_child = |cid: &'a str| {
                if !cid.is_empty() && !coders.contains(cid) {
                    mao_internal.insert(cid);
                    if valid_coder && r.coder_asid != cid {
                        mao_parent.insert(cid, r.coder_asid.as_str());
                    }
                }
            };
            if let Some(rev) = r.reviewer_asid.as_deref() {
                mark_child(rev);
                mao_role.insert(rev, "Reviewer");
            }
            if let Some(adv) = r.advisor_asid.as_deref() {
                mark_child(adv);
                if mao_role.get(adv) != Some(&"Reviewer") {
                    mao_role.insert(adv, "Advisor");
                }
            }
            for sub in &r.subtasks {
                if let Some(sub_id) = sub.asid.as_deref() {
                    mark_child(sub_id);
                    mao_role.entry(sub_id).or_insert("Bot");
                }
            }
            for st in &r.steps {
                if matches!(
                    st.kind,
                    super::orchestration::MaoStepKind::Review
                        | super::orchestration::MaoStepKind::Advisor
                ) {
                    if let Some(step_id) = st.asid.as_deref() {
                        mark_child(step_id);
                    }
                }
            }
        }
        // Run membership from the run view: every item session and every
        // earlier attempt's session sits under the run's Lead.
        let mut run_child = HashMap::new();
        let mut run_lead_comp = HashMap::new();
        let mut needs_you = HashSet::new();
        let leads: HashSet<&str> = s.orchestration.runs.iter().filter_map(run_lead).collect();
        for m in run_members(&s.orchestration.runs).filter(|m| !leads.contains(m.child)) {
            mao_internal.insert(m.child);
            mao_parent.insert(m.child, m.lead);
            run_child.insert(m.child, m.lead);
            run_lead_comp.insert(m.lead, m.computer);
            if let Some(role) = m.role {
                mao_role.insert(m.child, role);
            }
            if m.needs_you {
                needs_you.insert(m.child);
            }
        }

        Self {
            s,
            curr,
            curr_sessions,
            comp_sessions,
            first_any_comp,
            first_live_comp,
            tile_comp,
            ctx_exact,
            ctx_any,
            mao_internal,
            mao_parent,
            mao_role,
            run_child,
            run_lead_comp,
            needs_you,
            live_cid,
        }
    }

    /// A run member whose item failed while its run goes on.
    #[inline]
    pub(super) fn child_needs_you(&self, asid: &str) -> bool {
        self.needs_you.contains(asid)
    }

    /// The computer of a run's Lead, when `lead` leads a run.
    fn lead_computer(&self, lead: &str) -> Option<&'a str> {
        let raw = self.run_lead_comp.get(lead).copied()?;
        Some(
            run_computer(raw)
                .or_else(|| self.computer_of_session(lead))
                .unwrap_or(self.curr),
        )
    }

    /// The computer a group rooted at `root` is drawn on: a run's Lead groups
    /// its members on the run's computer, wherever they run.
    #[inline]
    fn group_computer(&self, root: &str, found_on: &'a str) -> &'a str {
        self.lead_computer(root).unwrap_or(found_on)
    }

    /// A session and the computer listing it, `prefer` first.
    fn locate(&self, prefer: &'a str, asid: &str) -> Option<(&'a str, &'a AgentSessionInfo)> {
        if let Some(info) = self.session_on_computer(prefer, asid) {
            return Some((prefer, info));
        }
        if let Some(info) = self.curr_sessions.get(asid).copied() {
            return Some((self.curr, info));
        }
        let cid = self.live_cid.get(asid).copied()?;
        Some((cid, self.comp_sessions.get(cid)?.get(asid).copied()?))
    }

    /// Hidden (grouped) sessions in the sidebar's computer scope.
    fn hidden_sessions(&self) -> Vec<(&'a str, &'a AgentSessionInfo)> {
        let scope = self.s.sidebar_computer();
        let mut out = Vec::new();
        let mut add = |cid: &'a str, sessions: &'a [AgentSessionInfo]| {
            for info in sessions {
                if !info.deleted && self.is_hidden_sidebar_session_on(cid, info) {
                    out.push((cid, info));
                }
            }
        };
        if scope == "all" || scope == self.curr {
            add(self.curr, &self.s.sessions);
        }
        for (cid, data) in &self.s.computer_data {
            if cid == self.curr || cid == "all" || self.s.forgotten_computers.contains(cid) {
                continue;
            }
            if scope == "all" || scope == cid {
                add(cid.as_str(), &data.sessions);
            }
        }
        out
    }

    /// Grouped sessions whose main session is not in the list: the run's
    /// Lead is gone or on a computer outside the scope, or older lineage
    /// names a root that is gone (or none at all). `top` holds the
    /// `(computer, asid)` of every main session in the scope.
    pub(super) fn delegated(
        &self,
        top: &HashSet<(String, String)>,
    ) -> Vec<(String, AgentSessionInfo)> {
        let scope = self.s.sidebar_computer();
        let in_scope = |c: &str| scope == "all" || scope == c;
        let listed = |c: &str, r: &str| top.contains(&(c.to_owned(), r.to_owned()));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for (comp, info) in self.hidden_sessions() {
            let asid = info.asid.0.as_str();
            let root = match self.run_child.get(asid).copied() {
                Some(lead) => self.lead_computer(lead).map(|c| (c, lead)),
                None => self
                    .sidebar_root(asid)
                    .filter(|&r| r != asid)
                    .map(|r| (self.group_computer(r, comp), r)),
            };
            if root.is_some_and(|(c, r)| listed(c, r)) {
                continue;
            }
            if seen.insert((comp, asid)) {
                out.push((comp.to_owned(), info.clone()));
            }
        }
        // Members running on a computer outside the scope, whose Lead's
        // computer is in it but whose Lead is gone.
        for (&child, &lead) in &self.run_child {
            let Some(lc) = self.lead_computer(lead) else {
                continue;
            };
            if !in_scope(lc) || listed(lc, lead) {
                continue;
            }
            if let Some((cc, info)) = self.locate(lc, child) {
                if !in_scope(cc) && !info.deleted && seen.insert((cc, child)) {
                    out.push((cc.to_owned(), info.clone()));
                }
            }
        }
        self.sort_children(&mut out);
        out
    }

    /// Working and waiting children first, then the newest.
    fn sort_children(&self, list: &mut [(String, AgentSessionInfo)]) {
        let busy = |comp: &str, info: &AgentSessionInfo| {
            matches!(
                self.s.activity_on(comp, info),
                super::Activity::Working | super::Activity::NeedsYou
            )
        };
        list.sort_by(|(ca, a), (cb, b)| {
            busy(cb, b)
                .cmp(&busy(ca, a))
                .then_with(|| b.updated_ms.cmp(&a.updated_ms))
                .then_with(|| a.asid.0.cmp(&b.asid.0))
                .then_with(|| ca.cmp(cb))
        });
    }

    #[inline]
    pub(super) fn mao_role_of(&self, asid: &str) -> Option<&'static str> {
        self.mao_role.get(asid).copied()
    }

    #[inline]
    fn session_on_computer(&self, computer: &str, asid: &str) -> Option<&'a AgentSessionInfo> {
        let computer = if matches!(computer, "" | "self") {
            "local"
        } else {
            computer
        };
        if computer == self.curr {
            self.curr_sessions.get(asid).copied()
        } else {
            self.comp_sessions
                .get(computer)
                .and_then(|m| m.get(asid).copied())
        }
    }

    fn computer_of_session(&self, asid: &str) -> Option<&'a str> {
        if self.s.selected.as_deref() == Some(asid) {
            if let Some(comp) = self
                .s
                .tiles
                .get(self.s.focus)
                .filter(|t| t.asid.as_deref() == Some(asid))
                .and_then(|t| t.computer.as_deref())
            {
                return Some(comp);
            }
        }
        if let Some(comp) = self.tile_comp.get(asid).copied() {
            return Some(comp);
        }
        if self.curr != "all" && self.curr_sessions.contains_key(asid) {
            return Some(self.curr);
        }
        if let Some(comp) = self.first_any_comp.get(asid).copied() {
            return Some(comp);
        }
        if let Some(comp) = self.s.session_computers.get(asid).map(String::as_str) {
            return Some(comp);
        }
        if self.curr_sessions.contains_key(asid) {
            return Some("local");
        }
        None
    }

    fn session_by_id(&self, asid: &str) -> Option<&'a AgentSessionInfo> {
        if self.s.selected.as_deref() == Some(asid) {
            if let Some(comp) = self
                .s
                .tiles
                .get(self.s.focus)
                .filter(|t| t.asid.as_deref() == Some(asid))
                .and_then(|t| t.computer.as_deref())
            {
                if let Some(info) = self.session_on_computer(comp, asid) {
                    return Some(info);
                }
            }
        }
        if let Some(comp) = self.tile_comp.get(asid).copied() {
            if let Some(info) = self.session_on_computer(comp, asid) {
                return Some(info);
            }
        }
        if let Some(info) = self.curr_sessions.get(asid).copied() {
            return Some(info);
        }
        if let Some(comp) = self.s.session_computers.get(asid).map(String::as_str) {
            if let Some(info) = self.session_on_computer(comp, asid) {
                return Some(info);
            }
        }
        self.first_live_comp.get(asid).copied()
    }

    #[inline]
    fn lineage_computer(&self, asid: &str, ancestor: Option<&str>) -> &'a str {
        self.computer_of_session(asid)
            .or_else(|| ancestor.and_then(|id| self.computer_of_session(id)))
            .unwrap_or(self.curr)
    }

    #[inline]
    fn subagent_context(&self, asid: &str) -> Option<&'a SubagentContext> {
        let computer = self.lineage_computer(asid, self.s.selected.as_deref());
        if let Some(info) = self.session_on_computer(computer, asid) {
            if let Some(exact) = self
                .ctx_exact
                .get(&(computer, asid, info.agent_id.as_str()))
            {
                return Some(exact);
            }
        }
        self.ctx_any.get(&(computer, asid)).copied()
    }

    #[inline]
    pub(super) fn is_hidden_sidebar_session_on(
        &self,
        computer: &str,
        info: &AgentSessionInfo,
    ) -> bool {
        child_metadata(info)
            || self.ctx_any.contains_key(&(computer, info.asid.0.as_str()))
            || self.mao_internal.contains(info.asid.0.as_str())
    }

    pub(super) fn sidebar_sessions(&self) -> Vec<(String, &'a AgentSessionInfo)> {
        let scope = self.s.sidebar_computer();
        let mut out = Vec::new();
        if scope == "all" {
            for info in &self.s.sessions {
                if !self.is_hidden_sidebar_session_on(self.curr, info) {
                    out.push((self.curr.to_string(), info));
                }
            }
            for (cid, data) in &self.s.computer_data {
                if cid == self.curr || cid == "all" || self.s.forgotten_computers.contains(cid) {
                    continue;
                }
                for info in &data.sessions {
                    if !self.is_hidden_sidebar_session_on(cid, info) {
                        out.push((cid.clone(), info));
                    }
                }
            }
        } else if scope == self.curr {
            for info in &self.s.sessions {
                if !self.is_hidden_sidebar_session_on(self.curr, info) {
                    out.push((self.curr.to_string(), info));
                }
            }
        } else if let Some(data) = self.s.computer_data.get(scope) {
            if !self.s.forgotten_computers.contains(scope) {
                for info in &data.sessions {
                    if !self.is_hidden_sidebar_session_on(scope, info) {
                        out.push((scope.to_string(), info));
                    }
                }
            }
        }
        out
    }

    pub(super) fn sidebar_root(&self, asid: &'a str) -> Option<&'a str> {
        let mut current = asid;
        let mut visited = HashSet::new();
        while visited.insert(current) {
            let info = self.session_by_id(current);
            let context = self.subagent_context(current);
            let mao_parent = self.mao_parent.get(current).copied();
            let ancestor = info
                .and_then(parent)
                .or_else(|| context.and_then(|c| c.ancestor.as_deref()))
                .or(mao_parent);
            if let Some(ancestor) = ancestor {
                current = ancestor;
            } else if context.is_some()
                || info.is_some_and(child_metadata)
                || self.mao_internal.contains(current)
                || (info.is_none()
                    && self
                        .ctx_any
                        .contains_key(&(self.lineage_computer(current, None), current)))
            {
                return None;
            } else {
                return Some(current);
            }
        }
        None
    }

    /// Build children lists for all visible roots in `scope` in a single $O(N)$ pass.
    /// Keyed by the root's `(computer, asid)`; each child carries the
    /// computer it runs on, which differs from the root's for a remote Bot.
    pub(super) fn children_by_root(
        &self,
    ) -> HashMap<(String, String), Vec<(String, AgentSessionInfo)>> {
        let scope = self.s.sidebar_computer();
        let mut buckets: HashMap<(String, String), HashMap<String, (String, AgentSessionInfo)>> =
            HashMap::new();
        let mut put = |root_comp: &str, root: &str, comp: &str, info: &AgentSessionInfo| {
            buckets
                .entry((root_comp.to_string(), root.to_string()))
                .or_default()
                .entry(info.asid.0.clone())
                .or_insert_with(|| (comp.to_string(), info.clone()));
        };

        if scope == "all" || scope == self.curr {
            for (root_asid, descs) in &self.s.descendants_by_root {
                for d in descs {
                    if !d.deleted && d.asid.0 != *root_asid {
                        put(self.curr, root_asid, self.curr, d);
                    }
                }
            }
            for cand in &self.s.sessions {
                if cand.deleted {
                    continue;
                }
                let cid = cand.asid.0.as_str();
                if let Some(root) = self.sidebar_root(cid).filter(|&r| r != cid) {
                    put(self.group_computer(root, self.curr), root, self.curr, cand);
                }
                if let Some(mao_root) = self.mao_parent.get(cid).copied().filter(|&r| r != cid) {
                    put(
                        self.group_computer(mao_root, self.curr),
                        mao_root,
                        self.curr,
                        cand,
                    );
                }
            }
        }

        let mut add_remote_computer = |cid: &'a str, sessions: &'a [AgentSessionInfo]| {
            for cand in sessions {
                if cand.deleted {
                    continue;
                }
                let start = cand.asid.0.as_str();
                let mut add_to = |anc: &str| {
                    if anc != start {
                        put(self.group_computer(anc, cid), anc, cid, cand);
                    }
                };
                if let Some(p) = parent(cand) {
                    add_to(p);
                }
                if let Some(p) = self
                    .ctx_any
                    .get(&(cid, start))
                    .and_then(|c| c.ancestor.as_deref())
                {
                    add_to(p);
                }
                let mut current = start;
                let mut visited = HashSet::new();
                while visited.insert(current) {
                    if current != start {
                        add_to(current);
                    }
                    let from_info = self.session_by_id(current).and_then(parent);
                    let from_ctx = self
                        .ctx_any
                        .get(&(cid, current))
                        .and_then(|c| c.ancestor.as_deref());
                    let from_mao = self.mao_parent.get(current).copied();
                    if let Some(next) = from_info.or(from_ctx).or(from_mao) {
                        current = next;
                    } else {
                        break;
                    }
                }
            }
        };

        if scope == "all" {
            for (cid, data) in &self.s.computer_data {
                if cid == self.curr || cid == "all" || self.s.forgotten_computers.contains(cid) {
                    continue;
                }
                add_remote_computer(cid, &data.sessions);
            }
        } else if scope != self.curr {
            if let Some((cid, data)) = self.s.computer_data.get_key_value(scope) {
                if !self.s.forgotten_computers.contains(scope) {
                    add_remote_computer(cid, &data.sessions);
                }
            }
        }

        // Run members join their Lead's group from whichever computer lists
        // them, so a Bot on another computer still sits under its Lead.
        for (&child, &lead) in &self.run_child {
            let Some(lc) = self.lead_computer(lead) else {
                continue;
            };
            if (scope != "all" && scope != lc) || self.s.forgotten_computers.contains(lc) {
                continue;
            }
            if let Some((cc, info)) = self.locate(lc, child).filter(|(_, i)| !i.deleted) {
                put(lc, lead, cc, info);
            }
        }

        buckets
            .into_iter()
            .map(|(key, by_id)| {
                let mut list: Vec<(String, AgentSessionInfo)> = by_id.into_values().collect();
                self.sort_children(&mut list);
                (key, list)
            })
            .collect()
    }
}

fn parent(info: &AgentSessionInfo) -> Option<&str> {
    info.parent_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "null" && *id != info.asid.0)
}

fn child_metadata(info: &AgentSessionInfo) -> bool {
    parent(info).is_some()
        || info.mode.as_deref() == Some("subagent")
        || [info.agent_role.as_deref(), info.agent_name.as_deref()]
            .into_iter()
            .flatten()
            .any(|value| !value.trim().is_empty())
}

impl UiState {
    fn lineage_computer(&self, asid: &str, ancestor: Option<&str>) -> Option<String> {
        self.computer_of_session(asid)
            .or_else(|| ancestor.and_then(|id| self.computer_of_session(id)))
            .or_else(|| Some(self.current_computer().to_owned()))
    }

    fn subagent_context(&self, asid: &str) -> Option<&SubagentContext> {
        let computer = self.lineage_computer(asid, self.selected.as_deref())?;
        let agent = self
            .session_on_computer(&computer, asid)
            .map(|info| info.agent_id.as_str());
        if let Some(agent) = agent {
            if let Some(exact) = self.cfg.ui.subagent_contexts.iter().rev().find(|context| {
                context.computer == computer && context.asid == asid && context.agent == agent
            }) {
                return Some(exact);
            }
        }
        self.cfg
            .ui
            .subagent_contexts
            .iter()
            .rev()
            .find(|context| context.computer == computer && context.asid == asid)
    }

    /// The Lead a Shepherd run gave this session to, from the run view
    /// first and older run evidence next.
    fn run_parent_of(&self, asid: &str) -> Option<&str> {
        let runs = &self.orchestration.runs;
        run_members(runs)
            .filter(|m| m.child == asid)
            .last()
            .filter(|m| !leads_a_run(runs, m.child))
            .map(|m| m.lead)
            .or_else(|| self.orchestration.parent_session_of(asid))
    }

    /// Whether a Shepherd run gave this session work: it is grouped under the
    /// run's Lead, never a main session of its own.
    pub(super) fn is_run_child_session(&self, asid: &str) -> bool {
        !asid.is_empty()
            && ((run_members(&self.orchestration.runs).any(|m| m.child == asid)
                && !leads_a_run(&self.orchestration.runs, asid))
                || self.orchestration.is_internal_child_session(asid))
    }

    pub(super) fn is_subagent_session(&self, info: &AgentSessionInfo) -> bool {
        child_metadata(info)
            || self
                .lineage_computer(&info.asid.0, None)
                .is_some_and(|computer| self.is_subagent_session_on(&computer, info))
    }

    pub(super) fn is_subagent_session_on(&self, computer: &str, info: &AgentSessionInfo) -> bool {
        child_metadata(info)
            || self
                .cfg
                .ui
                .subagent_contexts
                .iter()
                .any(|context| context.computer == computer && context.asid == info.asid.0)
    }

    /// The actual pane selection remains the child. Only its sidebar context
    /// walks observed ancestry; unknown ancestry produces no invented selection.
    pub(super) fn sidebar_root<'a>(&'a self, asid: &'a str) -> Option<&'a str> {
        let mut current = asid;
        let mut visited = std::collections::HashSet::new();
        while visited.insert(current) {
            let info = self.session_by_id(current);
            let context = self.subagent_context(current);
            let mao_parent = self.run_parent_of(current);
            let ancestor = info
                .and_then(parent)
                .or_else(|| context.and_then(|c| c.ancestor.as_deref()))
                .or(mao_parent);
            if let Some(ancestor) = ancestor {
                current = ancestor;
            } else if context.is_some()
                || info.is_some_and(child_metadata)
                || self.is_run_child_session(current)
                || (info.is_none()
                    && self
                        .lineage_computer(current, None)
                        .is_some_and(|computer| {
                            self.cfg.ui.subagent_contexts.iter().any(|context| {
                                context.computer == computer && context.asid == current
                            })
                        }))
            {
                return None;
            } else {
                return Some(current);
            }
        }
        None
    }

    fn has_ancestor_path(&self, computer: &str, start: &str, target: &str) -> bool {
        let mut current = start;
        let mut visited = std::collections::HashSet::new();
        while visited.insert(current) {
            if current == target {
                return true;
            }
            let from_info = self.session_by_id(current).and_then(parent);
            let from_ctx = self
                .cfg
                .ui
                .subagent_contexts
                .iter()
                .rev()
                .find(|c| c.computer == computer && c.asid == current)
                .and_then(|c| c.ancestor.as_deref());
            let from_mao = self.run_parent_of(current);
            if let Some(next) = from_info.or(from_ctx).or(from_mao) {
                current = next;
            } else {
                return false;
            }
        }
        false
    }

    pub(super) fn toggle_session_group(
        &mut self,
        computer: &str,
        root_asid: &str,
        currently_expanded: bool,
    ) {
        let key = format!("{computer}:{root_asid}");
        if currently_expanded {
            self.sidebar_expanded_groups.remove(&key);
            self.sidebar_collapsed_groups.insert(key);
        } else {
            self.sidebar_collapsed_groups.remove(&key);
            self.sidebar_expanded_groups.insert(key);
        }
    }

    pub(super) fn remember_subagent_context(&mut self, child: &str, ancestor: Option<&str>) {
        self.remember_subagent_context_with_agent(child, ancestor, None);
    }

    pub(super) fn remember_subagent_context_with_agent(
        &mut self,
        child: &str,
        ancestor: Option<&str>,
        agent_hint: Option<&str>,
    ) {
        let child = child.trim();
        if ancestor.map(str::trim) == Some(child) || child.is_empty() {
            return;
        }
        let ancestor = ancestor
            .map(str::trim)
            .filter(|id| !id.is_empty() && *id != "null" && *id != child);
        let Some(computer) = self.lineage_computer(child, ancestor) else {
            return;
        };
        // Never allow a parent or ancestor session to be demoted into a child of
        // one of its own descendants (e.g. when a subagent messages its parent).
        if let Some(anc) = ancestor {
            if self.has_ancestor_path(&computer, anc, child) {
                return;
            }
        }
        let old = self.subagent_context(child).cloned();
        let agent = self
            .session_by_id(child)
            .map(|info| info.agent_id.clone())
            .filter(|agent| !agent.is_empty())
            .or_else(|| {
                agent_hint
                    .map(str::trim)
                    .filter(|agent| !agent.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                old.as_ref()
                    .map(|c| c.agent.clone())
                    .filter(|agent| !agent.is_empty())
            })
            .or_else(|| {
                ancestor
                    .and_then(|id| self.session_by_id(id))
                    .map(|info| info.agent_id.clone())
                    .filter(|agent| !agent.is_empty())
            })
            .unwrap_or_default();
        let ancestor = self
            .session_by_id(child)
            .and_then(parent)
            .or(ancestor)
            .map(str::to_owned)
            .or_else(|| old.as_ref().and_then(|c| c.ancestor.clone()));
        let context = SubagentContext {
            computer,
            agent,
            asid: child.to_owned(),
            ancestor,
        };
        if old.as_ref() != Some(&context) {
            self.edit(ConfigEdit::RememberSubagent(context));
        }
        self.remove_child_recency(child);
    }

    pub(super) fn remember_session_lineage(&mut self, info: &AgentSessionInfo) {
        let Some(computer) = self.lineage_computer(&info.asid.0, parent(info)) else {
            return;
        };
        self.remember_session_lineage_on(&computer, info);
    }

    pub(super) fn remember_session_lineage_on(&mut self, computer: &str, info: &AgentSessionInfo) {
        let old = self
            .cfg
            .ui
            .subagent_contexts
            .iter()
            .rev()
            .find(|context| context.computer == computer && context.asid == info.asid.0)
            .cloned();
        if child_metadata(info) || old.is_some() {
            // The metadata may be arriving before the inventory entry exists, or
            // updating a cross-agent child whose stored agent was the parent's.
            let agent = if !info.agent_id.is_empty() {
                info.agent_id.clone()
            } else {
                old.as_ref().map(|c| c.agent.clone()).unwrap_or_default()
            };
            let context = SubagentContext {
                computer: computer.to_owned(),
                agent,
                asid: info.asid.0.clone(),
                ancestor: parent(info)
                    .map(str::to_owned)
                    .or_else(|| old.as_ref().and_then(|context| context.ancestor.clone())),
            };
            if old.as_ref() != Some(&context) {
                self.edit(ConfigEdit::RememberSubagent(context));
            }
            if self.current_computer() == computer {
                self.remove_child_recency(&info.asid.0);
            } else {
                self.sidebar_opened
                    .remove(&format!("{computer}:{}", info.asid.0));
            }
        }
    }

    fn remove_child_recency(&mut self, child: &str) {
        let Some(computer) = self.lineage_computer(child, None) else {
            return;
        };
        if let Some(time) = self.sidebar_opened.remove(&format!("{computer}:{child}")) {
            if let Some(root) = self.sidebar_root(child).map(str::to_owned) {
                let opened = self
                    .sidebar_opened
                    .entry(format!("{computer}:{root}"))
                    .or_default();
                *opened = (*opened).max(time);
            }
        }
    }

    pub(super) fn remember_timeline_lineage(&mut self, ancestor: &str, items: &[TimelineItem]) {
        let ancestor_is_subagent = self
            .session_by_id(ancestor)
            .is_some_and(|info| self.is_subagent_session(info))
            || self.subagent_context(ancestor).is_some();
        for item in items {
            self.remember_item_lineage(ancestor, ancestor_is_subagent, item);
            if let AgentPart::ToolGroup(group) = &item.part {
                if let Some(single) = group.single_item.as_deref() {
                    self.remember_item_lineage(ancestor, ancestor_is_subagent, single);
                }
                if let Some(latest) = group.latest.as_deref() {
                    self.remember_item_lineage(ancestor, ancestor_is_subagent, latest);
                }
                for surfaced in &group.surfaced {
                    self.remember_item_lineage(ancestor, ancestor_is_subagent, surfaced);
                }
            }
        }
    }

    fn remember_item_lineage(
        &mut self,
        ancestor: &str,
        ancestor_is_subagent: bool,
        item: &TimelineItem,
    ) {
        if let AgentPart::Tool(call) = &item.part {
            if let Some(child) = &call.child_session_id {
                // Collab tools inside a subagent (e.g. sendInput / wait / message)
                // may reference the parent or sibling thread; only spawn operations
                // inside a subagent can establish new parent→child lineage.
                if ancestor_is_subagent {
                    let op = call
                        .input
                        .get("operation")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if !op.is_empty() && !op.to_ascii_lowercase().contains("spawn") {
                        return;
                    }
                }
                // Never demote a known root session that already owns children.
                let child_is_known_root = self
                    .session_by_id(child)
                    .is_some_and(|info| !child_metadata(info))
                    && self
                        .lineage_computer(child, Some(ancestor))
                        .is_some_and(|comp| {
                            self.cfg.ui.subagent_contexts.iter().any(|ctx| {
                                ctx.computer == comp
                                    && ctx.ancestor.as_deref() == Some(child.as_str())
                            })
                        });
                if child_is_known_root {
                    return;
                }
                self.remember_subagent_context(child, Some(ancestor));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::inbox::Update;
    use crate::ui::{search, sessions, Mode};
    use muqun_gateway::agents::ports::AgentSessionSnapshot;
    use serde_json::json;

    fn info(id: &str) -> AgentSessionInfo {
        serde_json::from_value(json!({"asid":id,"agent_id":"codex","title":id,"status":"idle","updated_ms":super::super::now_ms()})).unwrap()
    }
    fn snapshot(info: AgentSessionInfo, timeline: Vec<TimelineItem>) -> Box<AgentSessionSnapshot> {
        Box::new(AgentSessionSnapshot {
            info,
            timeline,
            permissions: vec![],
            forms: vec![],
            inbox: vec![],
            seq: 1,
        })
    }
    fn state() -> UiState {
        let (tx, _) = crate::model::commands::channel();
        let mut state = UiState::new(tx);
        state.cfg.current_computer = "local".into();
        state.apply_updates(vec![Update::AgentSessions {
            agent: "codex".into(),
            sessions: vec![info("root")],
        }]);
        state.selected = Some("root".into());
        state.mode = Mode::Session;
        state
    }

    #[test]
    fn detail_open_and_split_keep_child_context_without_promoting_recent_or_pinned_rows() {
        let mut state = state();
        let child = "019a0000-0000-7000-8000-000000000007";
        state.cfg.general.pinned.push(child.into());
        state.open_detail("root", child);
        state.apply_updates(vec![Update::Detail {
            asid: child.into(),
            result: Ok(snapshot(info(child), vec![])),
        }]);
        assert_eq!(state.selected.as_deref(), Some("root"));
        assert_eq!(sessions::listed(&state), vec!["root"]);
        state.open_session(child);
        let mut busy = info(child);
        busy.status = muqun_gateway::agents::AgentSessionStatus::Busy;
        state.apply_updates(vec![Update::Snapshot(snapshot(busy, vec![]))]);
        assert_eq!(state.selected.as_deref(), Some(child));
        assert_eq!(sessions::listed(&state), vec!["root"]);
        assert!(search::row_selected(&state, "root"));
        assert!(!state.sidebar_opened.contains_key(&format!("local:{child}")));
        state.open_session("root");
        state.open_in_tile(child);
        assert_eq!(state.selected.as_deref(), Some(child));
        assert!(state.tile_of(child).is_some());
        assert_eq!(sessions::listed(&state), vec!["root"]);
        state.apply_updates(vec![Update::AgentSessions {
            agent: "codex".into(),
            sessions: vec![info("root")],
        }]);
        assert!(
            state.session_by_id(child).is_some(),
            "root inventory refresh retains the open child metadata"
        );
    }

    #[test]
    fn restart_and_partial_hydration_reuse_scoped_lineage_but_do_not_guess_uuid_titles() {
        let mut state = state();
        state.remember_subagent_context("child", Some("root"));
        let saved = serde_json::to_value(&state.cfg).unwrap();
        let mut restarted = self::state();
        restarted.cfg = serde_json::from_value(saved).unwrap();
        restarted.apply_updates(vec![Update::AgentSessions {
            agent: "codex".into(),
            sessions: vec![
                info("root"),
                info("child"),
                info("019a0000-0000-7000-8000-000000000009"),
            ],
        }]);
        restarted.selected = Some("child".into());
        restarted.cfg.general.pinned.push("child".into());
        assert!(!sessions::listed(&restarted).contains(&"child".into()));
        assert!(
            sessions::listed(&restarted).contains(&"019a0000-0000-7000-8000-000000000009".into())
        );
        assert_eq!(restarted.selected.as_deref(), Some("child"));
        assert_eq!(restarted.sidebar_root("child"), Some("root"));
        restarted.cfg.current_computer = "mini".into();
        assert!(
            !restarted.is_subagent_session(&info("child")),
            "computer identities cannot leak"
        );
        restarted.cfg.current_computer = "local".into();
        // Cross-agent delegations match persisted SubagentContext by (computer, asid)
        // even if `context.agent` was initially recorded as the parent's agent_id.
        let mut cross_agent_child = info("child");
        cross_agent_child.agent_id = "opencode".into();
        restarted.sessions = vec![cross_agent_child.clone()];
        assert!(
            restarted.is_subagent_session(&cross_agent_child),
            "cross-agent child matches persisted lineage by (computer, asid)"
        );
        assert_eq!(restarted.sidebar_root("child"), Some("root"));
    }

    #[test]
    fn older_configs_and_explicit_role_metadata_do_not_promote_a_child_after_sparse_updates() {
        let mut state = state();
        state.cfg = serde_json::from_value(json!({})).unwrap();
        let mut child = info("uuid-looking-child");
        child.agent_role = Some("explorer".into());
        state.merge_sessions(vec![child]);
        state.merge_sessions(vec![info("uuid-looking-child")]);
        state.selected = Some("uuid-looking-child".into());
        state.cfg.general.pinned.push("uuid-looking-child".into());
        assert!(!sessions::listed(&state).contains(&"uuid-looking-child".into()));
        assert_eq!(state.sidebar_root("uuid-looking-child"), None);
        // Subagent mode/role/name hides subagents for ALL agents, not only Codex.
        let mut non_codex_sub = info("opencode-subagent");
        non_codex_sub.agent_id = "opencode".into();
        non_codex_sub.mode = Some("subagent".into());
        state.merge_sessions(vec![non_codex_sub]);
        state.selected = Some("opencode-subagent".into());
        assert!(!sessions::listed(&state).contains(&"opencode-subagent".into()));

        let mut claude_named_sub = info("claude-named-subagent");
        claude_named_sub.agent_id = "claude".into();
        claude_named_sub.agent_name = Some("researcher".into());
        state.merge_sessions(vec![claude_named_sub]);
        state.selected = Some("claude-named-subagent".into());
        assert!(!sessions::listed(&state).contains(&"claude-named-subagent".into()));
    }

    #[test]
    fn cross_agent_remember_uses_child_agent_id_when_known() {
        let mut state = state();
        let mut child = info("cross-child");
        child.agent_id = "claude".into();
        state.sessions.push(child.clone());
        state.remember_subagent_context("cross-child", Some("root"));
        let ctx = state
            .cfg
            .ui
            .subagent_contexts
            .iter()
            .find(|c| c.asid == "cross-child")
            .unwrap();
        assert_eq!(ctx.agent, "claude");
        assert_eq!(ctx.ancestor.as_deref(), Some("root"));
        assert!(state.is_subagent_session(&child));
        assert!(!sessions::listed(&state).contains(&"cross-child".into()));
    }

    #[test]
    fn all_computers_keeps_remote_child_evidence_across_background_inventory_refreshes() {
        let mut state = state();
        state.set_sidebar_computer("all".into());
        let mut child = info("remote-child");
        child.parent_id = Some("remote-root".into());
        child.agent_role = Some("explorer".into());
        let update = |sessions| Update::Computer {
            computer: "mini".into(),
            generation: 1,
            updates: vec![Update::AgentSessions {
                agent: "codex".into(),
                sessions,
            }],
        };
        state.apply_updates(vec![update(vec![info("remote-root"), child])]);
        state.apply_updates(vec![update(vec![
            info("remote-root"),
            info("remote-child"),
        ])]);
        state.selected = Some("remote-child".into());
        let visible = sessions::listed(&state);
        assert!(visible.contains(&"remote-root".to_string()));
        assert!(visible.contains(&"root".to_string()));
        assert!(!visible.contains(&"remote-child".to_string()));
        assert_eq!(state.sidebar_root("remote-child"), Some("remote-root"));
        assert!(state
            .cfg
            .ui
            .subagent_contexts
            .iter()
            .any(|context| context.computer == "mini" && context.asid == "remote-child"));
    }

    #[test]
    fn parent_tool_hydration_reclassifies_legacy_child_rows_without_deleting_their_metadata() {
        let mut state = state();
        state.merge_sessions(vec![info("child")]);
        let tool: TimelineItem = serde_json::from_value(json!({"id":"spawn","message_id":"m1","role":"assistant","seq":1,"updated_ms":1,"part":{"type":"tool","id":"spawn","name":"task","input":{},"state":"completed","status":"completed","child_session_id":"child"}})).unwrap();
        state.apply_updates(vec![Update::Snapshot(snapshot(info("root"), vec![tool]))]);
        assert_eq!(sessions::listed(&state), vec!["root"]);
        assert!(state.session_by_id("child").is_some());
        assert_eq!(state.sidebar_root("child"), Some("root"));
    }

    #[test]
    fn subagent_messaging_parent_never_hides_root_session_from_sidebar() {
        let mut state = state();
        state.merge_sessions(vec![info("root"), info("child-a"), info("child-b")]);
        // Root spawns two subagents.
        let spawn_a: TimelineItem = serde_json::from_value(json!({
            "id": "spawn-a", "message_id": "m1", "role": "assistant", "seq": 1, "updated_ms": 1,
            "part": {"type": "tool", "id": "spawn-a", "name": "subagent", "input": {"operation": "spawnAgent"}, "state": "completed", "status": "completed", "child_session_id": "child-a"}
        })).unwrap();
        let spawn_b: TimelineItem = serde_json::from_value(json!({
            "id": "spawn-b", "message_id": "m1", "role": "assistant", "seq": 2, "updated_ms": 2,
            "part": {"type": "tool", "id": "spawn-b", "name": "subagent", "input": {"operation": "spawnAgent"}, "state": "completed", "status": "completed", "child_session_id": "child-b"}
        })).unwrap();
        state.apply_updates(vec![Update::Snapshot(snapshot(
            info("root"),
            vec![spawn_a, spawn_b],
        ))]);
        assert_eq!(sessions::listed(&state), vec!["root"]);

        // Now child-a sends a collab message whose target points back at root!
        let reply_to_root: TimelineItem = serde_json::from_value(json!({
            "id": "msg-parent", "message_id": "m2", "role": "assistant", "seq": 1, "updated_ms": 3,
            "part": {"type": "tool", "id": "msg-parent", "name": "subagent", "input": {"operation": "sendInput"}, "state": "completed", "status": "completed", "child_session_id": "root"}
        })).unwrap();
        state.apply_updates(vec![Update::Snapshot(snapshot(
            info("child-a"),
            vec![reply_to_root],
        ))]);

        // Root must STILL be visible in the sidebar, and no cycle may be recorded.
        assert_eq!(sessions::listed(&state), vec!["root"]);
        assert!(!state.is_subagent_session(&info("root")));
        assert!(state.is_subagent_session(&info("child-a")));
        assert_eq!(state.sidebar_root("child-a"), Some("root"));
    }

    // --- Shepherd runs in the sidebar -----------------------------------

    fn at(id: &str, updated_ms: u64) -> AgentSessionInfo {
        let mut info = info(id);
        info.updated_ms = updated_ms;
        info
    }

    /// A UI with these sessions on this computer and nothing else.
    fn fresh(sessions: Vec<AgentSessionInfo>) -> UiState {
        let (tx, _) = crate::model::commands::channel();
        let mut state = UiState::new(tx);
        state.cfg.current_computer = "local".into();
        state.sessions = sessions;
        state
    }

    /// A run on `computer` led by `lead`, with these view items.
    fn run(
        computer: &str,
        lead: &str,
        items: serde_json::Value,
    ) -> super::super::orchestration::MaoRun {
        super::super::orchestration::MaoRun {
            id: format!("o_{lead}"),
            computer: computer.into(),
            coder_asid: lead.into(),
            v2: super::super::orchestration::parse_v2(&json!({ "items": items })),
            ..Default::default()
        }
    }

    fn bot(task: &str, asid: &str) -> serde_json::Value {
        json!({"task_id": task, "role": "bot", "asid": asid, "status": {"kind": "running"}})
    }

    #[test]
    fn a_runs_bot_sessions_sit_under_the_lead_not_beside_it() {
        let now = super::super::now_ms();
        let mut state = fresh(
            ["lead", "bot-a", "bot-b-first", "bot-b", "review", "other"]
                .into_iter()
                .map(|id| at(id, now))
                .collect(),
        );
        state.orchestration.runs.push(run(
            "local",
            "lead",
            json!([
                {"task_id": "t0", "role": "lead", "asid": "lead"},
                bot("t1", "bot-a"),
                {"task_id": "t2", "role": "bot", "asid": "bot-b", "attempt": 2,
                 "attempts": [
                    {"n": 1, "asid": "bot-b-first", "end_reason": "taken_over"},
                    {"n": 2, "asid": "bot-b"}
                 ]},
                {"task_id": "t3", "role": "review", "asid": "review"}
            ]),
        ));

        let mut top = sessions::listed(&state);
        top.sort();
        assert_eq!(top, vec!["lead", "other"]);
        state.sidebar_all_sessions = true;
        let mut top = sessions::listed(&state);
        top.sort();
        assert_eq!(top, vec!["lead", "other"]);

        let (children, expanded) = sessions::group_of(&state, "local", "lead");
        let mut children: Vec<_> = children
            .into_iter()
            .map(|(_, id, role)| (id, role))
            .collect();
        children.sort();
        assert_eq!(
            children,
            vec![
                ("bot-a".to_string(), "Bot".to_string()),
                ("bot-b".to_string(), "Bot".to_string()),
                ("bot-b-first".to_string(), "Bot".to_string()),
                ("review".to_string(), "Review".to_string()),
            ]
        );
        assert!(!expanded, "a run's group starts collapsed");
        // The session a takeover replaced keeps its Lead for selection and
        // stays out of the palette and the running list.
        assert_eq!(state.sidebar_root("bot-b-first"), Some("lead"));
        assert!(sessions::is_hidden_sidebar_session(
            &state,
            &info("bot-b-first")
        ));
        assert!(!sessions::is_hidden_sidebar_session(&state, &info("lead")));
    }

    #[test]
    fn recent_count_and_order_ignore_children_but_follow_their_activity() {
        let now = super::super::now_ms();
        // The Lead itself is older than the recent window; its Bot is the
        // newest activity of all.
        let old = now - 3 * 24 * 60 * 60 * 1000 - 1;
        let mut state = fresh(vec![
            at("lead", old),
            at("other", now - 500),
            at("bot", now - 10),
        ]);
        state
            .orchestration
            .runs
            .push(run("local", "lead", json!([bot("t1", "bot")])));

        assert_eq!(sessions::listed(&state), vec!["lead", "other"]);
        assert_eq!(sessions::delegated_and_count(&state).1, 2);
        state.sidebar_all_sessions = true;
        assert_eq!(sessions::delegated_and_count(&state).1, 2);

        // Once the other session is newer than the Bot, it leads again.
        state.sidebar_all_sessions = false;
        state.sessions[1].updated_ms = now;
        assert_eq!(sessions::listed(&state), vec!["other", "lead"]);
    }

    #[test]
    fn a_child_waiting_for_the_person_opens_its_group() {
        let now = super::super::now_ms();
        let mut state = fresh(vec![
            at("lead", now),
            at("bot", now),
            at("lead-2", now),
            at("bot-2", now),
        ]);
        state
            .orchestration
            .runs
            .push(run("local", "lead", json!([bot("t1", "bot")])));
        assert!(!sessions::group_of(&state, "local", "lead").1);

        state.waiting_forms.insert(
            "bot".into(),
            vec![serde_json::from_value(
                json!({"id":"q","asid":"bot","title":"Question","fields":[],"nonblocking":false}),
            )
            .unwrap()],
        );
        assert!(sessions::group_of(&state, "local", "lead").1);
        // The person closes it while the Bot still waits: it stays closed.
        state.toggle_session_group("local", "lead", true);
        assert!(!sessions::group_of(&state, "local", "lead").1);

        // A failed item of a run still going opens its group, and only
        // while it is failed.
        let failed = json!([{"task_id": "t2", "role": "bot", "asid": "bot-2",
                             "status": {"kind": "failed", "reason": "exit 1"}}]);
        state
            .orchestration
            .runs
            .push(run("local", "lead-2", failed));
        assert!(sessions::group_of(&state, "local", "lead-2").1);
        state.orchestration.runs[1] = run("local", "lead-2", json!([bot("t2", "bot-2")]));
        assert!(!sessions::group_of(&state, "local", "lead-2").1);
    }

    #[test]
    fn delegated_sessions_without_a_main_session_share_one_group() {
        let now = super::super::now_ms();
        let mut state = fresh(vec![
            at("lead", now),
            at("bot", now),
            at("orphan-bot", now),
            at("old-child", now),
        ]);
        state
            .orchestration
            .runs
            .push(run("local", "lead", json!([bot("t1", "bot")])));
        // A run whose Lead session was deleted.
        state.orchestration.runs.push(run(
            "local",
            "deleted-lead",
            json!([bot("t2", "orphan-bot")]),
        ));
        // Older lineage naming a root that is gone.
        state.remember_subagent_context("old-child", Some("deleted-root"));

        assert_eq!(sessions::listed(&state), vec!["lead"]);
        let (mut members, count) = sessions::delegated_and_count(&state);
        members.sort();
        assert_eq!(
            members,
            vec![
                ("local".to_string(), "old-child".to_string()),
                ("local".to_string(), "orphan-bot".to_string()),
            ]
        );
        assert_eq!(count, 1);
    }

    #[test]
    fn a_remote_bot_groups_under_its_lead_in_both_scopes() {
        let now = super::super::now_ms();
        let mut state = fresh(vec![at("lead", now)]);
        state
            .computer_data
            .entry("mini".into())
            .or_default()
            .sessions = vec![at("remote-bot", now), at("mini-own", now - 5)];
        state
            .orchestration
            .runs
            .push(run("local", "lead", json!([bot("t1", "remote-bot")])));

        for scope in ["local", "all"] {
            state.cfg.sidebar_computer = scope.into();
            let listed = sessions::listed(&state);
            assert!(listed.contains(&"lead".to_string()), "{scope}: {listed:?}");
            assert!(
                !listed.contains(&"remote-bot".to_string()),
                "{scope}: {listed:?}"
            );
            let (children, _) = sessions::group_of(&state, "local", "lead");
            assert_eq!(
                children,
                vec![(
                    "mini".to_string(),
                    "remote-bot".to_string(),
                    "Bot".to_string()
                )],
                "{scope}"
            );
            assert!(
                sessions::delegated_and_count(&state).0.is_empty(),
                "{scope}"
            );
        }
        // Seen from the Bot's computer alone, its Lead is not in the list.
        state.cfg.sidebar_computer = "mini".into();
        assert_eq!(sessions::listed(&state), vec!["mini-own"]);
        assert_eq!(
            sessions::delegated_and_count(&state).0,
            vec![("mini".to_string(), "remote-bot".to_string())]
        );
    }
}
