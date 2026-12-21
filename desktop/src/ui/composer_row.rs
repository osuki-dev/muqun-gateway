//! The session composer's control row: agent, model and effort, branch,
//! and Git context. It folds one step at a time to fit the
//! card it sits in (the card's own width, not the window's): labels become
//! icons, model and effort join into one chip, and last the least needed
//! controls move into a "…" menu, so the row stays one line beside the
//! send buttons and everything stays a click away.

use rune::{icon, row, text, El, Icon};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Menu, MenuItem};

use super::composer::{catalog_models, effort_menu, model_menu, switch_mode, switch_model};
use super::copy::tr_ref;
use super::labels::readable_catalog_id;
use super::parts::glyphs;
use super::{OpenMenu, UiState};
use crate::config::Language;
use crate::model::compose::BranchInfo;

// ---- glyphs (from `desktop/assets/glyphs`) ----

use super::icons::catalog::PROCESSOR as MODEL;

// ---- metrics ------------------------------------------------------------------------

/// A pill (`ControlSize::Small` ghost/neutral button): 10 pt each side + border/rounding headroom.
const PILL_PAD: f32 = 22.0;
/// `composer::pill` (`model_menu` / `effort_menu`): 12 pt each side + 1 pt border each side.
const MENU_PILL_PAD: f32 = 26.0;
/// Compact controls keep enough room around their glyph.
const ICON_PILL: f32 = 32.0;
const GLYPH: f32 = 14.0;
/// Between pills in the row.
const ROW_GAP: f32 = 8.0;
/// Between the composer's action buttons.
pub const ACTION_GAP: f32 = 6.0;
/// Compact-tile gap between inline action buttons.
pub const COMPACT_ACTION_GAP: f32 = 4.0;
/// The card's own side padding (12 pt each side).
pub const CARD_PAD: f32 = 24.0;

#[derive(Clone, Copy, Debug)]
struct RowMetrics {
    compact: bool,
    pill_h: f32,
    icon_pill: f32,
    px: f32,
    pill_pad: f32,
    menu_pill_pad: f32,
    glyph: f32,
    agent_icon: f32,
    row_gap: f32,
    min_fold: usize,
}

impl RowMetrics {
    const FULL: Self = Self {
        compact: false,
        pill_h: PILL_H,
        icon_pill: ICON_PILL,
        px: 12.0,
        pill_pad: PILL_PAD,
        menu_pill_pad: MENU_PILL_PAD,
        glyph: GLYPH,
        agent_icon: super::composer::AGENT_ICON,
        row_gap: ROW_GAP,
        min_fold: 0,
    };

    const COMPACT: Self = Self {
        compact: true,
        pill_h: 26.0,
        icon_pill: 26.0,
        px: 8.0,
        pill_pad: 18.0,
        menu_pill_pad: 18.0,
        glyph: 12.5,
        agent_icon: 13.5,
        row_gap: 5.0,
        min_fold: 1,
    };

    fn for_mode(compact: bool) -> Self {
        if compact {
            Self::COMPACT
        } else {
            Self::FULL
        }
    }

    fn radius(self, k: &Kit) -> f32 {
        if self.compact {
            k.radius.md
        } else {
            k.radius.lg
        }
    }
}

const PILL_H: f32 = 32.0;

fn text_w(s: &str, style: rune::TextStyle) -> f32 {
    rune::text::measure(s, &[], style, None).0
}

// ---- what the row shows -------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ModelLook {
    /// Model and effort, two chips.
    Split,
    /// One chip: "Opus 5.5 · Medium".
    Joined,
    /// The model's name; effort is in its menu.
    Name,
    /// The name's first word ("Opus"); the rest in the tooltip and menu.
    Short,
    /// The model glyph; name and effort in the tooltip and menu.
    Icon,
}

/// One fold of the row, from [`FOLDS`]: each step folds one more thing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Fold {
    model: ModelLook,
    branch_icon: bool,
    more_branch: bool,
    more_agent: bool,
}

const FULL: Fold = Fold {
    model: ModelLook::Split,
    branch_icon: false,
    more_branch: false,
    more_agent: false,
};

/// The steps, in the order the row gives them up: words before meaning;
/// the agent icon is the last to leave; the pane header still names it.
const FOLDS: [fn(&mut Fold); 7] = [
    |f| f.model = ModelLook::Joined,
    |f| f.branch_icon = true,
    |f| f.model = ModelLook::Name,
    |f| f.model = ModelLook::Short,
    |f| f.more_branch = true,
    |f| f.model = ModelLook::Icon,
    |f| f.more_agent = true,
];

fn fold_at(level: usize) -> Fold {
    let mut f = FULL;
    for step in FOLDS.iter().take(level) {
        step(&mut f);
    }
    f
}

struct ModelChip {
    name: String,
    /// The effort's label when the model has effort levels.
    effort: Option<String>,
    variant: Option<String>,
    variants: Vec<String>,
    models: Vec<(String, String, String)>,
    current: Option<muqun_gateway::agents::ModelRef>,
}

/// The open session's controls, read once per frame.
pub struct Controls {
    language: Language,
    dark: bool,
    agent_id: String,
    agent_name: String,
    model: Option<ModelChip>,
    branch: Option<(String, BranchInfo)>,
    git: Option<super::ResolvedSessionGit>,
    asid: muqun_gateway::agents::AgentSessionId,
    busy: bool,
    modes: Vec<muqun_gateway::agents::ModeInfo>,
    mode: Option<String>,
}

impl Controls {
    pub fn for_session(
        s: &UiState,
        asid: &str,
        catalog: Option<&crate::hub::CatalogView>,
    ) -> Option<Controls> {
        let info = s.session_by_id(asid)?;
        let models = catalog.map(catalog_models).unwrap_or_default();
        let default_model = catalog.and_then(|c| c.catalog.defaults.model.as_ref());
        let model = match info.model.as_ref().or(default_model) {
            Some(m) => {
                let selected = catalog.and_then(|v| super::labels::catalog_model_info(v, m));
                let variants: Vec<String> = selected
                    .and_then(|i| i.variants.as_ref())
                    .map(|v| v.iter().map(|v| v.id.clone()).collect())
                    .unwrap_or_default();
                Some(ModelChip {
                    name: super::labels::format_model_name(
                        m,
                        "Model",
                        selected.map(|i| i.name.as_str()),
                    ),
                    effort: (!variants.is_empty()).then(|| effort_label(m.variant.as_deref())),
                    variant: m.variant.clone(),
                    variants,
                    current: Some(m.clone()),
                    models,
                })
            }
            None if !models.is_empty() => Some(ModelChip {
                name: "Model".into(),
                effort: None,
                variant: None,
                variants: Vec::new(),
                current: None,
                models,
            }),
            None => None,
        };
        let git = s.session_git_by_id(asid);
        let branch = git.as_ref().map(|g| {
            let cwd = info
                .directory
                .clone()
                .or_else(|| g.repo_root.clone())
                .unwrap_or_default();
            let cached = s.branches.get(&cwd).cloned().unwrap_or_default();
            let merged = BranchInfo {
                current: Some(g.display_branch()),
                local: cached.local,
                remote_url: g.remote_url.clone().or(cached.remote_url),
                remote_host: cached.remote_host,
            };
            (cwd, merged)
        });
        Some(Controls {
            language: s.cfg.general.language,
            dark: s.dark,
            agent_id: info.agent_id.clone(),
            agent_name: s.agent_name(&info.agent_id),
            model,
            branch,
            git,
            asid: info.asid.clone(),
            busy: s.session_busy(asid),
            // OpenCode personas (build/plan/custom agents) are workflow choices,
            // independent of the Gateway-owned permission preference.
            modes: if info.agent_id == "opencode" {
                catalog
                    .map(|view| {
                        view.catalog
                            .modes
                            .iter()
                            .filter(|mode| super::labels::selectable_mode(mode))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
            mode: info.mode.clone(),
        })
    }

    fn tr(&self, en: &'static str) -> &'static str {
        tr_ref(self.language, en)
    }

    fn branch_text(&self, compact: bool) -> Option<&str> {
        let (_, info) = self.branch.as_ref()?;
        let current = info.current.as_deref().unwrap_or("Git");
        if compact && current.len() > 3 {
            Some("Git")
        } else {
            Some(current)
        }
    }

    /// Whether anything goes into the "…" menu at `f`.
    fn has_more(&self, f: Fold) -> bool {
        (f.more_branch && self.branch.is_some()) || f.more_agent || self.modes.len() > 1
    }

    /// The row's width at fold `f`, as it will lay out.
    #[cfg(test)]
    fn width(&self, k: &Kit, f: Fold) -> f32 {
        self.width_with(k, f, RowMetrics::FULL)
    }

    fn width_with(&self, k: &Kit, f: Fold, m: RowMetrics) -> f32 {
        let btn_font = k.ty.small_medium;
        let mut items: Vec<f32> = Vec::new();
        if !f.more_agent {
            items.push(m.icon_pill);
        }
        if let Some(mc) = &self.model {
            let reload_only = mc.models.is_empty() && mc.variants.is_empty();
            match f.model {
                ModelLook::Split => {
                    if mc.models.is_empty() {
                        items.push(text_w(&format!("{} ↻", mc.name), btn_font) + m.pill_pad);
                    } else {
                        items.push(text_w(&mc.name, btn_font) + m.menu_pill_pad);
                    }
                    if let Some(e) = &mc.effort {
                        items.push(text_w(e, btn_font) + m.menu_pill_pad);
                    }
                }
                ModelLook::Joined => {
                    if reload_only {
                        items.push(text_w(&reload_label(mc, f.model), btn_font) + m.pill_pad);
                    } else {
                        items.push(text_w(&joined(mc), btn_font) + m.pill_pad);
                    }
                }
                ModelLook::Name => {
                    if reload_only {
                        items.push(text_w(&reload_label(mc, f.model), btn_font) + m.pill_pad);
                    } else {
                        items.push(text_w(&mc.name, btn_font) + m.pill_pad);
                    }
                }
                ModelLook::Short => {
                    if reload_only {
                        items.push(text_w(&reload_label(mc, f.model), btn_font) + m.pill_pad);
                    } else {
                        items.push(text_w(short_name(&mc.name), btn_font) + m.pill_pad);
                    }
                }
                ModelLook::Icon => {
                    if reload_only {
                        items.push(
                            (text_w(&reload_label(mc, f.model), btn_font) + m.pill_pad)
                                .max(m.icon_pill),
                        );
                    } else {
                        items.push(m.icon_pill);
                    }
                }
            }
        }
        if !f.more_branch {
            if let Some(label) = self.branch_text(f.branch_icon) {
                items.push(m.glyph + 5.0 + text_w(label, btn_font) + m.pill_pad);
            }
            if let Some(pr) = self.git.as_ref().and_then(|g| g.pull_request.as_ref()) {
                let pr_label = format!("#{}", pr.number);
                items.push(text_w(&pr_label, btn_font) + m.pill_pad);
            }
        }
        if self.has_more(f) {
            items.push(m.icon_pill);
        }
        let gaps = items.len().saturating_sub(1) as f32 * m.row_gap;
        items.iter().sum::<f32>() + gaps
    }

    /// The richest fold that fits `room` points, or `None` when even the
    /// narrowest does not.
    fn fit_with(&self, k: &Kit, room: f32, m: RowMetrics) -> Option<Fold> {
        (m.min_fold..=FOLDS.len())
            .map(fold_at)
            .find(|f| self.width_with(k, *f, m) <= room)
    }
}

fn effort_label(variant: Option<&str>) -> String {
    variant
        .map(readable_catalog_id)
        .unwrap_or_else(|| "Default".into())
}

/// A model name's first word: "Opus 5.5" → "Opus".
fn short_name(name: &str) -> &str {
    name.split_whitespace().next().unwrap_or(name)
}

fn joined(m: &ModelChip) -> String {
    match &m.effort {
        Some(e) => format!("{} · {e}", m.name),
        None => m.name.clone(),
    }
}

fn reload_label(m: &ModelChip, look: ModelLook) -> String {
    match look {
        ModelLook::Split | ModelLook::Name => format!("{} ↻", m.name),
        ModelLook::Joined => format!("{} ↻", joined(m)),
        ModelLook::Short => format!("{} ↻", short_name(&m.name)),
        ModelLook::Icon => "↻".to_string(),
    }
}

// ---- pieces -------------------------------------------------------------------------

/// What a pill shows.
enum Face {
    Text(String),
    /// A glyph alone: the pill's label and tooltip say what it is.
    Glyph(&'static Icon),
}

/// A ghost pill that opens `menu` (toggling it). `label` is what assistive
/// technology reads; `help` the tooltip.
#[allow(clippy::too_many_arguments)]
fn pill_button(
    s: &UiState,
    k: &Kit,
    key: &str,
    face: Face,
    label: String,
    help: Option<String>,
    open: bool,
    menu: OpenMenu,
    m: RowMetrics,
) -> El {
    let square = matches!(face, Face::Glyph(..));
    let glyph_sz = m.glyph;
    let mut b = Button::new(label)
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .expanded(open)
        .on_press(move |s: &mut UiState| s.toggle_composer_menu(menu.clone()));
    if let Some(help) = help {
        b = b.help(help);
    }
    b = match face {
        Face::Text(t) => b.label_with(move |font, ink| text(t).font(font).color(ink)),
        Face::Glyph(glyph) => b.label_with(move |_, ink| icon(glyph, glyph_sz).color(ink)),
    };
    let mut e = b.build(k).key(key.to_string());
    if square {
        e = e.w(m.icon_pill).min_w(m.icon_pill).px(0.0);
    } else if m.compact {
        e = e.px(m.px).py(0.0);
    }
    let [c0, c1, _] = crate::theme::look::highlight_colors_for(k, k.dark);
    let mut e = e.h(m.pill_h).radius(m.radius(k)).border(0.0, c0.alpha(0.0));
    if open {
        e = e.linear_gradient(
            std::f32::consts::FRAC_PI_2,
            [(0.0, c0.alpha(0.20)), (1.0, c1.alpha(0.14))],
        );
    } else {
        e = e.fill(k.c.layer_01.alpha(s.look().surface_alpha(0.55)));
    }
    e
}

fn agent_chip(s: &UiState, c: &Controls, k: &Kit, m: RowMetrics) -> El {
    if c.busy {
        let brand = super::agents::color(&c.agent_id, c.dark);
        let label = format!("{} · {}", c.agent_name, c.tr("Working"));
        return row()
            .key("agent")
            .role("status")
            .label(label.clone())
            .help(label)
            .w(m.icon_pill)
            .min_w(m.icon_pill)
            .h(m.pill_h)
            .radius(m.radius(k))
            .fill(brand.alpha(0.14))
            .border(1.0, brand.alpha(0.32))
            .center()
            .child(super::agents::working_mark(&c.agent_id, m.agent_icon, k));
    }
    let mark = super::agents::mark(&c.agent_id, m.agent_icon, c.dark).a11y_hidden();
    row()
        .key("agent")
        .role("image")
        .label(c.agent_name.clone())
        .help(c.agent_name.clone())
        .w(m.icon_pill)
        .min_w(m.icon_pill)
        .h(m.pill_h)
        .radius(m.radius(k))
        .fill(k.c.layer_01.alpha(s.look().surface_alpha(0.55)))
        .center()
        .child(mark)
}

fn reload_model(s: &UiState, k: &Kit, c: &Controls, label: String, m: RowMetrics) -> El {
    Button::new(label)
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(c.tr("Reload model list"))
        .on_press(|s: &mut UiState| {
            if let Some(info) = s.current().cloned() {
                s.session_opened(&info);
            }
        })
        .build(k)
        .key("model-reload")
        .h(m.pill_h)
        .px(m.px)
        .py(0.0)
        .radius(m.radius(k))
        .fill(k.c.layer_01.alpha(s.look().surface_alpha(0.55)))
        .border(0.0, k.c.bg_accent.alpha(0.0))
}

#[allow(clippy::too_many_arguments)]
fn model_chips(
    s: &UiState,
    c: &Controls,
    catalog: Option<&crate::hub::CatalogView>,
    k: &Kit,
    layer: &mut Vec<El>,
    f: Fold,
    m: RowMetrics,
    line: El,
) -> El {
    let Some(mc) = &c.model else { return line };
    let open = s.menu == Some(OpenMenu::Model);
    if f.model == ModelLook::Split {
        let mut line = line;
        line = line.child(if mc.models.is_empty() {
            reload_model(s, k, c, reload_label(mc, f.model), m)
        } else {
            model_menu(
                s,
                k,
                layer,
                OpenMenu::Model,
                &c.asid.0,
                super::Slot::Session,
                &c.agent_id,
                open,
                mc.name.clone(),
                catalog,
                &mc.models,
                mc.current.as_ref(),
                switch_model,
            )
        });
        if !mc.variants.is_empty() {
            line = line.child(effort_menu(
                s,
                k,
                layer,
                &c.asid.0,
                super::Slot::Session,
                s.menu == Some(OpenMenu::Effort),
                mc.variant.as_deref(),
                &mc.variants,
            ));
        }
        return line;
    }
    let whole = joined(mc);
    let help = format!("{} {whole}", c.tr("Model:"));
    let face = match f.model {
        ModelLook::Joined => Face::Text(whole.clone()),
        ModelLook::Name => Face::Text(mc.name.clone()),
        ModelLook::Short => Face::Text(short_name(&mc.name).to_string()),
        _ => Face::Glyph(&MODEL),
    };
    if mc.models.is_empty() && mc.variants.is_empty() {
        return line.child(reload_model(s, k, c, reload_label(mc, f.model), m));
    }
    let trigger = pill_button(
        s,
        k,
        "model-pill",
        face,
        help.clone(),
        Some(help),
        open,
        OpenMenu::Model,
        m,
    );
    line.child(super::model_picker::popup(
        s,
        k,
        layer,
        &format!("model-{}", c.asid.0),
        trigger,
        open,
        super::Slot::Session,
        &c.agent_id,
        catalog,
        &mc.models,
        mc.current.as_ref(),
        switch_model,
    ))
}

fn branch_control(
    s: &UiState,
    c: &Controls,
    k: &Kit,
    _layer: &mut Vec<El>,
    f: Fold,
    m: RowMetrics,
) -> Option<El> {
    let label = c.branch_text(f.branch_icon)?.to_string();
    let display = label.clone();
    let glyph_sz = m.glyph;
    let help = c.git.as_ref().map(|g| {
        let mut parts = Vec::new();
        if let Some(ref repo) = g.repo_name {
            parts.push(repo.clone());
        }
        if let Some(ref br) = g.branch {
            parts.push(br.clone());
        }
        if g.is_worktree {
            if let Some(ref wt) = g.worktree {
                parts.push(format!("worktree: {wt}"));
            } else {
                parts.push("worktree".into());
            }
        }
        parts.join(" · ")
    });
    let chip = if !s.plugins.is_active("git", &s.cfg.plugins_disabled) {
        row()
            .key("branch")
            .role("image")
            .label(label)
            .gap(5.0)
            .center_y()
            .h(m.pill_h)
            .px(m.px)
            .radius(m.radius(k))
            .fill(k.c.layer_01.alpha(s.look().surface_alpha(0.55)))
            .child(icon(&super::icons::BRANCH, glyph_sz).color(k.c.icon_muted))
            .child(text(display).font(k.ty.small).color(k.c.text_muted))
    } else {
        let target_asid = c.asid.0.clone();
        let mut btn = Button::new(label)
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .label_with(move |font, ink| {
                row()
                    .gap(5.0)
                    .center_y()
                    .child(icon(&super::icons::BRANCH, glyph_sz).color(ink))
                    .child(text(display).font(font).color(ink))
            })
            .on_press(move |s: &mut UiState, tx: &mut rune::Tx| {
                s.open_git_window_for_tx(Some(&target_asid), tx);
            });
        if let Some(h) = help.filter(|h| !h.is_empty()) {
            btn = btn.help(h);
        }
        btn.build(k)
            .key("branch")
            .h(m.pill_h)
            .px(m.px)
            .py(0.0)
            .radius(m.radius(k))
            .fill(k.c.layer_01.alpha(s.look().surface_alpha(0.55)))
            .border(0.0, k.c.bg_accent.alpha(0.0))
    };
    if let Some(pr) = c.git.as_ref().and_then(|g| g.pull_request.as_ref()) {
        let pr_label = format!("#{}", pr.number);
        let pr_url = pr.url.clone();
        let pr_help = match pr.title.as_deref() {
            Some(title) if !title.is_empty() => format!("#{} · {title}", pr.number),
            _ => format!("Pull Request #{}", pr.number),
        };
        let accent = k.c.text_accent;
        let pr_btn = Button::new(pr_label.clone())
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help(pr_help)
            .label_with(move |font, _| text(pr_label).font(font).color(accent))
            .on_press(move |_: &mut UiState| {
                crate::platform::shell::open_url(&pr_url);
            })
            .build(k)
            .key("composer-pr")
            .h(m.pill_h)
            .px(if m.compact { 8.0 } else { 10.0 })
            .py(0.0)
            .radius(m.radius(k))
            .fill(k.c.bg_accent.alpha(if s.dark { 0.14 } else { 0.10 }))
            .border(0.0, k.c.bg_accent.alpha(0.0));
        return Some(
            row()
                .key("branch-group")
                .gap(m.row_gap)
                .center_y()
                .child(chip)
                .child(pr_btn),
        );
    }
    Some(chip)
}

/// The "…" menu: whatever the fold moved out of the row.
fn more_menu(
    s: &UiState,
    c: &Controls,
    k: &Kit,
    layer: &mut Vec<El>,
    f: Fold,
    m: RowMetrics,
) -> El {
    let open = s.menu == Some(OpenMenu::ComposerMore);
    let label = c.tr("More controls");
    let trigger = pill_button(
        s,
        k,
        "composer-more-pill",
        Face::Glyph(&super::icons::MORE),
        label.to_string(),
        Some(label.to_string()),
        open,
        OpenMenu::ComposerMore,
        m,
    );
    let mut menu = Menu::new(format!("composer-more-{}", c.asid.0))
        .placement(rune_kit::Placement::TopStart)
        .trigger(trigger)
        .open(open)
        .min_width(220.0)
        .on_close(|s: &mut UiState| s.menu = None);
    let mut first = true;
    let mut section = |menu: Menu| {
        let menu = if first { menu } else { menu.separator() };
        first = false;
        menu
    };
    if f.more_agent {
        menu = section(menu).item(
            MenuItem::new(c.agent_name.clone())
                .lead(super::agents::mark(
                    &c.agent_id,
                    super::composer::AGENT_ICON,
                    c.dark,
                ))
                .disabled(true),
        );
    }
    if let (true, Some((_, info))) = (f.more_branch, c.branch.as_ref()) {
        if s.plugins.is_active("git", &s.cfg.plugins_disabled) {
            let target_asid = c.asid.0.clone();
            menu = section(menu).item(
                MenuItem::new("Git")
                    .lead(icon(&super::icons::BRANCH, GLYPH).color(k.c.icon_muted))
                    .description(info.current.clone().unwrap_or_default())
                    .on_select(move |s: &mut UiState| {
                        s.menu = None;
                        s.open_git_window_for(Some(&target_asid));
                    }),
            );
            if let Some(pr) = c.git.as_ref().and_then(|g| g.pull_request.as_ref()) {
                let pr_url = pr.url.clone();
                let pr_desc = pr.title.clone().unwrap_or_default();
                menu = menu.item(
                    MenuItem::new(format!("Open PR #{}", pr.number))
                        .lead(icon(&glyphs::OPEN, GLYPH).color(k.c.text_accent))
                        .description(pr_desc)
                        .on_select(move |s: &mut UiState| {
                            s.menu = None;
                            crate::platform::shell::open_url(&pr_url);
                        }),
                );
            }
        }
    }
    if c.modes.len() > 1 {
        menu = section(menu);
        for choice in &c.modes {
            let pick = choice.id.clone();
            let label = if choice.name.trim().is_empty() {
                readable_catalog_id(&choice.id)
            } else {
                choice.name.clone()
            };
            menu = menu.item(
                MenuItem::new(label)
                    .checked(c.mode.as_deref().is_some_and(|mode| {
                        mode == choice.id || mode == super::labels::bare_catalog_id(&choice.id)
                    }))
                    .on_select(move |s: &mut UiState| switch_mode(s, pick.clone())),
            );
        }
    }
    menu.build(k, layer)
}

fn build(
    s: &UiState,
    c: &Controls,
    catalog: Option<&crate::hub::CatalogView>,
    k: &Kit,
    layer: &mut Vec<El>,
    f: Fold,
    m: RowMetrics,
) -> El {
    let mut line = row()
        .key("pills")
        .gap(m.row_gap)
        .center_y()
        .min_w(0.0)
        .shrink()
        .clip_soft(0.0);
    if !f.more_agent {
        line = line.child(agent_chip(s, c, k, m));
    }
    line = model_chips(s, c, catalog, k, layer, f, m, line);
    if !f.more_branch {
        if let Some(b) = branch_control(s, c, k, layer, f, m) {
            line = line.child(b);
        }
    }
    if c.has_more(f) {
        line = line.child(more_menu(s, c, k, layer, f, m));
    }
    line
}

/// The row on a line of its own, `room` points wide.
#[allow(dead_code)]
pub fn own_line(
    s: &UiState,
    c: &Controls,
    catalog: Option<&crate::hub::CatalogView>,
    k: &Kit,
    layer: &mut Vec<El>,
    room: f32,
) -> El {
    own_line_sized(s, c, catalog, k, layer, room, false)
}

/// The row on a line of its own, using compact `26pt` joined pills in multi-tile mode.
pub fn own_line_sized(
    s: &UiState,
    c: &Controls,
    catalog: Option<&crate::hub::CatalogView>,
    k: &Kit,
    layer: &mut Vec<El>,
    room: f32,
    compact: bool,
) -> El {
    let m = RowMetrics::for_mode(compact);
    let f = c
        .fit_with(k, room, m)
        .unwrap_or_else(|| fold_at(FOLDS.len()));
    build(s, c, catalog, k, layer, f, m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude() -> Controls {
        let efforts = vec!["low".into(), "medium".into(), "high".into()];
        Controls {
            language: Language::En,
            dark: false,
            agent_id: "claude".into(),
            agent_name: "Claude Code".into(),
            model: Some(ModelChip {
                name: "Opus 5.5".into(),
                effort: Some("Medium".into()),
                variant: Some("medium".into()),
                variants: efforts,
                models: vec![("anthropic".into(), "opus-5.5".into(), "Opus 5.5".into())],
                current: Some(muqun_gateway::agents::ModelRef {
                    provider_id: "anthropic".into(),
                    model_id: "opus-5.5".into(),
                    variant: Some("medium".into()),
                }),
            }),
            branch: Some((
                "/w".into(),
                BranchInfo {
                    current: Some("main".into()),
                    local: vec!["main".into(), "next".into()],
                    ..Default::default()
                },
            )),
            git: None,
            asid: muqun_gateway::agents::AgentSessionId("s".into()),
            busy: false,
            modes: Vec::new(),
            mode: None,
        }
    }

    /// Less room never shows more: each fold is no wider than the one
    /// before, so the row only ever folds further as a pane narrows.
    #[test]
    fn narrower_room_never_unfolds() {
        let k = Kit::neutral(false);
        let c = claude();
        let widths: Vec<f32> = (0..=FOLDS.len()).map(|l| c.width(&k, fold_at(l))).collect();
        assert!(widths.windows(2).all(|w| w[1] <= w[0]), "{widths:?}");

        let compact_widths: Vec<f32> = (RowMetrics::COMPACT.min_fold..=FOLDS.len())
            .map(|l| c.width_with(&k, fold_at(l), RowMetrics::COMPACT))
            .collect();
        assert!(
            compact_widths.windows(2).all(|w| w[1] <= w[0]),
            "compact fold widths must be monotonically non-increasing: {compact_widths:?}"
        );
        for (l, &cw) in (RowMetrics::COMPACT.min_fold..=FOLDS.len()).zip(&compact_widths) {
            let fw = c.width(&k, fold_at(l));
            assert!(
                cw < fw,
                "compact fold {l} ({cw}) must be narrower than full ({fw})"
            );
        }
        assert_eq!(
            c.fit_with(&k, f32::INFINITY, RowMetrics::COMPACT)
                .map(|f| f.model),
            Some(ModelLook::Joined),
            "compact tile row must start with Model + Effort joined into one pill"
        );
    }

    #[test]
    fn git_controls_only_appear_for_git_repositories_and_open_floating_window() {
        use muqun_gateway::agents::domain::SessionGitInfo;
        use serde_json::json;

        let (tx, _) = crate::model::commands::channel();
        let mut s = UiState::new(tx);
        let plain_dir = tempfile::tempdir().unwrap();
        let plain_session: muqun_gateway::agents::AgentSessionInfo =
            serde_json::from_value(json!({
                "asid": "plain-1",
                "agent_id": "codex",
                "title": "Non-git session",
                "directory": plain_dir.path().to_string_lossy(),
                "status": "idle",
                "updated_ms": 1
            }))
            .unwrap();
        let mut git_session: muqun_gateway::agents::AgentSessionInfo =
            serde_json::from_value(json!({
                "asid": "repo-1",
                "agent_id": "codex",
                "title": "Git worktree session",
                "directory": "/srv/wt-feature",
                "status": "idle",
                "updated_ms": 2
            }))
            .unwrap();
        git_session.git_info = Some(SessionGitInfo {
            branch: Some("feat/pr-badge".into()),
            repo_root: Some("/srv/wt-feature".into()),
            repo_name: Some("gateway-desktop".into()),
            worktree: Some("wt-feature".into()),
            is_worktree: true,
            origin_url: Some("https://github.com/muqun/gateway-desktop".into()),
            host: Some("github".into()),
            pr_number: Some(128),
            pr_url: Some("https://github.com/muqun/gateway-desktop/pull/128".into()),
            pr_state: Some("open".into()),
            ..Default::default()
        });
        s.sessions = vec![plain_session, git_session];

        // 1. Non-git directory has no Git controls and refuses `open_git_window_for`.
        assert!(!s.is_session_git_repo("plain-1"));
        let plain_controls = Controls::for_session(&s, "plain-1", None).unwrap();
        assert!(plain_controls.branch.is_none());
        assert!(plain_controls.git.is_none());
        s.selected = Some("plain-1".into());
        s.open_git_window_for(Some("plain-1"));
        assert!(!s.is_git_window_open_for(Some("plain-1")));

        // 2. Git worktree session resolves worktree branch + #128 PR and opens a `popped` floating window.
        assert!(s.is_session_git_repo("repo-1"));
        let git_controls = Controls::for_session(&s, "repo-1", None).unwrap();
        assert_eq!(
            git_controls.branch_text(false),
            Some("feat/pr-badge (wt-feature)")
        );
        assert_eq!(
            git_controls
                .git
                .as_ref()
                .and_then(|g| g.pull_request.as_ref())
                .map(|p| p.number),
            Some(128)
        );
        s.selected = Some("repo-1".into());
        s.open_git_window_for(Some("repo-1"));
        assert!(s.is_git_window_open_for(Some("repo-1")));
        assert!(
            s.tiles.iter().any(|t| t.popped),
            "Git / lazygit window must open as a unified popped floating window"
        );
    }
}
