use serde_json::Value;

/// GTK allocates in its monitor's integer scale. WebKit zoom reconciles it
/// with the owning Rune window (which can also have a fractional scale).
pub(crate) struct Viewport {
    #[allow(dead_code)]
    pub(crate) widget: (i32, i32),
    #[allow(dead_code)]
    pub(crate) zoom: f64,
    pub(crate) raster: (i32, i32),
}

const DEFAULT_MAX_RASTER_PIXELS: i64 = 16_777_216;
#[cfg(target_os = "linux")]
const LINUX_MAX_RASTER_PIXELS: i64 = 6_220_800;

#[cfg(any(target_os = "macos", test))]
pub(crate) fn viewport(event: &Value, native_scale: i32) -> Viewport {
    viewport_with_budget(event, native_scale, DEFAULT_MAX_RASTER_PIXELS)
}

pub(crate) fn viewport_with_budget(event: &Value, native_scale: i32, max_pixels: i64) -> Viewport {
    let max_pixels = max_pixels.clamp(64 * 64, DEFAULT_MAX_RASTER_PIXELS);
    let dimension =
        |key: &str, default: i64| event[key].as_i64().unwrap_or(default).clamp(64, 8192) as f64;
    let w = dimension("width", 800);
    let h = dimension("height", 600);
    let native = native_scale.max(1);
    // Bound the raw frame to `max_pixels`. Choose one scale for both dimensions so
    // hitting the budget doesn't change the page's aspect ratio or CSS layout.
    let max_scale = (8192.0 / w.max(h)).min((max_pixels as f64 / (w * h)).sqrt());
    let requested = event["scale"].as_f64().unwrap_or(1.0).clamp(0.25, 8.0);
    let zoom = requested.min(max_scale) / f64::from(native);
    let widget = (
        (w * zoom).round().max(1.0) as i32,
        (h * zoom).round().max(1.0) as i32,
    );
    let raster = (widget.0 * native, widget.1 * native);
    // Rounding an almost-full frame can also cross the budget.
    let widget = if i64::from(raster.0) * i64::from(raster.1) > max_pixels
        || raster.0.max(raster.1) > 8192
    {
        (
            (w * zoom).floor().max(1.0) as i32,
            (h * zoom).floor().max(1.0) as i32,
        )
    } else {
        widget
    };
    Viewport {
        widget,
        zoom,
        raster: (widget.0 * native, widget.1 * native),
    }
}

#[cfg(target_os = "linux")]
fn linux_pixel_budget() -> i64 {
    std::env::var("MUQUN_WEBVIEW_MAX_PIXELS")
        .ok()
        .and_then(|raw| raw.parse::<i64>().ok())
        .unwrap_or(LINUX_MAX_RASTER_PIXELS)
        .clamp(64 * 64, DEFAULT_MAX_RASTER_PIXELS)
}

#[cfg(target_os = "linux")]
mod context;
#[cfg(target_os = "linux")]
mod cursor;
#[cfg(target_os = "linux")]
mod draft;
#[cfg(target_os = "linux")]
mod frames;
#[cfg(target_os = "linux")]
mod input;
#[cfg(unix)]
mod ipc;
#[cfg(target_os = "macos")]
mod macos;
mod navigation;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    {
        use std::io::BufRead;
        let (ipc, mut reader) = ipc::open_from_args_or_env()?;
        let mut start = String::new();
        reader.read_line(&mut start)?;
        let event: Value = serde_json::from_str(&start)?;
        let url = event["url"].as_str().ok_or("Expected URL")?.to_owned();
        let uri = url::Url::parse(&url)?;
        let browser = event["mode"] == "browser";
        if event["type"] != "open"
            || !navigation::allowed(&uri, None)
            || (!browser && (uri.scheme() != "http" || uri.host_str() != Some("127.0.0.1")))
        {
            return Err("Expected a local panel".into());
        }

        #[cfg(target_os = "linux")]
        {
            run_linux(reader, ipc, event, &url, uri, browser)
        }
        #[cfg(target_os = "macos")]
        {
            macos::run(reader, ipc, event, url, uri, browser)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (reader, ipc, event, url, uri, browser);
            Err("Embedded WebView helper is only supported on Linux and macOS".into())
        }
    }
    #[cfg(not(unix))]
    {
        Err("Embedded WebView helper is only supported on Linux and macOS".into())
    }
}

#[cfg(target_os = "linux")]
fn run_linux(
    reader: std::io::BufReader<std::fs::File>,
    ipc: ipc::IpcSender,
    event: Value,
    url: &str,
    uri: url::Url,
    browser: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use futures_util::StreamExt;
    use gtk::glib;
    use gtk::prelude::*;
    use std::cell::Cell;
    use std::io::BufRead;
    use webkit2gtk::WebViewExt;
    use wry::{WebViewBuilder, WebViewBuilderExtUnix, WebViewExtUnix};

    let render_node = event["renderNode"].as_str();
    let max_pixels = linux_pixel_budget();
    configure_linux_renderer(render_node);
    gtk::init()?;
    let window = gtk::OffscreenWindow::new();
    // WebKitGTK scales its internal GPU backing store by the GDK monitor scale
    // (`deviceScaleFactor = monitor_scale * zoom`). Sizing the widget in GDK units
    // (`vp.widget`) and painting `web.draw(&cr)` onto a `device_scale = native_scale`
    // surface keeps CSS `innerWidth`/`devicePixelRatio` exact without 4x oversampling.
    let native_scale = detect_native_scale(&window);
    let initial = viewport_with_budget(&event, native_scale, max_pixels);
    let (w, h) = initial.widget;
    let area = gtk::Box::new(gtk::Orientation::Vertical, 0);
    area.set_size_request(w, h);
    window.set_default_size(w, h);
    window.resize(w, h);
    window.add(&area);
    let origin = uri.origin();
    let mut context = (!browser).then(|| context::Bridge::new(&origin));
    let view = WebViewBuilder::new()
        .with_incognito(true)
        .with_navigation_handler(move |address| {
            if matches!(address.as_str(), "about:srcdoc" | "about:blank") {
                return true;
            }
            url::Url::parse(&address).ok().is_some_and(|candidate| {
                navigation::allowed(&candidate, (!browser).then_some(&origin))
            })
        })
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .build_gtk(&area)?;
    let web = view.webview();
    web.set_zoom_level(initial.zoom);
    if let Some(bridge) = &mut context {
        bridge.set(&web, &event["context"], false);
    }

    web.connect_web_process_terminated(|_, why| {
        eprintln!("Web process terminated {why:?}");
        gtk::main_quit();
    });
    window.show_all();

    let (tx, mut rx) = futures_channel::mpsc::unbounded();
    std::thread::spawn(move || {
        for line in reader.lines().map_while(Result::ok) {
            if let Ok(command) = serde_json::from_str::<Value>(&line)
                && tx.unbounded_send(command).is_err()
            {
                break;
            }
        }
        let _ = tx.unbounded_send(serde_json::json!({"type": "close"}));
    });

    if event["capabilities"]
        .as_array()
        .is_some_and(|values| values.iter().any(|v| v == "cursor"))
    {
        cursor::observe(&web, ipc.clone());
    }
    let draft_in_flight = std::rc::Rc::new(Cell::new(false));
    if let Some(nonce) = event["draftNonce"].as_str().filter(|_| !browser) {
        draft::install(
            &web,
            uri.origin(),
            nonce.to_owned(),
            ipc.clone(),
            draft_in_flight.clone(),
        );
    }
    if browser {
        navigation::observe(&web, ipc.clone());
    }
    view.load_url(url)?;
    let frames = frames::Frames::new(
        window.clone(),
        &web,
        ipc,
        initial.widget,
        initial.raster,
        native_scale,
        render_node,
    );
    let inner = web.clone();
    let buttons = Cell::new(0u32);
    glib::MainContext::default().spawn_local(async move {
        let mut pending: Option<Value> = None;
        loop {
            let first = match pending.take() {
                Some(v) => v,
                None => match rx.next().await {
                    Some(v) => v,
                    None => break,
                },
            };
            let mut batch = vec![first];
            while batch.len() < 64 {
                match rx.try_recv() {
                    Ok(next) => batch.push(next),
                    Err(_) => break,
                }
            }
            let coalesced = coalesce_commands(batch, &mut pending);
            let mut should_close = false;
            for e in coalesced {
                match e["type"].as_str() {
                    Some("releaseSlot") => {
                        if let (Some(g), Some(s)) = (e["generation"].as_u64(), e["slot"].as_u64()) {
                            frames.release_slot(g, s as usize);
                        }
                    }
                    Some("fallbackShm") => {
                        frames.fallback_shm();
                    }
                    Some("resize") => {
                        let scale = detect_native_scale(&window);
                        let vp = viewport_with_budget(&e, scale, max_pixels);
                        let (w, h) = vp.widget;
                        inner.set_zoom_level(vp.zoom);
                        area.set_size_request(w, h);
                        window.resize(w, h);
                        frames.resize(vp.widget, vp.raster, scale);
                    }
                    Some("focus") => input::set_focus(&inner, e["focused"] == true),
                    Some("draftReply") if draft_in_flight.replace(false) => {
                        draft::reply(&inner, &e["id"], &e["error"])
                    }
                    Some("context") => {
                        if let Some(bridge) = &mut context {
                            bridge.set(&inner, &e["context"], true);
                        }
                    }
                    Some("navigate") if browser => {
                        if let Some(url) = e["url"].as_str().filter(|s| {
                            url::Url::parse(s)
                                .ok()
                                .is_some_and(|u| navigation::allowed(&u, None))
                        }) {
                            inner.load_uri(url);
                        }
                    }
                    Some("back") if browser => inner.go_back(),
                    Some("forward") if browser => inner.go_forward(),
                    Some("reload") if browser => inner.reload(),
                    Some("visible") => {
                        let visible = e["show"].as_bool().unwrap_or(true);
                        if visible {
                            window.show();
                        } else {
                            input::set_focus(&inner, false);
                            window.hide();
                        }
                        frames.set_visible(visible);
                    }
                    Some("close") => {
                        should_close = true;
                        break;
                    }
                    _ => input::forward(&inner, &e, &buttons),
                }
            }
            if should_close {
                break;
            }
        }
        gtk::main_quit();
    });
    gtk::main();
    drop(view);
    Ok(())
}

#[cfg(target_os = "linux")]
fn detect_native_scale(window: &gtk::OffscreenWindow) -> i32 {
    use gtk::gdk::prelude::MonitorExt;
    use gtk::prelude::WidgetExt;
    let display = window.display();
    display
        .primary_monitor()
        .or_else(|| display.monitor(0))
        .map(|m| m.scale_factor())
        .unwrap_or_else(|| window.scale_factor())
        .max(1)
}

/// Coalesce bursty resize, pointer-move, and wheel commands already queued in the
/// channel while preserving ordering around clicks, keys, slot releases, and close.
#[cfg(any(target_os = "linux", test))]
fn coalesce_commands(batch: Vec<Value>, _carry: &mut Option<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(batch.len());
    for cmd in batch {
        match (
            out.last().and_then(|prev| prev["type"].as_str()),
            cmd["type"].as_str(),
        ) {
            (Some("resize"), Some("resize")) => {
                *out.last_mut().unwrap() = cmd;
            }
            (Some("pointer"), Some("pointer"))
                if out.last().and_then(|p| p["phase"].as_str()) == Some("move")
                    && cmd["phase"].as_str() == Some("move")
                    && out.last().and_then(|p| p["button"].as_u64()) == cmd["button"].as_u64() =>
            {
                *out.last_mut().unwrap() = cmd;
            }
            (Some("wheel"), Some("wheel")) => {
                let prev = out.last_mut().unwrap();
                let dx = prev["dx"].as_f64().unwrap_or(0.0) + cmd["dx"].as_f64().unwrap_or(0.0);
                let dy = prev["dy"].as_f64().unwrap_or(0.0) + cmd["dy"].as_f64().unwrap_or(0.0);
                let mut merged = cmd;
                merged["dx"] = serde_json::json!(dx);
                merged["dy"] = serde_json::json!(dy);
                *prev = merged;
            }
            _ => out.push(cmd),
        }
    }
    out
}

/// Keep WebKitGTK's OpenGL/EGL/Skia GPU compositor active inside `WebProcess` while
/// delivering composited backing stores via shared memory into `GtkOffscreenWindow`
/// (which has no Wayland `wl_surface` GL context of its own). Pin WebKit to Rune's
/// active DRM render node on dual-GPU machines so WebGL/2D/SVG stay on the dGPU.
#[cfg(target_os = "linux")]
fn configure_linux_renderer(render_node: Option<&str>) {
    // SAFETY: this standalone helper is still single-threaded before gtk::init.
    unsafe {
        if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
            && std::env::var_os("WEBKIT_DMABUF_RENDERER_FORCE_SHM").is_none()
        {
            std::env::set_var("WEBKIT_DMABUF_RENDERER_FORCE_SHM", "1");
        }
        if let Some(node) = render_node.filter(|s| !s.is_empty())
            && std::env::var_os("WEBKIT_WEB_RENDER_DEVICE_FILE").is_none()
        {
            std::env::set_var("WEBKIT_WEB_RENDER_DEVICE_FILE", node);
        }
        if std::env::var_os("WEBKIT_SKIA_GPU_PAINTING_THREADS").is_none() {
            std::env::set_var("WEBKIT_SKIA_GPU_PAINTING_THREADS", "2");
        }
    }
}

#[cfg(test)]
mod dpi_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn viewport_preserves_css_layout_across_mixed_dpi_and_bounded_frames() {
        for (w, h, display, gtk) in [
            (640, 360, 1.0, 1),
            (640, 360, 1.25, 1),
            (2560, 1440, 2.0, 1),
            (640, 360, 1.25, 2),
            (2560, 1440, 2.0, 2),
            (5101, 2941, 2.0, 3),
            (8191, 8192, 4.0, 2),
        ] {
            let view = viewport(&json!({"width":w,"height":h,"scale":display}), gtk);
            let (x, y) = view.raster;
            assert!(x.max(y) <= 8192 && i64::from(x) * i64::from(y) <= 16_777_216);
            assert!((f64::from(view.widget.0) / view.zoom - f64::from(w)).abs() <= 1.0 / view.zoom);
            assert!((f64::from(view.widget.1) / view.zoom - f64::from(h)).abs() <= 1.0 / view.zoom);
            if w <= 2560 {
                assert_eq!(
                    view.raster,
                    (
                        (f64::from(w) * display) as i32,
                        (f64::from(h) * display) as i32
                    )
                );
            }
        }
    }

    #[test]
    fn linux_budget_keeps_hidpi_css_aspect_and_coalesces_burst_input() {
        let retina = viewport_with_budget(
            &json!({"width": 1440, "height": 900, "scale": 2.0}),
            2,
            6_220_800,
        );
        assert_eq!(retina.widget, (1440, 900));
        assert_eq!(retina.raster, (2880, 1800));
        assert!((retina.zoom - 1.0).abs() < 1e-9);

        let five_k = viewport_with_budget(
            &json!({"width": 2200, "height": 1360, "scale": 2.0}),
            2,
            6_220_800,
        );
        assert!(i64::from(five_k.raster.0) * i64::from(five_k.raster.1) <= 6_220_800);
        assert!((f64::from(five_k.widget.0) / five_k.zoom - 2200.0).abs() <= 2.0);

        let mut carry = None;
        let merged = coalesce_commands(
            vec![
                json!({"type": "resize", "width": 900, "height": 600, "scale": 2.0}),
                json!({"type": "resize", "width": 1440, "height": 900, "scale": 2.0}),
                json!({"type": "pointer", "phase": "move", "x": 10.0, "y": 20.0, "button": 0}),
                json!({"type": "pointer", "phase": "move", "x": 30.0, "y": 40.0, "button": 0}),
                json!({"type": "wheel", "x": 50.0, "y": 60.0, "dx": 0.0, "dy": -12.0}),
                json!({"type": "wheel", "x": 50.0, "y": 60.0, "dx": 2.0, "dy": -18.0}),
                json!({"type": "releaseSlot", "generation": 1, "slot": 0}),
            ],
            &mut carry,
        );
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[0]["width"], 1440);
        assert_eq!(merged[1]["x"], 30.0);
        assert_eq!(merged[2]["dy"], -30.0);
        assert_eq!(merged[2]["dx"], 2.0);
        assert_eq!(merged[3]["type"], "releaseSlot");
    }
}
