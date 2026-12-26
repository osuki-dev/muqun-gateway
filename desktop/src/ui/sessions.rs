//! The sidebar: navigation rows and the project tree of sessions.

use std::collections::HashMap;
use std::path::PathBuf;

use muqun_gateway::agents::{AgentProject, AgentSessionId};
use rune::El;
use rune::{el, TextEdit, Tx};
use rune_kit::glyphs::{FOLDER, FOLDER_OPEN, SEARCH};
use rune_kit::shell::{Sidebar, SidebarRow};
use rune_kit::{Kit, Menu, MenuItem, TextInput};

use super::icons::{INBOX, SETTINGS, TASK};
use super::{now_ms, title_of, Activity, Mode, OpenMenu, UiState};
use crate::config::ConfigEdit;
use crate::model::commands::Command;
use crate::model::projects::{
    derive, flatten, Project, ProjectPrefs, Sources, TreeOptions, TreeRow,
};
use crate::model::types::ListedSession;

const DEFAULT_OPEN: usize = 3;
const PER_PROJECT: usize = 8;
const RECENT_LIMIT: usize = 100;
pub(super) const RECENT_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Whether a session is grouped (a subagent, or a session a run gave work
/// to) rather than a main session. Reads the runs once: build it once per
/// list, then ask it per session.
pub(super) fn hidden_sidebar_filter(
    s: &UiState,
) -> impl Fn(&muqun_gateway::agents::AgentSessionInfo) -> bool + '_ {
    let runs = super::session_lineage::RunLineage::new(&s.orchestration.runs).internal;
    let curr = crate::config::normalize_active_computer(s.current_computer());
    move |info| {
        s.is_subagent_session(info)
            || runs.contains(info.asid.0.as_str())
            || super::orchestration::bots::is_bot_backing_session(s, &curr, &info.asid.0)
    }
}

type Session = muqun_gateway::agents::AgentSessionInfo;
/// Grouped sessions by their main session's `(computer, asid)`; each child
/// with the computer it runs on.
type Children = HashMap<(String, String), Vec<(String, Session)>>;

struct SidebarPass<'a> {
    index: super::session_lineage::LineageIndex<'a>,
    all_sessions: Vec<(String, &'a muqun_gateway::agents::AgentSessionInfo)>,
    recent_sessions: Option<Vec<(String, &'a muqun_gateway::agents::AgentSessionInfo)>>,
    by_id: HashMap<&'a str, (String, &'a muqun_gateway::agents::AgentSessionInfo)>,
    selected_root: Option<&'a str>,
    children_by_root: Children,
    now: u64,
}

impl<'a> SidebarPass<'a> {
    fn new(s: &'a UiState) -> Self {
        let now = now_ms();
        let index = super::session_lineage::LineageIndex::new(s);
        let all_sessions = index.sidebar_sessions();
        let mut by_id = HashMap::with_capacity(all_sessions.len());
        for (computer, info) in &all_sessions {
            by_id
                .entry(info.asid.0.as_str())
                .or_insert_with(|| (computer.clone(), *info));
        }
        let selected_root = s.selected.as_deref().and_then(|id| index.sidebar_root(id));
        let children_by_root = index.children_by_root();
        let recent_sessions = (!s.sidebar_all_sessions).then(|| {
            recent_sessions_from(
                s,
                &index,
                &children_by_root,
                all_sessions.clone(),
                selected_root,
                now,
            )
        });
        Self {
            index,
            all_sessions,
            recent_sessions,
            by_id,
            selected_root,
            children_by_root,
            now,
        }
    }

    fn recent(&self, s: &'a UiState) -> Vec<(String, &'a muqun_gateway::agents::AgentSessionInfo)> {
        if let Some(ref cached) = self.recent_sessions {
            cached.clone()
        } else {
            recent_sessions_from(
                s,
                &self.index,
                &self.children_by_root,
                self.all_sessions.clone(),
                self.selected_root,
                self.now,
            )
        }
    }
}

fn recent_sessions(
    s: &UiState,
    now: u64,
) -> Vec<(String, &muqun_gateway::agents::AgentSessionInfo)> {
    let index = super::session_lineage::LineageIndex::new(s);
    let sessions = index.sidebar_sessions();
    let selected_root = s.selected.as_deref().and_then(|id| index.sidebar_root(id));
    let children = index.children_by_root();
    recent_sessions_from(s, &index, &children, sessions, selected_root, now)
}

/// A main session's activity time: its own, or its newest grouped child's.
fn group_updated(children: &Children, computer: &str, info: &Session) -> u64 {
    children
        .get(&(computer.to_string(), info.asid.0.clone()))
        .into_iter()
        .flatten()
        .map(|(_, child)| child.updated_ms)
        .fold(info.updated_ms, u64::max)
}

/// Main sessions only (grouped children never take a place of their own),
/// newest activity first, a child's activity counting for its main session.
fn recent_sessions_from<'a>(
    s: &'a UiState,
    index: &super::session_lineage::LineageIndex<'a>,
    children: &Children,
    mut sessions: Vec<(String, &'a muqun_gateway::agents::AgentSessionInfo)>,
    selected_root: Option<&'a str>,
    now: u64,
) -> Vec<(String, &'a muqun_gateway::agents::AgentSessionInfo)> {
    let last_seen = |(computer, info): &(String, &muqun_gateway::agents::AgentSessionInfo)| {
        group_updated(children, computer, info)
            .max(info.time_viewed.unwrap_or(0))
            .max(
                s.sidebar_opened
                    .get(&format!("{computer}:{}", info.asid.0))
                    .copied()
                    .unwrap_or(0),
            )
    };
    // Sort strictly by actual session activity (`updated_ms`), never by
    // `time_viewed` or `sidebar_opened`, so hovering split tiles or clicking
    // a sidebar row only moves the highlight and never reorders the list.
    sessions.sort_by_cached_key(|(computer, info)| {
        (
            std::cmp::Reverse(group_updated(children, computer, info)),
            info.asid.0.clone(),
            computer.clone(),
        )
    });
    let active_comp = s.active_session_computer();
    let open_tile_roots: std::collections::HashSet<(String, String)> = s
        .tiles
        .iter()
        .enumerate()
        .filter_map(|(i, tile)| {
            let open = tile.asid.as_deref()?;
            let root = index.sidebar_root(open).unwrap_or(open).to_string();
            Some((s.tile_computer(i), root))
        })
        .collect();
    let busy = |computer: &str, info: &Session| {
        matches!(
            s.activity_on(computer, info),
            Activity::Working | Activity::NeedsYou
        )
    };
    // Sessions open now (the focused one and every tile's), on their own
    // computers: a main session stays while one of its children is open,
    // even when the child runs on another computer than its Lead.
    let mut open: std::collections::HashSet<(String, &str)> = s
        .tiles
        .iter()
        .enumerate()
        .filter_map(|(i, tile)| Some((s.tile_computer(i), tile.asid.as_deref()?)))
        .collect();
    if let Some(sel) = s.selected.as_deref() {
        open.insert((active_comp.clone(), sel));
    }
    let mut active_roots: std::collections::HashSet<(String, String)> = sessions
        .iter()
        .filter(|(computer, info)| busy(computer, info))
        .map(|(computer, info)| {
            let root = index
                .sidebar_root(&info.asid.0)
                .unwrap_or(&info.asid.0)
                .to_string();
            (computer.clone(), root)
        })
        .collect();
    // A child working, needing the person, or open keeps its main session.
    active_roots.extend(
        children
            .iter()
            .filter(|(_, list)| {
                list.iter().any(|(c, child)| {
                    busy(c, child)
                        || index.child_needs_you(c, child)
                        || open.contains(&(c.clone(), child.asid.0.as_str()))
                })
            })
            .map(|(key, _)| key.clone()),
    );
    let mut ordinary = 0;
    sessions.retain(|entry| {
        let (computer, info) = entry;
        let id = &info.asid.0;
        if (computer == &active_comp && selected_root == Some(id.as_str()))
            || open_tile_roots.contains(&(computer.clone(), id.clone()))
            || s.cfg.general.pinned.contains(id)
            || active_roots.contains(&(computer.clone(), id.clone()))
        {
            return true;
        }
        if now.saturating_sub(last_seen(entry)) > RECENT_AGE_MS || ordinary >= RECENT_LIMIT {
            return false;
        }
        ordinary += 1;
        true
    });
    sessions
}

fn nav(s: &UiState, k: &Kit, label: &str, icon: &'static rune::Icon, mode: Mode) -> El {
    // The theme's own glyph for the row, when its pack draws one.
    let themed = match mode {
        Mode::Settings => Some("chrome.settings"),
        _ => None,
    }
    .and_then(|name| {
        let color = if s.mode == mode {
            k.c.text_base
        } else {
            k.c.text_muted
        };
        super::art::themed_glyph(s, name, 16.0, color)
    });
    let row = SidebarRow::new(label);
    let mut row = match themed {
        Some(glyph) => row.avatar(glyph),
        None => row.icon(icon),
    }
    .selected(
        s.mode == mode && (mode != Mode::Settings || s.settings_tab != super::SettingsTab::Plugins),
    )
    .on_select(move |s: &mut UiState, _: &mut Tx| s.go(mode));
    if mode == Mode::Inbox {
        let waiting = s.waiting_count();
        if waiting > 0 {
            row = row.badge(waiting.to_string());
        }
    } else if mode == Mode::Mao {
        let active = s.orchestration.active_count();
        if active > 0 {
            row = row.badge(active.to_string());
        }
    }
    row.build(k).key(format!("nav-{label}"))
}

fn projects_with<'a>(s: &'a UiState, pass: &SidebarPass<'a>) -> Vec<Project> {
    // Search always receives the complete inventory for the selected computer
    // scope. Nothing is deleted, archived or hidden in the backend.
    let recent_only = !s.sidebar_all_sessions && s.search.text.trim().is_empty();
    let sessions = if recent_only {
        pass.recent(s)
    } else {
        pass.all_sessions.clone()
    };
    let listed: Vec<ListedSession> = sessions
        .into_iter()
        .map(|(_, x)| ListedSession {
            asid: x.asid.0.clone(),
            directory: x.directory.clone(),
        })
        .collect();
    let known: Vec<AgentProject> = if s.sidebar_computer() == s.current_computer() {
        s.known_projects.values().flatten().cloned().collect()
    } else {
        Vec::new()
    };
    let recent: Vec<PathBuf> = if s.sidebar_computer() == "local" {
        s.cfg.general.last_cwd.values().cloned().collect()
    } else {
        Vec::new()
    };
    let home = dirs::home_dir();
    let mut projects = derive(&Sources {
        sessions: &listed,
        dirs: &s.directories,
        known: &known,
        recent: &recent,
        prefs: &s.cfg.ui.projects,
        session_pins: &s.cfg.general.pinned,
        home: home.as_deref(),
    });
    if recent_only {
        projects.retain(|p| p.pinned || !p.sessions.is_empty());
    }
    projects
}

fn scope<'a>(s: &'a UiState, pass: &SidebarPass<'a>, k: &Kit, layer: &mut Vec<El>) -> El {
    let open = s.menu == Some(OpenMenu::SidebarScope);
    let language = s.cfg.general.language;
    let t = |word| super::copy::tr(language, word);
    let title = t(if s.sidebar_all_sessions {
        "All sessions"
    } else {
        "Recent sessions"
    });
    let recent_count = pass.recent(s).len();
    let all_count = pass.all_sessions.len();
    let count = if s.sidebar_all_sessions {
        all_count
    } else {
        recent_count
    };
    let tip = format!("{title} ({count})");
    let icon_color = if open {
        k.c.text_base
    } else if s.sidebar_all_sessions {
        k.c.text_accent
    } else {
        k.c.icon_muted
    };
    let mut trigger = rune::row()
        .key("sidebar-scope")
        .size(32.0, 32.0)
        .center()
        .radius(k.radius.md)
        .role("button")
        .label(tip.clone())
        .help(tip)
        .child(super::art::icon_or_glyph(
            s,
            "chrome.parameters",
            &super::icons::catalog::SIDEBAR_FILTER,
            15.0,
            icon_color,
        ));
    if open {
        trigger = trigger.fill(s.look().tint(k.c.layer_01, 0.55));
    } else {
        trigger = trigger.fill(rune::Color::TRANSPARENT).hover(k.c.hover);
    }
    let trigger = k.interactive(trigger).on_press(move |s: &mut UiState| {
        s.menu = (!open).then_some(OpenMenu::SidebarScope);
    });
    let mut menu = Menu::new("sidebar-scope-menu")
        .trigger(trigger)
        .open(open)
        .min_width(210.0)
        .placement(rune_kit::Placement::BottomEnd)
        .on_close(|s: &mut UiState| s.menu = None);
    for (all, word, n) in [
        (true, "All sessions", all_count),
        (false, "Recent sessions", recent_count),
    ] {
        menu = menu.item(
            MenuItem::new(format!("{} ({n})", t(word)))
                .checked(s.sidebar_all_sessions == all)
                .on_select(move |s: &mut UiState| {
                    s.sidebar_all_sessions = all;
                    s.edit(ConfigEdit::SidebarAllSessions(all));
                    s.menu = None;
                }),
        );
    }
    menu.build(k, layer)
}

/// The number beside "Recent sessions"/"All sessions": main sessions only.
#[cfg(test)]
fn session_count(s: &UiState, pass: &SidebarPass<'_>) -> usize {
    if s.sidebar_all_sessions {
        pass.all_sessions.len()
    } else {
        pass.recent(s).len()
    }
}

fn project_label(language: crate::config::Language, p: &Project) -> String {
    if p.is_no_folder() {
        super::copy::tr(language, "No folder")
    } else if p.is_other() {
        super::copy::tr(language, "Other")
    } else {
        format!("{}{}", p.display.0, p.display.1)
    }
}

/// The sidebar's rows, as drawn (folded projects and the search applied).
fn tree_rows(
    s: &UiState,
    all: &[Project],
    by_id: &HashMap<&str, (String, &muqun_gateway::agents::AgentSessionInfo)>,
    children: &Children,
) -> Vec<TreeRow> {
    let query = s.search.text.trim().to_lowercase();
    flatten(
        all,
        &TreeOptions {
            query: &query,
            open: &s.open_projects,
            full: &s.full_projects,
            default_open: if !s.sidebar_all_sessions && query.is_empty() {
                usize::MAX
            } else {
                DEFAULT_OPEN
            },
            per_project: if !s.sidebar_all_sessions && query.is_empty() {
                usize::MAX
            } else {
                PER_PROJECT
            },
        },
        // A search finds a main session by its grouped children's titles too.
        |asid| {
            by_id.get(asid).map(|(computer, info)| {
                let mut title = title_of(info);
                if !query.is_empty() {
                    for (_, child) in children
                        .get(&(computer.clone(), asid.to_string()))
                        .into_iter()
                        .flatten()
                    {
                        title.push('\n');
                        title.push_str(&title_of(child));
                    }
                }
                title
            })
        },
    )
}

/// The sessions the sidebar shows, top to bottom (Alt+↑ / Alt+↓ walk them).
pub fn listed(s: &UiState) -> Vec<String> {
    if !s.sidebar_all_sessions && s.search.text.trim().is_empty() {
        return recent_sessions(s, now_ms())
            .into_iter()
            .map(|(_, i)| i.asid.0.clone())
            .collect();
    }
    let pass = SidebarPass::new(s);
    tree_rows(
        s,
        &projects_with(s, &pass),
        &pass.by_id,
        &pass.children_by_root,
    )
    .into_iter()
    .filter_map(|row| match row {
        TreeRow::Session { asid, .. } => Some(asid),
        _ => None,
    })
    .collect()
}

fn tree<'a>(
    s: &'a UiState,
    pass: &SidebarPass<'a>,
    k: &Kit,
    layer: &mut Vec<El>,
) -> (Vec<El>, bool) {
    if !s.sidebar_all_sessions && s.search.text.trim().is_empty() {
        let recent = pass.recent(s);
        let has_listed = !recent.is_empty();
        let mut out = Vec::with_capacity(recent.len() * 2);
        for (computer, info) in recent {
            push_session_group(s, pass, k, layer, &mut out, &computer, info);
        }
        return (out, has_listed);
    }
    let all = projects_with(s, pass);
    let by_id: HashMap<&str, &Project> = all.iter().map(|p| (p.id.as_str(), p)).collect();
    let rows = tree_rows(s, &all, &pass.by_id, &pass.children_by_root);
    let has_listed = rows.iter().any(|r| matches!(r, TreeRow::Session { .. }));
    let mut out = Vec::with_capacity(rows.len());
    for (i, row) in rows.into_iter().enumerate() {
        match row {
            TreeRow::Gap => out.push(el().key(format!("gap-{i}")).h(8.0).w_full()),
            TreeRow::Project { id, open } => {
                let project = by_id.get(id.as_str());
                let label = project
                    .map_or_else(|| id.clone(), |p| project_label(s.cfg.general.language, p));
                let mut row = SidebarRow::new(label)
                    .icon(if open { &FOLDER_OPEN } else { &FOLDER })
                    .select_only();
                if let Some(p) = project {
                    if let Some(branch) = &p.branch {
                        row = row.detail(super::timeline::clip(branch, 18));
                    }
                }
                let key = format!("project-{id}");
                let editable = project.is_some_and(|p| !p.is_no_folder() && !p.is_other());
                if editable && s.rename_project.as_deref() == Some(id.as_str()) {
                    row = row.renaming(
                        &s.project_edit,
                        |s: &mut UiState| &mut s.project_edit,
                        commit_project_rename,
                        |s: &mut UiState, _: &mut Tx| s.rename_project = None,
                    );
                } else if let (true, Some(p), Some(OpenMenu::Project { id: open_id, at })) =
                    (editable, project, &s.menu)
                {
                    if open_id == &id {
                        mount_project_menu(s, k, layer, p, &key, *at);
                    }
                }
                let toggle_id = id.clone();
                let mut el = row
                    .on_select(move |s: &mut UiState, _: &mut Tx| {
                        s.open_projects.insert(toggle_id.clone(), !open);
                    })
                    .build(k)
                    .key(key);
                if editable {
                    let id = id.clone();
                    el = el.on_secondary_press(move |s: &mut UiState, at, _: &mut Tx| {
                        s.menu = Some(OpenMenu::Project {
                            id: id.clone(),
                            at: Some(at.into()),
                        });
                    });
                }
                out.push(el);
            }
            TreeRow::Session { asid, .. } => {
                if let Some((computer, info)) = pass.by_id.get(asid.as_str()) {
                    push_session_group(s, pass, k, layer, &mut out, computer, info);
                } else {
                    out.push(el().key(format!("session-{asid}")).h(0.0));
                }
            }
            TreeRow::More { project, hidden } => {
                let key = format!("more-{project}");
                out.push(
                    SidebarRow::new(super::copy::localize(
                        s.cfg.general.language,
                        super::copy::tr(s.cfg.general.language, &format!("More ({hidden})")),
                    ))
                    .depth(1)
                    .select_only()
                    .on_select(move |s: &mut UiState, _: &mut Tx| {
                        s.full_projects.insert(project.clone());
                    })
                    .build(k)
                    .key(key),
                );
            }
        }
    }
    (out, has_listed)
}

/// The prefs the owner set for a project root (defaults when none).
fn prefs_of(s: &UiState, root: &str) -> ProjectPrefs {
    s.cfg.ui.projects.get(root).cloned().unwrap_or_default()
}

fn set_prefs(s: &mut UiState, root: &str, change: impl FnOnce(&mut ProjectPrefs)) {
    let mut prefs = prefs_of(s, root);
    change(&mut prefs);
    s.menu = None;
    s.edit(ConfigEdit::Project {
        root: root.to_string(),
        prefs,
    });
}

fn commit_project_rename(s: &mut UiState, _: &mut Tx) {
    if let Some(root) = s.rename_project.take() {
        let name = s.project_edit.text.trim().to_string();
        set_prefs(s, &root, |p| p.name = (!name.is_empty()).then_some(name));
    }
}

fn context_menu_point(row_key: &str, at: Option<super::MenuPoint>) -> (f32, f32) {
    at.map(|p| (p.x, p.y))
        .or_else(|| rune::memo::window_layout_with(row_key, |r| (r[0], r[1] + r[3])))
        .unwrap_or((0.0, 0.0))
}

/// Pin, hide, rename: one project's context menu, opened on secondary press.
fn mount_project_menu(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    p: &Project,
    row_key: &str,
    at: Option<super::MenuPoint>,
) {
    let prefs = prefs_of(s, &p.id);
    let id = p.id.clone();
    let name = prefs.name.clone().unwrap_or_else(|| p.display.1.clone());
    let (pin_id, hide_id, reset_id) = (id.clone(), id.clone(), id.clone());
    let language = s.cfg.general.language;
    let t = |en: &'static str| super::copy::tr_ref(language, en);
    let (x, y) = context_menu_point(row_key, at);
    let mut menu = Menu::new(format!("pmenu-{id}"))
        .label(t("Project actions"))
        .open(true)
        .at(x, y)
        .min_width(180.0)
        .focus_return(row_key)
        .modal_secondary_repost(true)
        .on_close(|s: &mut UiState| s.menu = None)
        .item(
            MenuItem::new(if prefs.pinned {
                t("Unpin project")
            } else {
                t("Pin project")
            })
            .on_select(move |s: &mut UiState| set_prefs(s, &pin_id, |p| p.pinned = !p.pinned)),
        )
        .item(
            MenuItem::new(if prefs.hidden {
                t("Show project")
            } else {
                t("Hide project")
            })
            .on_select(move |s: &mut UiState| set_prefs(s, &hide_id, |p| p.hidden = !p.hidden)),
        )
        .item(
            MenuItem::new(t("Rename…")).on_select(move |s: &mut UiState| {
                s.menu = None;
                s.rename_project = Some(id.clone());
                s.project_edit = TextEdit::new(name.clone());
                s.project_edit.focused = true;
            }),
        );
    if prefs.name.is_some() {
        menu = menu.item(
            MenuItem::new(t("Reset name"))
                .on_select(move |s: &mut UiState| set_prefs(s, &reset_id, |p| p.name = None)),
        );
    }
    menu.build_overlay(k, layer);
}

fn commit_rename(s: &mut UiState, _: &mut Tx) {
    let Some(asid) = s.rename_asid.take() else {
        return;
    };
    let comp = s
        .rename_computer
        .take()
        .or_else(|| s.computer_of_session(&asid))
        .unwrap_or_else(|| s.current_computer().to_string());
    let title = s.rename_edit.text.trim().to_string();
    if title.is_empty() {
        return;
    }
    if comp == s.current_computer() {
        if let Some(info) = s.sessions.iter_mut().find(|i| i.asid.0 == asid) {
            info.title = title.clone();
        }
    } else if let Some(data) = s.computer_data.get_mut(&comp) {
        if let Some(info) = data.sessions.iter_mut().find(|i| i.asid.0 == asid) {
            info.title = title.clone();
        }
    }
    super::orchestration::on_user_renamed_session(s, &asid, &title);
    s.sync_session_computer(&comp, &asid);
    s.send(Command::RenameSession {
        asid: AgentSessionId(asid),
        title,
    });
}

pub(super) fn agent_supports_move_session(agent_id: &str) -> bool {
    matches!(
        agent_id,
        "opencode"
            | "pi"
            | "claude"
            | "antigravity"
            | "gemini"
            | "copilot"
            | "grok"
            | "deepseek"
            | "qoder"
            | "fx"
    )
}

pub(super) fn pick_session_working_directory(s: &mut UiState, computer: &str, asid: &str) {
    let language = s.cfg.general.language;
    s.menu = None;
    if UiState::is_remote_computer_id(computer) {
        s.toast_error(
            super::copy::tr_ref(language, "Change working directory"),
            Some(
                super::copy::tr_ref(
                    language,
                    "Pick a folder on the computer that owns this session.",
                )
                .to_string(),
            ),
        );
        return;
    }
    if !s.in_split() && s.current_computer() != computer {
        s.switch_computer(computer.to_owned());
    } else {
        s.sync_session_computer(computer, asid);
    }
    let start = s
        .session_on_computer(computer, asid)
        .or_else(|| s.session_by_id(asid))
        .and_then(|i| i.directory.clone())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir());
    let owned_asid = asid.to_owned();
    crate::platform::dialogs::pick_folder(
        super::copy::tr_ref(language, "Change working directory"),
        start,
        move |folder| {
            crate::platform::dialogs::post(crate::model::inbox::UiAction::SessionMovePicked {
                asid: owned_asid.clone(),
                directory: folder,
            });
        },
    );
}

fn start_rename(s: &mut UiState, computer: &str, asid: &str) {
    let computer = crate::config::normalize_active_computer(computer);
    if !s.in_split() && s.current_computer() != computer {
        s.switch_computer(computer.clone());
    }
    let title = s
        .session_on_computer(&computer, asid)
        .map(title_of)
        .unwrap_or_default();
    s.menu = None;
    s.rename_computer = Some(computer);
    s.rename_asid = Some(asid.to_string());
    s.rename_edit = TextEdit::new(title);
    s.rename_edit.focused = true;
}

/// Rename, pin, fork, delete: one session's context menu, opened on secondary press.
fn mount_session_menu(
    s: &UiState,
    k: &Kit,
    layer: &mut Vec<El>,
    computer: &str,
    asid: &str,
    row_key: &str,
    at: Option<super::MenuPoint>,
) {
    let pinned = s.cfg.general.pinned.iter().any(|p| p == asid);
    let id = asid.to_string();
    let comp = computer.to_string();
    let (rename_id, pin_id, fork_id, delete_id) = (id.clone(), id.clone(), id.clone(), id.clone());
    let (rename_comp, split_comp, fork_comp, delete_comp) =
        (comp.clone(), comp.clone(), comp.clone(), comp.clone());
    let (move_id, move_comp) = (id.clone(), comp.clone());
    let split_id = id.clone();
    let can_move = s
        .session_on_computer(computer, asid)
        .is_some_and(|info| agent_supports_move_session(&info.agent_id));
    let language = s.cfg.general.language;
    let t = |en: &'static str| super::copy::tr_ref(language, en);
    let (x, y) = context_menu_point(row_key, at);
    let mut menu = Menu::new(format!("smenu-{computer}-{id}"))
        .label(t("Session actions"))
        .open(true)
        .at(x, y)
        .min_width(180.0)
        .focus_return(row_key)
        .modal_secondary_repost(true)
        .on_close(|s: &mut UiState| s.menu = None)
        .item(
            MenuItem::new(t("Rename…"))
                .on_select(move |s: &mut UiState| start_rename(s, &rename_comp, &rename_id)),
        );
    if can_move {
        menu = menu.item(MenuItem::new(t("Change working directory…")).on_select(
            move |s: &mut UiState| {
                pick_session_working_directory(s, &move_comp, &move_id);
            },
        ));
    }
    menu.item(
        MenuItem::new(if pinned { t("Unpin") } else { t("Pin") }).on_select(
            move |s: &mut UiState| {
                s.menu = None;
                s.edit(ConfigEdit::TogglePin(pin_id.clone()));
            },
        ),
    )
    .item(
        MenuItem::new(t("Add to split view")).on_select(move |s: &mut UiState| {
            s.menu = None;
            s.open_in_tile_on(&split_comp, &split_id);
        }),
    )
    .item(MenuItem::new(t("Fork")).on_select(move |s: &mut UiState| {
        s.menu = None;
        if !s.in_split() && s.current_computer() != fork_comp {
            s.switch_computer(fork_comp.clone());
        } else {
            s.sync_session_computer(&fork_comp, &fork_id);
        }
        s.send(Command::ForkSession {
            asid: AgentSessionId(fork_id.clone()),
            message_id: None,
        });
    }))
    .separator()
    .item(
        MenuItem::new(t("Delete"))
            .danger(true)
            .on_select(move |s: &mut UiState| {
                s.menu = None;
                s.delete_session_on(&delete_comp, &delete_id);
            }),
    )
    .build_overlay(k, layer);
}

/// The agent's mark with a small lit dot at its corner: breathing in the
/// agent's colour while it works, the warning colour while it waits on the
/// owner, the danger colour when it failed.
fn avatar_with_state(
    s: &UiState,
    k: &Kit,
    look: &crate::theme::look::Look,
    info: &muqun_gateway::agents::AgentSessionInfo,
    activity: Activity,
) -> El {
    let mark = super::agents::mark(&info.agent_id, 14.0, s.dark);
    let dot = |c: rune::Color| {
        el().size(7.0, 7.0)
            .radius(3.5)
            .fill(c)
            .border(1.5, k.c.bg_deep)
    };
    let badge = match activity {
        Activity::Working => {
            let c = super::agents::color(&info.agent_id, s.dark);
            Some(
                look.pulse(
                    el().size(7.0, 7.0)
                        .absolute(10.0, 10.0)
                        .child(look.spark(dot(c), c)),
                ),
            )
        }
        Activity::NeedsYou => {
            let c = k.c.warning.icon;
            Some(
                look.pulse(
                    el().size(7.0, 7.0)
                        .absolute(10.0, 10.0)
                        .child(look.spark(dot(c), c)),
                ),
            )
        }
        Activity::Failed => Some(dot(k.c.danger.icon).absolute(10.0, 10.0)),
        Activity::Idle => None,
    };
    let mut avatar = el().size(16.0, 16.0).center().child(mark);
    if let Some(b) = badge {
        avatar = avatar.child(b.a11y_hidden());
    }
    avatar
}

fn child_role_label(
    s: &UiState,
    pass: &SidebarPass<'_>,
    child: &Session,
    language: crate::config::Language,
) -> String {
    let cid = child.asid.0.as_str();
    if let Some(role) = pass.index.mao_role_of(cid) {
        return super::copy::tr(language, role);
    }
    if let Some(role) = child
        .agent_role
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let agent_display = s.agent_name(&child.agent_id);
        let fallback = super::agents::fallback_name(&child.agent_id);
        if !role.eq_ignore_ascii_case(&child.agent_id)
            && !role.eq_ignore_ascii_case(&agent_display)
            && !role.eq_ignore_ascii_case(fallback)
        {
            return role.to_string();
        }
    }
    String::new()
}

/// The key a group keeps its expand/collapse choice under.
fn group_key(computer: &str, root: &str) -> String {
    format!("{computer}:{root}")
}

/// The key that remembers a need the person closed a group on.
pub(super) fn need_key(group: &str, need: &str) -> String {
    format!("{group}\u{1f}{need}")
}

/// The key that lifts a group's row cap.
fn all_rows_key(group: &str) -> String {
    need_key(group, "all")
}

/// Whether a group shows its children.
/// - The person's explicit expand wins.
/// - A need the person has not closed the group on opens it, even after an
///   earlier collapse: closing it while that need lasts holds, a new need
///   (another child, or the same child again after it stopped) reopens it.
/// - Otherwise an explicit collapse holds, and an untouched group opens
///   only for `auto` (the open session is in it, or a search matches a
///   child). Working children alone leave it closed: the row says so.
fn is_group_expanded(s: &UiState, key: &str, needs: &[String], auto: bool) -> bool {
    if s.sidebar_expanded_groups.contains(key) {
        return true;
    }
    if needs
        .iter()
        .any(|need| !s.sidebar_collapsed_groups.contains(&need_key(key, need)))
    {
        return true;
    }
    !s.sidebar_collapsed_groups.contains(key) && auto
}

/// What a group's children say, as its main row and its opening use them.
struct GroupState<'p> {
    children: &'p [(String, Session)],
    /// Children working or waiting on the person (the badge).
    working: usize,
    /// One name per current need: a waiting permission, question or remote
    /// request, or a failed item's task and attempt.
    needs: Vec<String>,
    /// The open session is one of the children, on its own computer.
    viewing: bool,
    expanded: bool,
}

/// The names of what a child needs the person for, added to `out`.
fn child_needs(
    s: &UiState,
    pass: &SidebarPass<'_>,
    comp: &str,
    child: &Session,
    out: &mut Vec<String>,
) {
    let asid = child.asid.0.as_str();
    if s.activity_on(comp, child) == Activity::NeedsYou {
        let before = out.len();
        for p in s.waiting_perms.get(asid).into_iter().flatten() {
            out.push(format!("{asid}/p/{}", p.id));
        }
        for f in s.waiting_forms.get(asid).into_iter().flatten() {
            out.push(format!("{asid}/f/{}", f.id));
        }
        for p in s.fleet_pending.get(comp).into_iter().flatten() {
            if p.asid == asid {
                out.push(format!("{asid}/r/{}", p.request));
            }
        }
        if out.len() == before {
            out.push(format!("{asid}/w"));
        }
    }
    if let Some((task, attempt)) = pass.index.failed_item(asid) {
        out.push(format!("{asid}/x/{task}/{attempt}"));
    }
}

/// Reads a group's children once: badge count, needs, the open session,
/// and whether the group is open.
fn group_state<'p>(
    s: &UiState,
    pass: &SidebarPass<'_>,
    key: &str,
    root: Option<&str>,
    children: &'p [(String, Session)],
) -> GroupState<'p> {
    let query = s.search.text.trim().to_lowercase();
    let active = s.active_session_computer();
    let selected = s.selected.as_deref();
    let mut state = GroupState {
        children,
        working: 0,
        needs: Vec::new(),
        viewing: false,
        expanded: false,
    };
    let mut matched = false;
    for (comp, child) in children {
        if matches!(
            s.activity_on(comp, child),
            Activity::Working | Activity::NeedsYou
        ) {
            state.working += 1;
        }
        child_needs(s, pass, comp, child, &mut state.needs);
        state.viewing |= *comp == active && selected == Some(child.asid.0.as_str());
        matched |= !query.is_empty() && title_of(child).to_lowercase().contains(&query);
    }
    // A descendant the inventory does not list yet, on the root's computer.
    state.viewing |= root.is_some_and(|root| {
        key.strip_suffix(root)
            .and_then(|c| c.strip_suffix(':'))
            .is_some_and(|c| c == active)
            && selected.is_some_and(|sel| sel != root)
            && pass.selected_root == Some(root)
    });
    state.expanded =
        !children.is_empty() && is_group_expanded(s, key, &state.needs, state.viewing || matched);
    state
}

/// A main session's group.
fn group<'p>(s: &UiState, pass: &'p SidebarPass<'_>, computer: &str, asid: &str) -> GroupState<'p> {
    let children = pass
        .children_by_root
        .get(&(computer.to_string(), asid.to_string()))
        .map(Vec::as_slice)
        .unwrap_or_default();
    group_state(s, pass, &group_key(computer, asid), Some(asid), children)
}

/// Ordinary children a group draws before its "More" row.
const CHILD_ROWS: usize = 16;
/// The most rows a group draws before "More" is pressed, children that need
/// the person included (the run view is gateway data: it bounds nothing).
const GROUP_ROWS: usize = 64;
/// The most rows a group draws at all, after "More".
const GROUP_ROWS_ALL: usize = 512;

/// The children a group draws, how many it leaves out, and whether "More"
/// was pressed. Children that need the person (sorted first) are drawn up
/// to the bound; the open child is always drawn.
fn drawn_children<'c>(
    s: &UiState,
    pass: &SidebarPass<'_>,
    key: &str,
    children: &'c [(String, Session)],
) -> (Vec<&'c (String, Session)>, usize, bool) {
    let all = s.sidebar_expanded_groups.contains(&all_rows_key(key));
    let (cap, bound) = if all {
        (GROUP_ROWS_ALL, GROUP_ROWS_ALL)
    } else {
        (CHILD_ROWS, GROUP_ROWS)
    };
    let active = s.active_session_computer();
    let viewed = children.iter().position(|(comp, child)| {
        *comp == active && s.selected.as_deref() == Some(child.asid.0.as_str())
    });
    let mut drawn = Vec::new();
    for (i, entry) in children.iter().enumerate() {
        let (comp, child) = entry;
        // Keep a place for the open child when it comes later.
        let reserved = usize::from(viewed.is_some_and(|v| v > i));
        let room = drawn.len() + reserved < bound;
        if viewed == Some(i) || (room && (i < cap || pass.index.child_needs_you(comp, child))) {
            drawn.push(entry);
        }
    }
    let hidden = children.len() - drawn.len();
    (drawn, hidden, all)
}

fn push_session_group<'a>(
    s: &'a UiState,
    pass: &SidebarPass<'a>,
    k: &Kit,
    layer: &mut Vec<El>,
    out: &mut Vec<El>,
    computer: &str,
    info: &muqun_gateway::agents::AgentSessionInfo,
) {
    let asid = info.asid.0.as_str();
    let state = group(s, pass, computer, asid);
    out.push(session_row(s, pass, k, layer, computer, info, &state));
    if state.expanded {
        out.push(session_children_block(
            s,
            pass,
            k,
            Some(computer),
            &group_key(computer, asid),
            &if computer == s.current_computer() {
                asid.to_string()
            } else {
                format!("{computer}-{asid}")
            },
            state.children,
        ));
    }
}

/// A main session's group as the sidebar draws it: each child's computer,
/// session and role label, and whether the group is open.
#[cfg(test)]
pub(super) fn group_of(
    s: &UiState,
    computer: &str,
    root: &str,
) -> (Vec<(String, String, String)>, bool) {
    let pass = SidebarPass::new(s);
    let state = group(s, &pass, computer, root);
    let expanded = state.expanded;
    let rows = state
        .children
        .iter()
        .map(|(comp, child)| {
            (
                comp.clone(),
                child.asid.0.clone(),
                child_role_label(s, &pass, child, s.cfg.general.language),
            )
        })
        .collect();
    (rows, expanded)
}

/// The children a main session's group draws, and how many it leaves out.
#[cfg(test)]
pub(super) fn drawn_of(s: &UiState, computer: &str, root: &str) -> (Vec<String>, usize) {
    let pass = SidebarPass::new(s);
    let state = group(s, &pass, computer, root);
    let (drawn, hidden, _) = drawn_children(s, &pass, &group_key(computer, root), state.children);
    (
        drawn.iter().map(|(_, c)| c.asid.0.clone()).collect(),
        hidden,
    )
}

/// The needs of a main session's group, as its row and the toggle see them.
#[cfg(test)]
pub(super) fn needs_of(s: &UiState, computer: &str, root: &str) -> Vec<String> {
    let pass = SidebarPass::new(s);
    group(s, &pass, computer, root).needs
}

#[cfg(test)]
pub(super) fn count(s: &UiState) -> usize {
    session_count(s, &SidebarPass::new(s))
}

/// The rows of a group's children. `computer` is the main session's; a child
/// on another computer names it.
fn session_children_block(
    s: &UiState,
    pass: &SidebarPass<'_>,
    k: &Kit,
    computer: Option<&str>,
    group: &str,
    key: &str,
    children: &[(String, Session)],
) -> El {
    let language = s.cfg.general.language;
    let look = s.look();
    let accent = look.accent_ink(k);
    let all_scope = s.sidebar_computer() == "all";
    let mut list = rune::col()
        .key(format!("session-children-list-{key}"))
        .grow(1.0)
        .min_w(0.0)
        .pl(8.0)
        .gap(2.0);

    let (drawn, hidden, all_shown) = drawn_children(s, pass, group, children);
    for (child_comp, child) in drawn {
        let cid = child.asid.0.clone();
        let activity = s.activity_on(child_comp, child);
        let selected = *child_comp == s.active_session_computer()
            && s.mode == Mode::Session
            && s.selected.as_deref() == Some(cid.as_str());
        let mut meta_parts = Vec::with_capacity(3);
        let role = child_role_label(s, pass, child, language);
        if !role.is_empty() {
            meta_parts.push(role);
        }
        if computer.map_or(all_scope, |c| c != child_comp) {
            meta_parts.push(s.computer_short_name(child_comp));
        }
        let right_meta = meta_parts.join(" · ");
        let comp = child_comp.clone();
        let cid_click = cid.clone();
        let mut item = rune::row()
            .key(if *child_comp == s.current_computer() {
                format!("session-child-{cid}")
            } else {
                format!("session-child-{child_comp}-{cid}")
            })
            .w_full()
            .h(34.0)
            .px(8.0)
            .gap(7.0)
            .center_y()
            .radius(k.radius.md)
            .cursor(rune::Cursor::Pointer)
            .role("button")
            .label(title_of(child))
            .help(format!(
                "{} · {}",
                s.agent_name(&child.agent_id),
                title_of(child)
            ))
            .child(avatar_with_state(s, k, &look, child, activity))
            .child(
                look.legible_text(
                    k,
                    rune::text(title_of(child))
                        .font(k.ty.small)
                        .color(if selected { accent } else { k.c.text_muted })
                        .truncate()
                        .grow(1.0)
                        .min_w(0.0),
                ),
            );
        if !right_meta.is_empty() {
            item = item.child(
                look.legible_text(
                    k,
                    rune::text(right_meta)
                        .font(k.ty.caption())
                        .color(if matches!(activity, Activity::Working) {
                            k.c.text_accent
                        } else {
                            k.c.text_faint
                        })
                        .truncate(),
                ),
            );
        }
        let item = k.interactive(item).control_click_presses();
        list = list.child(item.on_press(move |s: &mut UiState, tx: &mut Tx| {
            let mods = tx.mods();
            if mods.ctrl || mods.cmd || mods.alt || mods.shift {
                s.open_in_tile_on(&comp, &cid_click);
            } else {
                s.open_session_on(&comp, &cid_click);
            }
            tx.focus("draft", false);
        }));
    }
    if hidden > 0 {
        let more = rune::row()
            .key(format!("session-children-more-{key}"))
            .w_full()
            .h(28.0)
            .px(8.0)
            .center_y()
            .radius(k.radius.md)
            .child(
                look.legible_text(
                    k,
                    rune::text(
                        super::copy::tr_ref(language, "More ({n})")
                            .replace("{n}", &hidden.to_string()),
                    )
                    .font(k.ty.caption())
                    .color(k.c.text_muted),
                ),
            );
        // Past the full view's bound the line only counts what is left.
        list = list.child(if all_shown {
            more
        } else {
            let all = all_rows_key(group);
            k.interactive(more.role("button"))
                .on_press(move |s: &mut UiState| {
                    s.sidebar_expanded_groups.insert(all.clone());
                })
        });
    }

    rune::row()
        .key(format!("session-children-{key}"))
        .w_full()
        .pl(20.0)
        .mb(6.0)
        .child(
            el().w(1.5)
                .h_full()
                .radius(1.0)
                .fill(k.c.border_weak.alpha(0.8)),
        )
        .child(list)
}

#[allow(clippy::too_many_arguments)]
fn session_row(
    s: &UiState,
    pass: &SidebarPass<'_>,
    k: &Kit,
    layer: &mut Vec<El>,
    computer: &str,
    info: &muqun_gateway::agents::AgentSessionInfo,
    group: &GroupState<'_>,
) -> El {
    let child_count = group.children.len();
    let working_child_count = group.working;
    let expanded = group.expanded;
    let child_needs_you = !group.needs.is_empty();
    let asid = info.asid.0.as_str();
    let is_active_computer = computer == s.current_computer();
    let is_focused_computer = computer == s.active_session_computer();
    let look = s.look();
    let mut activity = s.activity_on(computer, info);
    if child_needs_you {
        // The Lead says a child needs the person, even with the group closed.
        activity = super::Activity::NeedsYou;
    } else if activity == super::Activity::Idle
        && (working_child_count > 0 || (is_active_computer && s.orchestration.row_working(asid)))
    {
        activity = super::Activity::Working;
    }
    let pinned = s.cfg.general.pinned.iter().any(|p| p == asid);
    let flat = !s.sidebar_all_sessions && s.search.text.trim().is_empty();
    let git = s.session_git(computer, info);
    let directory = git.as_ref().and_then(|g| g.repo_name.clone()).or_else(|| {
        info.directory
            .as_deref()
            .and_then(|path| std::path::Path::new(path).file_name())
            .map(|name| name.to_string_lossy().into_owned())
    });
    let mut subtitle_parts = Vec::with_capacity(5);
    let role = child_role_label(s, pass, info, s.cfg.general.language);
    if !role.is_empty() {
        subtitle_parts.push(role);
    }
    if s.sidebar_computer() == "all" {
        subtitle_parts.push(s.computer_short_name(computer));
    }
    if is_active_computer {
        if let Some(mao) = s.orchestration.row_status(asid, s.cfg.general.language) {
            subtitle_parts.push(mao);
        }
    }
    if let Some(dir) = directory {
        subtitle_parts.push(dir);
    }
    if let Some(ref g) = git {
        let branch_label = g.display_branch();
        if !branch_label.is_empty() {
            subtitle_parts.push(branch_label);
        }
    }
    let subtitle = subtitle_parts.join(" · ");
    let row_is_selected = if expanded && s.search.text.trim().is_empty() {
        is_focused_computer && s.mode == super::Mode::Session && s.selected.as_deref() == Some(asid)
    } else {
        // A child open on another computer still marks its main session.
        (is_focused_computer && super::search::row_selected_with_root(s, asid, pass.selected_root))
            || (group.viewing && super::search::row_selected_with_root(s, asid, Some(asid)))
    };
    let row_title = format!("{}{}", if pinned { "★ " } else { "" }, title_of(info));
    let sub_ink =
        k.c.text_muted
            .alpha(0.74 + 0.26 * look.text_contrast.clamp(0.0, 1.0));
    let row_h = if flat { 52.0 } else { 48.0 };
    let avatar_el = avatar_with_state(s, k, &look, info, activity);
    let mut row = SidebarRow::new(row_title.clone())
        .depth(if flat { 0 } else { 1 })
        .height(row_h)
        .avatar(avatar_with_state(s, k, &look, info, activity))
        .subtitle(subtitle.clone())
        .subtitle_color(sub_ink)
        .selected(row_is_selected);
    let id = asid.to_string();
    let comp = computer.to_string();
    let renaming = s.rename_asid.as_deref() == Some(asid)
        && s.rename_computer
            .as_deref()
            .unwrap_or_else(|| s.current_computer())
            == computer;
    if renaming {
        row = row.renaming(
            &s.rename_edit,
            |s: &mut UiState| &mut s.rename_edit,
            commit_rename,
            |s: &mut UiState, _: &mut Tx| {
                s.rename_asid = None;
                s.rename_computer = None;
            },
        );
    } else if child_count > 0 {
        let toggle_comp = comp.clone();
        let toggle_id = id.clone();
        let needs = group.needs.clone();
        // A child that needs the person marks the pill in the warning colour,
        // apart from the accent of merely working children.
        let (fill, ink, label) = if child_needs_you {
            (k.c.warning.icon.alpha(0.16), k.c.warning.fg, "Needs you")
        } else if working_child_count > 0 {
            (
                k.c.bg_accent.alpha(if s.dark { 0.20 } else { 0.12 }),
                k.c.text_accent,
                "Sub-sessions",
            )
        } else {
            (k.c.text_base.alpha(0.08), k.c.text_muted, "Sub-sessions")
        };
        let label = super::copy::tr_ref(s.cfg.general.language, label);
        let group_pill = k
            .interactive(
                rune::row()
                    .key(format!("sgrp-toggle-{computer}-{asid}"))
                    .h(20.0)
                    .px(6.0)
                    .gap(3.5)
                    .center_y()
                    .radius(k.radius.md)
                    .fill(fill)
                    .role("button")
                    .label(label)
                    .help(label)
                    .child(
                        rune::text(child_count.to_string())
                            .font(k.ty.caption())
                            .color(ink),
                    )
                    .child(super::art::directional_arrow(
                        s,
                        k,
                        9.0,
                        if expanded {
                            std::f32::consts::FRAC_PI_2
                        } else {
                            0.0
                        },
                        if child_needs_you || working_child_count > 0 {
                            ink
                        } else {
                            k.c.text_faint
                        },
                    )),
            )
            .on_press(move |s: &mut UiState| {
                s.toggle_session_group(&toggle_comp, &toggle_id, expanded, &needs);
            });
        row = match sidebar_pr_badge(s, k, computer, asid, git.as_ref()) {
            Some(pr_pill) => row.trailing(
                rune::row()
                    .gap(4.0)
                    .center_y()
                    .child(pr_pill)
                    .child(group_pill),
            ),
            None => row.trailing(group_pill),
        };
    } else if let Some(pr_pill) = sidebar_pr_badge(s, k, computer, asid, git.as_ref()) {
        row = row.trailing(pr_pill);
    }
    let row_key = if is_active_computer {
        format!("session-{asid}")
    } else {
        format!("session-{computer}-{asid}")
    };
    let (menu_key, rename_id, rename_comp) =
        (format!("{computer}:{asid}"), id.clone(), comp.clone());
    if !renaming {
        if let Some(OpenMenu::Session { key, at }) = &s.menu {
            if key == &menu_key {
                mount_session_menu(s, k, layer, computer, asid, &row_key, *at);
            }
        }
    }
    let accent = look.accent_ink(k);
    if !renaming && look.text_contrast > 0.02 {
        // Build the two-line row directly so both title and subtitle carry
        // polarity-matched GPU glyph contrast halos (`Look::legible_text`)
        // over sheer low-opacity glass wallpapers.
        let mut trailing_el: Option<El> = None;
        if child_count > 0 {
            let toggle_comp = comp.clone();
            let toggle_id = id.clone();
            let needs = group.needs.clone();
            let (fill, ink, label) = if child_needs_you {
                (k.c.warning.icon.alpha(0.16), k.c.warning.fg, "Needs you")
            } else if working_child_count > 0 {
                (
                    k.c.bg_accent.alpha(if s.dark { 0.20 } else { 0.12 }),
                    k.c.text_accent,
                    "Sub-sessions",
                )
            } else {
                (k.c.text_base.alpha(0.08), k.c.text_muted, "Sub-sessions")
            };
            let label = super::copy::tr_ref(s.cfg.general.language, label);
            let group_pill = k
                .interactive(
                    rune::row()
                        .key(format!("sgrp-toggle-{computer}-{asid}"))
                        .h(20.0)
                        .px(6.0)
                        .gap(3.5)
                        .center_y()
                        .radius(k.radius.md)
                        .fill(fill)
                        .role("button")
                        .label(label)
                        .help(label)
                        .child(
                            look.legible_text(
                                k,
                                rune::text(child_count.to_string())
                                    .font(k.ty.caption())
                                    .color(ink),
                            ),
                        )
                        .child(super::art::directional_arrow(
                            s,
                            k,
                            9.0,
                            if expanded {
                                std::f32::consts::FRAC_PI_2
                            } else {
                                0.0
                            },
                            if child_needs_you || working_child_count > 0 {
                                ink
                            } else {
                                k.c.text_faint
                            },
                        )),
                )
                .on_press(move |s: &mut UiState| {
                    s.toggle_session_group(&toggle_comp, &toggle_id, expanded, &needs);
                });
            trailing_el = Some(match sidebar_pr_badge(s, k, computer, asid, git.as_ref()) {
                Some(pr_pill) => rune::row()
                    .gap(4.0)
                    .center_y()
                    .child(pr_pill)
                    .child(group_pill),
                None => group_pill,
            });
        } else if let Some(pr_pill) = sidebar_pr_badge(s, k, computer, asid, git.as_ref()) {
            trailing_el = Some(pr_pill);
        }

        let title_ink = if row_is_selected {
            accent
        } else {
            k.c.text_muted
        };
        let title_font = rune::TextStyle {
            weight: (520.0 + 60.0 * look.text_contrast).min(640.0),
            ..k.ty.ui_compact
        };
        let a11y_label = if subtitle.is_empty() {
            row_title.clone()
        } else {
            format!("{row_title}, {subtitle}")
        };
        let pl = 8.0 + if flat { 0.0 } else { 14.0 };
        let line1 = rune::row()
            .key("line1")
            .w_full()
            .gap(6.0)
            .center_y()
            .child(
                rune::row()
                    .key("avatar")
                    .size(16.0, 16.0)
                    .center()
                    .child(avatar_el)
                    .a11y_hidden(),
            )
            .child(
                look.legible_text(
                    k,
                    rune::text(row_title)
                        .key("label")
                        .font(title_font)
                        .color(title_ink)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .a11y_hidden(),
                ),
            );
        let line2 = rune::row().key("line2").w_full().pl(22.0).child(
            look.legible_text(
                k,
                rune::text(subtitle)
                    .key("subtitle")
                    .font(k.ty.caption())
                    .color(sub_ink)
                    .truncate()
                    .w_full()
                    .a11y_hidden(),
            ),
        );
        let mut custom_row = rune::row()
            .label(a11y_label)
            .w_full()
            .h(row_h)
            .pl(pl)
            .pr(8.0)
            .gap(6.0)
            .center_y()
            .radius(k.radius.lg)
            .cursor(rune::Cursor::Pointer)
            .hover_group()
            .focusable(true)
            .focus_selected(row_is_selected)
            .child(
                rune::col()
                    .key("lines")
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .child(line1)
                    .child(line2),
            )
            .children(trailing_el);
        custom_row = k.interactive(custom_row);
        return custom_row
            .on_press(move |s: &mut UiState, tx: &mut Tx| {
                let mods = tx.mods();
                if mods.ctrl || mods.cmd || mods.alt || mods.shift {
                    s.open_in_tile_on(&comp, &id);
                } else {
                    s.open_session_on(&comp, &id);
                }
                tx.focus("draft", false);
            })
            .on_double_press(move |s: &mut UiState, _: &mut Tx| {
                start_rename(s, &rename_comp, &rename_id)
            })
            .role("listitem")
            .control_click_presses()
            .key(row_key)
            .help(info.directory.clone().unwrap_or_default())
            .mb(if expanded { 2.0 } else { 4.0 })
            .on_secondary_press(move |s: &mut UiState, at, _: &mut Tx| {
                s.menu = Some(OpenMenu::Session {
                    key: menu_key.clone(),
                    at: Some(at.into()),
                });
            });
    }
    let mut row_k = k.clone();
    if row_is_selected && !renaming {
        row_k.c.text_base = accent;
        row_k.c.pressed = rune::Color::TRANSPARENT;
    }
    // Ctrl-, Cmd-, Alt-, or Shift-click opens the session beside the current one.
    row.on_select(move |s: &mut UiState, tx: &mut Tx| {
        let mods = tx.mods();
        if mods.ctrl || mods.cmd || mods.alt || mods.shift {
            s.open_in_tile_on(&comp, &id);
        } else {
            s.open_session_on(&comp, &id);
        }
        tx.focus("draft", false);
    })
    .on_double_click(move |s: &mut UiState, _: &mut Tx| start_rename(s, &rename_comp, &rename_id))
    .build(&row_k)
    .control_click_presses()
    .key(row_key)
    .help(info.directory.clone().unwrap_or_default())
    .radius(k.radius.lg)
    .mb(if expanded { 2.0 } else { 4.0 })
    .on_secondary_press(move |s: &mut UiState, at, _: &mut Tx| {
        s.menu = Some(OpenMenu::Session {
            key: menu_key.clone(),
            at: Some(at.into()),
        });
    })
}

fn sidebar_pr_badge(
    s: &UiState,
    k: &Kit,
    computer: &str,
    asid: &str,
    git: Option<&super::ResolvedSessionGit>,
) -> Option<El> {
    let pr = git?.pull_request.as_ref()?;
    let label = format!("#{}", pr.number);
    let url = pr.url.clone();
    let help = match pr.title.as_deref() {
        Some(title) if !title.is_empty() => format!("#{} · {title}", pr.number),
        _ => format!("Pull Request #{}", pr.number),
    };
    let (fill, ink) = if pr.draft {
        (k.c.text_base.alpha(0.08), k.c.text_muted)
    } else {
        (
            k.c.bg_accent.alpha(if s.dark { 0.18 } else { 0.11 }),
            k.c.text_accent,
        )
    };
    Some(
        k.interactive(
            rune::row()
                .key(format!("spr-{computer}-{asid}"))
                .h(20.0)
                .px(6.0)
                .center_y()
                .radius(k.radius.md)
                .fill(fill)
                .role("button")
                .label(help.clone())
                .help(help)
                .child(rune::text(label).font(k.ty.caption()).color(ink)),
        )
        .cursor(rune::Cursor::Pointer)
        .on_press(move |_: &mut UiState| {
            crate::platform::shell::open_url(&url);
        }),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComputerLink {
    Online,
    Offline,
    /// Paired, but nothing in memory says whether it answers.
    Paired,
}

/// How a computer's link is doing, from state already in memory (no read):
/// the Desktop's own connection to it first (a computer still connecting is
/// `Paired`, not `Online`), then the gateway's peer list for a computer the
/// Desktop has no connection to.
fn computer_link(s: &UiState, id: &str) -> ComputerLink {
    use crate::model::fleet_attention::LinkState;
    let local = matches!(id, "local" | "self");
    let key = if local { "local" } else { id };
    let shown = s.current_computer() == key;
    if shown && s.hub_down.is_some() {
        return ComputerLink::Offline;
    }
    let own = s.is_computer_paired(key) && !s.forgotten_computers.contains(key);
    match s.computer_links.get(key).filter(|_| own) {
        Some(LinkState::Up) => return ComputerLink::Online,
        Some(LinkState::Down) => return ComputerLink::Offline,
        Some(LinkState::Connecting) => return ComputerLink::Paired,
        None => {}
    }
    match s.peer_by_id(id).map(|p| p.reachable) {
        Some(true) => ComputerLink::Online,
        Some(false) => ComputerLink::Offline,
        None if local => ComputerLink::Online,
        None => ComputerLink::Paired,
    }
}

fn computer_switcher(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let scope = s.sidebar_computer();
    let open = s.menu == Some(OpenMenu::ComputerPicker);

    let glyph = if scope == "all" {
        &super::parts::glyphs::NETWORK
    } else {
        &super::parts::glyphs::COMPUTER
    };
    let (icon_ink, text_ink) = if open {
        (k.c.icon_base, k.c.text_base)
    } else {
        (k.c.icon_muted, k.c.text_muted)
    };
    let mut trigger = rune::row()
        .key("computer-switcher-trigger")
        .max_w(148.0)
        .shrink()
        .min_w(0.0)
        .h(32.0)
        .px(8.0)
        .gap(6.0)
        .center_y()
        .radius(k.radius.lg)
        .cursor(rune::Cursor::Pointer)
        .role("button")
        .label(super::copy::tr_ref(language, "Switch computer"))
        .child(rune::icon(glyph, 15.0).color(icon_ink))
        .child(
            s.look().legible_text(
                k,
                rune::text(s.computer_short_name(scope))
                    .font(k.ty.ui)
                    .color(text_ink)
                    .truncate()
                    .shrink()
                    .min_w(0.0),
            ),
        )
        .child(super::art::directional_arrow(
            s,
            k,
            12.0,
            if open {
                -std::f32::consts::FRAC_PI_2
            } else {
                std::f32::consts::FRAC_PI_2
            },
            icon_ink,
        ))
        .on_press(|s: &mut UiState| {
            let open = s.menu == Some(OpenMenu::ComputerPicker);
            s.menu = (!open).then_some(OpenMenu::ComputerPicker);
        });
    if open {
        trigger = trigger.fill(s.look().tint(k.c.layer_01, 0.55));
    } else {
        trigger = trigger.fill(rune::Color::TRANSPARENT).hover(k.c.hover);
    }

    let mut menu = Menu::new("computer-switcher-menu")
        .trigger(trigger)
        .open(open)
        .min_width(240.0)
        .placement(rune_kit::Placement::BottomStart)
        .on_close(|s: &mut UiState| s.menu = None);

    // 1. All computers option
    menu = menu.item(
        MenuItem::new(super::copy::tr_ref(language, "All computers"))
            .description(super::copy::tr_ref(language, "Show all sessions"))
            .lead(rune::icon(&super::parts::glyphs::NETWORK, 15.0).color(k.c.icon_muted))
            .checked(scope == "all")
            .on_select(|s: &mut UiState| {
                s.menu = None;
                s.set_sidebar_computer("all".to_string());
            }),
    );

    menu = menu.separator();

    // 2. Individual computers
    for comp in s.all_computers() {
        let cid = comp.server_id.clone();
        if cid == "all" {
            continue;
        }
        let is_selected = scope == cid || (scope == "local" && cid == "self");
        let link = computer_link(s, &cid);
        let is_paired = s.is_computer_paired(&cid);

        let local = matches!(cid.as_str(), "local" | "self");
        let observed = local || s.peers.iter().any(|p| p.server_id == cid);
        if !observed && !is_paired {
            continue;
        }
        let desc = if link == ComputerLink::Offline {
            super::copy::tr(language, "Offline")
        } else if local {
            super::copy::tr(language, "This computer")
        } else if link == ComputerLink::Paired {
            super::copy::tr(language, "Paired")
        } else if !is_paired {
            super::copy::tr(language, "Unpaired · Click to link")
        } else {
            super::copy::tr(language, "Online")
        };

        let target_id = cid.clone();
        let status_color = match link {
            ComputerLink::Paired => k.c.icon_muted,
            ComputerLink::Online => k.c.success.fg,
            ComputerLink::Offline => k.c.warning.fg,
        };

        let lead = if !is_paired && !local {
            super::art::icon_or_glyph(
                s,
                "chrome.scan",
                &super::parts::glyphs::COMPUTER,
                16.0,
                status_color,
            )
        } else {
            rune::icon(&super::parts::glyphs::COMPUTER, 16.0).color(status_color)
        };

        menu = menu.item(
            MenuItem::new(comp.name.clone())
                .description(desc)
                .lead(lead)
                .checked(is_selected)
                .on_select(move |s: &mut UiState| {
                    s.menu = None;
                    s.set_sidebar_computer(target_id.clone());
                }),
        );
    }

    menu.separator()
        .item(
            MenuItem::new(super::copy::tr_ref(language, "Manage computers"))
                .lead(super::art::icon_or_glyph(
                    s,
                    "chrome.parameters",
                    &super::icons::CONTROLS,
                    16.0,
                    k.c.text_muted,
                ))
                .on_select(|s: &mut UiState| {
                    s.open_settings(super::SettingsTab::Computers);
                }),
        )
        .build(k, layer)
}

pub fn view(s: &UiState, k: &Kit, layer: &mut Vec<El>) -> El {
    let language = s.cfg.general.language;
    let titles = super::search::titles_shown(s);
    let pass = SidebarPass::new(s);
    let header_box = rune::col()
        .key("sidebar-header-box")
        .w_full()
        .pb(4.0)
        .child(search_toolbar(s, &pass, k, layer));

    let mut sidebar = Sidebar::new()
        .inset(4.0)
        .label(super::copy::tr_ref(language, "Sessions"))
        .header(header_box);

    let has_sessions = !pass.all_sessions.is_empty();
    if !has_sessions {
        sidebar = sidebar.child(
            rune::text(super::copy::tr_ref(language, "No sessions yet"))
                .key("empty-sessions")
                .font(k.ty.small)
                .color(k.c.text_faint)
                .px(12.0)
                .py(8.0),
        );
    }
    let searching = !s.search.text.trim().is_empty();
    if !searching && !s.sidebar_all_sessions && has_sessions && pass.recent(s).is_empty() {
        sidebar = sidebar.child(super::search::note(
            k,
            "no-recent",
            super::copy::tr(
                language,
                "No recent sessions. Open All sessions to continue earlier work.",
            ),
        ));
    }
    if titles {
        let (rows, has_listed) = tree(s, &pass, k, layer);
        if searching && has_sessions && !has_listed {
            sidebar = sidebar.child(super::search::note(
                k,
                "no-titles",
                super::copy::tr(language, "No session titles match"),
            ));
        }
        for row in rows {
            sidebar = sidebar.child(row);
        }
    }
    if let Some(group) = super::search::group(s, k) {
        sidebar = sidebar.child(group);
    }
    if let Some(bots_panel) = bots_sidebar_view(s, k) {
        sidebar = sidebar.footer(bots_panel);
    }
    if let Some(running) = super::running::view(s, k) {
        sidebar = sidebar.footer(running);
    }
    let plugins = SidebarRow::new(super::copy::tr_ref(language, "Plugins"))
        .icon(&super::icons::GRID)
        .selected(s.mode == Mode::Settings && s.settings_tab == super::SettingsTab::Plugins)
        .on_select(|s: &mut UiState, _: &mut Tx| {
            s.open_settings(super::SettingsTab::Plugins);
        })
        .build(k)
        .key("nav-plugins");
    // Measure localized labels at the active text scale; each pair wraps
    // to one column when its two complete labels no longer fit.
    let cell_width = ["Plugins", "Inbox", "Tasks", "Shepherd", "Settings"]
        .iter()
        .map(|label| {
            rune::text::measure(super::copy::tr_ref(language, label), &[], k.ty.ui, None).0 + 64.0
        })
        .fold(0.0_f32, f32::max)
        .ceil();
    let cell = |item: El| item.w(0.0).grow(1.0).min_w(cell_width);
    let mut entries = vec![plugins];
    for (id, label, glyph, mode) in [
        ("inbox", "Inbox", &INBOX, Mode::Inbox),
        ("tasks", "Tasks", &TASK, Mode::Tasks),
        (
            "mao",
            "Shepherd",
            &super::parts::glyphs::WORKFLOW,
            Mode::Mao,
        ),
        ("settings", "Settings", &SETTINGS, Mode::Settings),
    ] {
        if crate::plugin::is_enabled(id, &s.cfg.plugins_disabled) {
            entries.push(nav(s, k, super::copy::tr_ref(language, label), glyph, mode));
        }
    }
    let mut footer = rune::col()
        .key("sidebar-navigation")
        .w_full()
        .gap(6.0)
        .pt(10.0);
    let mut entries = entries.into_iter();
    while let Some(left) = entries.next() {
        let mut pair = rune::row().w_full().gap(6.0).flex_wrap().child(cell(left));
        if let Some(right) = entries.next() {
            pair = pair.child(cell(right));
        }
        footer = footer.child(pair);
    }
    let sidebar = sidebar.footer(footer);
    match link_warning(s, k) {
        Some(warning) => sidebar.footer(warning),
        None => sidebar,
    }
    .build(k)
    .key(if s.sidebar_all_sessions {
        "sidebar-all-view"
    } else {
        "sidebar-recent-view"
    })
}

/// Collapsible `Bots` section in the sidebar footer (above `Running`), listing
/// every named Bot of the active computer (or across all computers when `"all"`
/// is selected) with live working/approval status. Clicking a row opens that
/// Bot's single resident session (`Ctrl/Cmd/Alt/Shift` opens in split tile).
fn bots_sidebar_view(s: &UiState, k: &Kit) -> Option<El> {
    const BOTS_LIST_MAX_H: f32 = 212.0;
    const BOT_ENTRY_H: f32 = 40.0;

    let list = super::orchestration::bots::sidebar_bots(s);
    if list.is_empty() {
        return None;
    }
    let language = s.cfg.general.language;
    let look = s.look();
    let open = !s.orchestration.bots.sidebar_closed;
    let show_computer = s.sidebar_computer() == "all";
    let now = now_ms();

    let mut working_count = 0usize;
    let mut waiting_count = 0usize;
    for (comp, bot) in &list {
        if let Some(asid) = bot.active_asid.as_deref() {
            if let Some(info) = s.session_on_computer(comp, asid) {
                match s.activity_on(comp, info) {
                    Activity::NeedsYou => waiting_count += 1,
                    Activity::Working => working_count += 1,
                    _ => {}
                }
            }
        }
    }

    let lead = if working_count > 0 && look.motion {
        crate::ui::art::ActivityMark::Compact.build(k)
    } else {
        rune::icon(&super::icons::AGENT, 14.0).color(if waiting_count > 0 {
            k.c.warning.icon
        } else if working_count > 0 {
            k.c.text_accent
        } else {
            k.c.icon_muted
        })
    };
    let chevron = super::art::directional_arrow(
        s,
        k,
        12.0,
        if open {
            std::f32::consts::FRAC_PI_2
        } else {
            0.0
        },
        k.c.icon_muted,
    );
    let mut trailing = rune::row().gap(8.0).center_y().a11y_hidden();
    if waiting_count > 0 {
        let warn = k.c.warning.icon;
        trailing = trailing.child(look.pulse(el().size(6.0, 6.0).radius(3.0).fill(warn)));
    }
    let trailing = trailing.child(chevron);
    let words = super::copy::tr_ref(language, "Bots");
    let head = SidebarRow::new(words)
        .avatar(lead)
        .badge(list.len().to_string())
        .trailing(trailing)
        .on_select(|s: &mut UiState, _: &mut Tx| {
            s.orchestration.bots.sidebar_closed = !s.orchestration.bots.sidebar_closed;
        })
        .build(k)
        .key("nav-bots")
        .expanded(open);

    let mut block = rune::col().key("sidebar-bots").w_full().child(head);
    if open {
        let rows: Vec<El> = list
            .into_iter()
            .map(|(comp, bot)| {
                let info = bot
                    .active_asid
                    .as_deref()
                    .and_then(|asid| s.session_on_computer(&comp, asid));
                let activity = info
                    .map(|i| s.activity_on(&comp, i))
                    .unwrap_or(Activity::Idle);
                let waiting = activity == Activity::NeedsYou;
                let working = activity == Activity::Working;
                let live_task = bot.active_asid.as_deref().and_then(|asid| {
                    s.tasks.iter().find(|t| {
                        matches!(
                            t.state.as_str(),
                            "queued" | "dispatching" | "working" | "waiting"
                        ) && t.asid.as_deref() == Some(asid)
                    })
                });
                let subtitle = if waiting {
                    super::copy::tr(language, "Needs you")
                } else if working {
                    let since = live_task
                        .map(|t| t.started_ms)
                        .filter(|&ms| ms > 0)
                        .or_else(|| {
                            bot.active_asid
                                .as_deref()
                                .and_then(|id| s.busy_since.get(id).copied())
                        })
                        .or_else(|| info.map(|i| i.updated_ms))
                        .unwrap_or(now);
                    let step = live_task
                        .and_then(|t| t.progress.as_deref())
                        .filter(|p| !p.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| super::copy::tr(language, "Working…"));
                    format!(
                        "{step} · {}",
                        super::running::elapsed(now.saturating_sub(since), language)
                    )
                } else {
                    let role_first = bot
                        .role
                        .lines()
                        .map(str::trim)
                        .find(|line| !line.is_empty());
                    match role_first {
                        Some(r) => r.chars().take(44).collect(),
                        None => match bot.spec.model.as_deref().filter(|m| !m.is_empty()) {
                            Some(m) => format!(
                                "{} · {}",
                                s.agent_name(&bot.spec.agent),
                                m.rsplit('/').next().unwrap_or(m)
                            ),
                            None => s.agent_name(&bot.spec.agent),
                        },
                    }
                };
                let title = if show_computer {
                    format!("{} · {}", bot.name, s.computer_name(&comp))
                } else {
                    bot.name.clone()
                };
                let mark = super::agents::mark(&bot.spec.agent, 14.0, s.dark);
                let avatar = if waiting || working {
                    let lit = if waiting {
                        k.c.warning.icon
                    } else {
                        super::agents::color(&bot.spec.agent, s.dark)
                    };
                    let dot = el()
                        .size(7.0, 7.0)
                        .radius(3.5)
                        .fill(lit)
                        .border(1.5, k.c.bg_deep)
                        .absolute(10.0, 10.0);
                    el().size(16.0, 16.0)
                        .center()
                        .child(mark)
                        .child(look.pulse(dot).a11y_hidden())
                } else if bot.active_asid.is_some() {
                    let dot = el()
                        .size(6.0, 6.0)
                        .radius(3.0)
                        .fill(k.c.success.icon.alpha(0.75))
                        .border(1.2, k.c.bg_deep)
                        .absolute(10.0, 10.0);
                    el().size(16.0, 16.0)
                        .center()
                        .child(mark)
                        .child(dot.a11y_hidden())
                } else {
                    el().size(16.0, 16.0).center().child(mark)
                };
                let selected = s.mode == Mode::Session
                    && bot.active_asid.as_deref().is_some_and(|asid| {
                        s.selected.as_deref() == Some(asid) && s.active_session_computer() == comp
                    });
                let bot_id = bot.id.clone();
                let target_comp = comp.clone();
                let help = title.clone();
                let mut r = SidebarRow::new(title)
                    .depth(0)
                    .height(BOT_ENTRY_H)
                    .avatar(avatar)
                    .subtitle(subtitle)
                    .selected(selected);
                if waiting {
                    r = r.subtitle_color(k.c.warning.fg);
                }
                r.on_select(move |s: &mut UiState, tx: &mut Tx| {
                    let mods = tx.mods();
                    let in_tile = mods.ctrl || mods.cmd || mods.alt || mods.shift;
                    super::orchestration::bots::open_bot(s, &target_comp, &bot_id, None, in_tile);
                })
                .build(k)
                .key(format!("sidebar-bot-{comp}-{}", bot.id))
                .help(help)
            })
            .collect();
        block = block.child(
            rune::col()
                .key("sidebar-bots-scroll")
                .w_full()
                .max_h(BOTS_LIST_MAX_H)
                .scroll(rune::ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_edge_fade(10.0)
                .child(
                    rune::col()
                        .key("sidebar-bots-list")
                        .role("list")
                        .label(words)
                        .w_full()
                        .children(rows),
                ),
        );
    }
    Some(block)
}

/// Keep the computer switcher, session filter, and search on one merged row;
/// retain the full-width search input while focused or while a query exists.
fn search_toolbar<'a>(s: &'a UiState, pass: &SidebarPass<'a>, k: &Kit, layer: &mut Vec<El>) -> El {
    let expanded = s.search.focused || !s.search.text.is_empty();
    let language = s.cfg.general.language;
    let motion = if s.cfg.appearance.reduced_motion {
        rune::Spring::NONE
    } else {
        rune::Spring::new(0.3, 0.04)
    };
    let new_btn = k
        .interactive(
            rune::row()
                .key("sidebar-new-session-btn")
                .size(32.0, 32.0)
                .center()
                .radius(k.radius.md)
                .fill(k.c.bg_base.alpha(0.0))
                .hover(k.c.hover)
                .role("button")
                .label(super::copy::tr_ref(language, "New session"))
                .help(super::copy::tr_ref(language, "New session"))
                .child(rune::icon(&super::icons::PLUS, 15.0).color(k.c.icon_muted)),
        )
        .on_press(|s: &mut UiState| {
            s.menu = None;
            s.new_session_from_sidebar();
        });
    rune::row()
        .key("sidebar-search-toolbar")
        .w_full()
        .center_y()
        .gap(if expanded { 0.0 } else { 2.0 })
        .child(
            rune::row()
                .key("scope-slot")
                .w(0.0)
                .min_w(0.0)
                .grow(if expanded { 0.0 } else { 1.0 })
                .gap(2.0)
                .center_y()
                .clip_soft(0.0)
                .opacity(if expanded { 0.0 } else { 1.0 })
                .motion(motion)
                .child(computer_switcher(s, k, layer).shrink().min_w(0.0))
                .child(el().grow(1.0))
                .child(scope(s, pass, k, layer)),
        )
        .child(
            search(s, k)
                .w(32.0)
                .min_w(32.0)
                .grow(if expanded { 1.0 } else { 0.0 })
                .motion(motion),
        )
        .child(
            rune::row()
                .w(if expanded { 0.0 } else { 32.0 })
                .min_w(0.0)
                .clip_soft(0.0)
                .opacity(if expanded { 0.0 } else { 1.0 })
                .motion(motion)
                .child(new_btn),
        )
}

/// The search field: a quiet well the width of the rows, its icon on the
/// rows' icon column, and a clear button only once there is something to clear.
fn search(s: &UiState, k: &Kit) -> El {
    let language = s.cfg.general.language;
    if !s.search.focused && s.search.text.is_empty() {
        return k
            .interactive(
                rune::row()
                    .key("search")
                    .size(32.0, 32.0)
                    .center()
                    .radius(k.radius.md)
                    .fill(k.c.bg_base.alpha(0.0))
                    .hover(k.c.hover)
                    .role("button")
                    .label(super::copy::tr_ref(language, "Search sessions"))
                    .help(super::copy::tr_ref(language, "Search sessions"))
                    .child(rune::icon(&SEARCH, 15.0).color(k.c.icon_muted)),
            )
            .on_press(|s: &mut UiState| {
                s.menu = None;
                s.focus_search(s.content.only);
            });
    }
    let only = s.content.only;
    let mut field = TextInput::new(&s.search)
        .placeholder(if !s.search.focused && s.search.text.is_empty() {
            ""
        } else if only {
            super::copy::tr_ref(language, "Search in messages")
        } else if s.content.supported {
            super::copy::tr_ref(language, "Search sessions and messages")
        } else {
            super::copy::tr_ref(language, "Search sessions")
        })
        .leading_icon(&SEARCH)
        .leading_icon_size(14.0)
        .width(None)
        .plain()
        .on_edit(|s: &mut UiState| {
            if s.menu == Some(OpenMenu::SidebarScope) {
                s.menu = None;
            }
            &mut s.search
        })
        .on_change(|s: &mut UiState, _: &mut Tx| s.search_changed())
        .on_key(|s: &mut UiState, ev: &rune::KeyEvent, tx: &mut Tx| s.search_key(ev, tx));
    if !s.search.text.is_empty() {
        field = field
            .clear_button()
            .on_action(|s: &mut UiState, _: &mut Tx| s.close_search());
    }
    let mut well = rune::row()
        .key("search")
        .on_press(|s: &mut UiState| {
            if !s.search.focused {
                if s.menu == Some(OpenMenu::SidebarScope) {
                    s.menu = None;
                }
                s.focus_search(s.content.only);
            }
        })
        .label(super::copy::tr_ref(language, "Search sessions"))
        .help(super::copy::tr_ref(language, "Search sessions"))
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.text_base.alpha(0.06))
        .child(field.build(k).grow(1.0).shrink().min_w(0.0));
    if only {
        // The scope, said in the well; a press widens it to titles again.
        well = well.child(
            k.interactive(
                rune::row()
                    .key("search-scope")
                    .h(20.0)
                    .px(7.0)
                    .mr(4.0)
                    .center_y()
                    .radius(k.radius.lg)
                    .fill(k.c.bg_accent.alpha(if s.dark { 0.22 } else { 0.14 }))
                    .role("button")
                    .label(super::copy::tr(language, "Messages only"))
                    .help(super::keymap::tip(
                        &super::keymap::entry(super::keymap::Action::FocusSearch).what(language),
                        super::keymap::Action::FocusSearch,
                    ))
                    .child(
                        rune::text(super::copy::tr(language, "Messages"))
                            .font(k.ty.caption())
                            .color(k.c.text_accent)
                            .a11y_hidden(),
                    ),
            )
            .on_press(|s: &mut UiState| s.content.only = false),
        );
    }
    if s.search.focused {
        well.border(1.0, k.c.border_base)
    } else {
        well
    }
}

/// Nothing while the link to the gateway is fine; while it is down, one
/// compact warning row (the reason in its tooltip) that retries on a click.
fn link_warning(s: &UiState, k: &Kit) -> Option<El> {
    let why = s.hub_down.as_ref()?;
    let language = s.cfg.general.language;
    let word = super::copy::tr(language, "Gateway disconnected");
    let dot = el().size(6.0, 6.0).radius(3.0).fill(k.c.warning.icon);
    let look = s.look();
    Some(
        k.interactive(
            rune::row()
                .key("link-warning")
                .w_full()
                .h(26.0)
                .px(12.0)
                .gap(6.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.warning.icon.alpha(0.10))
                .role("button")
                .label(word.clone())
                .help(super::copy::tr(
                    language,
                    &format!("Reconnecting on its own. Click to retry now.\n{why}"),
                ))
                .child(
                    look.pulse(el().size(6.0, 6.0).child(look.spark(dot, k.c.warning.icon)))
                        .a11y_hidden(),
                )
                .child(
                    rune::text(word)
                        .font(k.ty.caption())
                        .color(k.c.warning.fg)
                        .truncate()
                        .grow(1.0)
                        .shrink()
                        .a11y_hidden(),
                )
                .child(
                    rune::text(super::copy::tr(language, "Retry"))
                        .font(k.ty.caption())
                        .color(k.c.text_muted)
                        .a11y_hidden(),
                ),
        )
        .on_press(|s: &mut UiState| s.send(Command::Refresh)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_search_click_focuses_input_and_preserves_selected_session() {
        let (tx, _) = crate::model::commands::channel();
        let mut state = UiState::new(tx);
        state.splash = None;
        crate::ui::test_state::session(&mut state);
        let selected = state.selected.clone();
        let mut rt = rune::Runtime::new(
            state,
            crate::ui::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let button = rt
            .elements()
            .into_iter()
            .find(|node| node.key.as_deref() == Some("search"))
            .unwrap();
        let x = button.rect[0] + button.rect[2] / 2.0;
        let y = button.rect[1] + button.rect[3] / 2.0;
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.search.focused);
        assert_eq!(rt.state.selected, selected);
    }

    #[test]
    fn selecting_a_sidebar_session_routes_the_next_paste_to_its_draft() {
        let (tx, _) = crate::model::commands::channel();
        let mut state = UiState::new(tx);
        state.splash = None;
        crate::ui::test_state::session(&mut state);
        state.sessions.push(session("paste-target", now_ms()));
        let mut rt = rune::Runtime::new(
            state,
            crate::ui::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let rect = rt
            .elements()
            .into_iter()
            .find(|n| n.key.as_deref() == Some("session-paste-target"))
            .unwrap()
            .rect;
        let (x, y) = (rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected.as_deref(), Some("paste-target"));
        rt.paste("pasted after switching");
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.draft.text, "pasted after switching");
    }

    fn session(id: &str, updated: u64) -> muqun_gateway::agents::AgentSessionInfo {
        serde_json::from_value(serde_json::json!({"asid":id,"agent_id":"codex","title":id,"status":"idle","directory":"/project","updated_ms":updated})).unwrap()
    }

    #[test]
    fn recent_scope_bounds_idle_history_but_preserves_pinned_open_and_working_sessions() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let overflow_id = format!("recent-{}", RECENT_LIMIT + 3);
        s.sessions = (0..(RECENT_LIMIT as u64 + 4))
            .map(|n| session(&format!("recent-{n}"), now_ms() - n))
            .collect();
        let old = now_ms() - RECENT_AGE_MS - 1;
        s.sessions.extend([
            session("old", old),
            session("pinned", old),
            session("open", old),
            session("working", old),
            session("waiting", old),
        ]);
        s.cfg.general.pinned = vec!["pinned".into()];
        s.selected = Some("open".into());
        s.sessions
            .iter_mut()
            .find(|i| i.asid.0 == "working")
            .unwrap()
            .status = muqun_gateway::agents::AgentSessionStatus::Busy;
        s.waiting_forms.insert("waiting".into(),vec![serde_json::from_value(serde_json::json!({"id":"question","asid":"waiting","title":"Question","fields":[],"nonblocking":false})).unwrap()]);
        let ids: Vec<_> = recent_sessions(&s, now_ms())
            .iter()
            .map(|(_, i)| i.asid.0.as_str())
            .collect();
        assert_eq!(ids.len(), RECENT_LIMIT + 4);
        for id in ["pinned", "open", "working", "waiting"] {
            assert!(ids.contains(&id));
        }
        assert!(!ids.contains(&"old"));
        assert!(!ids.contains(&overflow_id.as_str()));
    }

    #[test]
    fn recent_navigation_orders_activity_across_directories_and_ignores_folder_folds() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.sidebar_all_sessions = false;
        let now = now_ms();
        let mut oldest = session("oldest", now - 30);
        oldest.directory = Some("/a".into());
        let mut newest = session("newest", now);
        newest.directory = Some("/z".into());
        let historic = session("historic", now - RECENT_AGE_MS - 10);
        s.sessions = vec![oldest, newest, session("middle", now - 10), historic];
        s.open_projects.insert("/z".into(), false);
        assert_eq!(listed(&s), vec!["newest", "middle", "oldest"]);
        // Opening/viewing retains historic sessions in Recent sessions without
        // jumping them ahead of sessions with newer actual activity (`updated_ms`).
        s.sidebar_opened
            .insert(format!("{}:oldest", s.current_computer()), now + 1);
        s.sidebar_opened
            .insert(format!("{}:historic", s.current_computer()), now + 2);
        assert_eq!(listed(&s), vec!["newest", "middle", "oldest", "historic"]);
    }

    #[test]
    fn hovering_split_tiles_highlights_sidebar_without_reordering_recent_sessions() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.sidebar_all_sessions = false;
        let now = now_ms();
        s.sessions = vec![
            session("s1", now - 30),
            session("s2", now),
            session("s3", now - 10),
        ];
        s.tiles = vec![
            crate::ui::Tile::session("s1"),
            crate::ui::Tile::session("s2"),
        ];
        let expected_order = vec!["s2".to_string(), "s3".to_string(), "s1".to_string()];
        assert_eq!(listed(&s), expected_order);

        let computer = s.current_computer().to_string();
        s.focus_tile(0);
        s.sessions
            .iter_mut()
            .find(|i| i.asid.0 == "s1")
            .unwrap()
            .time_viewed = Some(now + 100);
        s.sidebar_opened.insert(format!("{computer}:s1"), now + 100);
        assert!(crate::ui::search::row_selected(&s, "s1"));
        assert!(!crate::ui::search::row_selected(&s, "s2"));
        assert_eq!(listed(&s), expected_order);

        s.focus_tile(1);
        s.sessions
            .iter_mut()
            .find(|i| i.asid.0 == "s2")
            .unwrap()
            .time_viewed = Some(now + 200);
        s.sidebar_opened.insert(format!("{computer}:s2"), now + 200);
        assert!(crate::ui::search::row_selected(&s, "s2"));
        assert!(!crate::ui::search::row_selected(&s, "s1"));
        assert_eq!(listed(&s), expected_order);

        s.focus_tile(0);
        s.sessions
            .iter_mut()
            .find(|i| i.asid.0 == "s1")
            .unwrap()
            .time_viewed = Some(now + 300);
        s.sidebar_opened.insert(format!("{computer}:s1"), now + 300);
        assert!(crate::ui::search::row_selected(&s, "s1"));
        assert!(!crate::ui::search::row_selected(&s, "s2"));
        assert_eq!(listed(&s), expected_order);
    }

    #[test]
    fn search_and_all_scope_reveal_old_sessions_without_changing_the_conversation() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.sessions = vec![
            session("current", now_ms()),
            session("historic", now_ms() - RECENT_AGE_MS - 1),
        ];
        s.selected = Some("current".into());
        s.draft = TextEdit::new("unfinished draft");
        assert!(listed(&s).contains(&"historic".into()));
        s.sidebar_all_sessions = false;
        assert!(!listed(&s).contains(&"historic".into()));
        s.sidebar_all_sessions = true;
        assert!(listed(&s).contains(&"historic".into()));
        assert_eq!(s.selected.as_deref(), Some("current"));
        assert_eq!(s.draft.text, "unfinished draft");
        s.sidebar_all_sessions = false;
        s.search = TextEdit::new("historic");
        assert_eq!(listed(&s), vec!["historic"]);
        s.open_session("historic");
        s.search = TextEdit::new("");
        s.selected = Some("current".into());
        assert!(listed(&s).contains(&"historic".into()));
    }

    #[test]
    fn closing_a_tile_keeps_its_session_in_recent_sidebar_and_refresh_preserves_working_sessions() {
        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let old = now_ms() - RECENT_AGE_MS - 1;
        let mut busy = session("codex-busy", old);
        busy.status = muqun_gateway::agents::AgentSessionStatus::Busy;
        s.sessions = vec![
            session("keep-open", now_ms()),
            session("closed-tile", old),
            busy,
        ];
        s.tiles = vec![
            crate::ui::Tile::session("keep-open"),
            crate::ui::Tile::session("closed-tile"),
        ];
        s.focus_tile(0);
        s.close_tile(1);
        let ids: Vec<_> = recent_sessions(&s, now_ms())
            .iter()
            .map(|(_, i)| i.asid.0.as_str())
            .collect();
        assert!(
            ids.contains(&"closed-tile"),
            "closing a tile must not hide its session from Recent sessions: {ids:?}"
        );
        // A partial/stale AgentSessions list must never evict a currently working session.
        s.apply_updates(vec![crate::model::inbox::Update::AgentSessions {
            agent: "codex".into(),
            sessions: vec![session("keep-open", now_ms())],
        }]);
        assert!(
            s.session_by_id("codex-busy").is_some(),
            "working Codex session must survive a partial AgentSessions refresh"
        );
    }

    #[test]
    fn the_chooser_tells_a_connected_from_an_unreachable_computer() {
        use crate::model::fleet_attention::LinkState;
        use crate::model::inbox::Update;
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        for (id, name) in [("srv-mini", "mini"), ("srv-lab", "lab")] {
            s.cfg.computers.insert(
                id.into(),
                crate::config::ComputerProfile {
                    name: name.into(),
                    url: Some(format!("https://{name}.example")),
                    token: Some("t".into()),
                    ..Default::default()
                },
            );
        }
        let link = |computer: &str, state| Update::FleetLink {
            computer: computer.into(),
            state,
        };
        s.switch_computer("srv-mini".into());
        s.apply_updates(vec![
            link("srv-mini", LinkState::Up),
            link("srv-lab", LinkState::Down),
        ]);
        assert_eq!(computer_link(&s, "srv-mini"), ComputerLink::Online);
        // A computer that is not the shown one has its own connection.
        assert_eq!(computer_link(&s, "srv-lab"), ComputerLink::Offline);
        s.apply_updates(vec![Update::HubLink(Some("connection refused".into()))]);
        assert_eq!(computer_link(&s, "srv-mini"), ComputerLink::Offline);

        // Just switched: still connecting is not Online, until it is up.
        s.apply_updates(vec![link("srv-lab", LinkState::Connecting)]);
        s.switch_computer("srv-lab".into());
        assert_eq!(computer_link(&s, "srv-lab"), ComputerLink::Paired);
        s.apply_updates(vec![link("srv-lab", LinkState::Up)]);
        assert_eq!(computer_link(&s, "srv-lab"), ComputerLink::Online);

        // Forgotten while the gateway still sees it as an unreachable peer:
        // neither its old link nor a late one hides what the peer list says.
        s.peers = vec![crate::hub::PeerMention {
            server_id: "srv-lab".into(),
            name: "lab".into(),
            reachable: false,
            revoked: false,
            current: false,
            url: None,
            machine_id: Some("srv-lab".into()),
        }];
        s.forget_computer("srv-lab");
        assert_eq!(computer_link(&s, "srv-lab"), ComputerLink::Offline);
        s.apply_updates(vec![link("srv-lab", LinkState::Up)]);
        assert_eq!(computer_link(&s, "srv-lab"), ComputerLink::Offline);
    }

    #[test]
    fn computer_switcher_lists_and_switches_computers() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.peers = vec![
            crate::hub::PeerMention {
                server_id: "self".into(),
                name: "studio".into(),
                reachable: true,
                revoked: false,
                current: true,
                url: None,
                machine_id: None,
            },
            crate::hub::PeerMention {
                server_id: "m2".into(),
                name: "mini".into(),
                reachable: true,
                revoked: false,
                current: false,
                url: None,
                machine_id: Some("m2".into()),
            },
        ];

        let comps = s.all_computers();
        assert_eq!(comps.len(), 2);
        assert_eq!(
            s.computer_name("self"),
            crate::ui::copy::tr(s.cfg.general.language, "This computer")
        );
        assert_eq!(s.computer_name("m2"), "mini");

        let k = Kit::neutral(s.dark);
        let mut layer = Vec::new();
        let _el = view(&s, &k, &mut layer);

        // Unpaired computer does not switch directly, it opens pairing dialog
        assert!(!s.is_computer_paired("m2"));
        s.open_pairing("m2".into());
        assert_eq!(s.pairing_target.as_deref(), Some("m2"));
        let mut modal_layer = Vec::new();
        crate::ui::pair_computer::mount(&s, &k, &mut modal_layer);
        assert!(!modal_layer.is_empty());
        s.close_pairing();
        assert_eq!(s.pairing_target, None);

        // Switch to mini
        s.switch_computer("m2".into());
        assert_eq!(s.current_computer(), "m2");
        assert!(s.peers[1].current);
        assert!(!s.peers[0].current);

        // Even if a remote hub reports `self` with `current: true` while viewing a remote peer,
        // `all_computers()` normalizes `current` so at most one computer is marked active.
        s.peers[0].current = true;
        let normalized = s.all_computers();
        assert_eq!(
            normalized.iter().filter(|p| p.current).count(),
            1,
            "at most one computer may be current: {normalized:?}"
        );
        assert!(normalized.iter().any(|p| p.server_id == "m2" && p.current));
        assert!(normalized
            .iter()
            .any(|p| p.server_id == "self" && !p.current));
    }

    #[test]
    fn ctrl_click_session_opens_in_split_view() {
        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.open_session("session-1");
        assert_eq!(s.selected.as_deref(), Some("session-1"));
        assert!(!s.in_split());

        // Opening another session with open_in_tile enters split view
        s.open_in_tile("session-2");
        assert!(s.in_split());
        assert_eq!(s.tiles.len(), 2);
        assert_eq!(s.tiles[0].asid.as_deref(), Some("session-1"));
        assert_eq!(s.tiles[1].asid.as_deref(), Some("session-2"));
    }

    #[test]
    fn opening_or_pinning_a_child_with_a_visible_parent_does_not_duplicate_it_in_sidebar() {
        use crate::hub::{SearchHit, TaskRow};
        use crate::ui::orchestration::{MaoRun, MaoSubtaskView};

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        let now = now_ms();

        let root = session("root", now);
        let mut codex_sub = session("codex-sub", now);
        codex_sub.agent_role = Some("explorer".into());
        codex_sub.parent_id = Some("root".into());

        let mut claude_sub = session("claude-sub", now);
        claude_sub.agent_id = "claude".into();
        claude_sub.mode = Some("subagent".into());
        claude_sub.parent_id = Some("root".into());

        let mut cross_child = session("cross-child", now);
        cross_child.agent_id = "opencode".into();

        let mao_rev = session("mao-rev", now);
        let mao_adv = session("mao-adv", now);
        let mao_sub = session("mao-sub", now);
        let search_sub = session("search-sub", now);
        let task_sub = session("task-sub", now);

        s.sessions = vec![
            root,
            codex_sub,
            claude_sub,
            cross_child,
            mao_rev,
            mao_adv,
            mao_sub,
            search_sub,
            task_sub,
        ];

        // Cross-agent child persisted under parent's agent_id ("codex")
        s.cfg
            .ui
            .subagent_contexts
            .push(crate::config::SubagentContext {
                computer: "local".into(),
                agent: "codex".into(),
                asid: "cross-child".into(),
                ancestor: Some("root".into()),
            });

        // MAO run owning reviewer, advisor, and delegated subtask
        s.orchestration.runs.push(MaoRun {
            id: "o_1".into(),
            coder_asid: "root".into(),
            reviewer_asid: Some("mao-rev".into()),
            advisor_asid: Some("mao-adv".into()),
            subtasks: vec![MaoSubtaskView {
                task_id: "t-sub".into(),
                asid: Some("mao-sub".into()),
                ..MaoSubtaskView::default()
            }],
            ..MaoRun::default()
        });

        // Search hit with parent_asid records lineage on open
        s.content.hits.push(SearchHit {
            asid: "search-sub".into(),
            agent_id: "claude".into(),
            parent_asid: Some("root".into()),
            ..SearchHit::default()
        });
        s.open_hit(0);

        // Child TaskRow records lineage via Update::Tasks
        s.apply_updates(vec![crate::model::inbox::Update::Tasks {
            rows: vec![
                TaskRow {
                    id: "t-root".into(),
                    asid: Some("root".into()),
                    ..TaskRow::default()
                },
                TaskRow {
                    id: "t-child".into(),
                    parent_task_id: Some("t-root".into()),
                    asid: Some("task-sub".into()),
                    agent_id: Some("codex".into()),
                    ..TaskRow::default()
                },
            ],
            default_cwd: None,
        }]);

        let hidden_ids = [
            "codex-sub",
            "claude-sub",
            "cross-child",
            "mao-rev",
            "mao-adv",
            "mao-sub",
            "search-sub",
            "task-sub",
        ];

        // Even when manually selected, pinned, and bumped in sidebar_opened,
        // NONE of these child sessions may ever appear in Recent, All, Palette, or Running.
        for child_id in hidden_ids {
            s.cfg.general.pinned.push(child_id.into());
            s.sidebar_opened
                .insert(format!("local:{child_id}"), now + 999);
            s.open_session(child_id);
            assert_eq!(s.selected.as_deref(), Some(child_id));

            s.sidebar_all_sessions = false;
            assert_eq!(
                listed(&s),
                vec!["root"],
                "recent sidebar leaked child {child_id}"
            );

            s.sidebar_all_sessions = true;
            assert_eq!(
                listed(&s),
                vec!["root"],
                "all-sessions sidebar leaked child {child_id}"
            );

            let palette_sessions: Vec<String> = super::super::palette::entries(&s)
                .into_iter()
                .filter_map(|e| match e.act {
                    super::super::palette::Act::Session(id) => Some(id),
                    _ => None,
                })
                .collect();
            assert_eq!(
                palette_sessions,
                vec!["root"],
                "palette leaked child {child_id}"
            );
        }
    }

    #[test]
    fn sidebar_computer_scope_filters_non_destructively_and_keeps_all_computers_on_open() {
        let (tx, mut rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.sidebar_all_sessions = false;
        s.cfg.appearance.theme_id = "system-omarchy".into();
        s.cfg.computers.insert(
            "mini".into(),
            crate::config::ComputerProfile {
                name: "mini".into(),
                url: Some("http://mini.local:9000".into()),
                token: Some("tok".into()),
                theme_id: Some("jade-tempest".into()),
                ..Default::default()
            },
        );
        let now = now_ms();
        s.sessions = vec![session("local-1", now - 10)];
        s.open_session("local-1");
        assert_eq!(s.mode, Mode::Session);
        assert_eq!(s.selected.as_deref(), Some("local-1"));

        // Fleet background sync populates remote sessions without switching active computer.
        s.apply_updates(vec![crate::model::inbox::Update::FleetSessions {
            computer: "mini".into(),
            sessions: vec![session("mini-1", now + 1_000)],
        }]);
        assert_eq!(s.current_computer(), "local");
        assert_eq!(listed(&s), vec!["local-1"]);

        // Switching sidebar scope to "all" merges all computers WITHOUT clearing open session.
        while rx.try_recv().is_ok() {}
        s.set_sidebar_computer("all".into());
        assert_eq!(s.sidebar_computer(), "all");
        assert_eq!(s.current_computer(), "local");
        assert_eq!(s.mode, Mode::Session);
        assert_eq!(s.selected.as_deref(), Some("local-1"));
        assert_eq!(listed(&s), vec!["mini-1", "local-1"]);

        // Filtering sidebar to "mini" does NOT kick the user out of the open local session.
        s.set_sidebar_computer("mini".into());
        assert_eq!(s.sidebar_computer(), "mini");
        assert_eq!(s.current_computer(), "local");
        assert_eq!(s.mode, Mode::Session);
        assert_eq!(s.selected.as_deref(), Some("local-1"));
        assert_eq!(listed(&s), vec!["mini-1"]);

        // Back to "all" and opening a remote session routes backend hub to "mini",
        // keeps sidebar scope on "all", and NEVER switches the global theme.
        s.set_sidebar_computer("all".into());
        while rx.try_recv().is_ok() {}
        s.open_session_on("mini", "mini-1");
        assert_eq!(s.current_computer(), "mini");
        assert_eq!(s.sidebar_computer(), "all");
        assert_eq!(s.selected.as_deref(), Some("mini-1"));
        assert_eq!(s.cfg.appearance.theme_id, "system-omarchy");
        assert_eq!(listed(&s), vec!["mini-1", "local-1"]);
        while let Ok(cmd) = rx.try_recv() {
            assert!(
                !matches!(cmd, Command::ThemeApply(..)),
                "switching computers must keep one global theme"
            );
        }

        // Clicking "+" while sidebar is filtered to "local" opens Home targeting "local".
        s.set_sidebar_computer("local".into());
        assert_eq!(s.current_computer(), "mini");
        s.new_session_from_sidebar();
        assert_eq!(s.mode, Mode::Home);
        assert_eq!(s.current_computer(), "local");
    }

    #[test]
    fn title_of_strips_multiline_system_suffixes_and_sidebar_groups_children_under_parent() {
        use crate::ui::orchestration::{MaoRun, MaoSubtaskView};

        let mut noisy = session("noisy-1", now_ms());
        noisy.title =
            "\n\n# Add a one-line docstring to auth.py.\n\nLead Advisor mode — Healthy: [codex]"
                .into();
        assert_eq!(title_of(&noisy), "Add a one-line docstring to auth.py.");

        let mut rev = session("rev-legacy", now_ms());
        rev.title =
            "You are the designated **Read-Only Senior Code Reviewer** for round 1...".into();
        assert_eq!(title_of(&rev), "Shepherd Code Review");

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        let now = now_ms();

        let root = session("root-lead", now);
        let mut worker = session("worker-1", now - 1);
        worker.agent_id = "opencode".into();
        worker.title = "Implement clamp.py".into();
        worker.status = muqun_gateway::agents::AgentSessionStatus::Busy;

        let mut reviewer = session("reviewer-1", now - 2);
        reviewer.agent_id = "codex".into();
        reviewer.title = "Shepherd Code Review".into();

        s.sessions = vec![root, worker, reviewer];
        s.orchestration.runs.push(MaoRun {
            id: "o_run1".into(),
            coder_asid: "root-lead".into(),
            reviewer_asid: Some("reviewer-1".into()),
            subtasks: vec![MaoSubtaskView {
                task_id: "t-worker-1".into(),
                asid: Some("worker-1".into()),
                ..MaoSubtaskView::default()
            }],
            ..MaoRun::default()
        });

        // Top-level navigation stays strictly at root-lead, while children group under root-lead.
        assert_eq!(listed(&s), vec!["root-lead"]);
        let (children, expanded) = group_of(&s, "local", "root-lead");
        let ids: Vec<_> = children.iter().map(|(_, id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["worker-1", "reviewer-1"]);

        // A working child alone leaves the group collapsed (its badge says
        // so); the person's toggle opens and closes it.
        assert!(!expanded);
        s.toggle_session_group("local", "root-lead", false, &[]);
        assert!(group_of(&s, "local", "root-lead").1);
        s.toggle_session_group("local", "root-lead", true, &[]);
        assert!(!group_of(&s, "local", "root-lead").1);
    }

    #[test]
    fn selected_sidebar_sessions_use_accent_text_without_background_or_split_label() {
        use crate::ui::orchestration::{MaoRun, MaoSubtaskView};
        use rune::{Env, Runtime};

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.splash = None;
        let now = now_ms();

        let mut parent = session("root-lead", now);
        parent.title = "Parent Lead".into();
        let mut child = session("worker-1", now - 1);
        child.agent_id = "opencode".into();
        child.title = "Child Worker".into();
        child.status = muqun_gateway::agents::AgentSessionStatus::Busy;

        s.sessions = vec![parent, child];
        s.orchestration.runs.push(MaoRun {
            id: "o_run1".into(),
            coder_asid: "root-lead".into(),
            subtasks: vec![MaoSubtaskView {
                task_id: "t-worker-1".into(),
                asid: Some("worker-1".into()),
                ..MaoSubtaskView::default()
            }],
            ..MaoRun::default()
        });
        s.open_session("root-lead");
        s.open_in_tile("worker-1");
        s.focus_tile(0);
        s.mode = Mode::Session;
        s.toggle_session_group("local", "root-lead", false, &[]);

        let mut rt = Runtime::new(s, crate::ui::view, (1400.0, 900.0), Env::new(true, 1.0));
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }

        let approx_color = |a: rune::Color, b: rune::Color| {
            (a.r - b.r).abs() < 5e-3
                && (a.g - b.g).abs() < 5e-3
                && (a.b - b.b).abs() < 5e-3
                && (a.a - b.a).abs() < 5e-3
        };

        let inspect_frame =
            |rt: &Runtime<UiState>, focused_tile_text: &str, idle_tile_text: &str| {
                let nodes = rt.elements();
                // Read accent and muted from the same frame's tile headers so parallel
                // theme tests mutating global `theme::apply` state cannot race.
                let accent = nodes
                    .iter()
                    .find(|n| {
                        n.key.as_deref() == Some("tile-title")
                            && n.text.as_deref() == Some(focused_tile_text)
                    })
                    .and_then(|n| n.text_color)
                    .expect("focused tile title color");
                let muted = nodes
                    .iter()
                    .find(|n| {
                        n.key.as_deref() == Some("tile-title")
                            && n.text.as_deref() == Some(idle_tile_text)
                    })
                    .and_then(|n| n.text_color)
                    .expect("unfocused tile title color");
                assert!(
                    !approx_color(accent, muted),
                    "accent and muted must be distinct: accent={accent:?}, muted={muted:?}"
                );

                // No sidebar node should carry a "split" label.
                let sidebar_idx = nodes
                    .iter()
                    .position(|n| n.key.as_deref() == Some("sidebar-frame"))
                    .expect("sidebar rendered");
                let is_descendant = |mut idx: usize, ancestor: usize| {
                    while let Some(p) = nodes[idx].parent {
                        if p == ancestor {
                            return true;
                        }
                        idx = p;
                    }
                    false
                };
                assert!(
                    !nodes.iter().enumerate().any(|(i, n)| {
                        is_descendant(i, sidebar_idx) && n.text.as_deref() == Some("split")
                    }),
                    "sidebar rows must never render a 'split' detail label"
                );

                let parent_idx = nodes
                    .iter()
                    .position(|n| n.key.as_deref() == Some("session-root-lead"))
                    .expect("parent row rendered");
                let child_idx = nodes
                    .iter()
                    .position(|n| n.key.as_deref() == Some("session-child-worker-1"))
                    .expect("expanded child row rendered");

                let parent_label_color = nodes
                    .iter()
                    .enumerate()
                    .find(|(i, n)| {
                        is_descendant(*i, parent_idx) && n.text.as_deref() == Some("Parent Lead")
                    })
                    .and_then(|(_, n)| n.text_color)
                    .expect("parent title text");
                let child_label_color = nodes
                    .iter()
                    .enumerate()
                    .find(|(i, n)| {
                        is_descendant(*i, child_idx) && n.text.as_deref() == Some("Child Worker")
                    })
                    .and_then(|(_, n)| n.text_color)
                    .expect("child title text");

                (
                    accent,
                    muted,
                    nodes[parent_idx].fill,
                    parent_label_color,
                    nodes[child_idx].fill,
                    child_label_color,
                )
            };

        // Parent tile focused: parent title uses accent with transparent fill; child is muted with transparent fill.
        let (accent, muted, p_fill, p_color, c_fill, c_color) =
            inspect_frame(&rt, "Parent Lead", "Child Worker");
        assert!(
            p_fill.a < 1e-3,
            "parent row fill must be transparent: {p_fill:?}"
        );
        assert!(
            c_fill.a < 1e-3,
            "child row fill must be transparent: {c_fill:?}"
        );
        assert!(
            approx_color(p_color, accent),
            "focused parent title must use accent: got {p_color:?}, expected {accent:?}"
        );
        assert!(
            approx_color(c_color, muted),
            "unfocused child title must use muted: got {c_color:?}, expected {muted:?}"
        );

        // Child tile focused (while expanded): only child title uses accent; parent returns to muted; neither has fill.
        rt.state.focus_tile(1);
        rt.invalidate();
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
        let (accent, muted, p_fill, p_color, c_fill, c_color) =
            inspect_frame(&rt, "Child Worker", "Parent Lead");
        assert!(
            p_fill.a < 1e-3,
            "parent row fill must stay transparent: {p_fill:?}"
        );
        assert!(
            c_fill.a < 1e-3,
            "child row fill must stay transparent: {c_fill:?}"
        );
        assert!(
            approx_color(p_color, muted),
            "parent title must return to muted when expanded child is focused: got {p_color:?}, expected {muted:?}"
        );
        assert!(
            approx_color(c_color, accent),
            "focused child title must use accent: got {c_color:?}, expected {accent:?}"
        );
    }

    #[test]
    fn sidebar_header_merges_computer_filter_and_search_on_one_row_and_omits_row_age() {
        use rune::{Env, Runtime};

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.appearance.reduced_motion = true;
        let now = now_ms();
        let mut three_days_old = session("ses-3d", now.saturating_sub(3 * 24 * 60 * 60 * 1000));
        three_days_old.title = "Audit billing pipeline".into();
        s.sessions = vec![three_days_old];

        let mut rt = Runtime::new(
            s,
            |state: &UiState, _: &mut rune::Cx<UiState>| {
                let k = Kit::neutral(true);
                let mut layer = Vec::new();
                let mut root = rune::col()
                    .w(280.0)
                    .h(600.0)
                    .child(view(state, &k, &mut layer));
                for item in layer {
                    root = root.child(item);
                }
                root
            },
            (300.0, 620.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        let nodes = rt.elements();

        assert!(
            !nodes
                .iter()
                .any(|n| n.key.as_deref() == Some("sidebar-new-session")),
            "removed redundant + New session button from sidebar header"
        );
        let switcher = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("computer-switcher-trigger"))
            .expect("computer switcher");
        let filter_btn = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("sidebar-scope"))
            .expect("filter icon button");
        let search_btn = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("search"))
            .expect("search icon button");
        let plus_btn = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("sidebar-new-session-btn"))
            .expect("new session + icon button");

        // All four controls share one single horizontal header line.
        assert!(
            (switcher.rect[1] - filter_btn.rect[1]).abs() < 2.0
                && (filter_btn.rect[1] - search_btn.rect[1]).abs() < 2.0
                && (search_btn.rect[1] - plus_btn.rect[1]).abs() < 2.0,
            "computer switcher ({:?}), filter ({:?}), search ({:?}), and plus ({:?}) must share one row",
            switcher.rect,
            filter_btn.rect,
            search_btn.rect,
            plus_btn.rect
        );
        assert!(
            switcher.rect[0] < filter_btn.rect[0]
                && filter_btn.rect[0] < search_btn.rect[0]
                && search_btn.rect[0] < plus_btn.rect[0],
            "order must be computer switcher -> filter -> search -> plus"
        );
        assert!(
            switcher.rect[0] + switcher.rect[2] < filter_btn.rect[0] - 8.0,
            "computer switcher ({:?}) should hug its label instead of stretching to filter ({:?})",
            switcher.rect,
            filter_btn.rect
        );
        // Computer switcher trigger must have no right-side 6×6 colored status dot.
        assert!(
            !nodes.iter().any(|n| {
                (n.rect[2] - 6.0).abs() < 0.5
                    && (n.rect[3] - 6.0).abs() < 0.5
                    && n.rect[0] >= switcher.rect[0]
                    && n.rect[0] + n.rect[2] <= switcher.rect[0] + switcher.rect[2]
                    && n.rect[1] >= switcher.rect[1]
                    && n.rect[1] + n.rect[3] <= switcher.rect[1] + switcher.rect[3]
            }),
            "computer switcher trigger must not render a 6x6 status dot"
        );

        // Session row must not render trailing "3d" age badge.
        assert!(
            !nodes.iter().any(|n| n.text.as_deref() == Some("3d")),
            "session rows must omit trailing relative-age text like 3d"
        );

        // Activating search expands the search input across the header row just as before.
        rt.state.focus_search(false);
        rt.invalidate();
        rt.frame(0.0);
        let expanded_nodes = rt.elements();
        let expanded_search = expanded_nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("search"))
            .expect("expanded search well");
        assert!(
            expanded_search.rect[2] > 240.0,
            "expanded search well should span the header row, got width {}",
            expanded_search.rect[2]
        );
    }

    #[test]
    fn sidebar_rows_omit_trailing_menu_chevron_align_with_running_and_open_context_menu_on_right_click(
    ) {
        use crate::ui::orchestration::{MaoRun, MaoSubtaskView};
        use rune::{Env, Runtime};

        let (tx, _rx) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        s.cfg.current_computer = "local".into();
        s.cfg.appearance.reduced_motion = true;
        s.splash = None;
        let now = now_ms();

        let mut plain = session("ses-plain", now);
        plain.title = "Plain Working Session".into();
        plain.status = muqun_gateway::agents::AgentSessionStatus::Busy;

        let mut grouped = session("ses-grouped", now - 1);
        grouped.title = "Grouped Session".into();
        let mut child = session("ses-worker", now - 2);
        child.title = "Worker Subagent".into();

        s.sessions = vec![plain, grouped, child];
        s.orchestration.runs.push(MaoRun {
            id: "o_1".into(),
            coder_asid: "ses-grouped".into(),
            subtasks: vec![MaoSubtaskView {
                task_id: "t-1".into(),
                asid: Some("ses-worker".into()),
                ..MaoSubtaskView::default()
            }],
            ..MaoRun::default()
        });
        s.open_session("ses-plain");
        s.mode = Mode::Session;

        let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 800.0), Env::new(true, 1.0));
        for _ in 0..10 {
            rt.frame(1.0 / 60.0);
        }

        let nodes = rt.elements();
        assert!(
            !nodes.iter().any(|n| {
                n.key
                    .as_deref()
                    .is_some_and(|k| k.starts_with("sbtn-") || k.starts_with("pbtn-"))
            }),
            "sidebar rows must not render trailing dropdown chevron buttons"
        );

        let is_descendant = |nodes: &[rune::ElementInfo], mut idx: usize, ancestor: usize| {
            while let Some(p) = nodes[idx].parent {
                if p == ancestor {
                    return true;
                }
                idx = p;
            }
            false
        };

        let plain_idx = nodes
            .iter()
            .position(|n| n.key.as_deref() == Some("session-ses-plain"))
            .expect("plain session row");
        let grouped_idx = nodes
            .iter()
            .position(|n| n.key.as_deref() == Some("session-ses-grouped"))
            .expect("grouped session row");
        let running_idx = nodes
            .iter()
            .position(|n| n.key.as_deref() == Some("nav-running"))
            .expect("Running footer row");

        // Outer widths and right edges match `nav-running` identically.
        let plain_right = nodes[plain_idx].rect[0] + nodes[plain_idx].rect[2];
        let grouped_right = nodes[grouped_idx].rect[0] + nodes[grouped_idx].rect[2];
        let running_right = nodes[running_idx].rect[0] + nodes[running_idx].rect[2];
        assert!(
            (plain_right - running_right).abs() < 0.5
                && (grouped_right - running_right).abs() < 0.5,
            "session row right edges ({plain_right}, {grouped_right}) must align with Running ({running_right})"
        );

        // Plain row's `lines` box and grouped row's `sgrp-toggle` pill extend all the way
        // to the row's 8pt inner padding (matching `nav-running`), with zero ~28pt button gap.
        let plain_lines = nodes
            .iter()
            .enumerate()
            .find(|(i, n)| {
                is_descendant(&nodes, *i, plain_idx) && n.key.as_deref() == Some("lines")
            })
            .map(|(_, n)| n)
            .expect("plain row lines");
        let group_pill = nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("sgrp-toggle-local-ses-grouped"))
            .expect("grouped row sub-session pill");
        assert!(
            (plain_right - (plain_lines.rect[0] + plain_lines.rect[2]) - 8.0).abs() < 1.0,
            "plain row text container must reach right inner padding (row_right={plain_right}, lines={:?})",
            plain_lines.rect
        );
        assert!(
            (grouped_right - (group_pill.rect[0] + group_pill.rect[2]) - 8.0).abs() < 1.0,
            "grouped row pill must reach right inner padding (row_right={grouped_right}, pill={:?})",
            group_pill.rect
        );

        // Right-clicking the lower (grouped) session row opens its context menu at the click point.
        let click2_x = nodes[grouped_idx].rect[0] + 80.0;
        let click2_y = nodes[grouped_idx].rect[1] + 24.0;
        rt.secondary_down(click2_x, click2_y);
        rt.secondary_up(click2_x, click2_y);
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
        }
        let open_nodes = rt.elements();
        let grouped_menu = open_nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("smenu-local-ses-grouped-menu"))
            .expect("grouped session context menu opened");
        assert!(
            (grouped_menu.rect[0] - click2_x).abs() < 2.0
                && (grouped_menu.rect[1] - click2_y).abs() < 2.0,
            "context menu should open at pointer ({click2_x}, {click2_y}), got {:?}",
            grouped_menu.rect
        );

        // Right-clicking the upper (plain) session row (outside the open menu) retargets in one click.
        let click_x = nodes[plain_idx].rect[0] + 60.0;
        let click_y = nodes[plain_idx].rect[1] + 12.0;
        assert!(
            click_y < grouped_menu.rect[1],
            "second right-click ({click_y}) must lie outside the first menu ({:?})",
            grouped_menu.rect
        );
        rt.secondary_down(click_x, click_y);
        rt.secondary_up(click_x, click_y);
        for _ in 0..20 {
            rt.frame(1.0 / 60.0);
        }
        let retargeted_nodes = rt.elements();
        assert!(
            !retargeted_nodes
                .iter()
                .any(|n| n.key.as_deref() == Some("smenu-local-ses-grouped-menu")),
            "previous session context menu dismissed"
        );
        let plain_menu = retargeted_nodes
            .iter()
            .find(|n| n.key.as_deref() == Some("smenu-local-ses-plain-menu"))
            .expect("second session context menu opened on single secondary press");
        assert!(
            (plain_menu.rect[0] - click_x).abs() < 2.0
                && (plain_menu.rect[1] - click_y).abs() < 2.0,
            "retargeted context menu should open at pointer ({click_x}, {click_y}), got {:?}",
            plain_menu.rect
        );

        // Selecting "Pin" (item 1) pins the session and closes the context menu.
        let (pin_x, pin_y) = rt
            .find("smenu-local-ses-plain-item1")
            .expect("Pin menu item");
        rt.pointer_down(pin_x, pin_y);
        rt.pointer_up(pin_x, pin_y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.menu.is_none());
        assert!(rt
            .state
            .cfg
            .general
            .pinned
            .contains(&"ses-plain".to_string()));
    }
}
