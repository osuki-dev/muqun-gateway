//! Interactive 3-step Welcome & Quick-Start Guide:
//! 1. Auto-detect installed coding agents, show discovered session counts,
//!    auto-configure ready defaults (or jump straight to Terminal login /
//!    Agent Settings).
//! 2. Visual quick-start tour of the All-Sessions sidebar, Home folder/agent
//!    picker, Split & Terminal panes, and Shepherd orchestration.
//! 3. Optional Mobile App QR pairing and multi-computer linking right inside
//!    the dialog.
//!
//! Shown automatically on first launch (even when local CLI sessions already
//! exist on disk) and re-openable anytime from Home (`Guide`), `Settings →
//! General`, or `Ctrl/Cmd+K`.

use rune::{col, el, icon, row, text, El, ScrollSpec, SurfaceFit};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};

use super::agents::{by_standing, Standing};
use super::copy::{localize, tr, tr_ref};
use super::{now_ms, Mode, SettingsTab, UiState};
use crate::branding::{app_mark_png, APP_NAME};
use crate::config::{ConfigEdit, Language};
use crate::model::commands::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WelcomeStep {
    #[default]
    Agents,
    Workflow,
    Connect,
}

impl WelcomeStep {
    const ALL: [Self; 3] = [Self::Agents, Self::Workflow, Self::Connect];

    fn index(self) -> usize {
        match self {
            Self::Agents => 0,
            Self::Workflow => 1,
            Self::Connect => 2,
        }
    }

    fn title(self, lang: Language) -> &'static str {
        match self {
            Self::Agents => tr_ref(lang, "1. Agents & Sessions"),
            Self::Workflow => tr_ref(lang, "2. How Desktop Works"),
            Self::Connect => tr_ref(lang, "3. Pair App & Computers"),
        }
    }
}

impl UiState {
    /// Whether the welcome wizard should render: either explicitly opened by
    /// the user (`welcome_open`) or on first launch once local agent discovery
    /// has reported (`!cfg.general.welcomed && cfg.general.last_agent.is_none()`).
    pub fn show_welcome(&self) -> bool {
        if self.welcome_open {
            return true;
        }
        !self.cfg.general.welcomed
            && self.splash.is_none()
            && self.gateway_setup.is_none()
            && self.agents_seen
            && !self.hub_label.is_empty()
            && self.cfg.general.last_agent.is_none()
            && self.mode == Mode::Home
    }

    pub(crate) fn dismiss_welcome(&mut self, start: bool) {
        self.welcome_open = false;
        self.local_invite = None;
        if !self.cfg.general.welcomed {
            self.edit(ConfigEdit::Welcomed);
        }
        if start {
            self.go(Mode::Home);
            self.start_draft.focused = true;
        }
    }

    fn set_welcome_step(&mut self, step: WelcomeStep) {
        if self.welcome_step == WelcomeStep::Connect && step != WelcomeStep::Connect {
            self.local_invite = None;
        }
        self.welcome_step = step;
    }
}

/// Mount the interactive welcome & quick-start wizard when due.
pub fn mount(s: &UiState, k: &Kit, layer: &mut Vec<El>) {
    if !s.show_welcome() {
        return;
    }
    let look = s.look();
    let language = s.cfg.general.language;

    let mut scrim = el()
        .key("welcome-scrim")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(k.c.scrim)
        .a11y_hidden();
    if look.blur {
        scrim = scrim.backdrop_blur(12.0);
    }
    layer.push(scrim);

    let header = build_header(s, k, language);
    let stepper = build_stepper(s, k, language);
    let body = match s.welcome_step {
        WelcomeStep::Agents => build_agents_step(s, k, language),
        WelcomeStep::Workflow => build_workflow_step(k, language),
        WelcomeStep::Connect => build_connect_step(s, k, language),
    };
    let footer = build_footer(s, k, &look, language);

    let card = col()
        .key("welcome-card")
        .w(620.0)
        .max_w(620.0)
        .gap(16.0)
        .px(26.0)
        .py(24.0)
        .role("dialog")
        .label(tr(language, "Welcome to Muqun"))
        .child(header)
        .child(stepper)
        .child(body)
        .child(footer);

    let card = look
        .dialog_motion(look.floating_surface(k, card, k.radius.xl))
        .modal(true, |s: &mut UiState| s.dismiss_welcome(false));
    let card = look.glow(card, k.c.bg_accent, 0.35);

    layer.push(
        el().key("welcome-layer")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .center()
            .child(card),
    );
}

fn build_header(s: &UiState, k: &Kit, language: Language) -> El {
    let look = s.look();
    let mut badge = el()
        .key("welcome-badge")
        .size(48.0, 48.0)
        .radius(k.radius.lg)
        .center()
        .fill(k.c.layer_02);
    if s.fx_on() {
        badge = badge.child(
            super::fx::metal("welcome-metal", 48.0, 14.0, k.c.bg_accent, 0.0).absolute(0.0, 0.0),
        );
    }
    if let Some(images) = s.images.as_ref() {
        badge = badge.child(
            super::art::picture(images, app_mark_png(), SurfaceFit::Fill)
                .size(30.0, 30.0)
                .radius(7.0)
                .clip_rounded(7.0),
        );
    }
    let badge = look.glow(badge, k.c.bg_accent, 0.55);

    let title_font = rune::TextStyle {
        size: 21.0,
        line_height: 27.0,
        ..k.ty.ui_medium
    };

    row()
        .w_full()
        .gap(14.0)
        .center_y()
        .child(badge)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(3.0)
                .child(
                    text(tr(language, "Welcome to Muqun"))
                        .font(title_font)
                        .color(k.c.text_base),
                )
                .child(
                    text(format!(
                        "{APP_NAME} Desktop · {}",
                        tr_ref(
                            language,
                            "Auto-detects your local coding agents and conversation history."
                        )
                    ))
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap(),
                ),
        )
        .child(
            Button::new(tr_ref(language, "Close"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut UiState| s.dismiss_welcome(false))
                .build(k)
                .key("welcome-close"),
        )
}

fn build_stepper(s: &UiState, k: &Kit, language: Language) -> El {
    let mut bar = row()
        .key("welcome-stepper")
        .w_full()
        .gap(6.0)
        .px(4.0)
        .py(4.0)
        .radius(k.radius.lg)
        .fill(k.c.layer_01.alpha(0.65));

    for step in WelcomeStep::ALL {
        let active = s.welcome_step == step;
        let label = step.title(language);
        let btn = Button::new(label)
            .variant(if active {
                ButtonVariant::Outline
            } else {
                ButtonVariant::GhostMuted
            })
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut UiState| s.set_welcome_step(step))
            .build(k)
            .key(format!("welcome-step-{}", step.index()))
            .grow(1.0);
        bar = bar.child(btn);
    }
    bar
}

fn build_agents_step(s: &UiState, k: &Kit, language: Language) -> El {
    let ranked = by_standing(&s.agents);
    let usable = ranked
        .iter()
        .filter(|(_, st)| *st == Standing::Usable)
        .count();
    let total_sessions = s.sessions.len();
    let project_count = {
        let mut dirs: Vec<&str> = s
            .sessions
            .iter()
            .filter_map(|info| info.directory.as_deref())
            .filter(|d| !d.trim().is_empty())
            .collect();
        dirs.sort_unstable();
        dirs.dedup();
        dirs.len()
    };

    let summary_title = if usable == 0 {
        tr(
            language,
            "No ready coding agent detected yet — sign in via terminal or enable one below.",
        )
    } else if total_sessions > 0 {
        localize(
            language,
            format!(
                "{} {}: {usable} · {}: {total_sessions} ({} {project_count})",
                tr_ref(language, "Auto-detected"),
                tr_ref(language, "ready agents"),
                tr_ref(language, "loaded sessions"),
                tr_ref(language, "projects"),
            ),
        )
    } else {
        localize(
            language,
            tr(
                language,
                &format!(
                    "{usable} agent{} ready to go.",
                    if usable == 1 { "" } else { "s" }
                ),
            ),
        )
    };

    let summary_bar = row()
        .key("welcome-summary")
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(10.0)
        .center_y()
        .flex_wrap()
        .radius(k.radius.md)
        .fill(k.c.layer_02.alpha(0.72))
        .border(1.0, k.c.border_weak.alpha(0.6))
        .child(
            el().size(8.0, 8.0)
                .radius(4.0)
                .fill(if usable > 0 {
                    k.c.success.icon
                } else {
                    k.c.warning.icon
                })
                .a11y_hidden(),
        )
        .child(
            text(summary_title)
                .font(k.ty.small_medium)
                .color(k.c.text_base)
                .grow(1.0)
                .min_w(180.0)
                .wrap(),
        )
        .child(
            Button::new(tr_ref(language, "Re-scan"))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut UiState| {
                    s.send(Command::Refresh);
                    s.refresh_agent_settings();
                })
                .build(k)
                .key("welcome-rescan"),
        )
        .child(
            Button::new(tr_ref(language, "Auto-configure"))
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .on_press(UiState::auto_configure_discovered_agents)
                .build(k)
                .key("welcome-autoconfigure"),
        );

    let mut list = col().key("welcome-agents").w_full().gap(6.0);
    for (a, standing) in ranked.iter() {
        let is_selected = s.start_agent == a.id;
        let session_count = s
            .sessions
            .iter()
            .filter(|info| info.agent_id == a.id)
            .count();
        let (dot_color, word) = match standing {
            Standing::Usable => (k.c.success.icon, standing.word(language)),
            Standing::Checking => (k.c.text_faint, standing.word(language)),
            Standing::Disabled | Standing::NotInstalled => {
                (k.c.text_faint, standing.word(language))
            }
            _ => (k.c.warning.icon, standing.word(language)),
        };
        let subtitle = if session_count > 0 {
            format!("{word} · {session_count} {}", tr_ref(language, "sessions"))
        } else {
            word.to_string()
        };

        let id_for_pick = a.id.clone();
        let id_for_cfg = a.id.clone();
        let action_control = match standing {
            Standing::Usable if is_selected => rune_kit::Badge::new(tr_ref(language, "Default"))
                .variant(rune_kit::BadgeVariant::Accent)
                .build(k)
                .key(format!("welcome-agent-default-{}", a.id)),
            Standing::Usable => Button::new(tr_ref(language, "Use"))
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    super::home::pick_agent(s, id_for_pick.clone());
                })
                .build(k)
                .key(format!("welcome-agent-use-{}", a.id)),
            Standing::NeedsSetup | Standing::NotRunning | Standing::NeedsUpdate => row()
                .gap(6.0)
                .center_y()
                .child(
                    Button::new(tr_ref(language, "Terminal login"))
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut UiState| {
                            s.dismiss_welcome(false);
                            s.focus_terminal();
                        })
                        .build(k)
                        .key(format!("welcome-agent-term-{}", a.id)),
                )
                .child(
                    Button::new(tr_ref(language, "Configure"))
                        .variant(ButtonVariant::Ghost)
                        .control_size(ControlSize::Small)
                        .on_press(move |s: &mut UiState| {
                            s.dismiss_welcome(false);
                            s.agent_details.insert(id_for_cfg.clone());
                            s.open_settings(SettingsTab::Agents);
                        })
                        .build(k)
                        .key(format!("welcome-agent-cfg-{}", a.id)),
                ),
            _ => Button::new(tr_ref(language, "Configure"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    s.dismiss_welcome(false);
                    s.agent_details.insert(id_for_cfg.clone());
                    s.open_settings(SettingsTab::Agents);
                })
                .build(k)
                .key(format!("welcome-agent-cfg-{}", a.id)),
        };

        list = list.child(
            row()
                .key(format!("welcome-agent-{}", a.id))
                .w_full()
                .min_h(42.0)
                .px(12.0)
                .py(6.0)
                .gap(10.0)
                .center_y()
                .radius(k.radius.md)
                .fill(if is_selected {
                    k.c.layer_02.alpha(0.88)
                } else {
                    k.c.layer_01.alpha(0.56)
                })
                .border(
                    1.0,
                    if is_selected {
                        k.c.bg_accent.alpha(0.55)
                    } else {
                        k.c.border_weak.alpha(0.35)
                    },
                )
                .child(super::agents::mark(&a.id, 18.0, s.dark).a11y_hidden())
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(super::agents::name(&a.id, &s.agents))
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base)
                                .truncate(),
                        )
                        .child(
                            row()
                                .gap(6.0)
                                .center_y()
                                .child(
                                    el().size(6.5, 6.5)
                                        .radius(3.25)
                                        .fill(dot_color)
                                        .a11y_hidden(),
                                )
                                .child(text(subtitle).font(k.ty.small).color(k.c.text_muted)),
                        ),
                )
                .child(action_control),
        );
    }

    let scroll = col()
        .key("welcome-agents-scroll")
        .w_full()
        .max_h(270.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(list);

    col()
        .w_full()
        .gap(10.0)
        .child(summary_bar)
        .child(scroll)
        .child(
            text(tr(
                language,
                "The left sidebar defaults to All sessions grouped by project folder — your existing Claude Code, Codex, OpenCode, Cursor, Pi, and Antigravity conversations appear automatically.",
            ))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap(),
        )
}

fn build_workflow_step(k: &Kit, language: Language) -> El {
    let cards = [
        (
            &rune_kit::glyphs::FOLDER,
            tr_ref(language, "All Sessions & Project Folders"),
            tr_ref(
                language,
                "Browse every local and remote conversation grouped by folder on the left. Toggle All / Recent anytime in the sidebar header.",
            ),
        ),
        (
            &super::parts::glyphs::TERMINAL,
            tr_ref(language, "Pick Folder, Agent & Model on Home"),
            tr_ref(
                language,
                "Choose a project folder at the top of the Home composer, pick your coding agent and model below, drag or paste screenshots, and press Enter.",
            ),
        ),
        (
            &super::parts::glyphs::COMPUTER,
            tr_ref(language, "Side-by-Side Split & Docked Terminal"),
            tr_ref(
                language,
                "Right-click any session → Add to split view to run multiple agents in parallel, or open the synced terminal and Git drawer beside your chat.",
            ),
        ),
        (
            &super::parts::glyphs::WORKFLOW,
            tr_ref(language, "Shepherd Multi-Agent & Inbox"),
            tr_ref(
                language,
                "Turn on Shepherd in the composer to let a Lead agent delegate coding & independent review bots, while Inbox collects every approval in one place.",
            ),
        ),
    ];

    let mut grid = col().key("welcome-workflow-cards").w_full().gap(8.0);
    for (idx, (glyph, title, desc)) in cards.into_iter().enumerate() {
        grid = grid.child(
            row()
                .key(format!("welcome-tip-{idx}"))
                .w_full()
                .px(12.0)
                .py(12.0)
                .gap(12.0)
                .items_start()
                .radius(k.radius.md)
                .fill(k.c.layer_01.alpha(0.62))
                .border(1.0, k.c.border_weak.alpha(0.45))
                .child(
                    el().size(32.0, 32.0)
                        .radius(k.radius.md)
                        .center()
                        .fill(k.c.bg_accent.alpha(0.14))
                        .child(icon(glyph, 16.0).color(k.c.text_accent).a11y_hidden()),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(3.0)
                        .child(text(title).font(k.ty.ui_medium).color(k.c.text_base))
                        .child(text(desc).font(k.ty.small).color(k.c.text_muted).wrap()),
                ),
        );
    }
    grid
}

fn build_connect_step(s: &UiState, k: &Kit, language: Language) -> El {
    let qr_body = if let Some(panel) = &s.local_invite {
        match &panel.snapshot {
            Some(invite) => {
                if let Some(code) = invite.pending.as_ref().filter(|c| c.expires_ms > now_ms()) {
                    col()
                        .w_full()
                        .items_center()
                        .gap(6.0)
                        .py(8.0)
                        .child(
                            text(code.name.clone())
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base),
                        )
                        .child(
                            text(tr(language, "Enter this code on the requesting device."))
                                .font(k.ty.small)
                                .color(k.c.text_muted),
                        )
                        .child(
                            text(code.code.clone())
                                .font(rune::TextStyle::new(26.0, 650.0).lh(34.0))
                                .color(k.c.text_accent),
                        )
                } else {
                    col()
                        .w_full()
                        .items_center()
                        .gap(8.0)
                        .py(6.0)
                        .child(invite.qr_view())
                        .child(
                            text(invite.address.clone())
                                .font(k.ty.small)
                                .color(k.c.text_muted)
                                .wrap(),
                        )
                }
            }
            None => col().w_full().py(14.0).items_center().child(
                text(tr(
                    language,
                    if panel.loading {
                        "Loading…"
                    } else {
                        "Could not load pairing information"
                    },
                ))
                .font(k.ty.small)
                .color(k.c.text_muted),
            ),
        }
    } else {
        col().w_full().items_start().gap(8.0).child(
            Button::new(tr_ref(language, "Show pairing QR code"))
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Small)
                .on_press(UiState::toggle_local_invite)
                .build(k)
                .key("welcome-show-qr"),
        )
    };

    col()
        .key("welcome-connect-step")
        .w_full()
        .gap(10.0)
        .child(
            col()
                .w_full()
                .px(14.0)
                .py(14.0)
                .gap(8.0)
                .radius(k.radius.md)
                .fill(k.c.layer_01.alpha(0.62))
                .border(1.0, k.c.border_weak.alpha(0.45))
                .child(
                    text(tr(language, "Pair Muqun Mobile App"))
                        .font(k.ty.ui_medium)
                        .color(k.c.text_base),
                )
                .child(
                    text(tr(
                        language,
                        "Watch running turns, answer tool approvals, and send follow-ups from your phone over direct end-to-end encrypted connection.",
                    ))
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .wrap(),
                )
                .child(qr_body),
        )
        .child(
            row()
                .w_full()
                .px(14.0)
                .py(14.0)
                .gap(12.0)
                .center_y()
                .radius(k.radius.md)
                .fill(k.c.layer_01.alpha(0.62))
                .border(1.0, k.c.border_weak.alpha(0.45))
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(3.0)
                        .child(
                            text(tr(language, "Link another Mac, Linux, or Windows computer"))
                                .font(k.ty.ui_medium)
                                .color(k.c.text_base),
                        )
                        .child(
                            text(tr(
                                language,
                                "Switch workspaces or mention @computer from one Desktop window.",
                            ))
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .wrap(),
                        ),
                )
                .child(
                    Button::new(tr_ref(language, "Computers settings"))
                        .variant(ButtonVariant::Outline)
                        .control_size(ControlSize::Small)
                        .on_press(|s: &mut UiState| {
                            s.dismiss_welcome(false);
                            s.open_settings(SettingsTab::Computers);
                        })
                        .build(k)
                        .key("welcome-open-computers"),
                ),
        )
}

fn build_footer(s: &UiState, k: &Kit, look: &crate::theme::look::Look, language: Language) -> El {
    let step = s.welcome_step;
    let prev = match step {
        WelcomeStep::Agents => None,
        WelcomeStep::Workflow => Some(WelcomeStep::Agents),
        WelcomeStep::Connect => Some(WelcomeStep::Workflow),
    };
    let next = match step {
        WelcomeStep::Agents => Some(WelcomeStep::Workflow),
        WelcomeStep::Workflow => Some(WelcomeStep::Connect),
        WelcomeStep::Connect => None,
    };

    let mut right = row().gap(8.0).center_y();
    if let Some(prev_step) = prev {
        right = right.child(
            Button::new(tr_ref(language, "Back"))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Large)
                .on_press(move |s: &mut UiState| s.set_welcome_step(prev_step))
                .build(k)
                .key("welcome-back"),
        );
    }
    if let Some(next_step) = next {
        right = right.child(
            Button::new(tr_ref(language, "Next"))
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Large)
                .on_press(move |s: &mut UiState| s.set_welcome_step(next_step))
                .build(k)
                .key("welcome-next"),
        );
    }
    right = right.child(
        look.glow(
            Button::new(tr_ref(language, "Start a session"))
                .variant(ButtonVariant::Submit)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut UiState| s.dismiss_welcome(true))
                .build(k)
                .key("welcome-start"),
            k.c.bg_accent,
            0.55,
        ),
    );

    row()
        .key("welcome-actions")
        .w_full()
        .pt(4.0)
        .gap(10.0)
        .center_y()
        .child(
            Button::new(tr_ref(language, "Skip guide"))
                .variant(ButtonVariant::GhostMuted)
                .control_size(ControlSize::Large)
                .on_press(|s: &mut UiState| s.dismiss_welcome(false))
                .build(k)
                .key("welcome-skip"),
        )
        .child(el().grow(1.0))
        .child(right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::commands;
    use rune::{Env, Runtime};

    #[test]
    fn first_launch_shows_welcome_even_with_existing_cli_sessions_and_walks_all_steps() {
        let (tx, _rx) = commands::channel();
        let mut s = UiState::new(tx);
        crate::ui::test_state::home(&mut s);
        // Simulate genuine first launch where CLI sessions already exist on disk.
        s.cfg.general.welcomed = false;
        s.cfg.general.last_agent = None;
        assert!(!s.sessions.is_empty());
        assert!(s.show_welcome());

        let mut rt = Runtime::new(s, crate::ui::view, (1280.0, 900.0), Env::new(true, 1.0));
        rt.frame(0.0);
        assert!(rt.find("welcome-card").is_some());
        assert!(rt.find("welcome-autoconfigure").is_some());

        // Step 1 -> Step 2
        let next = rt.find("welcome-next").expect("Next button on Step 1");
        rt.pointer_down(next.0, next.1);
        rt.pointer_up(next.0, next.1);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.welcome_step, WelcomeStep::Workflow);
        assert!(rt.find("welcome-workflow-cards").is_some());

        // Step 2 -> Step 3
        let next2 = rt.find("welcome-next").expect("Next button on Step 2");
        rt.pointer_down(next2.0, next2.1);
        rt.pointer_up(next2.0, next2.1);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.welcome_step, WelcomeStep::Connect);
        assert!(rt.find("welcome-show-qr").is_some());

        // Start a session dismisses wizard and marks welcomed.
        let start = rt.find("welcome-start").expect("Start button");
        rt.pointer_down(start.0, start.1);
        rt.pointer_up(start.0, start.1);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.show_welcome());
        assert!(rt.state.cfg.general.welcomed);
    }

    #[test]
    fn open_welcome_guide_reopens_wizard_on_demand_after_welcomed() {
        let (tx, _rx) = commands::channel();
        let mut s = UiState::new(tx);
        crate::ui::test_state::home(&mut s);
        assert!(s.cfg.general.welcomed);
        assert!(!s.show_welcome());

        s.open_welcome_guide();
        assert!(s.show_welcome());
        assert_eq!(s.welcome_step, WelcomeStep::Agents);
        s.dismiss_welcome(false);
        assert!(!s.show_welcome());
    }
}
