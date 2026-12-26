//! Inline chat-timeline Markdown code-fence renderer for external plugins
//! declaring `contributes.markdownFences`.
//!
//! Uses a bounded content-addressed cache (`SHA-256(lang + theme + code)`) so 120fps
//! timeline scrolling renders cached GPU `NativeView` trees or decoded `rune::Image`
//! textures with zero process overhead, while optionally opening an interactive
//! `WebView` surface on click.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, OnceLock};

use base64::Engine;
use rune_kit::{Badge, BadgeVariant, Markdown};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::*;
use crate::plugin::manifest::PluginMarkdownFence;
use crate::ui::parts::Tcx;

const MAX_FENCE_CACHE: usize = 64;
const MAX_SOURCE_TOGGLE_SET: usize = 256;

enum CachedFence {
    Pending,
    View(Box<native_view::Node>),
    Image {
        picture: native_media::Picture,
        decoded: OnceLock<rune::Image>,
        alt: String,
        width: Option<f32>,
        height: Option<f32>,
    },
    Markdown(String),
    Error(String),
}

type InFlightFence = (String, mpsc::Receiver<CachedFence>);

#[derive(Default)]
pub(super) struct FenceCache {
    entries: HashMap<String, CachedFence>,
    order: VecDeque<String>,
    in_flight: Vec<InFlightFence>,
}

impl FenceCache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.in_flight.clear();
    }

    fn insert(&mut self, key: String, value: CachedFence) {
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        } else if self.order.len() >= MAX_FENCE_CACHE {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
    }

    fn touch(&mut self, key: &str) {
        if self.order.back().is_some_and(|back| back == key) {
            return;
        }
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum FencePayload {
    View {
        view: native_view::Node,
    },
    Svg {
        svg: String,
        #[serde(default)]
        alt: Option<String>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        height: Option<f32>,
    },
    Image {
        src: String,
        #[serde(default)]
        alt: Option<String>,
        #[serde(default)]
        width: Option<f32>,
        #[serde(default)]
        height: Option<f32>,
    },
    Markdown {
        text: String,
    },
}

fn cache_hash(
    plugin_id: &str,
    lang: &str,
    dark: bool,
    theme_id: &str,
    accent_hex: &str,
    code: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(plugin_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(lang.as_bytes());
    hasher.update(b"\0");
    hasher.update(if dark { &b"dark"[..] } else { &b"light"[..] });
    hasher.update(b"\0");
    hasher.update(theme_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(accent_hex.as_bytes());
    hasher.update(b"\0");
    hasher.update(code.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn decode_fence_image(plugin_dir: &Path, src: &str) -> Result<native_media::Picture, String> {
    let trimmed = src.trim();
    if let Some(svg_b64) = trimmed.strip_prefix("data:image/svg+xml;base64,") {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(svg_b64.trim())
            .map_err(|_| "Invalid base64 SVG payload".to_string())?;
        let svg_str = std::str::from_utf8(&bytes)
            .map_err(|_| "SVG payload must be valid UTF-8".to_string())?;
        return svg_render::rasterize_svg_to_picture(svg_str);
    }
    let bytes = if let Some(rest) = trimmed.strip_prefix("data:image/") {
        let Some((_fmt, b64)) = rest.split_once(";base64,") else {
            return Err("Expected base64 data URI for inline fence image".into());
        };
        base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|_| "Invalid base64 image payload".to_string())?
    } else {
        let rel = trimmed.strip_prefix("media:").unwrap_or(trimmed);
        let candidate = Path::new(rel);
        if candidate.is_absolute()
            || !candidate
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err("Fence image path must be package-relative or a base64 data URI".into());
        }
        let raw = std::fs::read(plugin_dir.join(candidate))
            .map_err(|_| "Fence image file could not be read".to_string())?;
        if rel.to_ascii_lowercase().ends_with(".svg") {
            let svg_str = std::str::from_utf8(&raw)
                .map_err(|_| "Fence SVG file must be valid UTF-8".to_string())?;
            return svg_render::rasterize_svg_to_picture(svg_str);
        }
        raw
    };
    let format = image::guess_format(&bytes)
        .ok()
        .filter(|f| {
            matches!(
                f,
                image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP
            )
        })
        .ok_or_else(|| {
            "Unsupported inline fence image format (SVG, PNG, JPEG, or WebP)".to_string()
        })?;
    let (width, height) = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format)
        .into_dimensions()
        .map_err(|_| "Failed to read inline fence image dimensions".to_string())?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 12_000_000 {
        return Err("Inline fence image exceeds maximum dimensions".into());
    }
    Ok(native_media::Picture::encoded(bytes.into(), width, height))
}

fn parse_fence_output(plugin_dir: &Path, raw: Value) -> CachedFence {
    // Also accept a standard `definePlugin` `{ version: 1, view: ... }` envelope as a view!
    if raw.get("kind").is_none() && raw.get("view").is_some() {
        if let Ok(node) = serde_json::from_value::<native_view::Node>(raw["view"].clone()) {
            return CachedFence::View(Box::new(node));
        }
    }
    match serde_json::from_value::<FencePayload>(raw) {
        Ok(FencePayload::View { view }) => CachedFence::View(Box::new(view)),
        Ok(FencePayload::Svg {
            svg,
            alt,
            width,
            height,
        }) => match svg_render::rasterize_svg_to_picture(&svg) {
            Ok(picture) => CachedFence::Image {
                picture,
                decoded: OnceLock::new(),
                alt: alt.unwrap_or_default(),
                width,
                height,
            },
            Err(err) => CachedFence::Error(err),
        },
        Ok(FencePayload::Image {
            src,
            alt,
            width,
            height,
        }) => match decode_fence_image(plugin_dir, &src) {
            Ok(picture) => CachedFence::Image {
                picture,
                decoded: OnceLock::new(),
                alt: alt.unwrap_or_default(),
                width,
                height,
            },
            Err(err) => CachedFence::Error(err),
        },
        Ok(FencePayload::Markdown { text }) => CachedFence::Markdown(text),
        Err(err) => CachedFence::Error(format!("Invalid fence renderer response: {err}")),
    }
}

type DecodeJob = (
    PathBuf,
    mpsc::Receiver<Result<Value, String>>,
    mpsc::Sender<CachedFence>,
);

static FENCE_DECODE_WORKER: LazyLock<Mutex<Option<mpsc::Sender<DecodeJob>>>> =
    LazyLock::new(|| Mutex::new(None));

fn spawn_fence_decoder(
    plugin_dir: PathBuf,
    raw_rx: mpsc::Receiver<Result<Value, String>>,
) -> mpsc::Receiver<CachedFence> {
    let (tx, rx) = mpsc::channel();
    let mut job: DecodeJob = (plugin_dir, raw_rx, tx);
    let mut guard = FENCE_DECODE_WORKER
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(sender) = guard.as_ref() {
        match sender.send(job) {
            Ok(()) => return rx,
            Err(mpsc::SendError(returned)) => job = returned,
        }
    }
    let (work_tx, work_rx) = mpsc::channel::<DecodeJob>();
    let _ = work_tx.send(job);
    *guard = Some(work_tx);
    drop(guard);

    std::thread::Builder::new()
        .name("muqun-fence-decode".into())
        .spawn(move || {
            while let Ok((dir, reply_rx, out_tx)) = work_rx.recv_timeout(Duration::from_secs(30)) {
                let entry = match reply_rx.recv_timeout(Duration::from_secs(15)) {
                    Ok(Ok(val)) => parse_fence_output(&dir, val),
                    Ok(Err(err)) => CachedFence::Error(err),
                    Err(_) => CachedFence::Error("Fence worker stopped".into()),
                };
                let _ = out_tx.send(entry);
                crate::platform::dialogs::post(crate::model::inbox::UiAction::PluginAsyncReady);
            }
            let mut g = FENCE_DECODE_WORKER
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *g = None;
        })
        .ok();
    rx
}

impl ExternalPlugin {
    pub(super) fn find_fence(&self, language: &str) -> Option<&PluginMarkdownFence> {
        let needle = language.trim();
        if needle.is_empty() {
            return None;
        }
        self.manifest.contributes.markdown_fences.iter().find(|f| {
            f.languages
                .iter()
                .any(|l| l.trim().eq_ignore_ascii_case(needle))
        })
    }

    pub(super) fn fence_languages(&self) -> Vec<String> {
        let mut langs = Vec::new();
        for f in &self.manifest.contributes.markdown_fences {
            for lang in &f.languages {
                let norm = lang.trim().to_ascii_lowercase();
                if !norm.is_empty() && !langs.contains(&norm) {
                    langs.push(norm);
                }
            }
        }
        langs
    }

    pub(super) fn poll_fences(&self, tx: &mut rune::Tx) -> bool {
        let mut cache = self.fence_cache.lock().unwrap();
        if cache.in_flight.is_empty() {
            return false;
        }
        let mut settled = Vec::new();
        let mut still_running = Vec::new();
        for (hash, rx) in cache.in_flight.drain(..) {
            match rx.try_recv() {
                Ok(entry) => settled.push((hash, entry)),
                Err(mpsc::TryRecvError::Empty) => still_running.push((hash, rx)),
                Err(mpsc::TryRecvError::Disconnected) => {
                    settled.push((hash, CachedFence::Error("Fence worker stopped".into())));
                }
            }
        }
        cache.in_flight = still_running;
        if !cache.in_flight.is_empty() {
            tx.wake_after(Duration::from_millis(24));
        }
        let changed = !settled.is_empty();
        for (hash, entry) in settled {
            cache.insert(hash, entry);
        }
        changed
    }

    pub(super) fn render_fence(
        &self,
        cx: &Tcx<'_>,
        block_key: &str,
        language: &str,
        code: &str,
    ) -> Option<El> {
        let spec = self.find_fence(language)?;
        let k = cx.k;
        let ui_lang = cx.s.cfg.general.language;
        let accent_hex = k.c.bg_accent.hex();
        let hash = cache_hash(
            self.id,
            language,
            k.dark,
            &cx.s.cfg.appearance.theme_id,
            &accent_hex,
            code,
        );
        let toggle_key = format!("{}:{block_key}", self.id);
        let show_source = cx.s.fence_source_open.contains(&toggle_key);

        // Kick off background worker render on cache miss without blocking UI layout.
        {
            let mut cache = self.fence_cache.lock().unwrap();
            if !cache.entries.contains_key(&hash) {
                cache.insert(hash.clone(), CachedFence::Pending);
                let web_ctx = crate::plugin::context::web_context(cx.s, true);
                let ctx_val = serde_json::to_value(&web_ctx).unwrap_or(Value::Null);
                let theme_val = ctx_val.get("theme").cloned().unwrap_or(Value::Null);
                let fence_id = spec.id.clone();
                let lang_owned = language.to_owned();
                let code_owned = code.to_owned();
                let rx = if let Some(worker_entry) = self.manifest.worker_entry.as_deref() {
                    let entry_rel = worker_entry.to_owned();
                    self.worker.call_async(
                        || self.build_worker_command(&entry_rel, &web_ctx),
                        "fence",
                        json!({
                            "fenceId": fence_id,
                            "language": lang_owned,
                            "code": code_owned,
                            "theme": theme_val,
                            "context": ctx_val,
                        }),
                    )
                } else if let Some(entry_rel) = self.manifest.entry.as_deref() {
                    let (done_tx, done_rx) = mpsc::channel();
                    if let Ok(mut cmd) = self.build_worker_command(entry_rel, &web_ctx) {
                        cmd.env("MUQUN_PLUGIN_ACTION", "fence")
                            .env("MUQUN_FENCE_ID", &fence_id)
                            .env("MUQUN_FENCE_LANGUAGE", &lang_owned)
                            .env("MUQUN_FENCE_CODE", &code_owned);
                        let cancel = Arc::new(AtomicBool::new(false));
                        std::thread::Builder::new()
                            .name("muqun-plugin-fence".into())
                            .spawn(move || {
                                let res =
                                    run_script(cmd, cancel)
                                        .map_err(|f| f.detail)
                                        .and_then(|out| {
                                            serde_json::from_str::<Value>(&out.body).map_err(|e| {
                                                format!("Invalid fence JSON output: {e}")
                                            })
                                        });
                                let _ = done_tx.send(res);
                            })
                            .ok();
                    } else {
                        let _ = done_tx.send(Err("Bun runtime unavailable".into()));
                    }
                    done_rx
                } else {
                    let (done_tx, done_rx) = mpsc::channel();
                    let _ = done_tx.send(Err("No workerEntry or main entry configured".into()));
                    done_rx
                };
                let decoded_rx = spawn_fence_decoder(self.dir.clone(), rx);
                cache.in_flight.push((hash.clone(), decoded_rx));
            }
        }

        let title_label = spec
            .label
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.manifest.name);
        let toggle_id = toggle_key.clone();
        let copy_code = code.to_owned();
        let look = cx.s.look();
        let mut header = row()
            .key(format!("fence-hdr-{block_key}"))
            .w_full()
            .px(12.0)
            .py(7.0)
            .gap(8.0)
            .center_y()
            .fill(look.tint(k.c.layer_02, if k.dark { 0.48 } else { 0.62 }))
            .child(self.render_icon(cx.s, 14.0, k.c.icon_accent))
            .child(
                text(title_label)
                    .font(k.ty.small_medium)
                    .color(k.c.text_base),
            )
            .child(
                Badge::new(language.to_ascii_lowercase())
                    .variant(BadgeVariant::Neutral)
                    .build(k),
            )
            .child(el().grow(1.0));

        if let Some(surface) = spec.surface {
            let pid = self.id;
            let action = spec
                .action
                .clone()
                .unwrap_or_else(|| format!("fence:{}", spec.id));
            let target_code = code.to_owned();
            let target_lang = language.to_owned();
            header = header.child(
                Button::new(tr_ref(ui_lang, "Interactive"))
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |s: &mut UiState| {
                        if let Some(plugin) = s.plugins.get(pid) {
                            plugin.on_hook_action(
                                s,
                                Some(surface),
                                &action,
                                json!({
                                    "source": "markdown-fence",
                                    "language": target_lang,
                                    "code": target_code,
                                }),
                            );
                        }
                    })
                    .build(k)
                    .key(format!("fence-interactive-{block_key}")),
            );
        }

        header = header
            .child(
                Button::new(tr_ref(
                    ui_lang,
                    if show_source { "Preview" } else { "Source" },
                ))
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(move |s: &mut UiState| {
                    if !s.fence_source_open.remove(&toggle_id) {
                        if s.fence_source_open.len() >= MAX_SOURCE_TOGGLE_SET {
                            s.fence_source_open.clear();
                        }
                        s.fence_source_open.insert(toggle_id.clone());
                    }
                })
                .build(k)
                .key(format!("fence-toggle-{block_key}")),
            )
            .child(
                Button::new(tr_ref(ui_lang, "Copy"))
                    .variant(ButtonVariant::Ghost)
                    .control_size(ControlSize::Small)
                    .on_press(move |_: &mut UiState, tx: &mut rune::Tx| {
                        tx.copy(copy_code.clone());
                    })
                    .build(k)
                    .key(format!("fence-copy-{block_key}")),
            );

        let body = if show_source {
            el().w_full()
                .px(12.0)
                .py(10.0)
                .child(crate::ui::parts::code(
                    cx,
                    &format!("fence-src-{block_key}"),
                    code,
                    Some(language),
                    80,
                ))
        } else {
            let look = cx.s.look();
            let mut cache = self.fence_cache.lock().unwrap();
            cache.touch(&hash);
            match cache.entries.get(&hash) {
                Some(CachedFence::View(node)) => {
                    let mut dummy_layer = Vec::new();
                    let view_ctx =
                        PluginViewContext::new(cx.s, k, &look, block_key, 1.0, PluginSlot::Tile);
                    el().w_full().px(12.0).py(10.0).child(node.render_child(
                        &view_ctx,
                        self.id,
                        false,
                        &mut dummy_layer,
                    ))
                }
                Some(CachedFence::Image {
                    picture,
                    decoded,
                    alt,
                    width,
                    height,
                }) => {
                    let label_str = if alt.is_empty() {
                        title_label.to_owned()
                    } else {
                        alt.clone()
                    };
                    if let Some(img_cache) = cx.s.images.as_ref() {
                        let w = width.unwrap_or(picture.width as f32).clamp(48.0, 740.0);
                        let h = height
                            .unwrap_or(w * picture.height as f32 / picture.width.max(1) as f32)
                            .clamp(32.0, 640.0);
                        let byte_len = picture.byte_len;
                        let loaded = decoded
                            .get_or_init(|| picture.load_into_cache(img_cache))
                            .clone();
                        if loaded.error().is_some() {
                            el().w_full()
                                .px(12.0)
                                .py(10.0)
                                .child(text(label_str).color(k.c.text_muted).wrap())
                        } else {
                            let zoom_name = label_str.clone();
                            let tile = el()
                                .w_full()
                                .max_w(w)
                                .h(h)
                                .role("button")
                                .focusable(true)
                                .cursor(rune::Cursor::Pointer)
                                .label(label_str)
                                .pixels_fit(loaded.pixels(), rune::SurfaceFit::Fit)
                                .on_press(move |s: &mut UiState| {
                                    s.open_plugin_image(
                                        zoom_name.clone(),
                                        loaded.clone(),
                                        byte_len,
                                    );
                                });
                            el().w_full().px(12.0).py(10.0).center().child(tile)
                        }
                    } else {
                        el().w_full()
                            .px(12.0)
                            .py(10.0)
                            .child(text(label_str).color(k.c.text_muted).wrap())
                    }
                }
                Some(CachedFence::Markdown(md)) => el().w_full().px(12.0).py(10.0).child(
                    Markdown::new(md)
                        .selectable(true)
                        .style(crate::ui::parts::message_style(k))
                        .build(k),
                ),
                Some(CachedFence::Error(err)) => col()
                    .w_full()
                    .px(12.0)
                    .py(10.0)
                    .gap(6.0)
                    .child(
                        text(err.clone())
                            .font(k.ty.small)
                            .color(k.c.warning.fg)
                            .wrap(),
                    )
                    .child(crate::ui::parts::code(
                        cx,
                        &format!("fence-fallback-{block_key}"),
                        code,
                        Some(language),
                        40,
                    )),
                Some(CachedFence::Pending) | None => col()
                    .w_full()
                    .px(12.0)
                    .py(10.0)
                    .gap(6.0)
                    .child(
                        text(tr_ref(ui_lang, "Rendering…"))
                            .font(k.ty.small)
                            .color(k.c.text_muted),
                    )
                    .child(crate::ui::parts::code(
                        cx,
                        &format!("fence-pending-{block_key}"),
                        code,
                        Some(language),
                        24,
                    )),
            }
        };

        let card = col()
            .key(format!("plugin-fence-{}-{block_key}", self.id))
            .w_full()
            .radius(k.radius.md)
            .clip_corners([k.radius.md; 4])
            .fill(look.tint(k.c.layer_01, if k.dark { 0.62 } else { 0.85 }))
            .child(header)
            .child(
                el().w_full()
                    .h(1.0)
                    .fill(k.c.border_weak.alpha(k.c.border_weak.a * 0.45)),
            )
            .child(body);

        Some(if cx.s.has_multiple_visible_tiles() {
            card.w_full()
        } else {
            card.max_w(760.0)
        })
    }
}
