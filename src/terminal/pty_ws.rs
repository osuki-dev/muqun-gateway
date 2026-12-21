//! `GET /api/pty/ws`: interactive remote PTY WebSocket for paired Desktop/App devices.
//!
//! Spawns the host owner's login shell inside a real pseudo-terminal (`openpty`)
//! and bridges raw terminal I/O and resize events over a WebSocket using the
//! same paired-device authentication and E2EE v2 per-frame sealing (`FrameCodec`)
//! as `GET /api/ws`.
//!
//! The kept-terminal (`herdr-core`) path is Unix-only; ephemeral interactive
//! PTYs run via `openpty` on Unix and ConPTY (`CreatePseudoConsole`) on Windows.
#![cfg_attr(not(any(unix, windows)), allow(dead_code))]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    extract::{
        ws::{
            close_code, rejection::WebSocketUpgradeRejection, CloseFrame, Message, WebSocket,
            WebSocketUpgrade,
        },
        Extension, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
#[cfg(any(unix, windows))]
use base64::Engine as _;
use serde::Deserialize;
use serde_json::json;
#[cfg(any(unix, windows))]
use tokio::sync::mpsc;

use crate::agents::ws_routes::FrameCodec;
use crate::{api_error, require_device, AppState, EncryptedStreamContext};
#[cfg(any(unix, windows))]
use crate::{still_paired, STREAM_DEVICE_RECHECK_INTERVAL};

pub const PTY_WS_PATH: &str = "/api/pty/ws";
pub const PTY_WS_PROTOCOL: u64 = 1;

/// Largest inbound client frame (covers large pastes encoded as base64 JSON).
const MAX_INBOUND_FRAME_BYTES: usize = 256 * 1024;
/// Raw bytes read from the PTY per outbound frame.
const PTY_READ_CHUNK: usize = 32 * 1024;
/// Bounded back-pressure queue between PTY reader thread and WS writer.
const PTY_OUTPUT_QUEUE: usize = 64;
/// Bounded queue between WS reader and PTY writer thread.
const PTY_INPUT_QUEUE: usize = 256;
/// Max concurrent interactive PTYs per paired device.
const MAX_PTYS_PER_DEVICE: usize = 16;
/// Max concurrent interactive PTYs across all devices.
const MAX_PTYS_TOTAL: usize = 32;
/// How long to wait for final PTY output after the shell exits.
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(150);
/// Server heartbeat interval.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
/// Outbound WebSocket frame write timeout.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Default)]
pub(crate) struct PtyRegistry {
    active: Mutex<PtyCounts>,
}

#[derive(Debug, Default)]
struct PtyCounts {
    total: usize,
    per_device: HashMap<String, usize>,
}

pub(crate) struct PtySlot {
    registry: Arc<PtyRegistry>,
    device_id: String,
}

impl Drop for PtySlot {
    fn drop(&mut self) {
        let mut counts = self
            .registry
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        counts.total = counts.total.saturating_sub(1);
        if let Some(n) = counts.per_device.get_mut(&self.device_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.per_device.remove(&self.device_id);
            }
        }
    }
}

impl PtyRegistry {
    /// Return the number of currently active interactive PTY sessions.
    pub(crate) fn active_count(&self) -> usize {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .total
    }

    pub(crate) fn admit(self: &Arc<Self>, device_id: &str) -> Option<PtySlot> {
        let mut counts = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if counts.total >= MAX_PTYS_TOTAL {
            return None;
        }
        let dev = counts.per_device.get(device_id).copied().unwrap_or(0);
        if dev >= MAX_PTYS_PER_DEVICE {
            return None;
        }
        counts.total += 1;
        *counts.per_device.entry(device_id.to_owned()).or_insert(0) += 1;
        Some(PtySlot {
            registry: self.clone(),
            device_id: device_id.to_owned(),
        })
    }
}

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router.route(PTY_WS_PATH, get(upgrade))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WinSize {
    cols: u16,
    rows: u16,
    px_w: u16,
    px_h: u16,
}

impl WinSize {
    fn clamped(cols: u16, rows: u16, px_w: u16, px_h: u16) -> Self {
        Self {
            cols: cols.clamp(1, 512),
            rows: rows.clamp(1, 512),
            px_w,
            px_h,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PtyExit {
    Code(i32),
    #[cfg_attr(not(unix), allow(dead_code))]
    Signal(i32),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ClientMsg {
    Open {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default = "default_cols")]
        cols: u16,
        #[serde(default = "default_rows")]
        rows: u16,
        #[serde(default)]
        px_w: u16,
        #[serde(default)]
        px_h: u16,
        /// Optional existing `herdr-core` terminal id (e.g. `"t1"`) to reattach to.
        #[serde(default)]
        terminal_id: Option<String>,
        /// `true` asks for a kept herdr-core terminal that outlives this
        /// connection. Absent or `false`: the ephemeral PTY this route has
        /// always opened, ended when the connection closes.
        #[serde(default)]
        persistent: Option<bool>,
        /// Scrollback lines to replay on attach (main screen).
        #[serde(default)]
        history: Option<usize>,
        /// A new kept terminal's `origin` (`kept::origin_or`) and label.
        #[serde(default)]
        origin: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    Input {
        data: String,
    },
    AutomaticInput {
        data: String,
    },
    Resize {
        cols: u16,
        rows: u16,
        #[serde(default)]
        px_w: u16,
        #[serde(default)]
        px_h: u16,
    },
    Focus {
        #[cfg_attr(not(unix), allow(dead_code))]
        focused: bool,
    },
    Ping,
    Close {
        /// When true, terminate the underlying persistent terminal instead of
        /// only detaching this viewer.
        #[serde(default)]
        #[cfg_attr(not(unix), allow(dead_code))]
        kill: bool,
    },
}

#[derive(Debug, Clone)]
struct OpenRequest {
    cwd: PathBuf,
    size: WinSize,
    terminal_id: Option<String>,
    persistent: bool,
    #[cfg_attr(not(unix), allow(dead_code))]
    history: Option<usize>,
    #[cfg_attr(not(unix), allow(dead_code))]
    origin: Option<String>,
    #[cfg_attr(not(unix), allow(dead_code))]
    label: Option<String>,
}

fn default_cols() -> u16 {
    80
}

fn default_rows() -> u16 {
    24
}

pub(crate) fn resolve_cwd(requested: Option<&str>) -> PathBuf {
    let fallback = || {
        dirs::home_dir().unwrap_or_else(|| {
            if cfg!(windows) {
                PathBuf::from(r"C:\")
            } else {
                PathBuf::from("/")
            }
        })
    };
    let Some(raw) = requested.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback();
    };
    if raw.len() > 4096 || raw.chars().any(char::is_control) {
        return fallback();
    }
    let path = if raw == "~" {
        fallback()
    } else if let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| cfg!(windows).then(|| raw.strip_prefix("~\\")).flatten())
    {
        fallback().join(rest)
    } else {
        PathBuf::from(raw)
    };
    if path.is_dir() {
        clean_verbatim_cwd(std::fs::canonicalize(&path).unwrap_or(path))
    } else {
        fallback()
    }
}

/// Strip Windows `\\?\X:\...` verbatim prefixes returned by `fs::canonicalize`
/// so shells like `cmd.exe` and PowerShell receive an ordinary drive path.
fn clean_verbatim_cwd(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(stripped) = text.strip_prefix(r"\\?\") {
            let bytes = stripped.as_bytes();
            if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return PathBuf::from(stripped);
            }
        }
    }
    path
}

async fn upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    stream_crypto: Option<Extension<EncryptedStreamContext>>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if !cfg!(any(unix, windows)) {
        return api_error(
            StatusCode::NOT_IMPLEMENTED,
            "pty_unsupported",
            "remote PTY is not supported on this platform",
        )
        .into_response();
    }
    if let Err(refusal) = crate::platform::http::validate_ws_origin(&headers) {
        return refusal.into_response();
    }
    let device_id = match require_device(&state, &headers) {
        Ok(id) => id,
        Err(refusal) => return refusal.into_response(),
    };
    let Ok(upgrade) = upgrade else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "websocket_upgrade_required",
            "this route only answers a WebSocket upgrade",
        )
        .into_response();
    };
    let connection_id = uuid::Uuid::new_v4().to_string();
    let codec = match FrameCodec::for_context(
        stream_crypto.as_ref().map(|Extension(context)| context),
        &connection_id,
    ) {
        Ok(codec) => codec,
        Err(_) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "transport_key_unavailable",
                "encrypted transport is unavailable",
            )
            .into_response();
        }
    };
    let Some(slot) = state.pty_connections.admit(&device_id) else {
        return api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_ptys",
            "too many open remote terminals",
        )
        .into_response();
    };

    upgrade
        .max_message_size(MAX_INBOUND_FRAME_BYTES)
        .max_frame_size(MAX_INBOUND_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            run_pty_connection(state, socket, codec, device_id, connection_id, slot).await;
        })
}

async fn send_frame(
    socket: &mut WebSocket,
    codec: &mut FrameCodec,
    plaintext: &str,
) -> Result<(), ()> {
    let wire = codec.encode(plaintext).map_err(|_| ())?;
    tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(wire.into())))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

/// Send a close and finish the closing handshake: read (and drop) what the
/// client still sends until its close arrives, for at most 2 s. Dropping the
/// socket with unread input in its buffer resets the connection, and a reset
/// can cost the client the last frames it was sent (an `exit`).
async fn close_socket(socket: &mut WebSocket) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let close = socket.send(Message::Close(Some(CloseFrame {
        code: close_code::NORMAL,
        reason: "".into(),
    })));
    if !matches!(tokio::time::timeout_at(deadline, close).await, Ok(Ok(()))) {
        return;
    }
    while let Ok(Some(Ok(message))) = tokio::time::timeout_at(deadline, socket.recv()).await {
        if matches!(message, Message::Close(_)) {
            break;
        }
    }
}

async fn run_pty_connection(
    state: AppState,
    mut socket: WebSocket,
    mut codec: FrameCodec,
    device_id: String,
    connection_id: String,
    _slot: PtySlot,
) {
    let hello = json!({
        "t": "hello",
        "connection_id": connection_id,
        "protocol": PTY_WS_PROTOCOL,
    })
    .to_string();
    if send_frame(&mut socket, &mut codec, &hello).await.is_err() {
        return;
    }

    // Wait for the initial `open` frame within a single absolute 15 s deadline
    // so repeated `ping` frames cannot hold a PTY slot open indefinitely.
    let handshake_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let open_req = loop {
        let next = match tokio::time::timeout_at(handshake_deadline, socket.recv()).await {
            Ok(Some(Ok(msg))) => msg,
            _ => return,
        };
        let text = match next {
            Message::Text(t) => t.to_string(),
            Message::Ping(p) => {
                let _ = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Pong(p))).await;
                continue;
            }
            Message::Pong(_) => continue,
            Message::Close(_) => return,
            _ => continue,
        };
        let opened = match codec.decode(&text) {
            Ok(s) => s,
            Err(err) => {
                let _ = send_frame(
                    &mut socket,
                    &mut codec,
                    &json!({"t": "error", "code": err.code(), "message": "invalid frame"})
                        .to_string(),
                )
                .await;
                close_socket(&mut socket).await;
                return;
            }
        };
        match serde_json::from_str::<ClientMsg>(&opened) {
            Ok(ClientMsg::Open {
                cwd,
                cols,
                rows,
                px_w,
                px_h,
                terminal_id,
                persistent,
                history,
                origin,
                label,
            }) => {
                break OpenRequest {
                    cwd: resolve_cwd(cwd.as_deref()),
                    size: WinSize::clamped(cols, rows, px_w, px_h),
                    terminal_id: terminal_id
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    persistent: persistent == Some(true),
                    history,
                    origin,
                    label,
                }
            }
            Ok(ClientMsg::Ping) => {
                if send_frame(&mut socket, &mut codec, r#"{"t":"pong"}"#)
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Ok(ClientMsg::Close { .. }) => {
                close_socket(&mut socket).await;
                return;
            }
            _ => {
                let _ = send_frame(
                    &mut socket,
                    &mut codec,
                    &json!({"t": "error", "code": "open_required", "message": "first frame must be open"})
                        .to_string(),
                )
                .await;
                close_socket(&mut socket).await;
                return;
            }
        }
    };

    #[cfg(unix)]
    if open_req.persistent || open_req.terminal_id.is_some() {
        // Only an explicit request reaches herdr-core; everything else is the
        // ephemeral PTY this route has always opened.
        run_kept_pty(&state, &mut socket, &mut codec, &device_id, &open_req).await;
        return;
    }

    #[cfg(windows)]
    if open_req.persistent || open_req.terminal_id.is_some() {
        refuse(
            &mut socket,
            &mut codec,
            "persistent_unavailable",
            "kept terminals are not available on Windows",
        )
        .await;
        return;
    }

    #[cfg(any(unix, windows))]
    {
        run_ephemeral_pty(
            state,
            &mut socket,
            &mut codec,
            &device_id,
            open_req.cwd,
            open_req.size,
        )
        .await;
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (state, device_id, open_req);
        let _ = send_frame(
            &mut socket,
            &mut codec,
            &json!({"t": "error", "code": "pty_unsupported", "message": "unsupported platform"})
                .to_string(),
        )
        .await;
        close_socket(&mut socket).await;
    }
}

#[cfg(any(unix, windows))]
async fn refuse(socket: &mut WebSocket, codec: &mut FrameCodec, code: &str, message: &str) {
    let _ = send_frame(
        socket,
        codec,
        &json!({"t": "error", "code": code, "message": message}).to_string(),
    )
    .await;
    close_socket(socket).await;
}

#[cfg(unix)]
fn output_frame(payload: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
    json!({"t": "output", "data": encoded}).to_string()
}

/// `/api/pty/ws` on a kept herdr-core terminal: a new one (`persistent: true`)
/// or one of this device's own (`terminal_id`). Either fails with an `error`
/// frame and a close when it cannot be had -- never by opening some other
/// shell. Closing detaches; `close` with `kill: true` ends the terminal.
#[cfg(unix)]
async fn run_kept_pty(
    state: &AppState,
    socket: &mut WebSocket,
    codec: &mut FrameCodec,
    device_id: &str,
    open_req: &OpenRequest,
) {
    use crate::backend::herdr_core::{wire, AttachOptions, HcAttach, HcCloseReason, HcDisplay};
    use crate::terminal::kept::{self, KeptError, NewKept};

    if !still_paired(state, device_id) {
        refuse(
            socket,
            codec,
            "device_revoked",
            "device is no longer paired",
        )
        .await;
        return;
    }
    let (backend, _) = match kept::backend(&state.config).await {
        Ok(found) => found,
        Err(error) => {
            refuse(socket, codec, "persistent_unavailable", &error.message()).await;
            return;
        }
    };
    let size = open_req.size;
    let display = cell_size(size).map(|cell| HcDisplay {
        cell: Some(cell),
        ..HcDisplay::default()
    });
    let (terminal, reattach) = match &open_req.terminal_id {
        Some(id) => match kept::owned(&backend, device_id, id).await {
            Ok(terminal) => (terminal, true),
            Err(error) => {
                refuse(socket, codec, error.code(), &error.message()).await;
                return;
            }
        },
        None => match async {
            let origin = kept::origin_or(open_req.origin.as_deref(), kept::ORIGIN_PTY)?;
            let label = kept::label_checked(open_req.label.as_deref())?;
            kept::create(
                &backend,
                device_id,
                &origin,
                NewKept {
                    cwd: &open_req.cwd,
                    size: Some((size.cols, size.rows)),
                    label,
                    display: display.clone(),
                },
            )
            .await
        }
        .await
        {
            Ok(terminal) => (terminal, false),
            Err(
                error @ (KeptError::TooMany
                | KeptError::Unavailable(_)
                | KeptError::Foreign(_)
                | KeptError::Invalid(..)),
            ) => {
                refuse(socket, codec, error.code(), &error.message()).await;
                return;
            }
            Err(error) => {
                refuse(socket, codec, "pty_spawn_failed", &error.message()).await;
                return;
            }
        },
    };
    let history = open_req
        .history
        .map(|lines| lines.min(kept::MAX_ATTACH_HISTORY))
        .unwrap_or(if reattach { 2000 } else { 0 });
    let Some(hc_socket) = backend.socket() else {
        refuse(
            socket,
            codec,
            "persistent_unavailable",
            "the terminal service is not running",
        )
        .await;
        return;
    };
    let mut attach = match HcAttach::connect(
        hc_socket,
        &terminal.address,
        AttachOptions {
            cols: size.cols,
            rows: size.rows,
            history,
            display,
            resumed: false,
            observe: false,
        },
    )
    .await
    {
        Ok(attach) => attach,
        Err(error) => {
            tracing::warn!(
                "pty_ws: herdr-core attach to {} failed: {error}",
                terminal.address
            );
            if !reattach {
                let _ = backend.kill_and_remove(&terminal.address).await;
            }
            let error = KeptError::from(error);
            refuse(socket, codec, error.code(), &error.message()).await;
            return;
        }
    };

    let cwd = terminal
        .effective_cwd()
        .unwrap_or_else(|| open_req.cwd.clone());
    let opened = json!({
        "t": "opened",
        "cwd": cwd.to_string_lossy(),
        "terminal_id": terminal.address,
        "persistent": true,
    })
    .to_string();
    if send_frame(socket, codec, &opened).await.is_err() {
        let _ = attach.detach().await;
        return;
    }

    let channel = attach.channel;
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut recheck = tokio::time::interval(STREAM_DEVICE_RECHECK_INTERVAL);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await;
    let mut missed_pongs: u8 = 0;
    let mut kill_on_close = false;
    let mut ended = false;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if missed_pongs >= 2 {
                    break;
                }
                missed_pongs += 1;
                if tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Ping(Vec::new().into())))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            _ = recheck.tick() => {
                if !still_paired(state, device_id) {
                    let _ = send_frame(
                        socket,
                        codec,
                        &json!({"t": "error", "code": "device_revoked", "message": "device is no longer paired"})
                            .to_string(),
                    )
                    .await;
                    break;
                }
            }
            frame = attach.frames.recv() => match frame {
                Some(Ok((ch, wire::DATA, payload))) if ch == channel => {
                    if payload.is_empty() {
                        continue;
                    }
                    if send_frame(socket, codec, &output_frame(&payload)).await.is_err() {
                        break;
                    }
                    let consumed = u32::try_from(payload.len()).unwrap_or(u32::MAX);
                    if attach.send(wire::CREDIT, &consumed.to_le_bytes()).await.is_err() {
                        break;
                    }
                }
                Some(Ok((ch, wire::CLOSE, payload))) if ch == channel => {
                    // The terminal ended (also when it ends during the attach
                    // itself: those frames arrive here in order).
                    ended = true;
                    let exit = serde_json::from_slice::<HcCloseReason>(&payload)
                        .ok()
                        .map(|reason| match reason.signal {
                            Some(signal) => PtyExit::Signal(signal),
                            None => PtyExit::Code(reason.exit_code.unwrap_or(0)),
                        })
                        .unwrap_or(PtyExit::Code(0));
                    let _ = send_exit_frame(socket, codec, exit).await;
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => {
                    // herdr-core went away; the terminal may well still be
                    // running and can be reattached once it is back.
                    ended = true;
                    let _ = send_frame(
                        socket,
                        codec,
                        &json!({"t": "error", "code": "herdr_core_disconnected", "message": "the terminal service closed the stream"})
                            .to_string(),
                    )
                    .await;
                    break;
                }
            },
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else {
                    break;
                };
                missed_pongs = 0;
                match msg {
                    Message::Text(text) => {
                        let opened = match codec.decode(&text) {
                            Ok(s) => s,
                            Err(err) => {
                                let _ = send_frame(
                                    socket,
                                    codec,
                                    &json!({"t": "error", "code": err.code(), "message": "invalid frame"})
                                        .to_string(),
                                )
                                .await;
                                break;
                            }
                        };
                        let sent = match serde_json::from_str::<ClientMsg>(&opened) {
                            Ok(ClientMsg::Input { data }) => match decode_input(&data) {
                                Some(bytes) => attach.send(wire::DATA, &bytes).await,
                                None => Ok(()),
                            },
                            Ok(ClientMsg::AutomaticInput { data }) => match decode_input(&data) {
                                Some(bytes) => {
                                    let kind = if attach.automatic_input {
                                        wire::AUTOMATIC_INPUT
                                    } else {
                                        wire::DATA
                                    };
                                    attach.send(kind, &bytes).await
                                }
                                None => Ok(()),
                            },
                            Ok(ClientMsg::Resize { cols, rows, px_w, px_h }) => {
                                let size = WinSize::clamped(cols, rows, px_w, px_h);
                                match attach.send_resize(size.cols, size.rows).await {
                                    // herdr-core's RESIZE carries cells only; the
                                    // cell size in pixels travels as a display fact.
                                    Ok(()) => match cell_size(size) {
                                        Some(cell) => {
                                            let facts = HcDisplay { cell: Some(cell), ..HcDisplay::default() };
                                            attach
                                                .send(wire::FACTS, &serde_json::to_vec(&facts).unwrap_or_default())
                                                .await
                                        }
                                        None => Ok(()),
                                    },
                                    Err(error) => Err(error),
                                }
                            }
                            Ok(ClientMsg::Focus { focused }) => {
                                attach.send(wire::FOCUS, &[u8::from(focused)]).await
                            }
                            Ok(ClientMsg::Ping) => {
                                if send_frame(socket, codec, r#"{"t":"pong"}"#).await.is_err() {
                                    break;
                                }
                                Ok(())
                            }
                            Ok(ClientMsg::Close { kill }) => {
                                kill_on_close = kill;
                                break;
                            }
                            Ok(ClientMsg::Open { .. }) | Err(_) => Ok(()),
                        };
                        if sent.is_err() {
                            break;
                        }
                    }
                    Message::Ping(p) => {
                        if tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Pong(p)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Message::Pong(_) | Message::Binary(_) => {}
                    Message::Close(_) => break,
                }
            }
        }
    }

    if !ended {
        let _ = attach.detach().await;
    }
    if kill_on_close {
        if let Err(error) = backend.kill_and_remove(&terminal.address).await {
            tracing::warn!(
                "pty_ws: could not end kept terminal {}: {error}",
                terminal.address
            );
        }
    }
    close_socket(socket).await;
}

#[cfg(unix)]
fn decode_input(data: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()
        .filter(|bytes| !bytes.is_empty())
}

/// The cell size in pixels, when the client reported its pixel size.
#[cfg(unix)]
fn cell_size(size: WinSize) -> Option<[u32; 2]> {
    (size.px_w > 0 && size.px_h > 0).then(|| {
        [
            (u32::from(size.px_w) / u32::from(size.cols.max(1))).max(1),
            (u32::from(size.px_h) / u32::from(size.rows.max(1))).max(1),
        ]
    })
}

#[cfg(any(unix, windows))]
enum PtyWrite {
    Bytes(Vec<u8>),
    Resize(WinSize),
}

#[cfg(unix)]
use unix as os_pty;
#[cfg(windows)]
use windows as os_pty;

#[cfg(any(unix, windows))]
async fn run_ephemeral_pty(
    state: AppState,
    socket: &mut WebSocket,
    codec: &mut FrameCodec,
    device_id: &str,
    cwd: PathBuf,
    initial_size: WinSize,
) {
    if !still_paired(&state, device_id) {
        let _ = send_frame(
            socket,
            codec,
            &json!({"t": "error", "code": "device_revoked", "message": "device is no longer paired"})
                .to_string(),
        )
        .await;
        close_socket(socket).await;
        return;
    }
    let (exit_tx, mut exit_rx) = mpsc::channel::<PtyExit>(1);
    let (pty, _child) = match os_pty::spawn_shell(
        &cwd,
        initial_size,
        Box::new(move |exit| {
            let _ = exit_tx.blocking_send(exit);
        }),
    ) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = send_frame(
                socket,
                codec,
                &json!({"t": "error", "code": "pty_spawn_failed", "message": err.to_string()})
                    .to_string(),
            )
            .await;
            close_socket(socket).await;
            return;
        }
    };

    let mut reader = match pty.reader() {
        Ok(r) => r,
        Err(err) => {
            let _ = send_frame(
                socket,
                codec,
                &json!({"t": "error", "code": "pty_io_failed", "message": err.to_string()})
                    .to_string(),
            )
            .await;
            close_socket(socket).await;
            return;
        }
    };

    let opened = json!({
        "t": "opened",
        "cwd": cwd.to_string_lossy(),
    })
    .to_string();
    if send_frame(socket, codec, &opened).await.is_err() {
        return;
    }

    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(PTY_OUTPUT_QUEUE);
    let _read_thread = std::thread::Builder::new()
        .name("muqun-gw-pty-read".into())
        .spawn(move || {
            use std::io::Read as _;
            let mut buf = vec![0u8; PTY_READ_CHUNK];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                            #[cfg(windows)]
                            while matches!(reader.read(&mut buf), Ok(k) if k > 0) {}
                            return;
                        }
                    }
                }
            }
        });

    let (in_tx, mut in_rx) = mpsc::channel::<PtyWrite>(PTY_INPUT_QUEUE);
    let _write_thread = std::thread::Builder::new()
        .name("muqun-gw-pty-write".into())
        .spawn(move || {
            let mut pty = pty;
            while let Some(cmd) = in_rx.blocking_recv() {
                match cmd {
                    PtyWrite::Bytes(bytes) => {
                        if pty.write_all(&bytes).is_err() {
                            return;
                        }
                    }
                    PtyWrite::Resize(size) => pty.resize(size),
                }
            }
        });

    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;

    let mut recheck = tokio::time::interval(STREAM_DEVICE_RECHECK_INTERVAL);
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    recheck.tick().await;

    let mut missed_pongs: u8 = 0;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if missed_pongs >= 2 {
                    break;
                }
                missed_pongs += 1;
                if tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Ping(Vec::new().into())))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            _ = recheck.tick() => {
                if !still_paired(&state, device_id) {
                    let _ = send_frame(
                        socket,
                        codec,
                        &json!({"t": "error", "code": "device_revoked", "message": "device is no longer paired"})
                            .to_string(),
                    )
                    .await;
                    break;
                }
            }
            maybe_out = out_rx.recv() => {
                match maybe_out {
                    Some(chunk) => {
                        let encoded = base64::engine::general_purpose::STANDARD.encode(&chunk);
                        let frame = json!({"t": "output", "data": encoded}).to_string();
                        if send_frame(socket, codec, &frame).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        if let Ok(Some(exit)) =
                            tokio::time::timeout(EXIT_DRAIN_GRACE, exit_rx.recv()).await
                        {
                            let _ = send_exit_frame(socket, codec, exit).await;
                        }
                        break;
                    }
                }
            }
            maybe_exit = exit_rx.recv() => {
                if let Some(exit) = maybe_exit {
                    // Drain any remaining buffered output briefly before sending exit.
                    let deadline = tokio::time::Instant::now() + EXIT_DRAIN_GRACE;
                    while let Ok(Some(chunk)) = tokio::time::timeout_at(deadline, out_rx.recv()).await {
                        let encoded = base64::engine::general_purpose::STANDARD.encode(&chunk);
                        let frame = json!({"t": "output", "data": encoded}).to_string();
                        if send_frame(socket, codec, &frame).await.is_err() {
                            return;
                        }
                    }
                    let _ = send_exit_frame(socket, codec, exit).await;
                    break;
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(msg)) = incoming else {
                    break;
                };
                missed_pongs = 0;
                match msg {
                    Message::Text(text) => {
                        let opened = match codec.decode(&text) {
                            Ok(s) => s,
                            Err(err) => {
                                let _ = send_frame(
                                    socket,
                                    codec,
                                    &json!({"t": "error", "code": err.code(), "message": "invalid frame"})
                                        .to_string(),
                                )
                                .await;
                                break;
                            }
                        };
                        match serde_json::from_str::<ClientMsg>(&opened) {
                            Ok(ClientMsg::Input { data })
                            | Ok(ClientMsg::AutomaticInput { data }) => {
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                                    if !bytes.is_empty() && in_tx.send(PtyWrite::Bytes(bytes)).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            Ok(ClientMsg::Resize { cols, rows, px_w, px_h }) => {
                                let size = WinSize::clamped(cols, rows, px_w, px_h);
                                if in_tx.send(PtyWrite::Resize(size)).await.is_err() {
                                    break;
                                }
                            }
                            Ok(ClientMsg::Ping) => {
                                if send_frame(socket, codec, r#"{"t":"pong"}"#).await.is_err() {
                                    break;
                                }
                            }
                            Ok(ClientMsg::Close { .. }) => break,
                            Ok(ClientMsg::Open { .. }) | Ok(ClientMsg::Focus { .. }) | Err(_) => {}
                        }
                    }
                    Message::Ping(p) => {
                        if tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Pong(p)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break,
                    Message::Binary(_) => {}
                }
            }
        }
    }

    drop(in_tx);
    close_socket(socket).await;
}

#[cfg(any(unix, windows))]
async fn send_exit_frame(
    socket: &mut WebSocket,
    codec: &mut FrameCodec,
    exit: PtyExit,
) -> Result<(), ()> {
    let payload = match exit {
        PtyExit::Code(code) => json!({"t": "exit", "code": code}),
        PtyExit::Signal(signal) => json!({"t": "exit", "signal": signal}),
    };
    send_frame(socket, codec, &payload.to_string()).await
}

#[cfg(unix)]
mod unix {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    use super::{PtyExit, WinSize};

    pub(super) type OnExit = Box<dyn FnOnce(PtyExit) + Send>;

    fn user_shell() -> PathBuf {
        if let Some(shell) = std::env::var_os("SHELL").filter(|s| !s.is_empty()) {
            return shell.into();
        }
        // SAFETY: getpwuid returns a pointer into static storage or null; it is
        // read immediately on this thread.
        unsafe {
            let pw = libc::getpwuid(libc::getuid());
            if !pw.is_null() && !(*pw).pw_shell.is_null() {
                let shell = std::ffi::CStr::from_ptr((*pw).pw_shell);
                if let Ok(shell) = shell.to_str() {
                    if !shell.is_empty() {
                        return shell.into();
                    }
                }
            }
        }
        "/bin/sh".into()
    }

    fn winsize(size: WinSize) -> libc::winsize {
        libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: size.px_w,
            ws_ypixel: size.px_h,
        }
    }

    pub(super) struct Pty {
        master: File,
        _stop: io::PipeWriter,
        stopped: io::PipeReader,
    }

    pub(super) struct Reader {
        master: File,
        stopped: io::PipeReader,
    }

    impl Read for Reader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut fds = [
                libc::pollfd {
                    fd: self.master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.stopped.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                // SAFETY: poll reads and writes the two stack pollfds above.
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if fds[1].revents != 0 {
                    return Ok(0);
                }
                if fds[0].revents != 0 {
                    return self.master.read(buf);
                }
            }
        }
    }

    impl Pty {
        pub(super) fn reader(&self) -> io::Result<Reader> {
            Ok(Reader {
                master: self.master.try_clone()?,
                stopped: self.stopped.try_clone()?,
            })
        }

        pub(super) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.master.write_all(bytes)
        }

        pub(super) fn resize(&self, size: WinSize) {
            let ws = winsize(size);
            // SAFETY: TIOCSWINSZ reads one `winsize` from the pointer.
            unsafe {
                libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws);
            }
        }
    }

    pub(super) struct Child {
        pid: libc::pid_t,
        reaped: Arc<Mutex<bool>>,
    }

    impl Drop for Child {
        fn drop(&mut self) {
            let reaped = self.reaped.lock().unwrap_or_else(|e| e.into_inner());
            if !*reaped {
                let pid = self.pid;
                let flag = self.reaped.clone();
                // SAFETY: sending SIGHUP to our own unreaped child process group.
                unsafe {
                    libc::kill(-pid, libc::SIGHUP);
                    libc::kill(pid, libc::SIGHUP);
                }
                drop(reaped);
                // Escalate to SIGKILL after 2s if the shell ignores SIGHUP or is blocked,
                // preventing orphaned PTY children and leaked wait threads.
                let _ = std::thread::Builder::new()
                    .name("muqun-gw-pty-kill".into())
                    .spawn(move || {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        let reaped = flag.lock().unwrap_or_else(|e| e.into_inner());
                        if !*reaped {
                            // SAFETY: child is still unreaped, so pid has not been recycled.
                            unsafe {
                                libc::kill(-pid, libc::SIGKILL);
                                libc::kill(pid, libc::SIGKILL);
                            }
                        }
                    });
            }
        }
    }

    impl Child {
        fn watch(pid: libc::pid_t, on_exit: OnExit) -> io::Result<Self> {
            let reaped = Arc::new(Mutex::new(false));
            let flag = reaped.clone();
            std::thread::Builder::new()
                .name("muqun-gw-pty-wait".into())
                .spawn(move || {
                    loop {
                        // SAFETY: waitid fills the zeroed siginfo_t without reaping yet.
                        let rc = unsafe {
                            let mut info: libc::siginfo_t = std::mem::zeroed();
                            libc::waitid(
                                libc::P_PID,
                                pid as libc::id_t,
                                &mut info,
                                libc::WEXITED | libc::WNOWAIT,
                            )
                        };
                        if rc == 0
                            || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                        {
                            break;
                        }
                    }
                    let mut status = 0;
                    {
                        let mut reaped = flag.lock().unwrap_or_else(|e| e.into_inner());
                        // SAFETY: reaps our own exited child.
                        while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
                            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                                break;
                            }
                        }
                        *reaped = true;
                    }
                    on_exit(if libc::WIFSIGNALED(status) {
                        PtyExit::Signal(libc::WTERMSIG(status))
                    } else {
                        PtyExit::Code(libc::WEXITSTATUS(status))
                    });
                })?;
            Ok(Self { pid, reaped })
        }
    }

    pub(super) fn spawn_shell(
        cwd: &Path,
        size: WinSize,
        on_exit: OnExit,
    ) -> io::Result<(Pty, Child)> {
        let shell = user_shell();
        let name = shell
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "sh".into());
        let mut cmd = Command::new(&shell);
        cmd.arg0(format!("-{name}")).current_dir(cwd);
        spawn(cmd, size, on_exit)
    }

    fn spawn(mut cmd: Command, size: WinSize, on_exit: OnExit) -> io::Result<(Pty, Child)> {
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        #[cfg(target_os = "macos")]
        let mut ws = winsize(size);
        #[cfg(not(target_os = "macos"))]
        let ws = winsize(size);
        // SAFETY: openpty writes two fds; name and termios may be null.
        let rc = unsafe {
            #[cfg(target_os = "macos")]
            let winp = &mut ws as *mut libc::winsize;
            #[cfg(not(target_os = "macos"))]
            let winp = &ws as *const libc::winsize;

            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                winp,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openpty succeeded, so both are fresh owned fds.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        // SAFETY: mark both master and slave FD_CLOEXEC so no stray copies leak.
        unsafe {
            libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        }

        cmd.env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "muqun-gateway")
            .env_remove("TERM_PROGRAM_VERSION")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let (stopped, stop) = io::pipe()?;
        let child = cmd.spawn()?;
        let pid = child.id() as libc::pid_t;
        drop(cmd);
        Ok((
            Pty {
                master: File::from(master),
                _stop: stop,
                stopped,
            },
            Child::watch(pid, on_exit)?,
        ))
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::{c_void, OsStr, OsString};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::mem;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{FromRawHandle as _, OwnedHandle, RawHandle};
    use std::path::{Path, PathBuf};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::{PtyExit, WinSize};

    pub(super) type OnExit = Box<dyn FnOnce(PtyExit) + Send>;

    type Hpcon = *mut c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: u32,
        dw_y: u32,
        dw_x_size: u32,
        dw_y_size: u32,
        dw_x_count_chars: u32,
        dw_y_count_chars: u32,
        dw_fill_attribute: u32,
        dw_flags: u32,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: RawHandle,
        h_std_output: RawHandle,
        h_std_error: RawHandle,
    }

    #[repr(C)]
    struct StartupInfoExW {
        startup_info: StartupInfoW,
        lp_attribute_list: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: RawHandle,
        h_thread: RawHandle,
        dw_process_id: u32,
        dw_thread_id: u32,
    }

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(mem::size_of::<StartupInfoExW>() == 112);
        assert!(mem::size_of::<JobObjectExtendedLimitInformation>() == 144);
    };

    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
    const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
    const JOB_OBJECT_EXTENDED_LIMIT_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreatePipe(
            read_pipe: *mut RawHandle,
            write_pipe: *mut RawHandle,
            pipe_attributes: *const c_void,
            size: u32,
        ) -> i32;
        fn CloseHandle(object: RawHandle) -> i32;
        fn CreatePseudoConsole(
            size: Coord,
            input: RawHandle,
            output: RawHandle,
            flags: u32,
            hpc: *mut Hpcon,
        ) -> i32;
        fn ResizePseudoConsole(hpc: Hpcon, size: Coord) -> i32;
        fn ClosePseudoConsole(hpc: Hpcon);
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: u32,
            flags: u32,
            size: *mut usize,
        ) -> i32;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: u32,
            attribute: usize,
            value: *mut c_void,
            size: usize,
            prev_value: *mut c_void,
            return_size: *mut usize,
        ) -> i32;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateProcessW(
            application_name: *const u16,
            command_line: *mut u16,
            process_attributes: *const c_void,
            thread_attributes: *const c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *const c_void,
            current_directory: *const u16,
            startup_info: *mut StartupInfoW,
            process_information: *mut ProcessInformation,
        ) -> i32;
        fn CreateJobObjectW(job_attributes: *const c_void, name: *const u16) -> RawHandle;
        fn SetInformationJobObject(
            job: RawHandle,
            info_class: i32,
            info: *const c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
        fn ResumeThread(thread: RawHandle) -> u32;
        fn TerminateJobObject(job: RawHandle, exit_code: u32) -> i32;
        fn TerminateProcess(process: RawHandle, exit_code: u32) -> i32;
        fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: RawHandle, exit_code: *mut u32) -> i32;
    }

    fn hresult_to_io_error(hr: i32, op: &str) -> io::Error {
        let u = hr as u32;
        // `HRESULT_FROM_WIN32(err)` uses `FACILITY_WIN32` (`0x8007_xxxx`), encoding
        // the Win32 error code in the low 16 bits.
        if (u & 0xFFFF_0000) == 0x8007_0000 {
            let code = (u & 0xFFFF) as i32;
            if code != 0 {
                return io::Error::from_raw_os_error(code);
            }
        }
        io::Error::other(format!("{op} failed ({u:#010x})"))
    }

    fn coord(size: WinSize) -> Coord {
        Coord {
            x: i16::try_from(size.cols.max(1)).unwrap_or(i16::MAX),
            y: i16::try_from(size.rows.max(1)).unwrap_or(i16::MAX),
        }
    }

    fn encode_wide_nul(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn find_on_path(exe: &str) -> Option<PathBuf> {
        let path_var = std::env::var_os("PATH")?;
        std::env::split_paths(&path_var)
            .map(|dir| dir.join(exe))
            .find(|candidate| candidate.is_file())
    }

    fn user_shell_command() -> OsString {
        if let Some(custom) = std::env::var_os("MUQUN_SHELL").filter(|s| !s.is_empty()) {
            let p = PathBuf::from(&custom);
            if p.is_file() {
                return format!("\"{}\"", p.display()).into();
            }
        }
        if let Some(pwsh) = find_on_path("pwsh.exe") {
            return format!("\"{}\" -NoLogo", pwsh.display()).into();
        }
        let sys_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let win_ps = sys_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        if win_ps.is_file() {
            return format!("\"{}\" -NoLogo", win_ps.display()).into();
        }
        let comspec = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .unwrap_or_else(|| sys_root.join(r"System32\cmd.exe"));
        format!("\"{}\"", comspec.display()).into()
    }

    fn build_unicode_environment() -> Vec<u16> {
        let mut entries: Vec<(String, OsString, OsString)> = Vec::new();
        for (k, v) in std::env::vars_os() {
            let upper = k.to_string_lossy().to_ascii_uppercase();
            if matches!(
                upper.as_str(),
                "TERM" | "COLORTERM" | "TERM_PROGRAM" | "TERM_PROGRAM_VERSION"
            ) {
                continue;
            }
            entries.push((upper, k, v));
        }
        for (k, v) in [
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
            ("TERM_PROGRAM", "muqun-gateway"),
        ] {
            entries.push((k.to_owned(), OsString::from(k), OsString::from(v)));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut block = Vec::new();
        for (_, k, v) in entries {
            if k.is_empty() {
                continue;
            }
            block.extend(k.encode_wide());
            block.push(u16::from(b'='));
            block.extend(v.encode_wide());
            block.push(0);
        }
        block.push(0);
        block
    }

    struct PseudoConsole {
        raw: Hpcon,
        closed: AtomicBool,
        resize_lock: Mutex<()>,
    }

    // SAFETY: `PseudoConsole` serializes resize vs close via `resize_lock` and `closed`.
    unsafe impl Send for PseudoConsole {}
    // SAFETY: concurrent resize/close calls synchronize on `resize_lock` and `closed`.
    unsafe impl Sync for PseudoConsole {}

    impl PseudoConsole {
        fn close(&self) {
            if self.closed.swap(true, Ordering::AcqRel) {
                return;
            }
            let _guard = self.resize_lock.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: `self.closed` ensures `ClosePseudoConsole` runs at most once.
            unsafe {
                ClosePseudoConsole(self.raw);
            }
        }

        fn resize(&self, size: WinSize) {
            let _guard = self.resize_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            // SAFETY: `raw` remains open while `resize_lock` is held and `!closed`.
            unsafe {
                let _ = ResizePseudoConsole(self.raw, coord(size));
            }
        }
    }

    impl Drop for PseudoConsole {
        fn drop(&mut self) {
            self.close();
        }
    }

    pub(super) struct Pty {
        input: File,
        output: Option<File>,
        console: Arc<PseudoConsole>,
    }

    pub(super) struct Reader {
        output: File,
    }

    impl Read for Reader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.output.read(buf) {
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(0),
                other => other,
            }
        }
    }

    impl Pty {
        pub(super) fn reader(&self) -> io::Result<Reader> {
            let output = self
                .output
                .as_ref()
                .ok_or_else(|| io::Error::other("ConPTY output handle missing"))?
                .try_clone()?;
            Ok(Reader { output })
        }

        pub(super) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.input.write_all(bytes)
        }

        pub(super) fn resize(&self, size: WinSize) {
            self.console.resize(size);
        }
    }

    impl Drop for Pty {
        fn drop(&mut self) {
            self.output.take();
            let console = Arc::clone(&self.console);
            // Close on a short-lived helper thread if needed so dropping `Pty`
            // never stalls an async task while ConPTY flushes final output bytes.
            let _ = std::thread::Builder::new()
                .name("muqun-gw-conpty-close".into())
                .spawn(move || console.close());
        }
    }

    struct RawSendHandle(RawHandle);
    // SAFETY: Win32 process and job kernel handles are process-wide and thread-safe.
    unsafe impl Send for RawSendHandle {}

    pub(super) struct Child {
        job: Option<OwnedHandle>,
        process: Arc<Mutex<Option<OwnedHandle>>>,
        console: Arc<PseudoConsole>,
        reaped: Arc<AtomicBool>,
    }

    impl Drop for Child {
        fn drop(&mut self) {
            if !self.reaped.load(Ordering::Acquire) {
                if let Some(job) = self.job.as_ref() {
                    use std::os::windows::io::AsRawHandle as _;
                    // SAFETY: terminates all processes assigned to our job object.
                    unsafe {
                        let _ = TerminateJobObject(job.as_raw_handle(), 1);
                    }
                }
                if let Some(proc_handle) = self
                    .process
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    use std::os::windows::io::AsRawHandle as _;
                    // SAFETY: terminates the direct child if job assignment was refused.
                    unsafe {
                        let _ = TerminateProcess(proc_handle.as_raw_handle(), 1);
                    }
                }
            }
            self.job.take();
            let console = Arc::clone(&self.console);
            let _ = std::thread::Builder::new()
                .name("muqun-gw-conpty-end".into())
                .spawn(move || console.close());
        }
    }

    fn create_kill_on_close_job() -> Option<OwnedHandle> {
        // SAFETY: creates an unnamed Win32 job object configured with kill-on-close.
        unsafe {
            let raw = CreateJobObjectW(ptr::null(), ptr::null());
            if raw.is_null() {
                return None;
            }
            let job = OwnedHandle::from_raw_handle(raw);
            let mut info: JobObjectExtendedLimitInformation = mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                raw,
                JOB_OBJECT_EXTENDED_LIMIT_CLASS,
                (&raw const info).cast::<c_void>(),
                mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                return None;
            }
            Some(job)
        }
    }

    pub(super) fn spawn_shell(
        cwd: &Path,
        size: WinSize,
        on_exit: OnExit,
    ) -> io::Result<(Pty, Child)> {
        let mut pty_in_read: RawHandle = ptr::null_mut();
        let mut host_in_write: RawHandle = ptr::null_mut();
        let mut host_out_read: RawHandle = ptr::null_mut();
        let mut pty_out_write: RawHandle = ptr::null_mut();

        // SAFETY: creates two anonymous pipe pairs for ConPTY stdin/stdout.
        unsafe {
            if CreatePipe(&mut pty_in_read, &mut host_in_write, ptr::null(), 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            if CreatePipe(&mut host_out_read, &mut pty_out_write, ptr::null(), 0) == 0 {
                let err = io::Error::last_os_error();
                let _ = CloseHandle(pty_in_read);
                let _ = CloseHandle(host_in_write);
                return Err(err);
            }
        }
        // SAFETY: wraps freshly created pipe handles so early returns close them cleanly.
        let (pty_in_read, host_in_write, host_out_read, pty_out_write) = unsafe {
            (
                OwnedHandle::from_raw_handle(pty_in_read),
                OwnedHandle::from_raw_handle(host_in_write),
                OwnedHandle::from_raw_handle(host_out_read),
                OwnedHandle::from_raw_handle(pty_out_write),
            )
        };

        let mut raw_hpc: Hpcon = ptr::null_mut();
        {
            use std::os::windows::io::AsRawHandle as _;
            // SAFETY: passes valid read/write pipe handles to `CreatePseudoConsole`.
            let hr = unsafe {
                CreatePseudoConsole(
                    coord(size),
                    pty_in_read.as_raw_handle(),
                    pty_out_write.as_raw_handle(),
                    0,
                    &mut raw_hpc,
                )
            };
            if hr < 0 || raw_hpc.is_null() {
                return Err(hresult_to_io_error(hr, "CreatePseudoConsole"));
            }
        }
        // ConPTY duplicated the device ends into `conhost`; drop our copies now so
        // pipe EOF fires as soon as the pseudo-console closes.
        drop(pty_in_read);
        drop(pty_out_write);

        let console = Arc::new(PseudoConsole {
            raw: raw_hpc,
            closed: AtomicBool::new(false),
            resize_lock: Mutex::new(()),
        });

        let mut attr_bytes: usize = 0;
        // SAFETY: first call queries required byte count for 1 attribute slot.
        unsafe {
            let _ = InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut attr_bytes);
        }
        if attr_bytes == 0 {
            return Err(io::Error::last_os_error());
        }
        let words = attr_bytes.div_ceil(mem::size_of::<usize>());
        let mut attr_storage = vec![0usize; words];
        let attr_ptr = attr_storage.as_mut_ptr().cast::<c_void>();

        // SAFETY: initializes and populates `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE` in `attr_storage`.
        unsafe {
            if InitializeProcThreadAttributeList(attr_ptr, 1, 0, &mut attr_bytes) == 0 {
                return Err(io::Error::last_os_error());
            }
            if UpdateProcThreadAttribute(
                attr_ptr,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                raw_hpc,
                mem::size_of::<Hpcon>(),
                ptr::null_mut(),
                ptr::null_mut(),
            ) == 0
            {
                let err = io::Error::last_os_error();
                DeleteProcThreadAttributeList(attr_ptr);
                return Err(err);
            }
        }

        struct AttrListGuard(*mut c_void);
        impl Drop for AttrListGuard {
            fn drop(&mut self) {
                // SAFETY: `self.0` was initialized by `InitializeProcThreadAttributeList`.
                unsafe {
                    DeleteProcThreadAttributeList(self.0);
                }
            }
        }
        let _attr_guard = AttrListGuard(attr_ptr);

        let mut cmd_line = encode_wide_nul(&user_shell_command());
        let cwd_wide = encode_wide_nul(cwd.as_os_str());
        let env_block = build_unicode_environment();

        // SAFETY: zero-initializes `StartupInfoExW` and sets `cb` + `STARTF_USESTDHANDLES`
        // (with null std handles so the child binds to ConPTY instead of inheriting any
        // redirected stdio pipes from the gateway service or test runner).
        let mut si_ex: StartupInfoExW = unsafe { mem::zeroed() };
        si_ex.startup_info.cb = mem::size_of::<StartupInfoExW>() as u32;
        si_ex.startup_info.dw_flags = STARTF_USESTDHANDLES;
        si_ex.lp_attribute_list = attr_ptr;

        let job = create_kill_on_close_job();

        let mut pi: ProcessInformation = unsafe { mem::zeroed() };
        // SAFETY: spawns the shell suspended and attached to `raw_hpc` so we can assign
        // it to `job` before its primary thread executes or spawns any descendants.
        let spawned = unsafe {
            CreateProcessW(
                ptr::null(),
                cmd_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
                env_block.as_ptr().cast::<c_void>(),
                cwd_wide.as_ptr(),
                &raw mut si_ex.startup_info,
                &raw mut pi,
            )
        };
        if spawned == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: wraps both freshly created process and thread handles immediately.
        let (proc_owned, thread_owned) = unsafe {
            (
                OwnedHandle::from_raw_handle(pi.h_process),
                OwnedHandle::from_raw_handle(pi.h_thread),
            )
        };

        if let Some(job_ref) = job.as_ref() {
            use std::os::windows::io::AsRawHandle as _;
            // SAFETY: assigns the still-suspended child to the kill-on-close job object
            // before `ResumeThread`, preventing early child/grandchild escape.
            unsafe {
                let _ =
                    AssignProcessToJobObject(job_ref.as_raw_handle(), proc_owned.as_raw_handle());
            }
        }
        {
            use std::os::windows::io::AsRawHandle as _;
            // SAFETY: resumes the suspended primary thread of the newly spawned shell.
            let prev_suspend = unsafe { ResumeThread(thread_owned.as_raw_handle()) };
            if prev_suspend == u32::MAX {
                let err = io::Error::last_os_error();
                // SAFETY: terminates the unresumed child on `ResumeThread` failure.
                unsafe {
                    let _ = TerminateProcess(proc_owned.as_raw_handle(), 1);
                }
                return Err(err);
            }
        }
        drop(thread_owned);

        let wait_raw = {
            use std::os::windows::io::AsRawHandle as _;
            RawSendHandle(proc_owned.as_raw_handle())
        };
        let process_slot = Arc::new(Mutex::new(Some(proc_owned)));
        let reaped = Arc::new(AtomicBool::new(false));
        let process_for_wait = Arc::clone(&process_slot);
        let reaped_for_wait = Arc::clone(&reaped);
        let console_for_wait = Arc::clone(&console);

        std::thread::Builder::new()
            .name("muqun-gw-pty-wait".into())
            .spawn(move || {
                let h = wait_raw;
                let mut exit_code: u32 = 0;
                // SAFETY: `h.0` stays open in `process_for_wait` until after `GetExitCodeProcess`.
                unsafe {
                    let _ = WaitForSingleObject(h.0, INFINITE);
                    let _ = GetExitCodeProcess(h.0, &mut exit_code);
                }
                reaped_for_wait.store(true, Ordering::Release);
                process_for_wait
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                // Closing ConPTY flushes final VT bytes and unblocks the reader thread cleanly.
                console_for_wait.close();
                on_exit(PtyExit::Code(exit_code as i32));
            })?;

        Ok((
            Pty {
                input: File::from(host_in_write),
                output: Some(File::from(host_out_read)),
                console: Arc::clone(&console),
            },
            Child {
                job,
                process: process_slot,
                console,
                reaped,
            },
        ))
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::test_support::{serve, test_state};
    use crate::DeviceRecord;
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::Message as ClientMsgWs;

    fn device(token: &str) -> DeviceRecord {
        DeviceRecord {
            id: "dev-pty-win-1".into(),
            name: "Desktop".into(),
            token_hash: crate::hash_token(token),
            paired_unix_ms: 1,
            last_seen_unix_ms: 1,
            install_id: None,
            server_id: None,
            transport_key: None,
            kind: crate::connectivity::authority::DeviceKind::App,
        }
    }

    #[tokio::test]
    async fn windows_conpty_ws_spawns_shell_streams_io_and_reports_exit() {
        let state = test_state("admin", vec![device("pty-token")]);
        let app = mount(Router::new()).with_state(state);
        let base = serve(app).await;
        let ws_url = format!("{}{}", base.replace("http://", "ws://"), PTY_WS_PATH);

        let mut req = ws_url.into_client_request().unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer pty-token".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        let hello: serde_json::Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(hello["t"], "hello");

        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        ws.send(ClientMsgWs::text(
            json!({"t": "open", "cwd": cwd, "cols": 80, "rows": 24}).to_string(),
        ))
        .await
        .unwrap();
        let opened: serde_json::Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(opened["t"], "opened");
        assert!(
            !opened["cwd"]
                .as_str()
                .unwrap_or_default()
                .starts_with(r"\\?\"),
            "opened cwd must strip verbatim prefix: {opened}"
        );

        ws.send(ClientMsgWs::text(
            json!({"t": "resize", "cols": 100, "rows": 30}).to_string(),
        ))
        .await
        .unwrap();

        let mut output = String::new();
        let mut sent_cmd = false;
        let mut saw_exit = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
            if let ClientMsgWs::Text(text) = msg {
                let val: serde_json::Value = serde_json::from_str(&text).unwrap();
                match val["t"].as_str() {
                    Some("output") => {
                        let raw = base64::engine::general_purpose::STANDARD
                            .decode(val["data"].as_str().unwrap())
                            .unwrap();
                        output.push_str(&String::from_utf8_lossy(&raw));
                        if !sent_cmd && (output.contains('>') || output.contains("PS ")) {
                            sent_cmd = true;
                            let cmd = b"echo MUQUN_WIN_CONPTY_OK\r\nexit 0\r\n";
                            ws.send(ClientMsgWs::text(
                                json!({
                                    "t": "input",
                                    "data": base64::engine::general_purpose::STANDARD.encode(cmd),
                                })
                                .to_string(),
                            ))
                            .await
                            .unwrap();
                        }
                    }
                    Some("exit") => {
                        saw_exit = val["code"].as_i64();
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            output.contains("MUQUN_WIN_CONPTY_OK"),
            "expected marker in Windows ConPTY output, got: {output:?}"
        );
        assert_eq!(saw_exit, Some(0));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::test_support::{serve, test_state};
    use crate::DeviceRecord;
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::Message as ClientMsgWs;

    fn device(token: &str) -> DeviceRecord {
        DeviceRecord {
            id: "dev-pty-1".into(),
            name: "Desktop".into(),
            token_hash: crate::hash_token(token),
            paired_unix_ms: 1,
            last_seen_unix_ms: 1,
            install_id: None,
            server_id: None,
            transport_key: None,
            kind: crate::connectivity::authority::DeviceKind::App,
        }
    }

    #[tokio::test]
    async fn pty_ws_spawns_shell_streams_io_and_reports_exit() {
        let state = test_state("admin", vec![device("pty-token")]);
        let app = mount(Router::new()).with_state(state.clone());
        let base = serve(app).await;
        let ws_url = format!("{}{}", base.replace("http://", "ws://"), PTY_WS_PATH);

        let mut req = ws_url.into_client_request().unwrap();
        req.headers_mut()
            .insert("authorization", "Bearer pty-token".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        // 1. Expect hello
        let hello: serde_json::Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(hello["t"], "hello");

        // 2. Open PTY in /tmp
        ws.send(ClientMsgWs::text(
            json!({"t": "open", "cwd": "/tmp", "cols": 80, "rows": 24}).to_string(),
        ))
        .await
        .unwrap();
        let opened: serde_json::Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(opened["t"], "opened");

        // 3. Resize and run echo + exit
        ws.send(ClientMsgWs::text(
            json!({"t": "resize", "cols": 100, "rows": 30}).to_string(),
        ))
        .await
        .unwrap();
        let cmd = b"printf 'MUQUN_REMOTE_PTY_OK\\n'; exit 0\n";
        ws.send(ClientMsgWs::text(
            json!({
                "t": "input",
                "data": base64::engine::general_purpose::STANDARD.encode(cmd),
            })
            .to_string(),
        ))
        .await
        .unwrap();

        let mut output = String::new();
        let mut saw_exit = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
            if let ClientMsgWs::Text(text) = msg {
                let val: serde_json::Value = serde_json::from_str(&text).unwrap();
                match val["t"].as_str() {
                    Some("output") => {
                        let raw = base64::engine::general_purpose::STANDARD
                            .decode(val["data"].as_str().unwrap())
                            .unwrap();
                        output.push_str(&String::from_utf8_lossy(&raw));
                    }
                    Some("exit") => {
                        saw_exit = val["code"].as_i64();
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            output.contains("MUQUN_REMOTE_PTY_OK"),
            "expected marker in remote PTY output, got: {output:?}"
        );
        assert_eq!(saw_exit, Some(0));
    }

    #[tokio::test]
    async fn pty_ws_rejects_unauthenticated_upgrade() {
        let state = test_state("admin", vec![device("pty-token")]);
        let app = mount(Router::new()).with_state(state);
        let base = serve(app).await;
        let ws_url = format!("{}{}", base.replace("http://", "ws://"), PTY_WS_PATH);
        let err = tokio_tungstenite::connect_async(ws_url).await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("401") || msg.contains("Unauthorized"),
            "got: {msg}"
        );
    }

    #[tokio::test]
    async fn pty_ws_streams_over_e2ee_v2_transport_middleware() {
        use crate::connectivity::transport;
        use crate::platform::server::encrypted_transport;
        use axum::middleware;

        let material = [0x42u8; 32];
        let transport_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(material);
        let mut dev = device("pty-e2ee-token");
        dev.id = "dev-pty-e2ee".into();
        dev.transport_key = Some(transport_key);
        let state = test_state("admin", vec![dev]);
        let app = mount(Router::new())
            .layer(middleware::from_fn_with_state(
                state.clone(),
                encrypted_transport,
            ))
            .with_state(state);
        let base = serve(app).await;
        let ws_url = format!("{}{}", base.replace("http://", "ws://"), PTY_WS_PATH);

        let request_aad = format!("GET {PTY_WS_PATH}");
        let payload = json!({
            "token": "pty-e2ee-token",
            "content_type": null,
            "body": "",
        });
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let envelope = transport::seal_version(
            transport::VERSION_V2,
            &material,
            transport::Direction::Request,
            request_aad.as_bytes(),
            &serde_json::to_vec(&payload).unwrap(),
            now_ms,
        )
        .unwrap();
        let sealed_header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&envelope).unwrap());

        let mut req = ws_url.into_client_request().unwrap();
        req.headers_mut()
            .insert("x-muqun-transport", "1".parse().unwrap());
        req.headers_mut()
            .insert("x-muqun-device", "dev-pty-e2ee".parse().unwrap());
        req.headers_mut()
            .insert("x-muqun-envelope", sealed_header.parse().unwrap());

        let (mut ws, resp) = tokio_tungstenite::connect_async(req).await.unwrap();
        assert_eq!(
            resp.headers()
                .get("x-muqun-transport")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        // 1. First server frame is sealed and carries `cid` + `seq: 0`.
        let first_wire: serde_json::Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        let cid = first_wire["cid"].as_str().unwrap().to_owned();
        assert_eq!(first_wire["seq"], 0);
        let server_key = transport::derive_ws_server_key(&material, &cid, &envelope.nonce).unwrap();
        let client_key = transport::derive_ws_client_key(&material, &cid, &envelope.nonce).unwrap();
        let mut recv_seq = 0u64;
        let mut send_seq = 0u64;

        let open_frame = |frame: &serde_json::Value, seq: &mut u64| -> serde_json::Value {
            assert_eq!(frame["seq"].as_u64(), Some(*seq));
            let s = *seq;
            let aad = format!("{request_aad}\n{cid}\n{s}");
            let pt = transport::open_stream_event(
                &server_key,
                s,
                aad.as_bytes(),
                frame["c"].as_str().unwrap(),
            )
            .unwrap();
            *seq += 1;
            serde_json::from_slice(&pt).unwrap()
        };
        let seal_frame = |plain: &str, seq: &mut u64| -> String {
            let s = *seq;
            let aad = format!("{request_aad}\n{cid}\n{s}");
            let c = transport::seal_stream_event(&client_key, s, aad.as_bytes(), plain.as_bytes())
                .unwrap();
            *seq += 1;
            json!({ "seq": s, "c": c }).to_string()
        };

        let hello = open_frame(&first_wire, &mut recv_seq);
        assert_eq!(hello["t"], "hello");

        // 2. Send sealed open + resize + input command.
        ws.send(ClientMsgWs::text(seal_frame(
            &json!({"t": "open", "cwd": "/tmp", "cols": 80, "rows": 24}).to_string(),
            &mut send_seq,
        )))
        .await
        .unwrap();
        let opened_wire: serde_json::Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        let opened = open_frame(&opened_wire, &mut recv_seq);
        assert_eq!(opened["t"], "opened");

        ws.send(ClientMsgWs::text(seal_frame(
            &json!({"t": "resize", "cols": 111, "rows": 33}).to_string(),
            &mut send_seq,
        )))
        .await
        .unwrap();
        let cmd = b"printf 'E2EE_PTY_OK '; stty size; exit 0\n";
        ws.send(ClientMsgWs::text(seal_frame(
            &json!({
                "t": "input",
                "data": base64::engine::general_purpose::STANDARD.encode(cmd),
            })
            .to_string(),
            &mut send_seq,
        )))
        .await
        .unwrap();

        let mut output = String::new();
        let mut saw_exit = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(deadline, ws.next()).await {
            if let ClientMsgWs::Text(text) = msg {
                let wire: serde_json::Value = serde_json::from_str(&text).unwrap();
                let val = open_frame(&wire, &mut recv_seq);
                match val["t"].as_str() {
                    Some("output") => {
                        let raw = base64::engine::general_purpose::STANDARD
                            .decode(val["data"].as_str().unwrap())
                            .unwrap();
                        output.push_str(&String::from_utf8_lossy(&raw));
                    }
                    Some("exit") => {
                        saw_exit = val["code"].as_i64();
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            output.contains("E2EE_PTY_OK"),
            "expected E2EE_PTY_OK in output, got: {output:?}"
        );
        assert!(
            output.contains("33 111"),
            "expected resized stty size '33 111' in output, got: {output:?}"
        );
        assert_eq!(saw_exit, Some(0));
    }
}

#[cfg(all(test, unix))]
mod kept_tests {
    use super::*;
    use crate::test_support::{serve, test_state};
    use futures::stream::{SplitSink, SplitStream};
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    type Ws = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    type Tx = SplitSink<Ws, WsMsg>;
    type Rx = SplitStream<Ws>;

    fn device(id: &str, token: &str) -> crate::DeviceRecord {
        crate::DeviceRecord {
            id: id.into(),
            name: "Desktop".into(),
            token_hash: crate::hash_token(token),
            paired_unix_ms: 1,
            last_seen_unix_ms: 1,
            install_id: None,
            server_id: None,
            transport_key: None,
            kind: crate::connectivity::authority::DeviceKind::App,
        }
    }

    /// A gateway whose configuration has a herdr-core session on `socket`,
    /// with devices `dev-a` (`token-a`) and `dev-b` (`token-b`).
    async fn gateway(socket: Option<&std::path::Path>) -> String {
        let mut state = test_state(
            "admin",
            vec![device("dev-a", "token-a"), device("dev-b", "token-b")],
        );
        state.config.sessions = socket
            .map(|socket| crate::SessionConfig {
                id: "herdr-core".into(),
                label: "Herdr Core".into(),
                socket_path: socket.to_string_lossy().into_owned(),
                backend: crate::backend::BackendKind::HerdrCore,
            })
            .into_iter()
            .collect();
        serve(mount(Router::new()).with_state(state)).await
    }

    async fn connect(base: &str, token: &str) -> (Tx, Rx) {
        let mut req = format!("{}{}", base.replace("http://", "ws://"), PTY_WS_PATH)
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let (tx, mut rx) = ws.split();
        assert_eq!(next(&mut rx).await.unwrap()["t"], "hello");
        (tx, rx)
    }

    async fn next(rx: &mut Rx) -> Option<serde_json::Value> {
        loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.next()).await {
                Ok(Some(Ok(WsMsg::Text(text)))) => return serde_json::from_str(&text).ok(),
                Ok(Some(Ok(WsMsg::Ping(_) | WsMsg::Pong(_)))) => {}
                _ => return None,
            }
        }
    }

    async fn send(tx: &mut Tx, frame: serde_json::Value) {
        tx.send(WsMsg::text(frame.to_string())).await.unwrap();
    }

    async fn type_in(tx: &mut Tx, text: &str) {
        let data = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
        send(tx, json!({"t": "input", "data": data})).await;
    }

    /// Output until `marker` appears, or the exit frame / end of stream.
    async fn output_until(rx: &mut Rx, marker: &str) -> (String, Option<serde_json::Value>) {
        let mut output = String::new();
        while let Some(frame) = next(rx).await {
            match frame["t"].as_str() {
                Some("output") => {
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(frame["data"].as_str().unwrap())
                        .unwrap();
                    output.push_str(&String::from_utf8_lossy(&raw));
                    if output.contains(marker) {
                        return (output, None);
                    }
                }
                Some("exit") | Some("error") => return (output, Some(frame)),
                _ => {}
            }
        }
        (output, None)
    }

    #[tokio::test]
    async fn large_output_interleaved_with_input_arrives_intact() {
        use crate::backend::herdr_core::wire;
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
        const FRAMES: usize = 24;
        const FRAME_BYTES: usize = 128 * 1024;
        let dir = tempfile::Builder::new()
            .prefix("mq-w3-")
            .tempdir_in("/tmp")
            .unwrap();
        let sock = dir.path().join("hc.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // A herdr-core stand-in that streams frames far larger than a socket
        // buffer, so a frame read is always mid-way when input arrives.
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                    let reply = |result: serde_json::Value| {
                        format!(
                            "{}\n",
                            json!({"jsonrpc": "2.0", "id": req["id"], "result": result})
                        )
                    };
                    let terminal =
                        json!({"address": "t1", "state": "live", "cols": 80, "rows": 24});
                    match req["method"].as_str().unwrap_or("") {
                        "server.status" => {
                            // Run "from the gateway's own copy": this process.
                            let status = json!({"pid": std::process::id()});
                            let _ = w.write_all(reply(status).as_bytes()).await;
                        }
                        "terminal.list" => {
                            let _ = w
                                .write_all(reply(json!({"terminals": []})).as_bytes())
                                .await;
                        }
                        "terminal.run" => {
                            let _ = w.write_all(reply(terminal).as_bytes()).await;
                        }
                        "hello" if req["params"]["framed"] == false => {
                            let hello = json!({"generation": 1, "version": crate::backend::herdr_core::server::VERSION, "framed": false});
                            let _ = w.write_all(reply(hello).as_bytes()).await;
                        }
                        "hello" => {
                            let _ = w
                                .write_all(
                                    reply(json!({"generation": 1, "version": "x", "framed": true}))
                                        .as_bytes(),
                                )
                                .await;
                            let Ok(Some((0, wire::DATA, payload))) =
                                wire::read_frame_async(&mut reader).await
                            else {
                                return;
                            };
                            let attach: serde_json::Value =
                                serde_json::from_slice(&payload).unwrap();
                            let result = json!({"jsonrpc": "2.0", "id": attach["id"], "result": {"channel": 1, "terminal": terminal}});
                            let _ = w
                                .write_all(&wire::encode(
                                    0,
                                    wire::DATA,
                                    result.to_string().as_bytes(),
                                ))
                                .await;
                            tokio::spawn(async move {
                                while let Ok(Some(_)) = wire::read_frame_async(&mut reader).await {}
                            });
                            for k in 0..FRAMES {
                                let payload = vec![b'a' + (k % 26) as u8; FRAME_BYTES];
                                if w.write_all(&wire::encode(1, wire::DATA, &payload))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            let _ = w
                                .write_all(&wire::encode(
                                    1,
                                    wire::CLOSE,
                                    br#"{"reason":"exited","exit_code":7}"#,
                                ))
                                .await;
                        }
                        _ => {}
                    }
                });
            }
        });

        let base = gateway(Some(&sock)).await;
        let (mut tx, mut rx) = connect(&base, "token-a").await;
        send(
            &mut tx,
            json!({"t": "open", "cols": 80, "rows": 24, "persistent": true}),
        )
        .await;
        let typing = tokio::spawn(async move {
            let data = base64::engine::general_purpose::STANDARD.encode(b"x");
            let input = json!({"t": "input", "data": data}).to_string();
            while tx.send(WsMsg::text(input.clone())).await.is_ok() {
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
        });
        let mut output = Vec::new();
        let mut exit = None;
        while let Some(frame) = next(&mut rx).await {
            match frame["t"].as_str() {
                Some("output") => output.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(frame["data"].as_str().unwrap())
                        .unwrap(),
                ),
                Some("exit") => {
                    exit = frame["code"].as_i64();
                    break;
                }
                _ => {}
            }
        }
        typing.abort();
        let expected: Vec<u8> = (0..FRAMES)
            .flat_map(|k| vec![b'a' + (k % 26) as u8; FRAME_BYTES])
            .collect();
        assert_eq!(
            output.len(),
            expected.len(),
            "output lost or desynchronised"
        );
        assert!(output == expected, "output corrupted");
        assert_eq!(exit, Some(7));
    }

    #[tokio::test]
    async fn persistence_without_a_herdr_core_session_is_refused_not_faked() {
        let base = gateway(None).await;
        for open in [
            json!({"t": "open", "persistent": true}),
            json!({"t": "open", "terminal_id": "t1"}),
        ] {
            let (mut tx, mut rx) = connect(&base, "token-a").await;
            send(&mut tx, open).await;
            let refused = next(&mut rx).await.unwrap();
            assert_eq!(refused["t"], "error");
            assert_eq!(refused["code"], "persistent_unavailable");
            assert!(next(&mut rx).await.is_none(), "no shell after a refusal");
        }
    }

    #[cfg(herdr_core_embedded)]
    mod real_core {
        use super::*;
        use crate::backend::herdr_core::test_core::TestCore;
        use crate::backend::herdr_core::HerdrCoreBackend;

        async fn live(core: &TestCore) -> Vec<crate::backend::herdr_core::HcTerminal> {
            HerdrCoreBackend::new(Some(core.socket().to_path_buf()))
                .list_live_terminals(Default::default())
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn an_open_without_persistent_stays_ephemeral() {
            let core = TestCore::start();
            let base = gateway(Some(core.socket())).await;
            let (mut tx, mut rx) = connect(&base, "token-a").await;
            send(
                &mut tx,
                json!({"t": "open", "cwd": "/tmp", "cols": 80, "rows": 24}),
            )
            .await;
            let opened = next(&mut rx).await.unwrap();
            assert_eq!(opened["t"], "opened");
            assert!(opened.get("terminal_id").is_none() && opened.get("persistent").is_none());
            assert!(live(&core).await.is_empty(), "not a herdr-core terminal");
            type_in(&mut tx, "exit 0\n").await;
            let (_, end) = output_until(&mut rx, "\u{0}").await;
            assert_eq!(end.unwrap()["t"], "exit");
        }

        #[tokio::test]
        async fn a_kept_terminal_outlives_its_connection_for_its_owner_only() {
            let core = TestCore::start();
            let base = gateway(Some(core.socket())).await;
            let (mut tx, mut rx) = connect(&base, "token-a").await;
            send(
                &mut tx,
                json!({"t": "open", "cwd": "/tmp", "cols": 80, "rows": 24, "persistent": true}),
            )
            .await;
            let opened = next(&mut rx).await.unwrap();
            assert_eq!(opened["persistent"], true);
            let id = opened["terminal_id"].as_str().unwrap().to_owned();
            type_in(&mut tx, "echo KEPT_$((40+2))\r").await;
            assert!(output_until(&mut rx, "KEPT_42").await.0.contains("KEPT_42"));
            send(&mut tx, json!({"t": "close"})).await;
            while next(&mut rx).await.is_some() {}
            assert!(live(&core)
                .await
                .iter()
                .any(|t| t.address == id && t.owner() == Some("dev-a")));

            // Another device cannot reach it, nor can a name or remote address.
            for (token, target) in [
                ("token-b", id.as_str()),
                ("token-a", "rohan/t1"),
                ("token-a", "t999"),
            ] {
                let (mut tx, mut rx) = connect(&base, token).await;
                send(&mut tx, json!({"t": "open", "terminal_id": target})).await;
                let refused = next(&mut rx).await.unwrap();
                assert_eq!(refused["code"], "terminal_not_found", "{token} {target}");
                assert!(next(&mut rx).await.is_none(), "no shell after a refusal");
            }

            // Its owner reattaches, sees what it left, and ends it.
            let (mut tx, mut rx) = connect(&base, "token-a").await;
            send(
                &mut tx,
                json!({"t": "open", "terminal_id": id, "cols": 80, "rows": 24, "history": 50}),
            )
            .await;
            assert_eq!(next(&mut rx).await.unwrap()["terminal_id"], id.as_str());
            assert!(output_until(&mut rx, "KEPT_42").await.0.contains("KEPT_42"));
            send(&mut tx, json!({"t": "close", "kill": true})).await;
            while next(&mut rx).await.is_some() {}
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while live(&core).await.iter().any(|t| t.address == id) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "kill left {id} running"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        #[tokio::test]
        async fn a_kept_terminal_that_exits_reports_its_code() {
            let core = TestCore::start();
            let base = gateway(Some(core.socket())).await;
            let (mut tx, mut rx) = connect(&base, "token-a").await;
            send(&mut tx, json!({"t": "open", "persistent": true})).await;
            assert_eq!(next(&mut rx).await.unwrap()["t"], "opened");
            type_in(&mut tx, "exit 3\r").await;
            let (_, end) = output_until(&mut rx, "\u{0}").await;
            let end = end.expect("an exit frame");
            assert_eq!(
                (end["t"].as_str(), end["code"].as_i64()),
                (Some("exit"), Some(3))
            );
        }
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    #[test]
    fn active_count_tracks_live_pty_slots() {
        let registry = Arc::new(PtyRegistry::default());
        assert_eq!(registry.active_count(), 0);
        let s1 = registry.admit("dev-1").unwrap();
        let s2 = registry.admit("dev-2").unwrap();
        assert_eq!(registry.active_count(), 2);
        drop(s1);
        assert_eq!(registry.active_count(), 1);
        drop(s2);
        assert_eq!(registry.active_count(), 0);
    }
}
