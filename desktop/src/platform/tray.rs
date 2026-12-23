//! The status icon: Rune's tray (`StatusNotifierItem` over D-Bus on Linux,
//! `NSStatusBar` on macOS, and the notification area on Windows). Its tooltip
//! says how many sessions need the owner and its menu offers Settings, waiting
//! sessions, and recent sessions for 1-click switching, with Open Muqun and
//! Quit. A primary click brings the window up. When the window is closed
//! with "keep running in the tray" on, this is how the owner gets back.

use std::sync::Mutex;

use rune::{Tray, TrayEvent, TrayIcon, TrayItem, TraySpec};

/// What a tray click asks of the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayRequest {
    /// Show the window (with the host's activation token on Wayland).
    Open(Option<String>),
    /// Show the window on Settings.
    Settings,
    /// Show the window on this session (`computer` when known).
    Session {
        computer: Option<String>,
        asid: String,
    },
    Quit,
}

/// One recent session offered in the status menu for 1-click switching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayRecentSession {
    pub computer: String,
    pub asid: String,
    pub label: String,
    pub active: bool,
}

/// The menu's words, in the owner's language.
pub struct Words {
    pub open: String,
    pub settings: String,
    pub recent: String,
    pub quit: String,
    /// "2 sessions need you", or `None` when none does.
    pub waiting: Option<String>,
    pub tooltip: String,
}

static TRAY: Mutex<Option<Tray>> = Mutex::new(None);

/// Whether the icon is up (a tray host may still not be showing it).
pub fn active() -> bool {
    TRAY.lock().map(|t| t.is_some()).unwrap_or(false)
}

fn icon() -> Option<TrayIcon> {
    let image = image::load_from_memory(crate::branding::APP_MARK_PNG).ok()?;
    let rgba = image.to_rgba8();
    let (w, h) = rgba.dimensions();
    // Named through a binding: the colour-literal lint would read the call as CSS.
    let from_pixels = TrayIcon::rgba;
    Some(from_pixels(w, h, rgba.into_raw()))
}

fn encode_session_action(computer: Option<&str>, asid: &str) -> String {
    match computer.filter(|c| !c.is_empty()) {
        Some(comp) => format!("session\t{comp}\t{asid}"),
        None => format!("session\t\t{asid}"),
    }
}

fn decode_request(id: &str) -> Option<TrayRequest> {
    match id {
        "open" => Some(TrayRequest::Open(None)),
        "settings" => Some(TrayRequest::Settings),
        "quit" => Some(TrayRequest::Quit),
        other => {
            if let Some(rest) = other.strip_prefix("session\t") {
                let (comp, asid) = rest.split_once('\t')?;
                if asid.is_empty() {
                    return None;
                }
                return Some(TrayRequest::Session {
                    computer: (!comp.is_empty()).then(|| comp.to_string()),
                    asid: asid.to_string(),
                });
            }
            let asid = other.strip_prefix("session:")?;
            (!asid.is_empty()).then(|| TrayRequest::Session {
                computer: None,
                asid: asid.to_string(),
            })
        }
    }
}

fn menu(
    words: &Words,
    waiting_sessions: &[(String, String)],
    recent_sessions: &[TrayRecentSession],
) -> Vec<TrayItem> {
    let mut items = vec![
        TrayItem::action("open", words.open.clone()),
        TrayItem::action("settings", words.settings.clone()),
    ];
    if let Some(waiting) = words
        .waiting
        .as_ref()
        .filter(|_| !waiting_sessions.is_empty())
    {
        items.push(TrayItem::Separator);
        items.push(TrayItem::action("waiting", waiting.clone()).enabled(false));
        for (asid, title) in waiting_sessions.iter().take(6) {
            items.push(TrayItem::action(
                encode_session_action(None, asid),
                title.clone(),
            ));
        }
    }
    if !recent_sessions.is_empty() {
        items.push(TrayItem::Separator);
        items.push(TrayItem::action("recent", words.recent.clone()).enabled(false));
        for entry in recent_sessions.iter().take(6) {
            items.push(TrayItem::check(
                encode_session_action(Some(&entry.computer), &entry.asid),
                entry.label.clone(),
                entry.active,
            ));
        }
    }
    items.push(TrayItem::Separator);
    items.push(TrayItem::action("quit", words.quit.clone()));
    items
}

/// Put the icon up. `on_request` runs on the tray's thread.
pub fn start(words: &Words, on_request: impl Fn(TrayRequest) + Send + Sync + 'static) {
    let Some(icon) = icon() else {
        return;
    };
    let spec = TraySpec::new(crate::branding::APP_ID, crate::branding::APP_NAME, icon)
        .tooltip(words.tooltip.clone())
        .menu(menu(words, &[], &[]));
    match Tray::new(spec, move |event| match event {
        TrayEvent::Activate { token } => on_request(TrayRequest::Open(token)),
        TrayEvent::Menu(id) => {
            if let Some(req) = decode_request(&id) {
                on_request(req);
            }
        }
        _ => {}
    }) {
        Ok(tray) => {
            if let Ok(mut slot) = TRAY.lock() {
                *slot = Some(tray);
            }
        }
        Err(err) => tracing::info!("no status icon: {err}"),
    }
}

/// Show what needs the owner and recent sessions for 1-click switching.
pub fn update(
    words: &Words,
    waiting_sessions: &[(String, String)],
    recent_sessions: &[TrayRecentSession],
) {
    if let Ok(slot) = TRAY.lock() {
        if let Some(tray) = slot.as_ref() {
            tray.set_tooltip(words.tooltip.clone());
            tray.set_menu(menu(words, waiting_sessions, recent_sessions));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_words(waiting: Option<&str>) -> Words {
        Words {
            open: "Open Muqun".into(),
            settings: "Settings".into(),
            recent: "Recent".into(),
            quit: "Quit Muqun".into(),
            waiting: waiting.map(str::to_owned),
            tooltip: "Muqun".into(),
        }
    }

    #[test]
    fn tray_menu_includes_settings_waiting_and_recent_sessions_and_decodes_colon_asids() {
        let waiting = vec![("acp:1".to_string(), "Fix login".to_string())];
        let recent = vec![
            TrayRecentSession {
                computer: "local".into(),
                asid: "opencode:ses_123".into(),
                label: "Sidebar config · OpenCode".into(),
                active: true,
            },
            TrayRecentSession {
                computer: "mini".into(),
                asid: "pi:abc".into(),
                label: "Build iOS · Pi (Mini)".into(),
                active: false,
            },
        ];
        let built = menu(
            &sample_words(Some("1 session needs you")),
            &waiting,
            &recent,
        );
        let local_action = encode_session_action(Some("local"), "opencode:ses_123");
        let remote_action = encode_session_action(Some("mini"), "pi:abc");
        let waiting_action = encode_session_action(None, "acp:1");
        let shape: Vec<_> = built
            .iter()
            .map(|item| match item {
                TrayItem::Action { id, enabled, .. } => format!("action:{id}:{enabled}"),
                TrayItem::Check {
                    id,
                    enabled,
                    checked,
                    ..
                } => format!("check:{id}:{enabled}:{checked}"),
                TrayItem::Separator => "sep".into(),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(
            shape,
            vec![
                "action:open:true",
                "action:settings:true",
                "sep",
                "action:waiting:false",
                &format!("action:{waiting_action}:true"),
                "sep",
                "action:recent:false",
                &format!("check:{local_action}:true:true"),
                &format!("check:{remote_action}:true:false"),
                "sep",
                "action:quit:true",
            ]
        );

        assert_eq!(decode_request("open"), Some(TrayRequest::Open(None)));
        assert_eq!(decode_request("settings"), Some(TrayRequest::Settings));
        assert_eq!(decode_request("quit"), Some(TrayRequest::Quit));
        assert_eq!(
            decode_request(&local_action),
            Some(TrayRequest::Session {
                computer: Some("local".into()),
                asid: "opencode:ses_123".into(),
            })
        );
        assert_eq!(
            decode_request(&waiting_action),
            Some(TrayRequest::Session {
                computer: None,
                asid: "acp:1".into(),
            })
        );
    }
}
