//! Images an agent's markdown embeds by host path.
//!
//! An agent that renders a chart and says `![flow](./out/flow.png)` -- or
//! `file:///home/me/work/out/flow.png`, or the bare absolute path -- has
//! written a reference only its own machine can follow. The phone is handed
//! that string and has nothing to load it from, so the image is a blank.
//!
//! The text is left exactly as the agent wrote it: copy, export and "copy as
//! markdown" keep carrying the original paths. What changes is that each text
//! part leaving the gateway carries `image_assets`, a map from every image
//! source in it that resolves to an image file inside the session's directory
//! to the asset URL that serves that file. A client swaps the source for the
//! URL at render time; a source missing from the map -- a web URL, a data URI,
//! a path outside the directory, something that is not an image -- is left
//! alone, and an older gateway that sends no map at all leaves every image
//! exactly as before.
//!
//! The map is attached on the way out (snapshot, timeline, event replay, the
//! SSE stream and `/api/ws`), never stored, so the mirror and its event log
//! keep the agent's own parts. Every image listed is remembered here with the
//! directory that fenced it, which is what lets `GET /api/assets/{id}/content`
//! serve it: the id is the same path-derived `asset_id` the workspace index
//! uses, and the read is checked against that directory again at serve time.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::agents::domain::{
    AgentDomainEvent, AgentPart, MessageImageAsset, TimelineItem, TimelineRole,
};
use crate::agents::ports::agent::split_uploaded_attachment_suffix;
use crate::{
    api_error, asset_id, asset_json, content_envelope, read_asset_head, require_device,
    sniff_asset_type, ApiResult, AppState, AssetEntry, AssetKind,
};

mod originals;
mod previews;
pub(crate) use previews::maintain_cache;
pub(crate) mod registry;
pub(crate) mod tool_media;
mod versions;
pub(crate) use originals::content as image_content;
pub use originals::original_asset_id;
pub(crate) use originals::version_content as image_version_content;

/// How many served images are remembered. Old entries fall off; the next read
/// of the timeline that names them puts them back.
const MAX_SERVED_IMAGES: usize = 4096;
/// A part that embeds more images than this is not worth a filesystem walk for
/// each one on every streamed update.
const MAX_IMAGES_PER_PART: usize = 32;
/// How many session directories are remembered.
const MAX_SESSION_ROOTS: usize = 1024;

/// One image the gateway has told a client it may fetch, and the directory
/// that has to contain it when it is fetched.
#[derive(Debug, Clone)]
pub(crate) struct ServedImage {
    pub(crate) path: PathBuf,
    pub(crate) root: PathBuf,
}

#[derive(Default)]
struct Inner {
    /// Session id to its canonical directory.
    roots: HashMap<String, PathBuf>,
    root_order: VecDeque<String>,
    served: HashMap<String, ServedImage>,
    served_order: VecDeque<String>,
}

#[derive(Default)]
pub(crate) struct MessageImages {
    inner: Mutex<Inner>,
}

async fn registered_file(state: &AppState, id: &str) -> Option<ServedImage> {
    if let Some(image) = state.message_images.served(id) {
        return Some(image);
    }
    let image = registry::lookup(&state.db, id).await.ok()??;
    state.message_images.remember_served(id, image.clone());
    Some(image)
}

impl MessageImages {
    /// The image behind an id this gateway handed out, if it still remembers it.
    pub(crate) fn served(&self, id: &str) -> Option<ServedImage> {
        self.inner.lock().ok()?.served.get(id).cloned()
    }

    fn root_for(&self, asid: &str) -> Option<PathBuf> {
        self.inner.lock().ok()?.roots.get(asid).cloned()
    }

    /// Note where a session works, from anything that says so.
    pub(crate) fn remember_root(&self, asid: &str, directory: Option<&str>) -> Option<PathBuf> {
        let directory = directory?;
        {
            let inner = self.inner.lock().ok()?;
            if let Some(root) = inner.roots.get(asid) {
                return Some(root.clone());
            }
        }
        let root = image_root(directory)?;
        let mut inner = self.inner.lock().ok()?;
        if inner.roots.insert(asid.to_owned(), root.clone()).is_none() {
            inner.root_order.push_back(asid.to_owned());
            while inner.root_order.len() > MAX_SESSION_ROOTS {
                if let Some(old) = inner.root_order.pop_front() {
                    inner.roots.remove(&old);
                }
            }
        }
        Some(root)
    }

    pub(super) fn remember_served(&self, id: &str, image: ServedImage) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.served.insert(id.to_owned(), image).is_none() {
            inner.served_order.push_back(id.to_owned());
            while inner.served_order.len() > MAX_SERVED_IMAGES {
                if let Some(old) = inner.served_order.pop_front() {
                    inner.served.remove(&old);
                }
            }
        }
    }

    /// Fill in `image_assets` on every text part that embeds an image this
    /// root can serve. Parts with nothing servable are left without the field.
    pub(crate) fn attach(&self, root: &Path, items: &mut [TimelineItem]) {
        for item in items {
            let AgentPart::Text { text } = &item.part else {
                continue;
            };
            let assets = self.resolve_text(root, text);
            if !assets.is_empty() {
                let existing = item.image_assets.get_or_insert_default();
                existing.retain(|old| !assets.iter().any(|asset| asset.src == old.src));
                existing.extend(assets);
            }
        }
    }

    fn resolve_text(&self, root: &Path, text: &str) -> Vec<MessageImageAsset> {
        let mut assets = Vec::new();
        let mut sources = image_sources(text);
        for src in file_uris(text) {
            if !sources.iter().any(|have| have == &src) {
                sources.push(src);
            }
        }
        for src in workspace_file_paths(text, root) {
            let file_uri = format!("file://{src}");
            if !sources.iter().any(|have| have == &src || have == &file_uri) {
                sources.push(src);
            }
        }
        for src in sources.into_iter().take(MAX_IMAGES_PER_PART) {
            let Some((path, fence)) = hosted_file(&src, root) else {
                continue;
            };
            let head = read_asset_head(&path);
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let kind = sniff_asset_type(&head, &name);
            let id = asset_id(&path);
            let (width, height) = if kind.kind == AssetKind::Image {
                image_dimensions(&head).unzip()
            } else {
                (None, None)
            };
            let size = std::fs::metadata(&path).ok().map(|metadata| metadata.len());
            self.remember_served(&id, ServedImage { path, root: fence });
            assets.push(MessageImageAsset {
                src,
                url: format!("/api/assets/{id}/content"),
                asset_id: id.clone(),
                mime: kind.mime.to_owned(),
                width,
                height,
                thumbnail_url: (kind.kind == AssetKind::Image)
                    .then(|| format!("/api/agent-images/{id}/thumbnail")),
                preview_url: (kind.kind == AssetKind::Image)
                    .then(|| format!("/api/agent-images/{id}/preview")),
                download_url: Some(format!("/api/agent-images/{id}/download")),
                version_url: Some(format!("/api/agent-images/{id}/version")),
                size,
                unavailable_reason: None,
            });
        }
        assets
    }
}

/// True when a text part could embed an image or workspace file path -- the
/// cheap test that keeps every streamed delta of ordinary prose off the filesystem.
fn may_embed_image(item: &TimelineItem) -> bool {
    matches!(&item.part, AgentPart::Text { text }
        if text.contains("![")
            || contains_ascii_ignore_case(text, "<img")
            || contains_ascii_ignore_case(text, "file://")
            || contains_ascii_ignore_case(text, "sandbox:")
            || contains_absolute_path_hint(text))
}

fn contains_ascii_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n)
        .any(|w| w.eq_ignore_ascii_case(needle_lower.as_bytes()))
}

/// Cheap pre-filter for bare absolute workspace paths such as
/// `/home/user/repo/docs/guide.md`. Matches a `/` at a token boundary followed
/// by at least two path segments (`/<seg>/<seg>`), excluding `//` and `/api/`.
fn contains_absolute_path_hint(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(rel) = text[i..].find('/') {
        let pos = i + rel;
        i = pos + 1;
        let boundary = match pos.checked_sub(1).map(|p| bytes[p]) {
            None => true,
            Some(b) => {
                b.is_ascii_whitespace()
                    || matches!(
                        b,
                        b'(' | b'<' | b'[' | b'"' | b'\'' | b':' | b',' | b';' | b'*'
                    )
                    || !b.is_ascii()
            }
        };
        if !boundary {
            continue;
        }
        let rest = &text[pos + 1..];
        if rest.is_empty() || rest.starts_with('/') || rest.starts_with("api/") {
            continue;
        }
        let token_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '>' | ']' | '"' | '\'' | '`'))
            .unwrap_or(rest.len());
        let token = &rest[..token_end];
        if let Some(slash) = token.find('/') {
            if slash > 0 && slash + 1 < token.len() {
                return true;
            }
        }
    }
    false
}

/// A session's directory as an image fence: it has to exist, be a directory,
/// and not be the filesystem root.
pub(crate) fn image_root(directory: &str) -> Option<PathBuf> {
    let root = std::fs::canonicalize(directory.trim()).ok()?;
    (root.is_dir() && root.parent().is_some()).then_some(root)
}

/// Process-local image map for in-process clients (Muqun Desktop) that never
/// hit the HTTP attach path. Same fencing rules as the gateway routes.
fn local_images() -> &'static MessageImages {
    static IMAGES: OnceLock<MessageImages> = OnceLock::new();
    IMAGES.get_or_init(Default::default)
}

/// Keep Gateway transport instructions out of the user-visible transcript,
/// while promoting uploaded paths into attachment metadata.
fn promote_uploaded_attachment_suffix(items: &mut [TimelineItem]) {
    for item in items {
        if item.role != TimelineRole::User {
            continue;
        }
        let AgentPart::Text { text } = &item.part else {
            continue;
        };
        let visible = crate::mcp::inject::without_discovery_briefing(text);
        let (body, paths) = split_uploaded_attachment_suffix(visible);
        let body = crate::mcp::inject::without_discovery_briefing(body);
        if body == text && paths.is_empty() {
            continue;
        }
        let body = body.to_owned();
        let paths: Vec<String> = paths.into_iter().map(str::to_owned).collect();
        if !paths.is_empty() {
            let attachments = item.attachments.get_or_insert_with(Vec::new);
            for path in paths {
                if !attachments.iter().any(|existing| existing == &path) {
                    attachments.push(path);
                }
            }
        }
        if let AgentPart::Text { text } = &mut item.part {
            *text = body;
        }
    }
}

/// Attach `image_assets` the way the HTTP egress does for the App
/// (`attach_to_items` / `originals::attach`), for an in-process desktop that
/// never hits `/api`. Same fields the App reads on each text part and tool row.
fn take_nested_group_items(
    items: &mut [TimelineItem],
) -> (Vec<(usize, bool, usize)>, Vec<TimelineItem>) {
    let mut layout = Vec::new();
    let mut nested = Vec::new();
    for (idx, item) in items.iter_mut().enumerate() {
        if let AgentPart::ToolGroup(group) = &mut item.part {
            let has_single = group.single_item.is_some();
            let surfaced_len = group.surfaced.len();
            if has_single || surfaced_len > 0 {
                if let Some(single) = group.single_item.take() {
                    nested.push(*single);
                }
                nested.append(&mut group.surfaced);
                layout.push((idx, has_single, surfaced_len));
            }
        }
    }
    (layout, nested)
}

fn put_nested_group_items(
    items: &mut [TimelineItem],
    layout: Vec<(usize, bool, usize)>,
    nested: Vec<TimelineItem>,
) {
    let mut iter = nested.into_iter();
    for (idx, has_single, surfaced_len) in layout {
        if let AgentPart::ToolGroup(group) = &mut items[idx].part {
            if has_single {
                group.single_item = iter.next().map(Box::new);
            }
            group.surfaced = iter.by_ref().take(surfaced_len).collect();
        }
    }
}

pub fn enrich_timeline(asid: &str, directory: Option<&str>, items: &mut [TimelineItem]) {
    enrich_timeline_flat(asid, directory, items);
    let (layout, mut nested) = take_nested_group_items(items);
    if !nested.is_empty() {
        enrich_timeline_flat(asid, directory, &mut nested);
        put_nested_group_items(items, layout, nested);
    }
}

fn enrich_timeline_flat(asid: &str, directory: Option<&str>, items: &mut [TimelineItem]) {
    promote_uploaded_attachment_suffix(items);
    let mut has_tool = false;
    for item in items.iter_mut() {
        if let AgentPart::Tool(call) = &mut item.part {
            tool_media::normalize_tool_call(call);
            has_tool = true;
        }
    }
    let has_text_or_attach =
        items.iter().any(may_embed_image) || items.iter().any(|item| item.attachments.is_some());
    if !has_text_or_attach && !has_tool {
        return;
    }
    let images = local_images();
    let root = directory
        .filter(|d| !d.is_empty())
        .and_then(|d| images.remember_root(asid, Some(d)));
    if has_text_or_attach {
        if let Some(root) = root.as_ref() {
            images.attach(root, items);
        }
        // Codex / Cursor put user photos in `attachments` (often absolute uploads)
        // with `[Image #N]` in the text. The HTTP path runs `originals::attach`;
        // Desktop gets the same `image_assets` shape here, including when the
        // session directory is not known yet.
        attach_local_attachments(root.as_deref(), items);
    }
    if has_tool {
        attach_local_tool_files(root.as_deref(), items);
    }
}

/// Resolve canonical tool `file` content blocks (and completed empty-output
/// workspace file reads) into `image_assets` for in-process Desktop clients,
/// matching the HTTP egress contract in `originals::attach`.
fn attach_local_tool_files(root: Option<&Path>, items: &mut [TimelineItem]) {
    let mut hydrated_reads = 0usize;
    for item in items {
        let AgentPart::Tool(call) = &mut item.part else {
            continue;
        };
        if let Some(session_root) = root {
            if hydrated_reads < tool_media::MAX_HYDRATED_READS_PER_BATCH {
                if let Some((path, start, end)) = tool_media::empty_text_read_request(call) {
                    if let Some((resolved, fence)) = hosted_file(&path, session_root) {
                        if let Some((text, truncated)) =
                            tool_media::read_workspace_excerpt(&resolved, &fence, start, end)
                        {
                            call.output = Some(serde_json::Value::String(text));
                            if truncated {
                                call.truncated = true;
                            }
                            hydrated_reads += 1;
                        }
                    }
                }
            }
        }
        if tool_media::is_read_file_tool(&call.name)
            && call.state == crate::agents::domain::ToolCallStatus::Completed
            && !tool_media::has_text_output(call)
            && !call
                .content
                .as_ref()
                .and_then(serde_json::Value::as_array)
                .is_some_and(|parts| {
                    parts
                        .iter()
                        .any(|part| part["type"] == "file" && part["uri"].is_string())
                })
        {
            if let (Some(session_root), Some(path)) = (root, tool_media::input_path(&call.input)) {
                if tool_media::has_rich_document_extension(path)
                    && hosted_file(path, session_root).is_some()
                {
                    if let Some(uri) = tool_media::path_to_uri(path) {
                        let block = serde_json::json!({ "type": "file", "uri": uri });
                        match &mut call.content {
                            Some(serde_json::Value::Array(existing)) => existing.push(block),
                            _ => call.content = Some(serde_json::Value::Array(vec![block])),
                        }
                    }
                }
            }
        }
        let viewed_uri = tool_media::viewed_image_uri(call);
        let Some(serde_json::Value::Array(content)) = &mut call.content else {
            continue;
        };
        let mut discovered = Vec::new();
        for part in content.iter_mut() {
            if part["type"] != "file" {
                continue;
            }
            let Some(uri) = part.get("uri").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if uri.starts_with("data:") || uri.starts_with("/api/") {
                continue;
            }
            let allow_account_image = viewed_uri.as_deref() == Some(uri);
            let resolved = if allow_account_image {
                root.and_then(|r| account_file(uri, r).map(|(p, _)| p))
                    .or_else(|| resolve_host_media(uri, None))
            } else {
                root.and_then(|r| hosted_file(uri, r).map(|(p, _)| p))
            };
            let Some(path) = resolved else {
                continue;
            };
            let head = read_asset_head(&path);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| uri.to_owned());
            let kind = sniff_asset_type(&head, &name);
            if allow_account_image && kind.kind != AssetKind::Image {
                continue;
            }
            part["mime"] = serde_json::Value::String(kind.mime.to_owned());
            let (width, height) = if kind.kind == AssetKind::Image {
                image_dimensions(&head).unzip()
            } else {
                (None, None)
            };
            discovered.push(MessageImageAsset {
                src: path.to_string_lossy().into_owned(),
                asset_id: String::new(),
                url: path.to_string_lossy().into_owned(),
                mime: kind.mime.to_owned(),
                width,
                height,
                thumbnail_url: None,
                preview_url: None,
                download_url: None,
                version_url: None,
                size: std::fs::metadata(&path).ok().map(|m| m.len()),
                unavailable_reason: None,
            });
        }
        if !discovered.is_empty() {
            let assets = item.image_assets.get_or_insert_with(Vec::new);
            for asset in discovered {
                if !assets
                    .iter()
                    .any(|existing| existing.src == asset.src || existing.url == asset.url)
                {
                    assets.push(asset);
                }
            }
        }
    }
}

/// Resolve bare `attachments` paths into `image_assets` for in-process clients.
fn attach_local_attachments(root: Option<&Path>, items: &mut [TimelineItem]) {
    for item in items {
        let Some(sources) = item.attachments.clone() else {
            continue;
        };
        let assets = item.image_assets.get_or_insert_with(Vec::new);
        for src in sources {
            if assets
                .iter()
                .any(|a| a.src == src || a.url == src || a.src.ends_with(&src))
            {
                continue;
            }
            let Some(path) = root
                .and_then(|root| hosted_file(&src, root).map(|(path, _)| path))
                .or_else(|| {
                    let raw = strip_file_or_sandbox_uri(&src);
                    let expanded = match raw.strip_prefix("~/") {
                        Some(rest) => dirs::home_dir()?.join(rest),
                        None => PathBuf::from(raw),
                    };
                    expanded
                        .is_absolute()
                        .then(|| std::fs::canonicalize(expanded).ok())
                        .flatten()
                        .filter(|p| p.is_file())
                })
            else {
                continue;
            };
            let head = read_asset_head(&path);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| src.clone());
            let kind = sniff_asset_type(&head, &name);
            if kind.kind != AssetKind::Image {
                continue;
            }
            let (width, height) = image_dimensions(&head).unzip();
            // Same map the App consumes: src stays the wire source, url is what
            // the client loads (here a host path; over HTTP it is /api/assets/…).
            assets.push(MessageImageAsset {
                src: src.clone(),
                asset_id: String::new(),
                url: path.to_string_lossy().into_owned(),
                mime: kind.mime.to_owned(),
                width,
                height,
                thumbnail_url: None,
                preview_url: None,
                download_url: None,
                version_url: None,
                size: std::fs::metadata(&path).ok().map(|m| m.len()),
                unavailable_reason: None,
            });
        }
    }
}

/// Resolve a media `src` (markdown destination, attachment path, or gateway
/// `/api/assets|agent-images/…` URL) to a local file the desktop can draw.
pub fn resolve_host_media(src: &str, session_directory: Option<&str>) -> Option<PathBuf> {
    let src = src.trim();
    if src.is_empty() {
        return None;
    }
    if let Some(id) = asset_id_from_api(src) {
        if let Some(served) = local_images().served(&id) {
            return Some(served.path);
        }
    }
    if let Some(directory) = session_directory.filter(|d| !d.is_empty()) {
        if let Some(root) = image_root(directory) {
            if let Some((path, _)) = hosted_file(src, &root) {
                return Some(path);
            }
        }
    }
    // Same machine as the agent: absolute, `~/`, `file://`, or `sandbox:` paths that still exist.
    let had_uri = strip_local_file_uri(src).is_some();
    let stripped = strip_file_or_sandbox_uri(src);
    let mut candidates = vec![stripped.to_owned()];
    if had_uri && stripped.contains('%') {
        if let Some(decoded) = decode_uri_percent(stripped) {
            candidates.push(decoded);
        }
    }
    for raw in candidates {
        let expanded = if let Some(rest) = raw.strip_prefix("~/") {
            dirs::home_dir().map(|home| home.join(rest))
        } else {
            let path = Path::new(&raw);
            if path.is_absolute() {
                Some(path.to_path_buf())
            } else {
                session_directory
                    .filter(|d| !d.is_empty())
                    .map(|dir| Path::new(dir).join(path))
            }
        };
        if let Some(path) = expanded {
            if let Some(canon) = std::fs::canonicalize(&path).ok().filter(|p| p.is_file()) {
                return Some(canon);
            }
        }
    }
    None
}

fn asset_id_from_api(src: &str) -> Option<String> {
    let path = src.split('?').next()?;
    for prefix in ["/api/assets/", "/api/agent-images/"] {
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        let id = rest.split('/').next()?.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    None
}

/// The directory a session's images are fenced to: remembered, else asked of
/// the mirror, else of the agent that owns the session.
async fn session_root(state: &AppState, asid: &str) -> Option<PathBuf> {
    if let Some(root) = state.message_images.root_for(asid) {
        return Some(root);
    }
    let manager = state.agent_runtime.manager_for_session(asid).await?;
    let directory = match manager.mirror().session_directory(asid).await {
        Some(directory) => directory,
        None => manager.sessions().get_session(asid).await.ok()?.directory?,
    };
    state
        .message_images
        .remember_root(asid, Some(directory.as_str()))
}

#[derive(serde::Deserialize)]
pub(crate) struct AudioAssetQuery {
    pub(crate) uri: String,
}

/// Resolve tool audio against the agent-owned directory, never a client root.
/// The content endpoint authenticates, bounds and fences the subsequent read.
pub(crate) async fn audio_asset(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(asid): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<AudioAssetQuery>,
    headers: axum::http::HeaderMap,
) -> ApiResult<axum::Json<serde_json::Value>> {
    resolve_agent_file(state, asid, query, headers, Some(AssetKind::Audio)).await
}

pub(crate) async fn file_asset(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(asid): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<AudioAssetQuery>,
    headers: axum::http::HeaderMap,
) -> ApiResult<axum::Json<serde_json::Value>> {
    resolve_agent_file(state, asid, query, headers, None).await
}

/// Source selection is a Gateway decision. It never probes other computers or
/// grants access: the chosen computer applies the same explicit-file policy.
pub(crate) async fn file_source(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(asid): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<AudioAssetQuery>,
    headers: axum::http::HeaderMap,
) -> ApiResult<axum::Json<serde_json::Value>> {
    require_device(&state, &headers)?;
    let reference = absolute_file_reference(&query.uri);
    match (
        resolve_agent_file(state, asid, query, headers, None).await,
        reference,
    ) {
        (Err((axum::http::StatusCode::NOT_FOUND, _)), Some(path)) => {
            Ok(axum::Json(content_envelope(serde_json::json!({
                "file_source": {"state":"choose_computer", "path":path}
            }))))
        }
        (result, _) => result,
    }
}

fn absolute_file_reference(uri: &str) -> Option<String> {
    let path = if let Some(rest) = strip_local_file_uri(uri) {
        percent_decode(rest)?
    } else if has_scheme(uri) {
        return None;
    } else {
        uri.to_owned()
    };
    ((path.starts_with('/') || path.starts_with("~/") || is_windows_drive_path(&path))
        && !path.starts_with("//")
        && !path.starts_with("/api/")
        && path.len() <= 8192
        && !path.chars().any(char::is_control))
    .then_some(path)
}

async fn resolve_agent_file(
    state: AppState,
    asid: String,
    query: AudioAssetQuery,
    headers: axum::http::HeaderMap,
    expected: Option<AssetKind>,
) -> ApiResult<axum::Json<serde_json::Value>> {
    require_device(&state, &headers)?;
    let not_found = || {
        api_error(
            axum::http::StatusCode::NOT_FOUND,
            "audio_not_found",
            "audio output is unavailable inside this session",
        )
    };
    if query.uri.len() > 8192 {
        return Err(not_found());
    }
    let root = session_root(&state, &asid).await.ok_or_else(not_found)?;
    let asset = explicit_asset(&state, query.uri, root, expected).await?;
    Ok(axum::Json(content_envelope(
        serde_json::json!({ "asset": asset }),
    )))
}

/// One explicit-open policy and asset descriptor for local and remote files.
/// Reads still go through the existing authenticated asset endpoints.
pub(crate) async fn explicit_asset(
    state: &AppState,
    uri: String,
    root: PathBuf,
    expected: Option<AssetKind>,
) -> ApiResult<serde_json::Value> {
    if uri.len() > 8192 || uri.chars().any(char::is_control) {
        return Err(api_error(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_path",
            "Invalid file path",
        ));
    }
    let not_found = || {
        api_error(
            axum::http::StatusCode::NOT_FOUND,
            "file_unavailable",
            "File is unavailable or outside the allowed file locations",
        )
    };
    // Markdown may link to a URL returned by files.present instead of its
    // host path. Resolve only a registered asset, then recheck its original
    // fence and the normal explicit-open policy below.
    let registered = if uri.starts_with("/api/") {
        let id = asset_id_from_api(&uri).ok_or_else(not_found)?;
        Some(registered_file(state, &id).await.ok_or_else(not_found)?)
    } else {
        None
    };
    static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let permit = READS.try_acquire().map_err(|_| {
        api_error(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "file_busy",
            "File access is busy; try again",
        )
    })?;
    let owned_root = root;
    let read = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let uri = match registered {
            Some(image) => {
                let path = std::fs::canonicalize(&image.path).ok()?;
                if !path.starts_with(&image.root) {
                    return None;
                }
                path.to_str()?.to_owned()
            }
            None => uri,
        };
        let (path, fence) = if expected.is_none() {
            // A deliberate file open has the same account-home/cache policy
            // as the terminal's exact-path lookup. Passive image discovery
            // continues to use only the session/generated-image fences.
            account_file(&uri, &owned_root)?
        } else {
            hosted_file(&uri, &owned_root)?
        };
        let name = path.file_name()?.to_string_lossy().into_owned();
        let kind = sniff_asset_type(&read_asset_head(&path), &name);
        if expected.is_some_and(|expected| kind.kind != expected) {
            return None;
        }
        let metadata = std::fs::metadata(&path).ok()?;
        Some((path, fence, name, kind, metadata.len()))
    });
    let resolved = tokio::time::timeout(std::time::Duration::from_secs(10), read)
        .await
        .map_err(|_| {
            api_error(
                axum::http::StatusCode::GATEWAY_TIMEOUT,
                "file_timeout",
                "File access timed out; check this computer's file permissions or drive",
            )
        })?
        .unwrap_or_default();
    let (path, fence, name, kind, size) = resolved.ok_or_else(not_found)?;
    let id = asset_id(&path);
    let served = ServedImage {
        path: path.clone(),
        root: fence.clone(),
    };
    registry::remember(&state.db, &id, &served)
        .await
        .map_err(|error| {
            tracing::warn!("file handoff could not be retained: {error:#}");
            api_error(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "file_storage_unavailable",
                "File handoff could not be retained; try again",
            )
        })?;
    state.message_images.remember_served(&id, served);
    let entry = AssetEntry {
        id,
        path,
        name,
        size,
        modified_unix_ms: 0,
        root: fence,
        session_id: String::new(),
        workspace_id: None,
        tab_id: None,
        pane_id: None,
    };
    let mut asset = asset_json(&entry, kind);
    if kind.kind == AssetKind::Image {
        asset["thumbnail_url"] = format!("/api/agent-images/{}/thumbnail", entry.id).into();
        asset["preview_url"] = format!("/api/agent-images/{}/preview", entry.id).into();
    }
    asset["download_url"] = format!("/api/agent-images/{}/download", entry.id).into();
    asset["version_url"] = format!("/api/agent-images/{}/version", entry.id).into();
    Ok(asset)
}

/// Attach `image_assets` to items of one session. `directory` is used when the
/// caller already holds the session's info.
pub(crate) async fn attach_to_items(
    state: &AppState,
    asid: &str,
    directory: Option<&str>,
    items: &mut [TimelineItem],
) {
    attach_rows(
        state,
        asid,
        directory.map_or(ImageDirectory::Discover, |dir| {
            ImageDirectory::Snapshot(Some(dir))
        }),
        items,
    )
    .await
}

#[derive(Clone, Copy)]
enum ImageDirectory<'a> {
    Discover,
    Snapshot(Option<&'a str>),
}

/// A snapshot already carries the provider's directory. A retained read must
/// also handle a missing directory without asking the provider to discover it.
pub(crate) async fn attach_window(
    state: &AppState,
    asid: &str,
    snapshot: &mut super::ports::mirror::AgentSessionSnapshot,
) {
    let directory = ImageDirectory::Snapshot(snapshot.info.directory.as_deref());
    attach_rows(state, asid, directory, &mut snapshot.timeline).await;
    attach_inbox_files(state, asid, directory, &mut snapshot.inbox).await;
}

async fn attach_rows(
    state: &AppState,
    asid: &str,
    directory: ImageDirectory<'_>,
    items: &mut [TimelineItem],
) {
    attach_rows_flat(state, asid, directory, items).await;
    let (layout, mut nested) = take_nested_group_items(items);
    if !nested.is_empty() {
        attach_rows_flat(state, asid, directory, &mut nested).await;
        put_nested_group_items(items, layout, nested);
    }
}

async fn attach_rows_flat(
    state: &AppState,
    asid: &str,
    directory: ImageDirectory<'_>,
    items: &mut [TimelineItem],
) {
    // Same client-side recovery the App runs in `parseTimelineItem`, so HTTP
    // and Desktop both attach originals for ByPath handoffs.
    promote_uploaded_attachment_suffix(items);
    for item in items.iter_mut() {
        if let AgentPart::Tool(call) = &mut item.part {
            tool_media::normalize_tool_call(call);
        }
    }
    let needs_files = items.iter().any(|item| {
        item.attachments.is_some()
            || matches!(
                &item.part,
                AgentPart::Tool(call)
                    if call.content.is_some()
                        || tool_media::needs_workspace_read_enrichment(call)
            )
    });
    if !needs_files && !items.iter().any(may_embed_image) {
        return;
    }
    let root = match directory {
        ImageDirectory::Discover => session_root(state, asid).await,
        ImageDirectory::Snapshot(dir) => state
            .message_images
            .remember_root(asid, dir)
            .or_else(|| state.message_images.root_for(asid)),
    };
    originals::attach(state, asid, root.clone(), items).await;
    if let Some(root) = root {
        state.message_images.attach(&root, items);
    }
}

/// Give queued prompts the fields a transcript user row carries for its files,
/// so the App shows them with the same thumbnails: `attachments`, the sources
/// (an authorized image becomes its `/api/agent-images/{id}/original` URL),
/// and `image_assets`, keyed by those sources. Read from `payload.files[].uri`
/// for OpenCode and Codex alike; `payload` stays exactly as the agent sent it.
pub(crate) async fn attach_to_inbox(state: &AppState, asid: &str, items: &mut [serde_json::Value]) {
    attach_inbox_files(state, asid, ImageDirectory::Discover, items).await
}

async fn attach_inbox_files(
    state: &AppState,
    asid: &str,
    directory: ImageDirectory<'_>,
    items: &mut [serde_json::Value],
) {
    let mut rows = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let Some(files) = item
            .pointer("/payload/files")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        let sources: Vec<String> = files
            .iter()
            .filter_map(|file| {
                file.get("uri")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| file.as_str())
                    .map(str::to_owned)
            })
            .collect();
        if sources.is_empty() {
            continue;
        }
        rows.push((
            index,
            TimelineItem {
                id: String::new(),
                message_id: String::new(),
                role: crate::agents::domain::TimelineRole::User,
                part: AgentPart::Text {
                    text: String::new(),
                },
                seq: 0,
                updated_ms: 0,
                ordinal: 0,
                attachments: Some(sources),
                image_assets: None,
                generation: None,
                origin: None,
            },
        ));
    }
    if rows.is_empty() {
        return;
    }
    let (indexes, mut rows): (Vec<_>, Vec<_>) = rows.into_iter().unzip();
    attach_rows(state, asid, directory, &mut rows).await;
    for (index, row) in indexes.into_iter().zip(rows) {
        let Some(item) = items[index].as_object_mut() else {
            continue;
        };
        if let Some(attachments) = row.attachments {
            item.insert("attachments".into(), serde_json::json!(attachments));
        }
        if let Some(assets) = row.image_assets {
            item.insert("image_assets".into(), serde_json::json!(assets));
        }
    }
}

/// The same, for an event on its way to a stream or a replay.
pub(crate) async fn attach_to_event(state: &AppState, event: &mut AgentDomainEvent) {
    match event {
        AgentDomainEvent::InboxChanged { asid, items, .. } => {
            attach_to_inbox(state, &asid.0, items).await;
        }
        AgentDomainEvent::SessionUpdated { asid, info, .. } => {
            state
                .message_images
                .remember_root(&asid.0, info.directory.as_deref());
        }
        AgentDomainEvent::TimelineUpsert {
            asid,
            items,
            groups,
            ..
        } => {
            attach_to_items(state, &asid.0, None, items).await;
            if !groups.is_empty() {
                attach_to_items(state, &asid.0, None, groups).await;
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Finding image sources in markdown.

/// Every image source a markdown text embeds, in order and without repeats:
/// the destination of `![alt](dest "title")` (without its `<...>` wrapper) and
/// the `src` of an HTML `<img>`. Fenced code blocks and inline code spans are
/// skipped -- an image written there is shown as code, not loaded.
pub(crate) fn image_sources(markdown: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for_each_prose_segment(markdown, |segment| {
        markdown_image_sources(segment, &mut out);
        html_image_sources(segment, &mut out);
    });
    let mut seen = std::collections::HashSet::new();
    out.retain(|src| seen.insert(src.clone()));
    out
}

fn for_each_prose_segment(markdown: &str, mut visit: impl FnMut(&str)) {
    let mut fence: Option<(u8, usize)> = None;
    for line in markdown.lines() {
        if let Some((marker, count, rest)) = fence_marker(line) {
            match fence {
                None => {
                    fence = Some((marker, count));
                    continue;
                }
                Some((open, open_count))
                    if open == marker && count >= open_count && rest.trim().is_empty() =>
                {
                    fence = None;
                    continue;
                }
                Some(_) => continue,
            }
        }
        if fence.is_some() {
            continue;
        }
        for segment in prose_segments(line) {
            visit(segment);
        }
    }
}

/// A fence line: up to three spaces, then three or more backticks or tildes.
fn fence_marker(line: &str) -> Option<(u8, usize, &str)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let marker = *rest.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let count = rest.bytes().take_while(|byte| *byte == marker).count();
    (count >= 3).then(|| (marker, count, &rest[count..]))
}

/// The parts of one line outside inline code spans. A backtick run with no
/// closing run of the same length is literal text, as CommonMark has it.
fn prose_segments(line: &str) -> Vec<&str> {
    let bytes = line.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let run = bytes[i..].iter().take_while(|byte| **byte == b'`').count();
        let after = i + run;
        let mut j = after;
        let mut close = None;
        while j < bytes.len() {
            if bytes[j] == b'`' {
                let other = bytes[j..].iter().take_while(|byte| **byte == b'`').count();
                if other == run {
                    close = Some(j + other);
                    break;
                }
                j += other;
            } else {
                j += 1;
            }
        }
        match close {
            Some(end) => {
                segments.push(&line[start..i]);
                start = end;
                i = end;
            }
            None => i = after,
        }
    }
    segments.push(&line[start..]);
    segments
}

fn markdown_image_sources(text: &str, out: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(found) = text[i..].find("![") {
        let open = i + found;
        i = open + 2;
        if open > 0 && bytes[open - 1] == b'\\' {
            continue;
        }
        // The alt text, with nested brackets and escapes.
        let mut depth = 1;
        let mut j = open + 2;
        while j < bytes.len() && depth > 0 {
            match bytes[j] {
                b'\\' => j += 1,
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        if depth != 0 || bytes.get(j) != Some(&b'(') {
            continue;
        }
        j += 1;
        while bytes
            .get(j)
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            j += 1;
        }
        let (start, end) = if bytes.get(j) == Some(&b'<') {
            let Some(close) = text[j + 1..].find('>') else {
                continue;
            };
            (j + 1, j + 1 + close)
        } else {
            let start = j;
            let mut parens = 0usize;
            while j < bytes.len() {
                match bytes[j] {
                    b'\\' => j += 1,
                    b'(' => parens += 1,
                    b')' if parens == 0 => break,
                    b')' => parens -= 1,
                    b' ' | b'\t' => break,
                    _ => {}
                }
                j += 1;
            }
            (start, j.min(bytes.len()))
        };
        let src = &text[start..end];
        if !src.is_empty() {
            out.push(src.to_owned());
        }
        i = end.max(i);
    }
}

fn html_image_sources(text: &str, out: &mut Vec<String>) {
    let lower = text.to_ascii_lowercase();
    let mut i = 0;
    while let Some(found) = lower[i..].find("<img") {
        let tag_start = i + found + 4;
        let tag_end = lower[tag_start..]
            .find('>')
            .map_or(lower.len(), |end| tag_start + end);
        i = tag_end;
        let tag = &lower[tag_start..tag_end];
        let mut k = 0;
        while let Some(at) = tag[k..].find("src") {
            let name = k + at;
            k = name + 3;
            let preceded = name == 0
                || tag.as_bytes()[name - 1].is_ascii_whitespace()
                || tag.as_bytes()[name - 1] == b'/';
            if !preceded {
                continue;
            }
            let rest = tag[k..].trim_start();
            let Some(rest) = rest.strip_prefix('=') else {
                continue;
            };
            let value_offset = tag_start + (tag.len() - rest.trim_start().len());
            let original = &text[value_offset..tag_end];
            let src = match original.as_bytes().first() {
                Some(quote @ (b'"' | b'\'')) => original[1..]
                    .find(*quote as char)
                    .map(|end| &original[1..1 + end]),
                Some(_) => Some(
                    original
                        .split(|c: char| c.is_ascii_whitespace() || c == '/')
                        .next()
                        .unwrap_or(""),
                ),
                None => None,
            };
            if let Some(src) = src.filter(|src| !src.is_empty()) {
                out.push(src.to_owned());
            }
            break;
        }
    }
}

// ---------------------------------------------------------------------------
// Resolving one source.

/// A file the session may be shown: inside its own directory, or a file Codex
/// saved under `~/.codex/generated_images`. The second fence is that
/// directory, not the workspace, so a later read still refuses a path that
/// has been swapped out of it.
pub(crate) fn hosted_file(src: &str, session_root: &Path) -> Option<(PathBuf, PathBuf)> {
    resolve_in_fences(src, hosted_roots(session_root))
}

fn hosted_roots(session_root: &Path) -> Vec<PathBuf> {
    let mut fences = vec![session_root.to_path_buf()];
    if let Some(generated) = generated_images_root() {
        if fences.iter().all(|fence| fence != &generated) {
            fences.push(generated);
        }
    }
    fences
}

fn resolve_in_fences(src: &str, fences: Vec<PathBuf>) -> Option<(PathBuf, PathBuf)> {
    fences.into_iter().find_map(|fence| {
        let path = resolve_image_path(src, &fence)?;
        if crate::platform::assets::is_gateway_private_path(&path) {
            return None;
        }
        Some((path, fence))
    })
}

fn explicit_file(
    src: &str,
    mut fences: Vec<PathBuf>,
    home: Option<&Path>,
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Option<(PathBuf, PathBuf)> {
    fences.extend(
        crate::platform::assets::preview_lookup_roots(Vec::new(), "", home, candidates)
            .into_iter()
            .map(|root| root.path),
    );
    resolve_in_fences(src, fences)
}

/// Explicit file opens and structured user attachments share the terminal's
/// existing account-artifact policy. Prose and tool output do not use it.
fn account_file(src: &str, session_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let home = dirs::home_dir();
    let candidates = [
        Some(std::env::temp_dir()),
        Some(PathBuf::from("/tmp")),
        dirs::cache_dir(),
        home.as_ref().map(|home| home.join(".cache")),
    ];
    explicit_file(
        src,
        hosted_roots(session_root),
        home.as_deref(),
        candidates.into_iter().flatten(),
    )
}

fn generated_images_root() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    image_root(home.join(".codex").join("generated_images").to_str()?)
}

fn find_local_uri_scheme(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i..]
            .get(..7)
            .is_some_and(|w| w.eq_ignore_ascii_case(b"file://"))
        {
            return Some((i, 7));
        }
        if bytes[i..]
            .get(..8)
            .is_some_and(|w| w.eq_ignore_ascii_case(b"sandbox:"))
        {
            return Some((i, 8));
        }
    }
    None
}

/// `file://` or `sandbox:` paths written in prose, such as `Saved to: file:///…/page.pdf`
/// or `Saved to: sandbox:/…/page.pdf`.
/// Markdown inline links `[label](file://…)` / `[label](sandbox:/…)` are
/// skipped so code citations in Markdown do not turn into attachment rows
/// beneath the message; Markdown images `![alt](file://…)` are handled
/// separately by [`image_sources`].
/// Balanced path parentheses are retained; unmatched closing parentheses and
/// sentence punctuation delimit prose. Encode literal punctuation in filenames
/// with `%XX` to distinguish it from the surrounding sentence.
fn file_uris(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for_each_prose_segment(text, |segment| {
        let mut rest = segment;
        while let Some((index, scheme_len)) = find_local_uri_scheme(rest) {
            let before = rest[..index].trim_end();
            let in_markdown_link = before.ends_with("](")
                || before
                    .strip_suffix('<')
                    .is_some_and(|prefix| prefix.trim_end().ends_with("]("));
            let after = &rest[index + scheme_len..];
            let mut parens = 0usize;
            let mut end = after.len();
            for (at, c) in after.char_indices() {
                if c.is_whitespace()
                    || matches!(
                        c,
                        ']' | '"'
                            | '\''
                            | '>'
                            | '。'
                            | '，'
                            | '；'
                            | '：'
                            | '！'
                            | '？'
                            | '）'
                            | '】'
                    )
                    || (c == ')' && parens == 0)
                {
                    end = at;
                    break;
                }
                match c {
                    '(' => parens += 1,
                    ')' => parens -= 1,
                    _ => {}
                }
            }
            let raw_tail = after[..end].trim_end_matches(['.', ',', ';', ':', '!', '?']);
            let candidate_uri = &rest[index..index + scheme_len + raw_tail.len()];
            if !in_markdown_link {
                if let Some(local_path) = strip_local_file_uri(candidate_uri) {
                    let rooted = local_path.starts_with('/')
                        || local_path.starts_with("~/")
                        || is_windows_drive_path(local_path);
                    if rooted && !local_path.chars().any(char::is_control) {
                        out.push(candidate_uri.to_owned());
                    }
                }
            }
            rest = &after[end..];
        }
    });
    out
}

/// Bare absolute paths strictly under the session's canonical workspace `root`
/// (e.g. `/home/user/repo/docs/guide.md`). Agents often emit these in prose or
/// in plain unlabeled fenced path lists when listing files for the user to open.
///
/// Inline Markdown links `[label](/root/...)`, `file://` URIs (handled by
/// [`file_uris`]), inline code spans, and source-code fenced blocks are skipped.
fn workspace_file_paths(text: &str, root: &Path) -> Vec<String> {
    let Some(root_str) = root.to_str() else {
        return Vec::new();
    };
    let root_prefix = format!("{}/", root_str.trim_end_matches('/'));
    if root_prefix == "/" || !text.contains(&root_prefix) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for_each_prose_segment(text, |segment| {
        extract_prose_workspace_paths(segment, &root_prefix, &mut out);
    });
    extract_path_list_fence_paths(text, &root_prefix, &mut out);
    let mut seen = std::collections::HashSet::new();
    out.retain(|src| seen.insert(src.clone()));
    out
}

fn extract_prose_workspace_paths(segment: &str, root_prefix: &str, out: &mut Vec<String>) {
    let mut rest = segment;
    while let Some(index) = rest.find(root_prefix) {
        let prefix = &rest[..index];
        let lower_tail = prefix
            .get(prefix.len().saturating_sub(24)..)
            .unwrap_or(prefix)
            .to_ascii_lowercase();
        let after_file_scheme = lower_tail.ends_with("file://")
            || lower_tail.ends_with("file://localhost")
            || lower_tail.ends_with("sandbox:")
            || lower_tail.ends_with("sandbox://")
            || lower_tail.ends_with("sandbox://localhost");
        let before = prefix.trim_end();
        let in_markdown_link = before.ends_with("](")
            || before
                .strip_suffix('<')
                .is_some_and(|p| p.trim_end().ends_with("]("));
        let valid_start = match prefix.chars().next_back() {
            None => true,
            Some(c) => {
                c.is_whitespace()
                    || matches!(
                        c,
                        '(' | '<'
                            | '['
                            | '"'
                            | '\''
                            | ':'
                            | ','
                            | ';'
                            | '*'
                            | '：'
                            | '（'
                            | '【'
                            | '「'
                            | '『'
                            | '、'
                            | '，'
                    )
            }
        };
        let after = &rest[index..];
        let mut parens = 0usize;
        let mut end = after.len();
        for (at, c) in after.char_indices() {
            if c.is_whitespace()
                || matches!(
                    c,
                    ']' | '"'
                        | '\''
                        | '>'
                        | '`'
                        | '。'
                        | '，'
                        | '；'
                        | '：'
                        | '！'
                        | '？'
                        | '）'
                        | '】'
                        | '」'
                        | '』'
                        | '、'
                )
                || (c == ')' && parens == 0)
            {
                end = at;
                break;
            }
            match c {
                '(' => parens += 1,
                ')' => parens -= 1,
                _ => {}
            }
        }
        let candidate = after[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '*']);
        if valid_start
            && !after_file_scheme
            && !in_markdown_link
            && candidate.len() > root_prefix.len()
            && !candidate.chars().any(char::is_control)
        {
            out.push(candidate.to_owned());
        }
        rest = &after[end.max(root_prefix.len())..];
    }
}

fn is_plain_path_list_fence(info: &str) -> bool {
    let lang = info.trim().to_ascii_lowercase();
    lang.is_empty()
        || matches!(
            lang.as_str(),
            "text" | "txt" | "plain" | "plaintext" | "path" | "paths"
        )
}

fn looks_like_bare_workspace_path_line(line: &str, root_prefix: &str) -> bool {
    line.starts_with(root_prefix)
        && line.len() > root_prefix.len()
        && !line.chars().any(char::is_control)
        && !line.contains(" && ")
        && !line.contains(" || ")
        && !line.contains("; ")
        && !line.contains(" | ")
        && !line.contains(" > ")
        && !line.contains(" < ")
        && !line.contains('`')
        && !line.contains("$(")
}

fn extract_path_list_fence_paths(markdown: &str, root_prefix: &str, out: &mut Vec<String>) {
    let mut fence: Option<(u8, usize, bool)> = None;
    let mut block_lines: Vec<&str> = Vec::new();
    let flush = |lines: &mut Vec<&str>, allowed: bool, out: &mut Vec<String>| {
        if allowed {
            let non_empty: Vec<&str> = lines
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .collect();
            if !non_empty.is_empty()
                && non_empty
                    .iter()
                    .all(|line| looks_like_bare_workspace_path_line(line, root_prefix))
            {
                for line in non_empty {
                    out.push(line.to_owned());
                }
            }
        }
        lines.clear();
    };
    for line in markdown.lines() {
        if let Some((marker, count, rest)) = fence_marker(line) {
            match fence {
                None => {
                    fence = Some((marker, count, is_plain_path_list_fence(rest)));
                    block_lines.clear();
                    continue;
                }
                Some((open, open_count, allowed))
                    if open == marker && count >= open_count && rest.trim().is_empty() =>
                {
                    flush(&mut block_lines, allowed, out);
                    fence = None;
                    continue;
                }
                Some((_, _, allowed)) => {
                    if allowed {
                        block_lines.push(line);
                    }
                    continue;
                }
            }
        }
        if let Some((_, _, true)) = fence {
            block_lines.push(line);
        }
    }
    if let Some((_, _, allowed)) = fence {
        flush(&mut block_lines, allowed, out);
    }
}

/// The file an image source names, if it is a regular file strictly inside
/// `root` (which must already be canonical). Relative sources are read against
/// `root`; `file://` URLs and absolute paths as they are; `~/` against the
/// gateway account's home. Anything with another scheme is not a host path.
pub(crate) fn resolve_image_path(src: &str, root: &Path) -> Option<PathBuf> {
    let src = src.trim();
    if src.is_empty() || src.starts_with("//") || src.starts_with("/api/") {
        return None;
    }
    let (raw, decode_always) = if let Some(rest) = strip_local_file_uri(src) {
        (rest.to_owned(), true)
    } else if has_scheme(src) {
        return None;
    } else if let Some(rest) = src.strip_prefix("~/") {
        let home = dirs::home_dir()?;
        (home.join(rest).to_string_lossy().into_owned(), false)
    } else {
        (src.to_owned(), false)
    };
    let candidates = if decode_always {
        vec![percent_decode(&raw)?]
    } else {
        let mut candidates = vec![raw.clone()];
        if raw.contains('%') {
            candidates.extend(percent_decode(&raw));
        }
        candidates
    };
    candidates.into_iter().find_map(|candidate| {
        if candidate.starts_with("//") || candidate.starts_with("/api/") || candidate.contains('\0')
        {
            return None;
        }
        let expanded = if let Some(rest) = candidate.strip_prefix("~/") {
            dirs::home_dir()?.join(rest)
        } else {
            PathBuf::from(candidate)
        };
        let canonical = std::fs::canonicalize(root.join(expanded)).ok()?;
        (canonical.is_file() && canonical != root && canonical.starts_with(root))
            .then_some(canonical)
    })
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
}

fn strip_leading_slash_before_drive(path: &str) -> &str {
    if let Some(after) = path.strip_prefix('/') {
        if is_windows_drive_path(after) {
            return after;
        }
    }
    path
}

/// Strip a local `file://` or `sandbox:` URI scheme (`file:///...`,
/// `file://localhost/...`, `sandbox:/...`, `sandbox:///...`,
/// `sandbox://localhost/...`, `sandbox:~/...`, `sandbox:/C:/...`,
/// `sandbox:C:/...`). Returns `None` when `raw` does not carry one of those
/// schemes or names a remote authority (`file://other/...`,
/// `sandbox://other/...`) or UNC share (`//...`).
pub fn strip_local_file_uri(raw: &str) -> Option<&str> {
    if let Some(rest) = strip_prefix_ignore_case(raw, "file://") {
        let path = if let Some(after_host) = strip_prefix_ignore_case(rest, "localhost") {
            if !after_host.starts_with('/') {
                return None;
            }
            after_host
        } else if rest.starts_with('/') {
            rest
        } else if is_windows_drive_path(rest) {
            return Some(rest);
        } else {
            return None;
        };
        if path.starts_with("//") {
            return None;
        }
        return Some(strip_leading_slash_before_drive(path));
    }
    if let Some(rest) = strip_prefix_ignore_case(raw, "sandbox:") {
        if let Some(after_slashes) = rest.strip_prefix("//") {
            let path =
                if let Some(after_host) = strip_prefix_ignore_case(after_slashes, "localhost") {
                    if !after_host.starts_with('/') {
                        return None;
                    }
                    after_host
                } else if after_slashes.starts_with('/') {
                    after_slashes
                } else if after_slashes.starts_with("~/")
                    || after_slashes == "~"
                    || is_windows_drive_path(after_slashes)
                {
                    return Some(after_slashes);
                } else {
                    return None;
                };
            if path.starts_with("//") {
                return None;
            }
            return Some(strip_leading_slash_before_drive(path));
        }
        if rest.starts_with('/') {
            return Some(strip_leading_slash_before_drive(rest));
        }
        if !rest.is_empty() {
            return Some(rest);
        }
        return None;
    }
    None
}

/// Strip a local `file://` or `sandbox:` URI prefix if present, returning
/// `raw` unchanged otherwise.
pub fn strip_file_or_sandbox_uri(raw: &str) -> &str {
    strip_local_file_uri(raw).unwrap_or(raw)
}

/// Percent-decode `%XX` escapes in a URI path when valid UTF-8 without NULs.
pub fn decode_uri_percent(text: &str) -> Option<String> {
    percent_decode(text).filter(|decoded| !decoded.contains('\0'))
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// `scheme:` at the start, as a URL has it. Two characters at least, so a
/// Windows drive letter is not mistaken for one.
fn has_scheme(src: &str) -> bool {
    let Some(colon) = src.find(':') else {
        return false;
    };
    let scheme = &src[..colon];
    scheme.len() >= 2
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
}

/// `%XX` decoding into UTF-8; `None` for a malformed escape or invalid UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Width / height from an image file's header when the format is known.
/// Best effort: layout can proceed without them.
pub fn peek_image_dimensions(path: &Path) -> Option<(u32, u32)> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).ok()?;
    // JPEG SOF can sit past the first few KB; 256 KiB covers typical EXIF.
    let mut head = Vec::new();
    file.take(256 * 1024).read_to_end(&mut head).ok()?;
    image_dimensions(&head)
}

/// Width and height from the first bytes of a PNG, GIF, WebP or JPEG, when
/// they are there. Best effort: a client lays out without them.
pub(crate) fn image_dimensions(head: &[u8]) -> Option<(u32, u32)> {
    let be32 = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(head.get(at..at + 4)?.try_into().ok()?))
    };
    let le16 = |at: usize| -> Option<u32> {
        Some(u16::from_le_bytes(head.get(at..at + 2)?.try_into().ok()?) as u32)
    };
    let be16 = |at: usize| -> Option<u32> {
        Some(u16::from_be_bytes(head.get(at..at + 2)?.try_into().ok()?) as u32)
    };
    let le24 = |at: usize| -> Option<u32> {
        let b = head.get(at..at + 3)?;
        Some(b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16)
    };
    if head.starts_with(b"\x89PNG\r\n\x1a\n") && head.get(12..16) == Some(b"IHDR") {
        return Some((be32(16)?, be32(20)?));
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return match head.get(12..16)? {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8L" => {
                let b = head.get(21..25)?;
                let bits = u32::from_le_bytes(b.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            _ => None,
        };
    }
    if head.starts_with(b"\xff\xd8") {
        let mut i = 2;
        while i + 9 < head.len() {
            if head[i] != 0xff {
                return None;
            }
            let marker = head[i + 1];
            let length = be16(i + 2)? as usize;
            let is_frame = matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
            if is_frame {
                return Some((be16(i + 7)?, be16(i + 5)?));
            }
            i += 2 + length;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_source_selection_accepts_host_paths_not_urls_or_relative_guesses() {
        assert_eq!(
            absolute_file_reference("file:///Users/me/a%20b.pdf").as_deref(),
            Some("/Users/me/a b.pdf")
        );
        assert_eq!(
            absolute_file_reference("sandbox:/home/ryu/Documents/半刻留白/README.md").as_deref(),
            Some("/home/ryu/Documents/半刻留白/README.md")
        );
        assert_eq!(
            absolute_file_reference("sandbox:///home/ryu/My%20Docs/README.md").as_deref(),
            Some("/home/ryu/My Docs/README.md")
        );
        assert_eq!(
            absolute_file_reference("sandbox://localhost/home/ryu/README.md").as_deref(),
            Some("/home/ryu/README.md")
        );
        assert_eq!(
            absolute_file_reference("sandbox:~/Desktop/report").as_deref(),
            Some("~/Desktop/report")
        );
        assert_eq!(
            absolute_file_reference("sandbox:/C:/Users/me/report.pdf").as_deref(),
            Some("C:/Users/me/report.pdf")
        );
        assert_eq!(
            absolute_file_reference("sandbox:C:/Users/me/report.pdf").as_deref(),
            Some("C:/Users/me/report.pdf")
        );
        assert_eq!(
            absolute_file_reference("~/Desktop/report").as_deref(),
            Some("~/Desktop/report")
        );
        for bad in [
            "https://host/file",
            "file://other/path",
            "sandbox://other/path",
            "//host/path",
            "relative/file",
            "sandbox:relative/file",
            "/api/uploads/file",
            "file:///tmp/%00secret",
            "sandbox:/tmp/%00secret",
        ] {
            assert_eq!(absolute_file_reference(bad), None, "{bad}");
        }
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[tokio::test]
    async fn sandbox_uris_resolve_prose_files_and_markdown_images_identically_to_file_uris() {
        let (_scratch, root) = workspace();
        let sub = root.join("半刻留白");
        std::fs::create_dir_all(&sub).unwrap();
        let readme = sub.join("README.md");
        std::fs::write(&readme, "# 半刻留白\n").unwrap();
        let flow = root.join("out/flow.png");

        let state = crate::test_state("admin", vec![crate::test_device("d1", "token")]);
        let text = format!(
            "Saved to: sandbox:{}\n![diagram](sandbox:///{})\n[inline link](sandbox:{})",
            readme.display(),
            flow.display().to_string().trim_start_matches('/'),
            readme.display(),
        );
        let mut items = vec![item(&text)];
        attach_to_items(&state, "sandbox-prose", root.to_str(), &mut items).await;
        let assets = items[0].image_assets.as_ref().unwrap();
        assert_eq!(assets.len(), 2, "{assets:?}");
        assert!(assets.iter().any(|a| a.mime.starts_with("image/png")));
        assert!(assets.iter().any(|a| a.mime.starts_with("text/markdown")));
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[tokio::test]
    async fn file_source_selection_is_authenticated_and_preserves_local_file_policy() {
        use axum::{
            extract::{Path as RoutePath, Query, State},
            http::{HeaderMap, HeaderValue, StatusCode},
        };
        let root = crate::test_support::asset_test_dir("source-selection");
        let state = crate::test_state("admin", vec![crate::test_device("phone", "token")]);
        state.message_images.remember_root("session", root.to_str());
        let path = root.join("report.txt");
        let call = |headers| {
            file_source(
                State(state.clone()),
                RoutePath("session".into()),
                Query(AudioAssetQuery {
                    uri: path.to_string_lossy().into_owned(),
                }),
                headers,
            )
        };
        assert_eq!(
            call(HeaderMap::new()).await.unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer wrong"));
        assert_eq!(
            call(headers.clone()).await.unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        headers.insert("authorization", HeaderValue::from_static("Bearer token"));
        let missing = call(headers.clone()).await.unwrap().0;
        assert_eq!(missing["data"]["file_source"]["state"], "choose_computer");
        assert_eq!(
            missing["data"]["file_source"]["path"],
            path.to_string_lossy().as_ref()
        );
        std::fs::write(&path, "report").unwrap();
        let local = call(headers).await.unwrap().0;
        assert_eq!(local["data"]["asset"]["name"], "report.txt");
        assert!(local["data"].get("file_source").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn presented_report_download_links_resolve_without_treating_the_url_as_a_disk_path() {
        use axum::extract::{Path as RoutePath, Query, State};
        use axum::http::{HeaderMap, StatusCode};

        let root = crate::test_support::asset_test_dir("report-download-link");
        let mut state = crate::test_state("admin", vec![crate::test_device("phone", "token")]);
        state.message_images.remember_root("session", root.to_str());
        let path = root.join("report.pdf");
        std::fs::write(&path, b"%PDF-1.7\nreport").unwrap();
        let presented = explicit_asset(
            &state,
            path.to_string_lossy().into_owned(),
            root.clone(),
            None,
        )
        .await
        .unwrap();
        // Restart-like cold memory retains only the shared database. Both a
        // saved download and the App's metadata lookup must still work.
        state.message_images = std::sync::Arc::new(MessageImages::default());
        let downloaded = image_content(
            State(state.clone()),
            RoutePath((presented["id"].as_str().unwrap().into(), "download".into())),
            crate::bearer_headers("token"),
        )
        .await
        .unwrap();
        assert_eq!(downloaded.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(downloaded.into_body(), 1024)
                .await
                .unwrap(),
            b"%PDF-1.7\nreport".as_slice()
        );
        state.message_images = std::sync::Arc::new(MessageImages::default());
        state.message_images.remember_root("session", root.to_str());
        let call = |uri: String, headers| {
            file_source(
                State(state.clone()),
                RoutePath("session".into()),
                Query(AudioAssetQuery { uri }),
                headers,
            )
        };
        let uri = presented["download_url"].as_str().unwrap().to_owned();
        assert_eq!(
            call(uri.clone(), HeaderMap::new()).await.unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        let headers = crate::bearer_headers("token");
        let resolved = call(uri.clone(), headers.clone()).await.unwrap().0;
        assert_eq!(resolved["data"]["asset"]["path"], presented["path"]);
        assert_eq!(resolved["data"]["asset"]["kind"], "pdf");
        assert_eq!(
            call("/api/agent-images/unknown/download".into(), headers.clone())
                .await
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            call(uri, headers).await.unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[tokio::test]
    async fn queued_prompt_files_get_the_transcript_attachment_fields() {
        let state = crate::test_state("admin", vec![crate::test_device("phone", "token")]);
        let uploads = crate::ensure_uploads_dir().unwrap().canonicalize().unwrap();
        let image = uploads.join(format!("{}.png", uuid::Uuid::new_v4()));
        std::fs::write(&image, b"\x89PNG\r\n\x1a\nsynthetic").unwrap();
        let uri = format!("file://{}", image.display());
        let payload = serde_json::json!({
            "text": "Look",
            "files": [{"uri": uri, "name": "a.png", "mime": "image/png"}]
        });
        let mut items = vec![
            serde_json::json!({"id":"queued","type":"user","payload":payload,"delivery":"queue"}),
            serde_json::json!({"id":"text","type":"user","payload":{"text":"No files"},"delivery":"queue"}),
        ];
        attach_to_inbox(&state, "inbox-session", &mut items).await;
        let _ = std::fs::remove_file(&image);
        // The payload is the agent's own; the App reads the added fields.
        assert_eq!(items[0]["payload"], payload);
        let source = items[0]["attachments"][0].as_str().unwrap();
        assert!(source.starts_with("/api/agent-images/") && source.ends_with("/original"));
        let asset = &items[0]["image_assets"][0];
        assert_eq!(asset["src"], source);
        assert_eq!(asset["mime"], "image/png");
        assert!(asset["thumbnail_url"]
            .as_str()
            .is_some_and(|url| url.ends_with("/thumbnail")));
        assert!(items[1].get("attachments").is_none() && items[1].get("image_assets").is_none());
    }

    #[tokio::test]
    async fn agent_audio_is_authenticated_fenced_and_served_by_opaque_id() {
        use crate::{asset_content, bearer_headers, test_device, test_state};
        use axum::extract::{Path as RoutePath, Query, State};
        use axum::http::{HeaderMap, StatusCode};
        let (scratch, root) = workspace();
        let bytes = b"RIFF\x24\x00\x00\x00WAVEfmt ";
        std::fs::write(root.join("out/sample.wav"), bytes).unwrap();
        std::fs::write(scratch.path().join("outside.wav"), bytes).unwrap();
        let state = test_state("admin", vec![test_device("d1", "token")]);
        state
            .message_images
            .remember_root("agent-audio", root.to_str());
        let query = || {
            Query(AudioAssetQuery {
                uri: "out/sample.wav".into(),
            })
        };
        assert_eq!(
            audio_asset(
                State(state.clone()),
                RoutePath("agent-audio".into()),
                query(),
                HeaderMap::new()
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );
        let response = audio_asset(
            State(state.clone()),
            RoutePath("agent-audio".into()),
            query(),
            bearer_headers("token"),
        )
        .await
        .unwrap();
        let asset = &response.0["data"]["asset"];
        assert_eq!(asset["kind"], "audio");
        assert_eq!(asset["mime"], "audio/wav");
        let id = asset["id"].as_str().unwrap();
        let content = asset_content(
            State(state.clone()),
            RoutePath(id.to_owned()),
            bearer_headers("token"),
        )
        .await
        .unwrap();
        assert_eq!(
            axum::body::to_bytes(content.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            bytes
        );
        for uri in [
            "../outside.wav",
            "https://example.invalid/audio.wav",
            "out/flow.png",
        ] {
            assert_eq!(
                audio_asset(
                    State(state.clone()),
                    RoutePath("agent-audio".into()),
                    Query(AudioAssetQuery { uri: uri.into() }),
                    bearer_headers("token")
                )
                .await
                .unwrap_err()
                .0,
                StatusCode::NOT_FOUND
            );
        }
        #[cfg(unix)]
        {
            std::fs::remove_file(root.join("out/sample.wav")).unwrap();
            std::os::unix::fs::symlink(
                scratch.path().join("outside.wav"),
                root.join("out/sample.wav"),
            )
            .unwrap();
            assert_eq!(
                asset_content(
                    State(state),
                    RoutePath(id.to_owned()),
                    bearer_headers("token")
                )
                .await
                .unwrap_err()
                .0,
                StatusCode::NOT_FOUND
            );
        }
    }

    #[tokio::test]
    async fn file_outputs_resolve_and_recheck_the_selected_fence_on_download() {
        use crate::platform::assets::{asset_content, asset_download};
        use crate::{bearer_headers, test_device, test_state};
        use axum::extract::{Path as RoutePath, Query, State};
        use axum::http::{HeaderMap, StatusCode};
        let (scratch, root) = workspace();
        let video = b"\x00\x00\x00\x10ftypisom\x00\x00\x00\x00";
        let binary = b"\x00\xff\x00\xff";
        std::fs::write(root.join("out/clip.mp4"), video).unwrap();
        std::fs::write(root.join("out/archive.bin"), binary).unwrap();
        std::fs::write(scratch.path().join("outside.bin"), binary).unwrap();
        let state = test_state("admin", vec![test_device("d1", "token")]);
        state
            .message_images
            .remember_root("agent-files", root.to_str());
        assert_eq!(
            file_asset(
                State(state.clone()),
                RoutePath("agent-files".into()),
                Query(AudioAssetQuery {
                    uri: "out/archive.bin".into()
                }),
                HeaderMap::new(),
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );
        for (uri, kind, bytes) in [
            ("out/clip.mp4", "video", video.as_slice()),
            ("out/archive.bin", "binary", binary.as_slice()),
        ] {
            let response = file_asset(
                State(state.clone()),
                RoutePath("agent-files".into()),
                Query(AudioAssetQuery { uri: uri.into() }),
                bearer_headers("token"),
            )
            .await
            .unwrap();
            assert_eq!(response.0["data"]["asset"]["kind"], kind);
            let id = response.0["data"]["asset"]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            assert_eq!(
                asset_download(
                    State(state.clone()),
                    RoutePath(id.clone()),
                    HeaderMap::new()
                )
                .await
                .unwrap_err()
                .0,
                StatusCode::UNAUTHORIZED
            );
            let download = asset_download(
                State(state.clone()),
                RoutePath(id.clone()),
                bearer_headers("token"),
            )
            .await
            .unwrap();
            assert!(download.headers()["content-disposition"]
                .to_str()
                .unwrap()
                .starts_with("attachment;"));
            assert_eq!(
                axum::body::to_bytes(download.into_body(), 1024)
                    .await
                    .unwrap()
                    .as_ref(),
                bytes
            );
            if kind == "binary" {
                assert_eq!(
                    asset_content(
                        State(state.clone()),
                        RoutePath(id.clone()),
                        bearer_headers("token")
                    )
                    .await
                    .unwrap()
                    .status(),
                    StatusCode::UNSUPPORTED_MEDIA_TYPE
                );
            }
            #[cfg(unix)]
            {
                std::fs::remove_file(root.join(uri)).unwrap();
                std::os::unix::fs::symlink(scratch.path().join("outside.bin"), root.join(uri))
                    .unwrap();
                assert_eq!(
                    asset_download(State(state.clone()), RoutePath(id), bearer_headers("token"))
                        .await
                        .unwrap_err()
                        .0,
                    StatusCode::NOT_FOUND
                );
            }
        }
        assert_eq!(
            file_asset(
                State(state.clone()),
                RoutePath("agent-files".into()),
                Query(AudioAssetQuery {
                    uri: "https://example.invalid/archive.bin".into()
                }),
                bearer_headers("token")
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND
        );
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[test]
    fn explicit_file_opens_account_artifacts_without_widening_passive_discovery() {
        let (scratch, session) = workspace();
        let home = scratch.path().join("home");
        let desktop = home.join("Desktop");
        let generated = scratch.path().join("generated");
        let cache = scratch.path().join("cache");
        for directory in [&desktop, &generated, &cache] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let outside = scratch.path().join("private.md");
        std::fs::write(&outside, "not authorized").unwrap();
        let fences = vec![session.clone(), std::fs::canonicalize(&generated).unwrap()];
        for (path, fence) in [
            (desktop.join("report.md"), home.clone()),
            (session.join("report.md"), session.clone()),
            (generated.join("image.png"), generated.clone()),
            (cache.join("preview.png"), cache.clone()),
        ] {
            std::fs::write(&path, "fixture").unwrap();
            for source in [
                path.to_string_lossy().into_owned(),
                format!("file://{}", path.display()),
            ] {
                assert_eq!(
                    explicit_file(&source, fences.clone(), Some(&home), [cache.clone()]),
                    Some((
                        std::fs::canonicalize(&path).unwrap(),
                        std::fs::canonicalize(&fence).unwrap()
                    ))
                );
            }
        }
        let desktop_file = desktop.join("report.md");
        assert!(hosted_file(desktop_file.to_str().unwrap(), &session).is_none());
        assert!(explicit_file(
            outside.to_str().unwrap(),
            fences.clone(),
            Some(&home),
            [PathBuf::from("/"), scratch.path().to_path_buf()]
        )
        .is_none());
        #[cfg(unix)]
        {
            let link = desktop.join("escape.md");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(explicit_file(
                link.to_str().unwrap(),
                fences.clone(),
                Some(&home),
                [cache.clone()]
            )
            .is_none());
            // A file replaced after resolution is rechecked against its
            // selected home fence before any original or derivative read.
            std::fs::remove_file(&desktop_file).unwrap();
            std::os::unix::fs::symlink(&outside, &desktop_file).unwrap();
            assert!(originals::open_fenced(&desktop_file, &home).is_err());
        }
    }

    static SCRATCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend([8, 6, 0, 0, 0]);
        bytes
    }

    /// A scratch directory holding a `work` root, an image outside it, and the
    /// canonical root. Removed when dropped.
    fn workspace() -> (Scratch, PathBuf) {
        let dir = Scratch(std::env::temp_dir().join(format!(
            "muqun-message-images-{}-{}",
            std::process::id(),
            SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        std::fs::create_dir_all(dir.path()).unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("work");
        std::fs::create_dir_all(root.join("out")).unwrap();
        std::fs::create_dir_all(root.join("图 表")).unwrap();
        std::fs::write(root.join("out/flow.png"), png(640, 480)).unwrap();
        std::fs::write(root.join("图 表/深色 流程.png"), png(10, 20)).unwrap();
        std::fs::write(root.join("notes.md"), "# not an image\n").unwrap();
        std::fs::write(dir.path().join("outside.png"), png(1, 1)).unwrap();
        (dir, root)
    }

    fn item(text: &str) -> TimelineItem {
        TimelineItem {
            id: "m1:t0".into(),
            message_id: "m1".into(),
            role: crate::agents::domain::TimelineRole::Assistant,
            part: AgentPart::Text { text: text.into() },
            seq: 1,
            updated_ms: 0,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    fn attached(root: &Path, text: &str) -> Vec<MessageImageAsset> {
        let images = MessageImages::default();
        let mut items = vec![item(text)];
        images.attach(root, &mut items);
        items.remove(0).image_assets.unwrap_or_default()
    }

    #[test]
    fn user_egress_hides_discovery_and_retains_uploaded_attachments() {
        let briefing = crate::mcp::inject::DISCOVERY_BRIEFING;
        let upload = "/tmp/muqun-gateway/uploads/7069c1ad-7691-4221-a7e3-0c0c3f02e737.jpg";
        let plain = format!("hello\n\n<muqun-tools>\n{briefing}\n</muqun-tools>");
        let photo = format!("{plain}\n\nAttached files (on this host):\n- {upload}\n");
        let mut rows = vec![item(&plain), item(&photo), item(&plain)];
        rows[0].role = TimelineRole::User;
        rows[1].role = TimelineRole::User;
        promote_uploaded_attachment_suffix(&mut rows);
        for row in &rows[..2] {
            assert!(matches!(&row.part, AgentPart::Text { text } if text == "hello"));
        }
        assert!(rows[0].attachments.is_none());
        assert_eq!(
            rows[1].attachments.as_deref(),
            Some(&[upload.to_string()][..])
        );
        assert!(matches!(&rows[2].part, AgentPart::Text { text } if text == &plain));
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[tokio::test]
    async fn bare_file_image_passes_the_attachment_gate_without_changing_text() {
        let (_scratch, root) = workspace();
        let state = crate::test_state("admin", vec![]);
        let flow = root.join("out/flow.png");
        let uri = format!("file://{}", flow.display());
        for text in [&uri, &format!("Saved to: {uri}")] {
            let mut items = vec![item(text)];
            attach_to_items(&state, "bare-image", root.to_str(), &mut items).await;
            let assets = items[0]
                .image_assets
                .as_ref()
                .expect("bare file image asset");
            assert_eq!(assets.len(), 1);
            assert_eq!(assets[0].src, uri);
            assert_eq!(assets[0].asset_id, asset_id(&flow));
            assert_eq!(assets[0].mime, "image/png");
            assert_eq!((assets[0].width, assets[0].height), (Some(640), Some(480)));
            assert!(matches!(&items[0].part, AgentPart::Text { text: t } if t == text));
            let served = state.message_images.served(&assets[0].asset_id).unwrap();
            assert_eq!(served.path, flow);
            assert_eq!(served.root, root);
        }
        for (text, expected) in [
            ("![flow](out/flow.png)", true),
            ("<IMG SRC='out/flow.png'>", true),
            ("`![flow](out/flow.png)`", false),
            ("```md\n![flow](out/flow.png)\n```", false),
            ("ordinary prose and out/flow.png", false),
            ("https://example.invalid/flow.png", false),
        ] {
            let mut items = vec![item(text)];
            attach_to_items(&state, "bare-image", root.to_str(), &mut items).await;
            assert_eq!(items[0].image_assets.is_some(), expected, "{text}");
        }
    }

    #[test]
    fn finds_markdown_and_html_sources_outside_code() {
        let text = "intro ![a](./x.png) and ![b c](<my file.png> \"title\")\n\
            ![t](p.png 'single') `![no](code.png)` <img alt=x src=\"h.png\"/>\n\
            ```md\n![no](fenced.png)\n```\n\
            [![linked](inner.png)](https://example.com) ![d](dir/(1).png)\n\
            \\![escaped](no.png) ![a](./x.png) <IMG SRC='upper.png'>";
        assert_eq!(
            image_sources(text),
            [
                "./x.png",
                "my file.png",
                "p.png",
                "h.png",
                "inner.png",
                "dir/(1).png",
                "upper.png"
            ]
        );
    }

    #[tokio::test]
    async fn bare_file_uris_in_code_do_not_register_assets() {
        let (_scratch, root) = workspace();
        let uri = format!("file://{}", root.join("notes.md").display());
        for text in [
            format!("`{uri}`"),
            format!("``{uri}``"),
            format!("```text\n{uri}\n```"),
            format!("~~~\n{uri}\n~~~"),
            format!("```\n![flow](out/flow.png) {uri}\n```"),
        ] {
            let state = crate::test_state("admin", vec![]);
            let mut items = vec![item(&text)];
            attach_to_items(&state, "code-files", root.to_str(), &mut items).await;
            assert!(items[0].image_assets.is_none(), "{text}");
            assert!(state
                .message_images
                .served(&asset_id(&root.join("notes.md")))
                .is_none());
        }
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[tokio::test]
    async fn prose_uri_boundaries_preserve_parentheses_and_percent_escapes() {
        let (scratch, root) = workspace();
        std::fs::write(root.join("out/plot(1).png"), png(12, 34)).unwrap();
        let flow = format!("file://{}", root.join("out/flow.png").display());
        let plot = format!("file://{}", root.join("out/plot(1).png").display());
        let escaped = plot.replace('(', "%28").replace(')', "%29");
        let cjk =
            format!("file://{}", root.join("图 表/深色 流程.png").display()).replace(' ', "%20");
        let state = crate::test_state("admin", vec![]);
        for (text, expected) in [
            (plot.clone(), plot.clone()),
            (format!("Saved to: ({plot})."), plot.clone()),
            (format!("Saved to: {flow}."), flow.clone()),
            (format!("图片：{flow}。"), flow.clone()),
            (format!("图片：{flow}，完成。"), flow.clone()),
            (format!("Saved to: <{escaped}>."), escaped.clone()),
            (format!("图片：{cjk}。"), cjk.clone()),
        ] {
            let mut items = vec![item(&text)];
            attach_to_items(&state, "uri-boundaries", root.to_str(), &mut items).await;
            let assets = items[0].image_assets.as_ref().expect("prose URI asset");
            assert_eq!(assets.len(), 1, "{text}");
            assert_eq!(assets[0].src, expected, "{text}");
            assert_eq!(assets[0].mime, "image/png");
            assert!(matches!(&items[0].part, AgentPart::Text { text: t } if t == &text));
        }
        for uri in [
            format!("file://{}/%2e%2e/outside.png。", root.display()),
            format!("file://{}。", scratch.path().join("outside.png").display()),
            format!("{flow}%ZZ。"),
            "file://example.invalid/flow.png。".into(),
        ] {
            let mut items = vec![item(&uri)];
            attach_to_items(&state, "uri-boundaries", root.to_str(), &mut items).await;
            assert!(items[0].image_assets.is_none(), "{uri}");
        }
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[test]
    fn relative_absolute_and_file_urls_resolve_inside_the_root() {
        let (_dir, root) = workspace();
        let flow = root.join("out/flow.png");
        let absolute = flow.to_string_lossy().into_owned();
        assert_eq!(
            resolve_image_path("out/flow.png", &root),
            Some(flow.clone())
        );
        assert_eq!(
            resolve_image_path("./out/flow.png", &root),
            Some(flow.clone())
        );
        assert_eq!(resolve_image_path(&absolute, &root), Some(flow.clone()));
        assert_eq!(
            resolve_image_path(&format!("file://{absolute}"), &root),
            Some(flow.clone())
        );
        assert_eq!(
            resolve_image_path(&format!("FILE://localhost{absolute}"), &root),
            Some(flow)
        );
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[test]
    fn spaces_and_cjk_resolve_raw_or_percent_encoded() {
        let (_dir, root) = workspace();
        let cjk = root.join("图 表/深色 流程.png");
        assert_eq!(
            resolve_image_path("图 表/深色 流程.png", &root),
            Some(cjk.clone())
        );
        assert_eq!(
            resolve_image_path(
                "%E5%9B%BE%20%E8%A1%A8/%E6%B7%B1%E8%89%B2%20%E6%B5%81%E7%A8%8B.png",
                &root
            ),
            Some(cjk.clone())
        );
        let url = format!("file://{}", cjk.to_string_lossy().replace(' ', "%20"));
        assert_eq!(resolve_image_path(&url, &root), Some(cjk));
    }

    #[test]
    fn nothing_outside_the_root_or_off_host_resolves() {
        let (dir, root) = workspace();
        let outside = dir.path().join("outside.png");
        assert_eq!(resolve_image_path("../outside.png", &root), None);
        assert_eq!(resolve_image_path("out/../../outside.png", &root), None);
        assert_eq!(resolve_image_path(&outside.to_string_lossy(), &root), None);
        assert_eq!(resolve_image_path("/etc/hostname", &root), None);
        assert_eq!(resolve_image_path("out", &root), None);
        assert_eq!(resolve_image_path(".", &root), None);
        for off_host in [
            "https://example.com/out/flow.png",
            "http://example.com/x.png",
            "data:image/png;base64,iVBORw0KGgo=",
            "//example.com/out/flow.png",
            "/api/assets/as_0123/content",
        ] {
            assert_eq!(resolve_image_path(off_host, &root), None, "{off_host}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("escape.png")).unwrap();
            assert_eq!(resolve_image_path("escape.png", &root), None);
        }
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[test]
    fn a_text_part_gets_a_map_of_what_it_can_serve() {
        let (_dir, root) = workspace();
        let flow = root.join("out/flow.png");
        let text = format!(
            "![flow](./out/flow.png \"Flow\")\n![abs](file://{})\n![web](https://x.test/a.png)\n\
             ![md](notes.md) ![gone](missing.png) ![out](../outside.png)\n<img src=\"out/flow.png\">",
            flow.display()
        );
        let assets = attached(&root, &text);
        let id = asset_id(&flow);
        assert_eq!(
            assets
                .iter()
                .map(|asset| asset.src.as_str())
                .collect::<Vec<_>>(),
            [
                "./out/flow.png",
                &format!("file://{}", flow.display()),
                "notes.md",
                "out/flow.png",
            ]
        );
        // Local file outputs are now mapped too, not just image files.
        let notes = &assets[2];
        let notes_id = asset_id(&root.join("notes.md"));
        assert_eq!(notes.asset_id, notes_id);
        assert_eq!(notes.url, format!("/api/assets/{notes_id}/content"));
        assert_eq!(notes.mime, "text/markdown; charset=utf-8");
        assert_eq!((notes.width, notes.height), (None, None));
        for asset in assets.iter().filter(|asset| asset.src != "notes.md") {
            assert_eq!(asset.asset_id, id);
            assert_eq!(asset.url, format!("/api/assets/{id}/content"));
            assert_eq!(asset.mime, "image/png");
            assert_eq!((asset.width, asset.height), (Some(640), Some(480)));
        }
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[tokio::test]
    async fn prose_file_outputs_are_fenced_authenticated_and_rechecked_on_download() {
        use crate::platform::assets::asset_download;
        use crate::{bearer_headers, test_device, test_state};
        use axum::extract::{Path as RoutePath, State};
        use axum::http::{HeaderMap, StatusCode};

        let (scratch, root) = workspace();
        let notes = root.join("notes.md");
        let uri = format!("file://{}", notes.display());
        let outside = scratch.path().join("outside.png");
        let state = test_state("admin", vec![test_device("d1", "token")]);
        let text = format!(
            "Saved to: {uri}\nAgain: {uri}\nOutside: file://{}\n\
             Traversal: file://{}/../outside.png\nDirectory: file://{}\n\
             Remote: file://example.invalid/notes.md\n\
             Missing: file://{}/missing.md\nMalformed: {uri}%ZZ",
            outside.display(),
            root.display(),
            root.display(),
            root.display(),
        );
        let mut items = vec![item(&text)];
        attach_to_items(&state, "prose-files", root.to_str(), &mut items).await;
        let assets = items[0].image_assets.as_ref().unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].src, uri);
        assert_eq!(assets[0].mime, "text/markdown; charset=utf-8");
        assert_eq!((assets[0].width, assets[0].height), (None, None));
        let id = assets[0].asset_id.clone();
        let served = state.message_images.served(&id).unwrap();
        assert_eq!(served.path, notes);
        assert_eq!(served.root, root);
        assert!(state.message_images.served(&asset_id(&outside)).is_none());
        assert_eq!(
            asset_download(
                State(state.clone()),
                RoutePath(id.clone()),
                HeaderMap::new()
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );
        let response = asset_download(
            State(state.clone()),
            RoutePath(id.clone()),
            bearer_headers("token"),
        )
        .await
        .unwrap();
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"# not an image\n"
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(&notes).unwrap();
            std::os::unix::fs::symlink(&outside, &notes).unwrap();
            assert!(attached(&root, &uri).is_empty());
            assert_eq!(
                asset_download(State(state), RoutePath(id), bearer_headers("token"))
                    .await
                    .unwrap_err()
                    .0,
                StatusCode::NOT_FOUND
            );
        }
    }

    #[test]
    fn served_images_are_remembered_with_their_root_and_text_is_untouched() {
        let (_dir, root) = workspace();
        let images = MessageImages::default();
        let text = "see ![flow](out/flow.png)";
        let mut items = vec![item(text), item("no images here")];
        images.attach(&root, &mut items);
        assert!(matches!(&items[0].part, AgentPart::Text { text: t } if t == text));
        assert!(items[1].image_assets.is_none());
        let id = &items[0].image_assets.as_ref().unwrap()[0].asset_id;
        let served = images.served(id).unwrap();
        assert_eq!(served.path, root.join("out/flow.png"));
        assert_eq!(served.root, root);
        // Serialised as an optional field next to `attachments`.
        let wire = serde_json::to_value(&items[0]).unwrap();
        assert_eq!(wire["image_assets"][0]["src"], "out/flow.png");
        assert!(serde_json::to_value(&items[1])
            .unwrap()
            .get("image_assets")
            .is_none());
    }

    #[test]
    fn already_rewritten_urls_are_left_alone() {
        let (_dir, root) = workspace();
        let id = asset_id(&root.join("out/flow.png"));
        assert!(attached(&root, &format!("![x](/api/assets/{id}/content)")).is_empty());
    }

    #[test]
    fn the_filesystem_root_is_not_a_fence() {
        assert_eq!(image_root("/"), None);
        assert_eq!(image_root("/definitely/not/here"), None);
    }

    #[test]
    fn dimensions_come_from_the_header() {
        assert_eq!(image_dimensions(&png(3, 4)), Some((3, 4)));
        assert_eq!(image_dimensions(b"GIF89a\x05\x00\x07\x00"), Some((5, 7)));
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x11, 0x08, 0x00,
            0x20, 0x00, 0x40, 0x03, 0, 0, 0, 0,
        ];
        assert_eq!(image_dimensions(&jpeg), Some((64, 32)));
        assert_eq!(image_dimensions(b"not an image"), None);
    }

    #[test]
    fn desktop_resolve_finds_session_and_absolute_paths() {
        let (_dir, root) = workspace();
        let flow = root.join("out/flow.png");
        assert_eq!(
            resolve_host_media("./out/flow.png", root.to_str()),
            Some(flow.clone())
        );
        assert_eq!(
            resolve_host_media(flow.to_str().unwrap(), None),
            Some(std::fs::canonicalize(&flow).unwrap())
        );
        assert_eq!(
            asset_id_from_api(&format!("/api/assets/{}/content", asset_id(&flow))),
            Some(asset_id(&flow))
        );
        assert_eq!(
            asset_id_from_api("/api/agent-images/ai_abc/thumbnail"),
            Some("ai_abc".into())
        );
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[test]
    fn markdown_inline_file_links_are_not_attached_as_prose_files() {
        let (_dir, root) = workspace();
        let notes = root.join("notes.md");
        let flow = root.join("out/flow.png");
        let notes_uri = format!("file://{}", notes.display());
        let flow_uri = format!("file://{}", flow.display());

        let linked_only = format!(
            "Updated [notes.md]({notes_uri}), [`notes.md`]({notes_uri}), and [notes](<{notes_uri}>)."
        );
        assert!(attached(&root, &linked_only).is_empty());

        let mixed =
            format!("See [`notes.md`]({notes_uri}) and ![flow]({flow_uri})\nSaved to: {notes_uri}");
        let assets = attached(&root, &mixed);
        assert_eq!(
            assets
                .iter()
                .map(|asset| asset.src.as_str())
                .collect::<Vec<_>>(),
            vec![flow_uri.as_str(), notes_uri.as_str()]
        );
    }

    #[cfg_attr(windows, ignore = "not yet ported to Windows; see docs/windows.md")]
    #[tokio::test]
    async fn bare_workspace_paths_in_plain_fences_and_prose_register_assets() {
        use crate::platform::assets::asset_download;
        use crate::{bearer_headers, test_device, test_state};
        use axum::extract::{Path as RoutePath, State};
        use axum::http::StatusCode;

        let (scratch, root) = workspace();
        let docs = root.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let doc_a = docs.join("order-flow-platform-managed.md");
        let doc_b = docs.join("order-flow-hupun-erp.md");
        std::fs::write(&doc_a, "# Platform managed\n").unwrap();
        std::fs::write(&doc_b, "# Hupun ERP\n").unwrap();
        let notes = root.join("notes.md");
        let outside = scratch.path().join("outside.png");

        // Exact pattern agents emit when asked for file paths: plain unlabeled
        // fenced blocks containing one absolute workspace path per line, plus
        // bare paths in prose.
        let text = format!(
            "第一对：\n\n```\n{}\n{}\n```\n\n备注：{}。\n",
            doc_a.display(),
            doc_b.display(),
            notes.display(),
        );
        let state = test_state("admin", vec![test_device("d1", "token")]);
        let mut items = vec![item(&text)];
        attach_to_items(&state, "bare-workspace-files", root.to_str(), &mut items).await;
        let assets = items[0]
            .image_assets
            .as_ref()
            .expect("bare workspace file assets");
        assert_eq!(
            assets.iter().map(|a| a.src.as_str()).collect::<Vec<_>>(),
            vec![
                notes.to_string_lossy().as_ref(),
                doc_a.to_string_lossy().as_ref(),
                doc_b.to_string_lossy().as_ref(),
            ]
        );
        for asset in assets {
            assert_eq!(asset.mime, "text/markdown; charset=utf-8");
            assert!(asset.download_url.is_some());
        }
        let response = asset_download(
            State(state.clone()),
            RoutePath(assets[1].asset_id.clone()),
            bearer_headers("token"),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .as_ref(),
            b"# Platform managed\n"
        );

        // In-process Desktop `enrich_timeline` gets the same file assets.
        let mut desktop_items = vec![item(&text)];
        enrich_timeline("bare-desktop", root.to_str(), &mut desktop_items);
        let desktop_assets = desktop_items[0]
            .image_assets
            .as_ref()
            .expect("desktop bare workspace file assets");
        assert_eq!(desktop_assets.len(), 3);

        // Inline code, language-tagged code fences, mixed non-path fences,
        // markdown links, missing files, directories, and outside paths must
        // NOT register as bare workspace assets.
        for ignored in [
            format!("`{}`", notes.display()),
            format!("```rust\n{}\n```", notes.display()),
            format!("```sh\n{}\n```", notes.display()),
            format!("```\n{}\necho hello\n```", notes.display()),
            format!("[notes]({})", notes.display()),
            format!("[notes](<{}>)", notes.display()),
            format!("```\n{}\n```", outside.display()),
            format!("```\n{}/../outside.png\n```", root.display()),
            format!("```\n{}\n```", root.join("out").display()),
            format!("```\n{}/missing.md\n```", root.display()),
        ] {
            let mut items = vec![item(&ignored)];
            attach_to_items(&state, "bare-ignored", root.to_str(), &mut items).await;
            assert!(items[0].image_assets.is_none(), "{ignored}");
        }
    }
}
