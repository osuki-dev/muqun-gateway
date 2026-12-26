//! Window capabilities are distinct from non-window extension slots (toolbar, modal, command).
use super::{DesktopPlugin, PluginSlot, PluginViewContext};
use rune::{col, el, row, text, El};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKind {
    Tile,
    Page,
    Dock,
}
impl WindowKind {
    pub const ALL: [Self; 3] = [Self::Tile, Self::Page, Self::Dock];
    pub fn slot(self) -> PluginSlot {
        match self {
            Self::Tile => PluginSlot::Tile,
            Self::Page => PluginSlot::Page,
            Self::Dock => PluginSlot::Drawer,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Tile => "Tile",
            Self::Page => "Page",
            Self::Dock => "Dock",
        }
    }
    pub fn from_slot(slot: PluginSlot) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.slot() == slot)
    }
}

/// Panel placement glyphs share an outline; the divider identifies the actual layout.
impl WindowKind {
    pub(super) fn glyph(self) -> &'static rune::Icon {
        match self {
            Self::Tile => &crate::ui::icons::catalog::WINDOW_TILE,
            Self::Page => &crate::ui::icons::catalog::WINDOW_PAGE,
            Self::Dock => &crate::ui::icons::catalog::WINDOW_DOCK_RIGHT,
        }
    }

    pub(super) fn float_glyph() -> &'static rune::Icon {
        &crate::ui::icons::catalog::WINDOW_FLOAT
    }
}

/// Every window is framed by the host. Plugins return their content only.
pub fn render(
    plugin: &dyn DesktopPlugin,
    ctx: &PluginViewContext<'_>,
    layer: &mut Vec<El>,
) -> Option<El> {
    WindowKind::from_slot(ctx.surface)?;
    if !plugin.supports_surface(ctx.surface) {
        return None;
    }
    let body = plugin.render_surface(ctx, layer)?;
    Some(chrome(plugin.id(), ctx, body, layer))
}

fn sanitize_window_title(raw: &str) -> String {
    let first = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let cleaned = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > 80 {
        let head: String = cleaned.chars().take(79).collect();
        format!("{head}…")
    } else {
        cleaned
    }
}

/// Shared leading slot of the right dock header. Each shell is a tab of its own.
pub(crate) fn dock_tabs(s: &crate::ui::UiState, k: &rune_kit::Kit) -> Option<El> {
    use rune_kit::{Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant};
    if s.dock_tabs.is_empty() {
        return None;
    }
    let mut tabs = row().gap(4.0).center_y();
    for id in &s.dock_tabs {
        if id == super::browser::ID {
            tabs = tabs.child(super::browser::tabs(s, k, true));
            continue;
        }
        if id == "terminal" {
            tabs = tabs.child(crate::ui::terminal_panel::shell_tabs(s, k, true));
            continue;
        }
        let raw_title = if let Some(i) = s.docked_tile_index(id) {
            s.tiles[i]
                .asid
                .as_deref()
                .and_then(|asid| s.session_on_computer(&s.tile_computer(i), asid))
                .map(crate::ui::title_of)
                .unwrap_or_else(|| s.tiles[i].asid.clone().unwrap_or_default())
        } else if let Some(plugin) = s.plugins.get_enabled(id, &s.cfg.plugins_disabled) {
            plugin
                .window_title(s)
                .unwrap_or_else(|| plugin.title(s.cfg.general.language))
        } else {
            continue;
        };
        let active = s.selected_dock_tab() == Some(id.as_str());
        let title = sanitize_window_title(&raw_title);
        let select_id = id.clone();
        let close_id = id.clone();
        let close = crate::ui::copy::tr_ref(s.cfg.general.language, "Close tab");
        let mut select = Button::new(title.clone())
            .variant(if active {
                ButtonVariant::Outline
            } else {
                ButtonVariant::GhostMuted
            })
            .control_size(ControlSize::Regular)
            .on_press(move |s: &mut crate::ui::UiState| s.open_plugin_drawer(&select_id))
            .build(k)
            .key(format!("dock-tab-{id}"));
        if s.docked_tile_index(id).is_some() {
            let drag_id = id.clone();
            select = select.cursor(rune::Cursor::Grab).on_drag(
                move |s: &mut crate::ui::UiState, drag: &mut rune::Drag, _: &mut rune::Tx| {
                    s.drag_docked_session(&drag_id, drag)
                },
            );
        } else if s
            .plugins
            .get_enabled(id, &s.cfg.plugins_disabled)
            .is_some_and(|p| p.supports_surface(PluginSlot::Tile))
        {
            let drag_id = id.clone();
            select = select.cursor(rune::Cursor::Grab).on_drag(
                move |s: &mut crate::ui::UiState, drag: &mut rune::Drag, _: &mut rune::Tx| {
                    s.drag_docked_plugin(&drag_id, drag)
                },
            );
        }
        let dismiss = IconButton::new(k.glyph.close)
            .label(format!("{close} · {title}"))
            .help(close)
            .variant(IconButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut crate::ui::UiState| s.close_plugin_dock_tab(&close_id))
            .build(k)
            .key(format!("dock-tab-close-{id}"));
        tabs = tabs.child(row().center_y().child(select).child(dismiss));
    }
    Some(
        el().key("dock-tabs")
            .scroll_x()
            .h(34.0)
            .shrink()
            .min_w(0.0)
            .child(tabs),
    )
}

/// Append workspace/terminal actions to the unified `...` window menu.
pub(crate) fn append_dock_action_items(
    mut menu: rune_kit::Menu,
    s: &crate::ui::UiState,
    terminal: bool,
) -> rune_kit::Menu {
    use crate::ui::{copy::tr_ref, keymap, terminal_panel::TERMINAL_WINDOW, UiState};
    use rune_kit::MenuItem;

    let lang = s.cfg.general.language;
    let active_comp = s.active_session_computer();
    let is_remote = UiState::is_remote_computer_id(&active_comp);
    if is_remote {
        let host = s.computer_name(&active_comp);
        menu = menu
            .item(
                MenuItem::new(format!("{} ({host})", tr_ref(lang, "New remote terminal")))
                    .icon(&TERMINAL_WINDOW)
                    .shortcut(keymap::label(keymap::Action::TermNewTab))
                    .on_select_tx(|s: &mut UiState, tx| {
                        s.menu = None;
                        if !s.term.open && !s.has_terminal_tile() {
                            s.open_terminal();
                        }
                        s.term_new_tab();
                        s.focus_terminal_tx(tx);
                    }),
            )
            .item(
                MenuItem::new(tr_ref(lang, "New local terminal"))
                    .icon(&TERMINAL_WINDOW)
                    .on_select_tx(|s: &mut UiState, tx| {
                        s.menu = None;
                        if !s.term.open && !s.has_terminal_tile() {
                            s.open_terminal();
                        }
                        s.term_new_local_tab();
                        s.focus_terminal_tx(tx);
                    }),
            );
    } else {
        menu = menu.item(
            MenuItem::new(tr_ref(lang, "New terminal tab"))
                .icon(&TERMINAL_WINDOW)
                .shortcut(keymap::label(keymap::Action::TermNewTab))
                .on_select_tx(|s: &mut UiState, tx| {
                    s.menu = None;
                    if !s.term.open && !s.has_terminal_tile() {
                        s.open_terminal();
                    }
                    s.term_new_tab();
                    s.focus_terminal_tx(tx);
                }),
        );
    }
    menu = menu.item(
        MenuItem::new(tr_ref(lang, "Switch terminal to session folder"))
            .icon(&rune_kit::glyphs::FOLDER)
            .on_select_tx(|s: &mut UiState, tx| {
                s.menu = None;
                if !s.term.open && !s.has_terminal_tile() {
                    s.open_terminal();
                }
                s.term_sync_cwd();
                s.focus_terminal_tx(tx);
            }),
    );
    if s.plugins
        .get_enabled(super::browser::ID, &s.cfg.plugins_disabled)
        .is_some()
    {
        menu = menu.item(
            MenuItem::new(tr_ref(lang, "New browser tab"))
                .icon(&super::browser::GLOBE)
                .on_select_tx(|s: &mut UiState, tx| {
                    s.menu = None;
                    super::browser::new_tab(s);
                    tx.focus("browser-address", false);
                }),
        );
    }
    if terminal {
        menu = menu.separator().item(
            MenuItem::new(tr_ref(lang, "Restart terminal"))
                .icon(&crate::ui::icons::REFRESH)
                .on_select_tx(|s: &mut UiState, tx| {
                    s.menu = None;
                    s.restart_terminal();
                    s.focus_terminal_tx(tx);
                }),
        );
    }
    menu
}

pub fn chrome(id: &str, ctx: &PluginViewContext<'_>, body: El, layer: &mut Vec<El>) -> El {
    // Split tiles already have host chrome, including placement controls.
    if id == "terminal" || ctx.surface == PluginSlot::Tile {
        return body;
    }
    let mut header = row()
        .key(format!("window-header-{id}-{:?}", ctx.surface))
        .w_full()
        .h(rune_kit::shell::TOOLBAR_HEIGHT)
        .pl(10.0)
        .pr(6.0)
        .gap(6.0)
        .center_y()
        .window_drag();
    if let Some(tabs) = (ctx.surface == PluginSlot::Drawer)
        .then(|| dock_tabs(ctx.s, ctx.k))
        .flatten()
    {
        header = header.child(tabs).child(
            el().key("dock-tabs-spacer")
                .grow(1.0)
                .h_full()
                .a11y_hidden(),
        );
    } else if let Some(plugin) = ctx.s.plugins.get(id) {
        let raw_title = plugin
            .window_title(ctx.s)
            .unwrap_or_else(|| plugin.title(ctx.s.cfg.general.language));
        header = header
            .child(
                plugin
                    .render_icon(ctx.s, 14.0, ctx.k.c.text_accent)
                    .a11y_hidden(),
            )
            .child(
                text(sanitize_window_title(&raw_title))
                    .font(ctx.k.ty.ui_medium)
                    .color(ctx.k.c.text_base)
                    .single_line()
                    .truncate()
                    .min_w(0.0)
                    .w(0.0)
                    .grow(1.0),
            );
    } else {
        header = header.child(el().grow(1.0));
    }
    let mut controls = row()
        .key(format!("window-controls-{id}-{:?}", ctx.surface))
        .gap(4.0)
        .center_y();
    if let Some(actions) = ctx
        .s
        .plugins
        .get(id)
        .and_then(|p| p.window_actions(ctx.s, ctx.k))
    {
        controls = controls.child(actions);
    }
    controls = controls.child(super::window_controls(
        ctx.s,
        ctx.k,
        ctx.s.cfg.general.language,
        id,
        ctx.surface,
        layer,
    ));
    header = header.child(controls);
    col()
        .key(format!("plugin-window-{id}-{:?}", ctx.surface))
        .w_full()
        .h(0.0)
        .grow(1.0)
        .min_h(0.0)
        .child(header)
        .child(
            el().w_full()
                .h(1.0)
                .fill(ctx.k.alpha(ctx.k.c.border_weak, 0.25)),
        )
        .child(body.h(0.0).grow(1.0).min_h(0.0))
}

/// Mount an active `PluginSlot::Modal` surface into the root overlay layer.
pub fn mount_modal(s: &crate::ui::UiState, k: &rune_kit::Kit, scale: f32, layer: &mut Vec<El>) {
    let Some(plugin_id) = s.active_plugin_modal.as_deref() else {
        return;
    };
    let Some(plugin) = s.plugins.get_enabled(plugin_id, &s.cfg.plugins_disabled) else {
        return;
    };
    let look = s.look();
    let lang = s.cfg.general.language;
    let ctx = PluginViewContext {
        s,
        k,
        look: &look,
        tile_id: "modal",
        scale,
        surface: PluginSlot::Modal,
    };
    let Some(body) = plugin.render_surface(&ctx, layer) else {
        return;
    };
    let raw_title = plugin.window_title(s).unwrap_or_else(|| plugin.title(lang));
    let close_label = crate::ui::copy::tr_ref(lang, "Close");
    let header = row()
        .key(format!("plugin-modal-header-{plugin_id}"))
        .w_full()
        .h(rune_kit::shell::TOOLBAR_HEIGHT)
        .pl(14.0)
        .pr(8.0)
        .gap(8.0)
        .center_y()
        .child(plugin.render_icon(s, 15.0, k.c.text_accent).a11y_hidden())
        .child(
            text(sanitize_window_title(&raw_title))
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .single_line()
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            crate::ui::icons::header_button(k.glyph.close, close_label)
                .on_press(|s: &mut crate::ui::UiState| s.close_plugin_modal())
                .build(k)
                .key(format!("plugin-modal-close-{plugin_id}")),
        );

    let dialog = col()
        .key(format!("plugin-modal-{plugin_id}"))
        .w(680.0)
        .max_w(720.0)
        .max_h(560.0)
        .min_h(160.0)
        .child(header)
        .child(el().w_full().h(1.0).fill(k.c.border_muted))
        .child(col().w_full().grow(1.0).min_h(0.0).child(body));

    let dialog = look.floating_surface(k, dialog, k.radius.xl);
    let dialog = look
        .dialog_motion(dialog)
        .modal(true, |s: &mut crate::ui::UiState| s.close_plugin_modal());

    layer.push(look.modal_scrim(k, "plugin-modal-scrim"));
    layer.push(
        col()
            .key("plugin-modal-layer")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(24.0)
            .items_center()
            .justify_center()
            .child(dialog),
    );
}
