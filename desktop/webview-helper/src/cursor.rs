//! Forward the cursor WebKit chooses during native hit testing, including
//! controls inside frames. GDK3 exposes named cursors as opaque pixmaps.
use crate::ipc::IpcSender;
use gtk::{gdk, prelude::*};
use std::{cell::Cell, rc::Rc};
use webkit2gtk::{HitTestResultExt, WebViewExt};

struct CursorState {
    ipc: IpcSender,
    sent: Cell<&'static str>,
}

impl CursorState {
    fn send(&self, name: &'static str) {
        if self.sent.get() == name {
            return;
        }
        if self
            .ipc
            .send_json(&serde_json::json!({"type": "cursor", "cursor": name}))
            .is_ok()
        {
            self.sent.set(name);
        }
    }
}

pub fn observe(web: &webkit2gtk::WebView, ipc: IpcSender) {
    let Some(window) = web.window() else {
        return;
    };
    let display = window.display();
    // GTK caches named cursors on Wayland. X11 can supply a fresh opaque
    // pixmap instead; use WebKit's native target signal in that case.
    let named: Vec<_> = [
        "default",
        "pointer",
        "text",
        "crosshair",
        "move",
        "wait",
        "progress",
        "help",
        "grab",
        "grabbing",
        "not-allowed",
        "ew-resize",
        "ns-resize",
        "nwse-resize",
        "nesw-resize",
        "col-resize",
        "row-resize",
        "zoom-in",
        "zoom-out",
        "copy",
        "alias",
        "vertical-text",
        "cell",
        "context-menu",
    ]
    .into_iter()
    .filter_map(|name| Some((gdk::Cursor::from_name(&display, name)?, name)))
    .collect();
    let state = Rc::new(CursorState {
        ipc,
        sent: Cell::new("default"),
    });
    let native = Rc::new(Cell::new(None));
    let target = Rc::new(Cell::new("default"));
    let cursor = state.clone();
    let shape = native.clone();
    let fallback = target.clone();
    window.connect_cursor_notify(move |window| {
        let name = window.cursor().and_then(|current| {
            named
                .iter()
                .find(|(candidate, _)| candidate == &current)
                .map(|(_, name)| *name)
        });
        shape.set(name);
        cursor.send(name.unwrap_or(fallback.get()));
    });
    web.connect_mouse_target_changed(move |_, hit, _| {
        target.set(if hit.context_is_editable() {
            "text"
        } else if hit.context_is_link() {
            "pointer"
        } else {
            "default"
        });
        state.send(native.get().unwrap_or(target.get()));
    });
}
