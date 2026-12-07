//! Public Desktop presentation and workspace context shared by Bun workers and trusted plugin pages.
use crate::{
    config::Scheme,
    theme::{apply, color_scheme::ColorScheme},
    ui::UiState,
};
use muqun_gateway::agents::AgentSessionStatus;
use rune::Color;
use serde::Serialize;
use std::sync::OnceLock;

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebContext {
    locale: &'static str,
    platform: &'static str,
    desktop_version: &'static str,
    theme: Theme,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) workspace: Option<Workspace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session: Option<SessionSummary>,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Workspace {
    pub(crate) path: String,
    pub(crate) computer: String,
    pub(crate) is_remote: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) git: Option<WorkspaceGit>,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkspaceGit {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upstream: Option<String>,
    pub(crate) ahead: i64,
    pub(crate) behind: i64,
    pub(crate) detached: bool,
    pub(crate) changed_files: usize,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSummary {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) agent_id: String,
    pub(crate) status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Theme {
    id: String,
    color_scheme: &'static str,
    preference: Scheme,
    reduced_motion: bool,
    reduced_transparency: bool,
    text_scale: f32,
    #[serde(serialize_with = "serialize_colors")]
    colors: [Color; 9],
}

fn serialize_colors<S: serde::Serializer>(
    colors: &[Color; 9],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut map = serializer.serialize_map(Some(colors.len()))?;
    for (key, color) in [
        "background",
        "surface",
        "surfaceRaised",
        "border",
        "text",
        "textMuted",
        "accent",
        "onAccent",
        "danger",
    ]
    .into_iter()
    .zip(colors)
    {
        map.serialize_entry(key, &color.hex())?;
    }
    map.end()
}

fn colors(dark: bool) -> [Color; 9] {
    let scheme = if dark {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    };
    if let Some(p) = apply::palette(scheme) {
        return [
            p.background,
            p.surface,
            p.surface_raised,
            p.border,
            p.text,
            p.text_muted,
            p.primary,
            p.on_primary,
            p.danger,
        ];
    }
    static NEUTRAL: [OnceLock<[Color; 9]>; 2] = [OnceLock::new(), OnceLock::new()];
    *NEUTRAL[usize::from(dark)].get_or_init(|| {
        let c = rune_kit::Kit::neutral(dark).c;
        [
            c.bg_base,
            c.layer_01,
            c.layer_02,
            c.border_base,
            c.text_base,
            c.text_muted,
            c.bg_accent,
            c.text_inverse,
            c.danger.icon,
        ]
    })
}

fn status_str(status: &AgentSessionStatus) -> &'static str {
    match status {
        AgentSessionStatus::Idle => "idle",
        AgentSessionStatus::Busy => "busy",
        AgentSessionStatus::Retry => "retry",
        AgentSessionStatus::Failed => "failed",
        AgentSessionStatus::Interrupted => "interrupted",
        AgentSessionStatus::Unknown => "unknown",
    }
}

fn workspace_git(s: &UiState, path: &str) -> Option<WorkspaceGit> {
    let overview = s
        .selected
        .as_deref()
        .and_then(|asid| s.git_panels.get(asid))
        .and_then(|panel| panel.overview.as_ref())
        .or_else(|| {
            s.git_panels.values().find_map(|panel| {
                panel
                    .overview
                    .as_ref()
                    .filter(|ov| ov.toplevel.as_deref() == Some(path))
            })
        })?;
    if !overview.is_repo {
        return None;
    }
    Some(WorkspaceGit {
        branch: overview.branch.clone(),
        upstream: overview.upstream.clone(),
        ahead: overview.ahead,
        behind: overview.behind,
        detached: overview.detached,
        changed_files: overview.changed_files,
    })
}

pub(crate) fn web_context(s: &UiState, include_workspace: bool) -> WebContext {
    let appearance = &s.cfg.appearance;
    let dark = s.is_dark(s.system_dark.get().unwrap_or(s.dark));
    let current_computer = s.current_computer().to_owned();
    let computer_label = if current_computer == "local" {
        "local".to_owned()
    } else {
        s.computer_name(&current_computer)
    };
    let workspace = include_workspace.then(|| {
        let path = s
            .current()
            .and_then(|i| i.directory.clone())
            .unwrap_or_else(|| s.terminal_cwd().display().to_string());
        let git = workspace_git(s, &path);
        Workspace {
            path,
            computer: computer_label,
            is_remote: current_computer != "local",
            git,
        }
    });
    let session = include_workspace
        .then(|| s.current())
        .flatten()
        .map(|info| SessionSummary {
            id: info.asid.0.clone(),
            title: info.title.clone(),
            agent_id: info.agent_id.clone(),
            status: status_str(&info.status),
            model: info.model.as_ref().map(|m| {
                if m.provider_id.is_empty() {
                    m.model_id.clone()
                } else {
                    format!("{}/{}", m.provider_id, m.model_id)
                }
            }),
        });

    WebContext {
        locale: s.cfg.general.language.as_str(),
        platform: std::env::consts::OS,
        desktop_version: env!("CARGO_PKG_VERSION"),
        theme: Theme {
            id: apply::current_theme_id().unwrap_or_else(|| appearance.theme_id.clone()),
            color_scheme: if dark { "dark" } else { "light" },
            preference: appearance.scheme,
            reduced_motion: appearance.reduced_motion || s.system_reduced_motion.get(),
            reduced_transparency: appearance.reduced_transparency,
            text_scale: appearance.text_scale(),
            colors: colors(dark),
        },
        workspace,
        session,
    }
}
