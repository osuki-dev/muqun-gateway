//! Keeps the status icon (`platform/tray.rs`) in step with what needs the
//! owner (approvals and questions waiting, by session) and the most recent
//! main sessions for 1-click switching.

use super::copy::tr;
use super::UiState;
use crate::platform::tray::{TrayRecentSession, Words};

const MAX_RECENT_TRAY_SESSIONS: usize = 6;
const MAX_TRAY_TITLE_CHARS: usize = 32;

/// The tray's words for `count` sessions waiting.
pub fn words(language: crate::config::Language, count: usize) -> Words {
    let waiting = (count > 0).then(|| {
        if count == 1 {
            tr(language, "1 session needs you")
        } else {
            tr(language, &format!("{count} sessions need you"))
        }
    });
    Words {
        open: tr(language, "Open Muqun"),
        settings: tr(language, "Settings"),
        recent: tr(language, "Recent sessions"),
        quit: tr(language, "Quit Muqun"),
        tooltip: match &waiting {
            Some(w) => format!("Muqun · {w}"),
            None => "Muqun".into(),
        },
        waiting,
    }
}

fn clip_label(raw: &str, max_chars: usize) -> String {
    let clean: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    match clean.char_indices().nth(max_chars) {
        Some((at, _)) => format!("{}…", clean[..at].trim_end()),
        None => clean,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TrayShown {
    fingerprint: u64,
    language: crate::config::Language,
    waiting: Vec<(String, String)>,
    recent: Vec<TrayRecentSession>,
}

impl UiState {
    fn tray_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.cfg.general.language as u8).hash(&mut h);
        (self.mode == super::Mode::Session).hash(&mut h);
        self.selected.hash(&mut h);
        self.current_computer().hash(&mut h);
        self.agents.len().hash(&mut h);
        for info in &self.sessions {
            info.asid.0.hash(&mut h);
            info.updated_ms.hash(&mut h);
            info.title.hash(&mut h);
            info.parent_id.hash(&mut h);
            self.waiting_perms
                .get(&info.asid.0)
                .map_or(0, Vec::len)
                .hash(&mut h);
            self.waiting_forms
                .get(&info.asid.0)
                .map_or(0, Vec::len)
                .hash(&mut h);
        }
        let mut remote_keys: Vec<&String> = self.computer_data.keys().collect();
        remote_keys.sort_unstable();
        for comp in remote_keys {
            comp.hash(&mut h);
            if let Some(data) = self.computer_data.get(comp) {
                for info in &data.sessions {
                    info.asid.0.hash(&mut h);
                    info.updated_ms.hash(&mut h);
                    info.title.hash(&mut h);
                    info.parent_id.hash(&mut h);
                }
            }
        }
        h.finish()
    }

    pub(super) fn tray_recent_sessions(
        &self,
        waiting: &[(String, String)],
    ) -> Vec<TrayRecentSession> {
        let active_comp = self.active_session_computer();
        let index = super::session_lineage::LineageIndex::new(self);
        let children = index.children_by_root();
        let active_root = (self.mode == super::Mode::Session)
            .then(|| {
                self.selected
                    .as_deref()
                    .map(|id| index.sidebar_root(id).unwrap_or(id))
            })
            .flatten();

        let mut sessions = index.sidebar_sessions();
        sessions.sort_by_cached_key(|(computer, info)| {
            let group_ms = children
                .get(&(computer.clone(), info.asid.0.clone()))
                .into_iter()
                .flatten()
                .map(|(_, child)| child.updated_ms)
                .fold(info.updated_ms, u64::max);
            (
                std::cmp::Reverse(group_ms),
                info.asid.0.clone(),
                computer.clone(),
            )
        });

        let mut out = Vec::with_capacity(MAX_RECENT_TRAY_SESSIONS);
        for (computer, info) in sessions {
            if info.asid.0.starts_with("new-")
                || waiting.iter().any(|(asid, _)| asid == &info.asid.0)
            {
                continue;
            }
            let norm_comp = crate::config::normalize_active_computer(&computer);
            let active = active_root == Some(info.asid.0.as_str()) && norm_comp == active_comp;
            let title = clip_label(&super::title_of(info), MAX_TRAY_TITLE_CHARS);
            let agent = self.agent_name(&info.agent_id);
            let base = if agent.is_empty() || title.eq_ignore_ascii_case(&agent) {
                title
            } else {
                format!("{title} · {agent}")
            };
            let label = if Self::is_remote_computer_id(&norm_comp) {
                format!("{base} ({})", self.computer_short_name(&norm_comp))
            } else {
                base
            };
            out.push(TrayRecentSession {
                computer: norm_comp,
                asid: info.asid.0.clone(),
                label,
                active,
            });
            if out.len() >= MAX_RECENT_TRAY_SESSIONS {
                break;
            }
        }
        out
    }

    /// Refresh the tray when waiting sessions, recent sessions, or language changed.
    pub fn sync_tray(&mut self) {
        if !crate::platform::tray::active() {
            return;
        }
        let fingerprint = self.tray_fingerprint();
        if self
            .tray_shown
            .as_ref()
            .is_some_and(|shown| shown.fingerprint == fingerprint)
        {
            return;
        }
        let mut waiting: Vec<(String, String)> = self
            .sessions
            .iter()
            .filter(|s| {
                self.waiting_perms
                    .get(&s.asid.0)
                    .is_some_and(|p| !p.is_empty())
                    || self
                        .waiting_forms
                        .get(&s.asid.0)
                        .is_some_and(|f| !f.is_empty())
            })
            .map(|s| (s.asid.0.clone(), super::title_of(s)))
            .collect();
        waiting.sort();
        let recent = self.tray_recent_sessions(&waiting);
        let language = self.cfg.general.language;
        let unchanged = self.tray_shown.as_ref().is_some_and(|shown| {
            shown.language == language && shown.waiting == waiting && shown.recent == recent
        });
        let next = TrayShown {
            fingerprint,
            language,
            waiting,
            recent,
        };
        if !unchanged {
            crate::platform::tray::update(
                &words(language, next.waiting.len()),
                &next.waiting,
                &next.recent,
            );
        }
        self.tray_shown = Some(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::commands::channel;
    use muqun_gateway::agents::{AgentSessionId, AgentSessionInfo, AgentSessionStatus};

    fn session(asid: &str, agent: &str, title: &str, updated_ms: u64) -> AgentSessionInfo {
        serde_json::from_value(serde_json::json!({
            "asid": asid,
            "agent_id": agent,
            "title": title,
            "directory": "/tmp",
            "status": AgentSessionStatus::Idle,
            "updated_ms": updated_ms,
        }))
        .unwrap()
    }

    #[test]
    fn tray_recent_sessions_orders_newest_marks_active_and_skips_placeholders_and_waiting() {
        let (tx, _rx) = channel();
        let mut s = UiState::new(tx);
        s.sessions = vec![
            session("new-1", "pi", "Optimistic start", 500),
            session("s-wait", "claude", "Needs approval", 400),
            session("s-active", "opencode", "Sidebar layout cleanup", 300),
            session("s-older", "codex", "Windows tray menu", 200),
        ];
        s.mode = crate::ui::Mode::Session;
        s.selected = Some(AgentSessionId("s-active".into()).0);

        let waiting = vec![("s-wait".to_string(), "Needs approval".to_string())];
        let recent = s.tray_recent_sessions(&waiting);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].asid, "s-active");
        assert!(recent[0].active);
        assert!(recent[0].label.contains("Sidebar layout cleanup"));
        assert_eq!(recent[1].asid, "s-older");
        assert!(!recent[1].active);
    }
}
