// Muqun Simfarm WebView client (plain ESM, zero build step, zero outbound requests).
//
// Adapts BANG88/simfarm's reference WebCodecs H.264 1:1 viewer (`docs/PROTOCOL.md`,
// `docs/ARCHITECTURE.md`) for Muqun Desktop's `http://127.0.0.1:<port>/` loopback service:
// - Paired computer switching & remote `simfarm` daemon lifecycle over `/__muqun_rpc`
// - Token-authenticated binary WebSocket stream (`ws://127.0.0.1:<port>/v1?token=...`)
// - Live Muqun Desktop theme & guest `appearance` (`light`/`dark`) synchronization
// - Coalesced `requestAnimationFrame` canvas dirty notification for macOS WKWebView 60fps
// - Automatic JPEG stream fallback when a host WebView lacks an H.264 hardware/software decoder

import {
  BUTTON_ID,
  KEY_PHASE,
  TOUCH_EDGE,
  TOUCH_PHASE,
  VIDEO_TAG,
  decodeFrame,
  encodeControl,
  encodeInput,
} from "./protocol.js";

const $ = (sel, root = document) => root.querySelector(sel);

const els = {
  stage: $("#stage"),
  topCluster: $("#top-cluster"),
  bottomCluster: $("#bottom-cluster"),
  hostButton: $("#host-button"),
  hostDot: $("#host-dot"),
  hostName: $("#host-name"),
  hostMenu: $("#host-menu"),
  hostList: $("#host-list"),
  hostStatusLine: $("#host-status-line"),
  hostActions: $("#host-actions"),
  cfgProviders: $("#cfg-providers"),
  cfgTransport: $("#cfg-transport"),
  cfgSshWrap: $("#cfg-ssh-wrap"),
  cfgSsh: $("#cfg-ssh"),
  cfgUrlWrap: $("#cfg-url-wrap"),
  cfgUrl: $("#cfg-url"),
  cfgMock: $("#cfg-mock"),
  cfgApply: $("#cfg-apply"),
  openBrowserBtn: $("#open-browser-btn"),
  deviceButton: $("#device-button"),
  deviceName: $("#device-name"),
  dot: $("#dot"),
  menu: $("#menu"),
  menuList: $("#menu-list"),
  menuSearch: $("#menu-search"),
  rail: $("#rail"),
  railHandle: $("#rail-handle"),
  textRow: $("#text-row"),
  readout: $("#readout"),
  template: $("#stream-template"),
};

const LAST_DEVICE_KEY = "simfarm.deviceId";
const READOUT_KEY = "simfarm.readout";
const ZOOM_KEY = "simfarm.zoom";
const RAIL_KEY = "simfarm.rail";

// ---------------------------------------------------------------------------
// Per-instance loopback RPC & WebSocket token (`#muqun_token=...`)
// ---------------------------------------------------------------------------

function discoverRpcToken() {
  const meta = document.querySelector('meta[name="muqun-rpc-token"]');
  const metaVal = meta?.getAttribute("content")?.trim();
  if (metaVal) return metaVal;
  if (location.hash.length > 1) {
    const params = new URLSearchParams(location.hash.slice(1));
    const tok = params.get("muqun_token")?.trim();
    if (tok) return tok;
  }
  return "";
}

const INSTANCE_TOKEN = discoverRpcToken();

async function rpcCall(method, params = null) {
  const headers = { "content-type": "application/json" };
  if (INSTANCE_TOKEN) {
    headers.authorization = `Bearer ${INSTANCE_TOKEN}`;
  }
  const res = await fetch("/__muqun_rpc", {
    method: "POST",
    headers,
    body: JSON.stringify({ method, params }),
  });
  const payload = await res.json().catch(() => null);
  if (!res.ok || !payload || payload.ok !== true) {
    const msg =
      (payload && typeof payload.error === "string" && payload.error) ||
      `RPC ${method} failed (HTTP ${res.status})`;
    throw new Error(msg);
  }
  return payload.result;
}

/** Host state returned by `panel.ts` (`SimfarmHostState`), or null before initial load. */
let hostState = null;
let hostBusy = false;
let hostMenuOpen = false;

// ---------------------------------------------------------------------------
// Layout, rail, and zoom arithmetic
// ---------------------------------------------------------------------------

let railOpen = localStorage.getItem(RAIL_KEY) === "1";

function applyRailState() {
  document.body.classList.toggle("rail-open", railOpen);
  els.railHandle.setAttribute("aria-expanded", railOpen ? "true" : "false");
  els.railHandle.setAttribute("aria-label", railOpen ? "hide tools" : "show tools");
}

const ZOOM_MIN = 0.25;
const ZOOM_SNAP = [0.5, 0.75, 1];
const ZOOM_SNAP_RANGE = 0.03;

function snapZoom(value) {
  for (const point of ZOOM_SNAP) {
    if (Math.abs(value - point) <= ZOOM_SNAP_RANGE) return point;
  }
  return value;
}

let zoomChoice = (() => {
  const stored = localStorage.getItem(ZOOM_KEY);
  if (stored === "fit") return "fit";
  const n = Number(stored);
  return n >= ZOOM_MIN && n <= 1 ? n : null;
})();

let zoomPopOpen = false;

function autoZoom(fits) {
  for (const point of [...ZOOM_SNAP].reverse()) {
    if (point <= fits + 0.001) return point;
  }
  return "fit";
}

let readoutShown = localStorage.getItem(READOUT_KEY) === "1";
const SEARCH_THRESHOLD = 8;

const railGutter = () =>
  parseFloat(getComputedStyle(document.documentElement).getPropertyValue("--rail-gutter")) || 72;

const BEZEL = {
  ios: { pad: 13, radius: 46 },
  android: { pad: 11, radius: 32 },
  wechat: { pad: 11, radius: 32 },
  mock: { pad: 8, radius: 18 },
};

const bezelFor = (kind) => BEZEL[kind] ?? BEZEL.mock;

const FIRST_FRAME_GRACE_MS = 10000;
const TOP_PILL_HEIGHT = 56;

const avail = () => ({
  width: Math.max(120, innerWidth - 24 - (railOpen ? railGutter() : 16)),
  height: Math.max(120, innerHeight - 24 - TOP_PILL_HEIGHT),
});

function windowTargetFor(pt, chrome, availRoom, gutter = railGutter(), frame = 0, zoom = 1) {
  const want = {
    width: Math.round(pt.width * zoom) + frame + gutter + 24 + chrome.width,
    height: Math.round(pt.height * zoom) + frame + TOP_PILL_HEIGHT + 24 + chrome.height,
  };
  return {
    width: Math.round(Math.min(want.width, availRoom.width)),
    height: Math.round(Math.min(want.height, availRoom.height)),
    fits: want.width <= availRoom.width && want.height <= availRoom.height,
  };
}

function screenFitFor(pt, chrome, frame) {
  const room = {
    width: screen.availWidth - chrome.width - railGutter() - 24 - frame,
    height: screen.availHeight - chrome.height - TOP_PILL_HEIGHT - 24 - frame,
  };
  return Math.max(0.1, Math.min(1, room.width / pt.width, room.height / pt.height));
}

let sizedFor = "";

function sizeWindowFor(view) {
  // Never attempt `window.resizeTo` when embedded inside a Muqun Desktop tile/drawer.
  if (getMuqunDesktopContext()) return true;
  const pt = view.points();
  if (!pt.width || !pt.height) return true;
  const key = `${view.device.kind}:${pt.width}x${pt.height}:${zoomChoice ?? "auto"}`;
  if (key === sizedFor) return true;
  sizedFor = key;

  const body = bezelFor(view.device.kind);
  const frame = body.pad * 2 + 2;
  const chrome = {
    width: Math.max(0, outerWidth - innerWidth),
    height: Math.max(0, outerHeight - innerHeight),
  };
  const fits = screenFitFor(pt, chrome, frame);
  const wanted = zoomChoice ?? autoZoom(fits);
  const target = windowTargetFor(
    pt,
    chrome,
    { width: screen.availWidth, height: screen.availHeight },
    railGutter(),
    frame,
    wanted === "fit" ? fits : Math.min(wanted, fits),
  );
  try {
    resizeTo(target.width, target.height);
  } catch {
    // Ordinary browser tab: `layout()` scales smoothly to fit available room.
  }
  return target.fits;
}

// ---------------------------------------------------------------------------
// Connection state
// ---------------------------------------------------------------------------

let ws = null;
let reconnectTimer = null;
let nextId = 1;
const pending = new Map();
const streams = new Map();
let devices = [];
let activeStreamId = null;
let connectingTo = null;
/** Devices whose H.264 stream failed to decode in this browser and fell back to JPEG. */
const jpegFallbackDevices = new Set();

// ---------------------------------------------------------------------------
// Theme & Muqun Desktop WebView context synchronization
// ---------------------------------------------------------------------------

const THEME_KEYS = ["bg", "bgAlt", "fg", "fgDim", "line", "accent", "ok", "warn", "bad"];
const SAFE_COLOR = /^(?:#(?:[0-9a-f]{3}|[0-9a-f]{6}|[0-9a-f]{8})|rgba?\([0-9.,\s%/]+\))$/i;

let desktopMode = null;

function setMode(mode) {
  if (mode !== "light" && mode !== "dark") return;
  desktopMode = mode;
  document.documentElement.dataset.mode = mode;
}

function applyTheme(theme) {
  if (!theme || typeof theme !== "object") return false;
  const root = document.documentElement;
  let applied = 0;
  for (const key of THEME_KEYS) {
    const value = theme[key];
    if (typeof value !== "string" || !SAFE_COLOR.test(value.trim())) continue;
    root.style.setProperty(`--${key}`, value.trim());
    applied++;
  }
  if (theme.mode === "light" || theme.mode === "dark") setMode(theme.mode);
  return applied > 0;
}

function getMuqunDesktopContext() {
  if (window.muqunDesktop?.context) return window.muqunDesktop.context;
  try {
    return window.top?.muqunDesktop?.context ?? null;
  } catch {
    return null;
  }
}

function syncFromMuqunContext(ctx) {
  const root = document.documentElement;
  delete root.dataset.standalone;
  root.dataset.muqunHost = "desktop";
  if (!ctx?.theme) return;
  root.dataset.reducedTransparency = ctx.theme.reducedTransparency ? "true" : "false";
  if (!ctx.theme.reducedTransparency && typeof ctx.theme.windowOpacity === "number") {
    const op = Math.max(0.35, Math.min(1, ctx.theme.windowOpacity));
    root.style.setProperty("--glass-pill-alpha", `${Math.round(58 + op * 24)}%`);
    root.style.setProperty("--glass-menu-alpha", `${Math.round(68 + op * 22)}%`);
    root.style.setProperty("--glass-empty-alpha", `${Math.round(54 + op * 24)}%`);
  } else {
    root.style.removeProperty("--glass-pill-alpha");
    root.style.removeProperty("--glass-menu-alpha");
    root.style.removeProperty("--glass-empty-alpha");
  }
  const c = ctx.theme.colors ?? {};
  applyTheme({
    bg: c.background,
    bgAlt: c.surfaceRaised || c.surface,
    fg: c.text,
    fgDim: c.textMuted,
    line: c.border,
    accent: c.accent,
    bad: c.danger,
    mode: ctx.theme.colorScheme,
  });
  for (const view of streams.values()) pushAppearance(view);
}

function themeFromUrl() {
  const param = new URLSearchParams(location.search).get("theme");
  if (!param) return null;
  try {
    const b64 = param.replace(/-/g, "+").replace(/_/g, "/");
    const bytes = Uint8Array.from(atob(b64.padEnd(Math.ceil(b64.length / 4) * 4, "=")), (ch) =>
      ch.charCodeAt(0),
    );
    return JSON.parse(new TextDecoder().decode(bytes));
  } catch {
    return null;
  }
}

function pushAppearance(view) {
  if (hostState?.settings?.syncAppearance === false) return;
  if (!desktopMode || !view?.device.capabilities.appearance) return;
  request({ op: "appearance", streamId: view.streamId, mode: desktopMode }).catch((err) => {
    showError(`appearance: ${err.message}`);
  });
}

applyTheme(themeFromUrl());
const initialMuqunCtx = getMuqunDesktopContext();
if (initialMuqunCtx) {
  syncFromMuqunContext(initialMuqunCtx);
} else {
  document.documentElement.dataset.standalone = "true";
}
window.addEventListener("muqun:contextchange", () => {
  const ctx = getMuqunDesktopContext();
  if (ctx) syncFromMuqunContext(ctx);
});

// ---------------------------------------------------------------------------
// Paired Computer & Daemon Management (`/__muqun_rpc`)
// ---------------------------------------------------------------------------

function formatOsBadge(os) {
  if (!os || typeof os !== "string") return "";
  const lower = os.toLowerCase();
  if (lower.includes("macos") || lower.includes("darwin")) return "macOS";
  if (lower.includes("windows") || lower === "win32") return "Windows";
  if (lower.includes("linux")) return "Linux";
  return os;
}

function autoProvidersDescription(os) {
  const lower = typeof os === "string" ? os.toLowerCase() : "";
  if (lower.includes("macos") || lower.includes("darwin")) {
    return "Auto (macOS: ios, android, wechat)";
  }
  if (lower.includes("windows") || lower === "win32") {
    return "Auto (Windows: android, wechat)";
  }
  if (lower.includes("linux")) {
    return "Auto (Linux: android)";
  }
  return "Auto (OS supported)";
}

function applyHostState(state) {
  hostState = state;
  const comp = state?.selectedComputer;
  els.hostName.textContent = comp?.name ?? "This Computer";
  const compOnline = comp ? (comp.isLocal || comp.online !== false) : true;
  els.hostButton.title = comp
    ? `${comp.name} (${!compOnline ? "offline" : state.running ? "simfarm running" : "simfarm stopped"})`
    : "Select paired computer";

  const hostDotState = hostBusy
    ? "idle"
    : !compOnline
      ? "off"
      : state?.upgradeRequired
        ? "stalled"
        : state?.running
          ? "live"
          : "off";
  els.hostDot.className = `dot dot-${hostDotState}`;

  syncProviderOptionsForTargetOs();
  renderHostMenu();
  renderChrome();
}

function syncProviderOptionsForTargetOs() {
  const targetOs = hostState?.os ?? hostState?.selectedComputer?.os ?? null;
  const autoOpt = els.cfgProviders.querySelector('option[value="auto"]');
  if (autoOpt) {
    autoOpt.textContent = autoProvidersDescription(targetOs);
  }
  const iosOpt = els.cfgProviders.querySelector('option[value="ios"]');
  const lowerOs = typeof targetOs === "string" ? targetOs.toLowerCase() : "";
  const notMac = Boolean(lowerOs && !lowerOs.includes("macos") && !lowerOs.includes("darwin"));
  if (iosOpt) {
    iosOpt.disabled = notMac && els.cfgProviders.value !== "ios";
  }
}

function updateTransportFieldVisibility() {
  const mode = els.cfgTransport.value;
  els.cfgSshWrap.hidden = mode !== "ssh";
  els.cfgUrlWrap.hidden = mode !== "direct";
}

els.cfgTransport.onchange = updateTransportFieldVisibility;

function syncHostConfigForm() {
  if (!hostState?.settings) return;
  const s = hostState.settings;
  syncProviderOptionsForTargetOs();
  const hasProviderPreset = [...els.cfgProviders.options].some((o) => o.value === s.providers);
  if (!hasProviderPreset) {
    const customOpt = document.createElement("option");
    customOpt.value = s.providers;
    customOpt.textContent = s.providers;
    els.cfgProviders.append(customOpt);
  }
  els.cfgProviders.value = s.providers;
  els.cfgTransport.value = s.connectionMode;
  els.cfgSsh.value = s.sshHost ?? "";
  els.cfgUrl.value = s.directUrl ?? "";
  els.cfgMock.checked = Boolean(s.includeMock);
  updateTransportFieldVisibility();
}

function renderHostMenu() {
  if (!hostMenuOpen) return;
  const state = hostState;
  els.hostList.replaceChildren();

  const computers = state?.computers ?? [
    { id: "local", name: "This Computer", isLocal: true, online: true, reachable: true },
  ];
  for (const comp of computers) {
    const row = document.createElement("button");
    row.type = "button";
    row.className = "menu-row";
    const isOnline = comp.isLocal || (comp.online ?? comp.reachable) === true;
    const isCurrent =
      state?.selectedComputer?.id === comp.id ||
      (!state?.selectedComputer && comp.isLocal);
    if (isCurrent) row.classList.add("current");
    if (!isOnline) row.classList.add("dim");
    row.disabled = hostBusy;

    const statusDot = document.createElement("span");
    statusDot.className = `dot ${isOnline ? "dot-live" : "dot-off"}`;
    statusDot.title = isOnline ? "online" : "offline";
    row.append(statusDot);

    const label = document.createElement("span");
    label.className = "menu-row-title";
    label.textContent = comp.name;
    row.append(label);

    const osLabel = formatOsBadge(comp.os);
    const tag = document.createElement("span");
    tag.className = "menu-row-tag";
    tag.textContent = comp.isLocal
      ? osLabel
        ? `local · ${osLabel}`
        : "local"
      : isOnline
        ? osLabel || "online"
        : "offline";
    row.append(tag);

    row.onclick = () => {
      void switchPairedComputer(comp.id);
    };
    els.hostList.append(row);
  }

  // Daemon status summary & buttons
  els.hostStatusLine.classList.toggle("bad", Boolean(state?.upgradeRequired));
  if (!state) {
    els.hostStatusLine.textContent = INSTANCE_TOKEN
      ? "Loading host state…"
      : "Direct standalone simfarm session";
  } else if (state.upgradeRequired) {
    els.hostStatusLine.textContent =
      state.message ?? "Remote Muqun Gateway needs an upgrade or SSH tunnel over public networks.";
  } else if (state.running) {
    const h = state.health;
    const bindAddr = `${state.bindHost ?? "127.0.0.1"}:${state.settings.port}`;
    const tierNote =
      state.transportTier === "peer_exec_lan"
        ? " · LAN 60fps"
        : state.transportTier === "ssh"
          ? " · SSH tunnel"
          : "";
    const summary = h
      ? `Running on ${bindAddr}${tierNote} · ${h.devices} devices (${h.booted} booted)`
      : `Running on ${bindAddr}${tierNote}`;
    els.hostStatusLine.textContent = summary;
  } else {
    els.hostStatusLine.textContent =
      state.message || `Stopped on ${state.selectedComputer.name} (port ${state.settings.port})`;
  }

  els.hostActions.replaceChildren();
  if (INSTANCE_TOKEN) {
    const canStart = state ? state.canStart !== false && !state.upgradeRequired : true;
    if (!state?.running) {
      const startBtn = document.createElement("button");
      startBtn.type = "button";
      startBtn.className = "mini-btn";
      startBtn.textContent = hostBusy ? "Starting…" : "Start simfarm";
      startBtn.disabled = hostBusy || !canStart;
      startBtn.onclick = () => void runHostAction("startDaemon");
      els.hostActions.append(startBtn);
    } else {
      const restartBtn = document.createElement("button");
      restartBtn.type = "button";
      restartBtn.className = "mini-btn";
      restartBtn.textContent = hostBusy ? "Working…" : "Restart";
      restartBtn.disabled = hostBusy;
      restartBtn.onclick = () => void runHostAction("restartDaemon");

      const stopBtn = document.createElement("button");
      stopBtn.type = "button";
      stopBtn.className = "mini-btn";
      stopBtn.textContent = "Stop";
      stopBtn.disabled = hostBusy;
      stopBtn.onclick = () => void runHostAction("stopDaemon");

      els.hostActions.append(restartBtn, stopBtn);
    }
  }
}

async function switchPairedComputer(machine) {
  if (!INSTANCE_TOKEN || hostBusy) return;
  hostBusy = true;
  renderHostMenu();
  applyHostState(hostState);
  try {
    devices = [];
    offered = null;
    autoTried.clear();
    const next = await rpcCall("selectComputer", { machine, autoStart: true });
    hostBusy = false;
    applyHostState(next);
    syncHostConfigForm();
    closeHostMenu();
    if (next.running) connect();
    else disconnectSocket();
  } catch (err) {
    hostBusy = false;
    applyHostState(hostState);
    showError(err.message);
  }
}

async function runHostAction(method, params = null) {
  if (!INSTANCE_TOKEN || hostBusy) return;
  hostBusy = true;
  renderHostMenu();
  applyHostState(hostState);
  try {
    devices = [];
    offered = null;
    autoTried.clear();
    const next = await rpcCall(method, params);
    hostBusy = false;
    applyHostState(next);
    syncHostConfigForm();
    if (next.running) connect();
    else disconnectSocket();
  } catch (err) {
    hostBusy = false;
    applyHostState(hostState);
    showError(err.message);
  }
}

els.cfgApply.onclick = async () => {
  if (!INSTANCE_TOKEN || hostBusy) return;
  const patch = {
    providers: els.cfgProviders.value,
    connectionMode: els.cfgTransport.value,
    sshHost: els.cfgSsh.value.trim(),
    directUrl: els.cfgUrl.value.trim(),
    includeMock: els.cfgMock.checked,
  };
  await runHostAction("updateSettings", patch);
  if (hostState && !hostState.running && hostState.settings.connectionMode === "gateway") {
    await runHostAction("startDaemon");
  }
};

async function triggerOpenExternalBrowser() {
  if (!INSTANCE_TOKEN) {
    window.open(location.href, "_blank", "noopener");
    return;
  }
  try {
    await rpcCall("openExternalBrowser");
  } catch (err) {
    showError(err.message);
  }
}

els.openBrowserBtn.onclick = () => {
  closeHostMenu();
  void triggerOpenExternalBrowser();
};

function openHostMenu() {
  if (menuOpen) closeMenu();
  hostMenuOpen = true;
  els.hostMenu.hidden = false;
  els.hostButton.setAttribute("aria-expanded", "true");
  syncHostConfigForm();
  renderHostMenu();
  if (INSTANCE_TOKEN && !hostBusy) {
    rpcCall("getState")
      .then((s) => {
        applyHostState(s);
      })
      .catch(() => {});
  }
}

function closeHostMenu() {
  if (!hostMenuOpen) return;
  hostMenuOpen = false;
  els.hostMenu.hidden = true;
  els.hostButton.setAttribute("aria-expanded", "false");
}

els.hostButton.onclick = () => (hostMenuOpen ? closeHostMenu() : openHostMenu());

// ---------------------------------------------------------------------------
// Binary WebSocket `/v1` connection
// ---------------------------------------------------------------------------

function disconnectSocket() {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (ws) {
    ws.onclose = null;
    try {
      ws.close();
    } catch {}
    ws = null;
  }
  for (const [id, p] of pending) {
    p.reject(new Error("socket closed"));
    pending.delete(id);
  }
  for (const s of streams.values()) s.destroy();
  streams.clear();
  activeStreamId = null;
  renderAll();
}

function connect() {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  if (ws) {
    ws.onclose = null;
    try {
      ws.close();
    } catch {}
  }
  for (const s of streams.values()) s.destroy();
  streams.clear();
  activeStreamId = null;

  if (hostState && !hostState.running) {
    renderAll();
    return;
  }

  const proto = location.protocol === "https:" ? "wss" : "ws";
  const qs = INSTANCE_TOKEN ? `?token=${encodeURIComponent(INSTANCE_TOKEN)}` : "";
  const url = `${proto}://${location.host}/v1${qs}`;
  ws = new WebSocket(url);
  ws.binaryType = "arraybuffer";

  ws.onopen = () => {
    request({ op: "list" }).catch(() => {});
    renderChrome();
  };

  ws.onclose = () => {
    for (const [id, p] of pending) {
      p.reject(new Error("socket closed"));
      pending.delete(id);
    }
    for (const s of streams.values()) s.destroy();
    streams.clear();
    activeStreamId = null;
    renderAll();
    if (!hostState || hostState.running) {
      reconnectTimer = setTimeout(connect, 2000);
    }
  };

  ws.onmessage = (ev) => {
    const buf = new Uint8Array(ev.data);
    let frame;
    try {
      frame = decodeFrame(buf);
    } catch {
      return;
    }
    if (frame.channel === "video") streams.get(frame.streamId)?.onFrame(frame.tag, frame.data);
    else if (frame.channel === "control") onControl(frame.json);
    else if (frame.channel === "event") onEvent(frame.json);
  };
}

function request(req, timeoutMs = 25000) {
  return new Promise((resolve, reject) => {
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      reject(new Error("not connected"));
      return;
    }
    const id = nextId++;
    pending.set(id, { resolve, reject });
    ws.send(encodeControl({ id, ...req }));
    setTimeout(() => {
      if (pending.delete(id)) reject(new Error(`op "${req.op}" timed out`));
    }, timeoutMs);
  });
}

function onControl(json) {
  const p = pending.get(json.id);
  if (!p) return;
  pending.delete(json.id);
  if (json.ok === false) p.reject(new Error(json.error ?? "failed"));
  else p.resolve(json);
}

function onEvent(json) {
  switch (json.ev) {
    case "devices":
      devices = json.devices ?? [];
      renderMenu();
      if (offered) {
        const now = devices.find((d) => d.id === offered.id);
        if (now?.state === "booted") void select(offered.id);
        else if (now) offered = now;
      }
      restoreOrPick();
      renderChrome();
      break;
    case "screen":
      streams.get(json.streamId)?.onScreen(json);
      break;
    case "error":
      streams.get(json.streamId)?.markStalled(json.message);
      renderChrome();
      break;
    case "foreground":
      streams.get(json.streamId)?.setForeground(json.bundleId);
      break;
    case "dialog":
      streams.get(json.streamId)?.onDialog(json);
      break;
    default:
      break;
  }
}

const connected = () => ws?.readyState === WebSocket.OPEN;

// ---------------------------------------------------------------------------
// Attach / detach / boot
// ---------------------------------------------------------------------------

let offered = null;
let starting = false;
let startError = "";

async function select(deviceId, forcedCodec) {
  if (connectingTo) return;
  const device = devices.find((d) => d.id === deviceId);

  if (device && device.state !== "booted") {
    for (const id of [...streams.keys()]) await detach(id);
    offered = device;
    startError = "";
    renderAll();
    return;
  }

  offered = null;
  connectingTo = device?.name ?? deviceId;
  renderChrome();
  try {
    for (const id of [...streams.keys()]) await detach(id);
    await attach(deviceId, forcedCodec);
    localStorage.setItem(LAST_DEVICE_KEY, deviceId);
  } catch (err) {
    showError(err.message);
  } finally {
    connectingTo = null;
    renderAll();
  }
}

async function startOffered() {
  const device = offered;
  if (!device || starting) return;
  starting = true;
  renderAll();
  try {
    await request({ op: "boot", deviceId: device.id }, 45000);
    offered = null;
    starting = false;
    await select(device.id);
  } catch (err) {
    starting = false;
    startError = err.message;
    renderAll();
  }
}

const canDecodeH264 = typeof VideoDecoder !== "undefined";

function codecFor(deviceId, requested) {
  if (requested) return requested;
  const device = devices.find((d) => d.id === deviceId);
  const video = device?.capabilities?.video ?? [];
  if (jpegFallbackDevices.has(deviceId) && video.includes("jpeg")) {
    return "jpeg";
  }
  if (canDecodeH264) return undefined;
  if (!video.includes("jpeg")) {
    showError(
      "this WebView has no WebCodecs H.264 decoder — click 'Open in Browser' in the rail for hardware H.264",
    );
    return undefined;
  }
  return "jpeg";
}

async function attach(deviceId, requested) {
  const codec = codecFor(deviceId, requested);
  const reply = await request(
    codec ? { op: "attach", deviceId, codec } : { op: "attach", deviceId },
  );
  const view = new StreamView(reply.streamId, reply.device, reply.codec);
  streams.set(reply.streamId, view);
  activeStreamId = reply.streamId;
  els.stage.replaceChildren(...[...streams.values()].map((s) => s.el));
  view.el.focus({ preventScroll: true });
  pushAppearance(view);
  renderAll();
  return reply;
}

async function detach(streamId) {
  const view = streams.get(streamId);
  if (!view) return;
  streams.delete(streamId);
  view.destroy();
  sizedFor = "";
  if (activeStreamId === streamId) {
    activeStreamId = streams.size ? [...streams.keys()][0] : null;
  }
  try {
    await request({ op: "detach", streamId });
  } catch {}
  renderAll();
}

const autoTried = new Set();

function restoreOrPick() {
  if (streams.size > 0 || connectingTo) return;
  const booted = devices.filter((d) => d.state === "booted" && !autoTried.has(d.id));
  if (booted.length === 0) return;
  const last = localStorage.getItem(LAST_DEVICE_KEY);
  const realBooted = booted.filter((d) => d.kind !== "mock");
  const target =
    booted.find((d) => d.id === last) ??
    (realBooted.length === 1 ? realBooted[0] : booted.length === 1 ? booted[0] : null);
  if (!target) return;
  autoTried.add(target.id);
  void select(target.id);
}

const active = () => (activeStreamId === null ? null : (streams.get(activeStreamId) ?? null));

// ---------------------------------------------------------------------------
// Chrome, controls, and readout
// ---------------------------------------------------------------------------

function renderAll() {
  renderChrome();
  renderControls();
  renderMenu();
  renderHostMenu();
}

function renderChrome() {
  const view = active();
  const daemonStopped = hostState && !hostState.running;
  const name =
    connectingTo ??
    view?.device.name ??
    (daemonStopped
      ? hostBusy
        ? "starting simfarm…"
        : "daemon stopped"
      : connected()
        ? "no device"
        : "connecting…");
  els.deviceName.textContent = name;
  els.deviceButton.title = view?.device.id ?? "";
  document.title = view?.device.name
    ? `${view.device.name} — Simfarm`
    : "Simfarm";

  const state = !connected()
    ? "off"
    : connectingTo
      ? "idle"
      : (view?.health() ?? "off");
  els.dot.className = `dot dot-${state}`;
  els.dot.title = {
    live: "receiving frames",
    idle: "still — idle screen",
    stalled: "no frames / error",
    off: "not connected",
  }[state];

  renderReadout();
  if (!view) {
    els.stage.replaceChildren(emptyNote());
  }
}

async function enableMockDemoDevice() {
  if (!INSTANCE_TOKEN || hostBusy) return;
  await runHostAction("updateSettings", { includeMock: true });
  if (hostState?.running) {
    await runHostAction("restartDaemon");
  } else {
    await runHostAction("startDaemon", { includeMock: true });
  }
}

function emptyNote() {
  const box = document.createElement("div");
  box.className = "empty";

  if (hostState && !hostState.running) {
    const title = document.createElement("div");
    title.className = "empty-name";
    title.textContent = `${hostState.selectedComputer.name} · simfarm stopped`;
    box.append(title);

    if (hostState.message) {
      const msg = document.createElement("div");
      msg.className = hostState.upgradeRequired ? "empty-why bad" : "empty-why";
      msg.textContent = hostState.message;
      box.append(msg);
    } else {
      const hint = document.createElement("div");
      hint.className = "empty-why";
      hint.textContent =
        "Start the simfarm daemon on the selected computer to stream iOS, Android, or WeChat simulators at 1:1 60fps.";
      box.append(hint);
    }

    if (hostState.startCommandPreview) {
      const cmd = document.createElement("code");
      cmd.className = "empty-cmd";
      cmd.textContent = hostState.startCommandPreview;
      box.append(cmd);
    }

    const canStart = hostState.canStart !== false && !hostState.upgradeRequired;
    if (INSTANCE_TOKEN && canStart) {
      const actions = document.createElement("div");
      actions.className = "empty-actions";

      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = "start";
      btn.textContent = hostBusy ? "starting…" : "Start simfarm";
      btn.disabled = hostBusy;
      btn.onclick = () => void runHostAction("startDaemon");
      actions.append(btn);

      if (!hostState.settings?.includeMock) {
        const mockBtn = document.createElement("button");
        mockBtn.type = "button";
        mockBtn.className = "start secondary";
        mockBtn.textContent = "Start with mock device";
        mockBtn.disabled = hostBusy;
        mockBtn.onclick = () => void runHostAction("startDaemon", { includeMock: true });
        actions.append(mockBtn);
      }
      box.append(actions);
    }
    return box;
  }

  if (offered) {
    const name = document.createElement("div");
    name.className = "empty-name";
    name.textContent = offered.name;
    const state = document.createElement("div");
    state.textContent = starting ? "starting simulator…" : "shut down";
    box.append(name, state);

    if (offered.capabilities?.boot) {
      const start = document.createElement("button");
      start.type = "button";
      start.className = "start";
      start.textContent = starting ? "starting…" : "Boot simulator";
      start.disabled = starting;
      start.onclick = startOffered;
      box.append(start);
    } else {
      const why = document.createElement("div");
      why.className = "empty-why";
      why.textContent = "this provider cannot cold-boot the device — start it on the host and it will appear automatically";
      box.append(why);
    }

    if (startError) {
      const err = document.createElement("div");
      err.className = "empty-why bad";
      err.textContent = startError;
      box.append(err);
    }
    return box;
  }

  if (!connected()) {
    const text = document.createElement("div");
    text.textContent = hostBusy ? "starting simfarm…" : "connecting to simfarm…";
    box.append(text);
    return box;
  }

  const booted = devices.filter((d) => d.state === "booted");
  const bootable = devices.filter((d) => d.state !== "booted" && d.capabilities?.boot);
  const compTitle = hostState?.selectedComputer?.name ?? "Simfarm";

  if (devices.length === 0) {
    const title = document.createElement("div");
    title.className = "empty-name";
    title.textContent = `${compTitle} · no simulators detected`;
    const why = document.createElement("div");
    why.className = "empty-why";
    why.textContent =
      "Boot an iOS Simulator, Android Emulator/adb device, or WeChat DevTools project on the target computer — or try the built-in 60fps mock device.";
    box.append(title, why);

    if (INSTANCE_TOKEN && !hostState?.settings?.includeMock) {
      const actions = document.createElement("div");
      actions.className = "empty-actions";
      const mockBtn = document.createElement("button");
      mockBtn.type = "button";
      mockBtn.className = "start";
      mockBtn.textContent = hostBusy ? "starting…" : "Try mock device";
      mockBtn.disabled = hostBusy;
      mockBtn.onclick = () => void enableMockDemoDevice();
      actions.append(mockBtn);
      box.append(actions);
    }
    return box;
  }

  if (booted.length === 0) {
    const title = document.createElement("div");
    title.className = "empty-name";
    title.textContent = `${compTitle} · no booted simulators`;
    const why = document.createElement("div");
    why.className = "empty-why";
    why.textContent = `${devices.length} simulator${devices.length === 1 ? "" : "s"} discovered in shut-down state.`;
    box.append(title, why);

    const actions = document.createElement("div");
    actions.className = "empty-actions";
    if (bootable.length > 0) {
      const first = bootable[0];
      const bootBtn = document.createElement("button");
      bootBtn.type = "button";
      bootBtn.className = "start";
      bootBtn.textContent = `Boot ${first.name}`;
      bootBtn.onclick = async () => {
        offered = first;
        await startOffered();
      };
      actions.append(bootBtn);
    }
    const browseBtn = document.createElement("button");
    browseBtn.type = "button";
    browseBtn.className = "start secondary";
    browseBtn.textContent = `Browse simulators (${devices.length})`;
    browseBtn.onclick = () => {
      openMenu();
      showAll = true;
      renderMenu();
    };
    actions.append(browseBtn);

    if (INSTANCE_TOKEN && !hostState?.settings?.includeMock) {
      const mockBtn = document.createElement("button");
      mockBtn.type = "button";
      mockBtn.className = "start secondary";
      mockBtn.textContent = "Try mock device";
      mockBtn.disabled = hostBusy;
      mockBtn.onclick = () => void enableMockDemoDevice();
      actions.append(mockBtn);
    }
    box.append(actions);
    return box;
  }

  const text = document.createElement("div");
  text.textContent = "Pick a simulator from the selector above";
  box.append(text);
  return box;
}

function renderReadout() {
  const view = active();
  els.readout.hidden = !readoutShown && !errorUntil;
  if (!view) {
    if (!errorUntil) els.readout.textContent = "";
    return;
  }
  const errSpans = [...els.readout.querySelectorAll("span.bad")];
  els.readout.replaceChildren(...view.readout(), ...errSpans);
}

const ICONS = {
  home: ["M3 10.6 12 3.2l9 7.4", "M5.6 9.4V20.4h12.8V9.4"],
  lock: ["M4.8 10.6h14.4v9.8H4.8z", "M8.4 10.6V7.2a3.6 3.6 0 0 1 7.2 0v3.4"],
  back: ["M15 4.8 8 12l7 7.2"],
  app_switch: ["M5 5h14v14H5z"],
  menu: ["M4 7h16", "M4 12h16", "M4 17h16"],
  power: ["M12 3.2v8.6", "M7.4 6.4a8 8 0 1 0 9.2 0"],
  siri: ["M12 4a8 8 0 1 0 0 16 8 8 0 0 0 0-16z", "M12 8.6a3.4 3.4 0 1 0 0 6.8 3.4 3.4 0 0 0 0-6.8z"],
  volume_up: ["M3.6 9.4h3.4L11.4 5.6v12.8L7 14.6H3.6z", "M15.4 12h5", "M17.9 9.5v5"],
  volume_down: ["M3.6 9.4h3.4L11.4 5.6v12.8L7 14.6H3.6z", "M15.4 12h5"],
  camera: ["M3.6 8h4.2l1.6-2.2h5.2L16.2 8h4.2v11.6H3.6z", "M12 10a3.2 3.2 0 1 0 0 6.4 3.2 3.2 0 0 0 0-6.4z"],
  ringer_mute: ["M7.8 17V11a4.2 4.2 0 0 1 8.4 0v6", "M5.8 17h12.4", "M10.3 20h3.4", "M4 4l16 16"],
  action: ["M12 4v16", "M5 8l14 8", "M19 8 5 16"],
  rotate: ["M4.2 12a7.8 7.8 0 0 1 13.4-5.4", "M18 2.8v4h-4", "M19.8 12a7.8 7.8 0 0 1-13.4 5.4", "M6 21.2v-4h4"],
  text: [
    "M3.2 7.4h17.6v9.2H3.2z",
    "M6.6 10.6h.02", "M10 10.6h.02", "M13.6 10.6h.02", "M17 10.6h.02",
    "M7.6 13.6h8.8",
  ],
  info: ["M12 4a8 8 0 1 0 0 16 8 8 0 0 0 0-16z", "M12 11v5.2", "M12 8.1h.01"],
  zoom: ["M10.8 4a6.8 6.8 0 1 0 0 13.6 6.8 6.8 0 0 0 0-13.6z", "M15.8 15.8 20.4 20.4"],
  external: ["M14 4h6v6", "M20 4l-9.5 9.5", "M18 13.5V19a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1V7a1 1 0 0 1 1-1h5.5"],
  chevron_left: ["M15 5 8 12l7 7"],
  chevron_right: ["M9 5l7 7-7 7"],
};

function iconSvg(name) {
  const paths = ICONS[name];
  if (!paths) return null;
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  for (const d of paths) {
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute("d", d);
    svg.append(p);
  }
  return svg;
}

function railButton(icon, label, onClick, abbrText = "") {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "rail-button";
  b.setAttribute("aria-label", label);
  b.onclick = onClick;

  const svg = abbrText ? null : iconSvg(icon);
  if (svg) {
    b.append(svg);
  } else {
    const abbr = document.createElement("span");
    abbr.className = "rail-abbr";
    abbr.textContent = abbrText || label.slice(0, 2);
    b.append(abbr);
  }

  const tag = document.createElement("span");
  tag.className = "rail-label";
  tag.textContent = label;
  b.append(tag);
  return b;
}

function renderControls() {
  const view = active();
  els.rail.replaceChildren();
  els.textRow.hidden = true;
  els.bottomCluster.hidden = true;

  if (!view) {
    els.rail.hidden = true;
    els.railHandle.hidden = true;
    return;
  }
  els.rail.hidden = false;
  els.railHandle.hidden = false;
  els.railHandle.replaceChildren(iconSvg(railOpen ? "chevron_right" : "chevron_left"));
  const caps = view.device.capabilities;

  for (const name of caps.buttons ?? []) {
    const id = BUTTON_ID[name];
    if (id === undefined) continue;
    els.rail.append(
      railButton(name, name, () => {
        view.send({ kind: "button", phase: KEY_PHASE.DOWN, buttonId: id });
        setTimeout(() => view.send({ kind: "button", phase: KEY_PHASE.UP, buttonId: id }), 60);
      }),
    );
  }

  const tools = document.createDocumentFragment();
  if (caps.rotate) {
    tools.append(
      railButton("rotate", "rotate", () => {
        const next = nextOrientation(view.screen?.orientation ?? "portrait");
        request({ op: "rotate", streamId: view.streamId, orientation: next }).catch((e) =>
          showError(e.message),
        );
      }),
    );
  }

  if (caps.text) {
    const toggle = railButton("text", "text", () => {
      els.bottomCluster.hidden = false;
      els.textRow.hidden = !els.textRow.hidden;
      els.bottomCluster.hidden = els.textRow.hidden;
      toggle.classList.toggle("on", !els.textRow.hidden);
      if (!els.textRow.hidden) $(".text-input", els.textRow).focus();
    });
    tools.append(toggle);
  }

  const zoom = railButton("zoom", "zoom", () => {
    zoomPopOpen = !zoomPopOpen;
    renderControls();
  });
  zoom.classList.toggle("on", zoomPopOpen || (zoomChoice !== null && zoomChoice !== 1));
  if (zoomPopOpen) zoom.append(zoomPopover(view));
  tools.append(zoom);

  const info = railButton("info", "info", () => {
    readoutShown = !readoutShown;
    localStorage.setItem(READOUT_KEY, readoutShown ? "1" : "0");
    renderControls();
    renderReadout();
  });
  info.classList.toggle("on", readoutShown);
  tools.append(info);

  if (INSTANCE_TOKEN) {
    tools.append(
      railButton("external", "open in browser", () => {
        void triggerOpenExternalBrowser();
      }),
    );
  }

  if (els.rail.childElementCount > 0 && tools.childElementCount > 0) {
    const sep = document.createElement("div");
    sep.className = "rail-sep";
    els.rail.append(sep);
  }
  els.rail.append(tools);
}

function zoomPopover(view) {
  const pop = document.createElement("div");
  pop.className = "zoom-pop";
  pop.onclick = (e) => e.stopPropagation();

  const value = document.createElement("span");
  value.className = "zoom-value";

  const slider = document.createElement("input");
  slider.type = "range";
  slider.min = String(Math.round(ZOOM_MIN * 100));
  slider.max = "100";
  slider.step = "1";
  slider.setAttribute("aria-label", "zoom");

  const fit = document.createElement("button");
  fit.type = "button";
  fit.className = "zoom-fit";
  fit.textContent = "fit";

  const paint = () => {
    const shown = zoomChoice ?? autoZoom(view.zoom ?? 1);
    value.textContent =
      shown === "fit"
        ? `fit · ${Math.round((view.zoom ?? 1) * 100)}%`
        : `${Math.round(shown * 100)}%`;
    if (shown !== "fit") slider.value = String(Math.round(shown * 100));
    fit.classList.toggle("on", shown === "fit");
    value.classList.toggle("auto", zoomChoice === null);
  };

  const applyLive = () => {
    for (const v of streams.values()) v.layout();
    paint();
    renderReadout();
  };

  slider.oninput = () => {
    zoomChoice = snapZoom(Number(slider.value) / 100);
    localStorage.setItem(ZOOM_KEY, String(zoomChoice));
    applyLive();
  };
  slider.onchange = () => {
    sizedFor = "";
    const cur = streams.get(activeStreamId);
    if (cur) sizeWindowFor(cur);
    applyLive();
  };

  fit.onclick = () => {
    zoomChoice = "fit";
    localStorage.setItem(ZOOM_KEY, "fit");
    sizedFor = "";
    const cur = streams.get(activeStreamId);
    if (cur) sizeWindowFor(cur);
    applyLive();
  };

  paint();
  pop.append(slider, value, fit);
  return pop;
}

function closeZoomPop() {
  if (!zoomPopOpen) return;
  zoomPopOpen = false;
  renderControls();
}

function nextOrientation(current) {
  const ring = ["portrait", "landscape_left", "portrait_upside_down", "landscape_right"];
  return ring[(ring.indexOf(current) + 1) % ring.length] ?? "portrait";
}

let errorUntil = 0;

function showError(message) {
  const span = document.createElement("span");
  span.className = "bad";
  span.textContent = `${els.readout.textContent ? " · " : ""}${message}`;
  els.readout.append(span);
  errorUntil = Date.now() + 6000;
  els.readout.hidden = false;
  setTimeout(() => {
    span.remove();
    if (Date.now() >= errorUntil) {
      errorUntil = 0;
      renderReadout();
    }
  }, 6000);
}

// ---------------------------------------------------------------------------
// Device dropdown
// ---------------------------------------------------------------------------

let menuOpen = false;
let showAll = false;
let menuIndex = 0;

function openMenu() {
  if (hostMenuOpen) closeHostMenu();
  menuOpen = true;
  showAll = false;
  menuIndex = 0;
  els.menu.hidden = false;
  els.deviceButton.setAttribute("aria-expanded", "true");
  els.menuSearch.value = "";
  renderMenu();
  if (!els.menuSearch.hidden) els.menuSearch.focus();
}

function closeMenu() {
  menuOpen = false;
  els.menu.hidden = true;
  els.deviceButton.setAttribute("aria-expanded", "false");
}

function menuRows() {
  const booted = devices.filter((d) => d.state === "booted");
  const rest = devices.filter((d) => d.state !== "booted");
  const query = els.menuSearch.value.trim().toLowerCase();
  const match = (d) => !query || d.name.toLowerCase().includes(query);

  const rows = [];
  for (const d of (showAll || query ? devices : booted).filter(match)) {
    rows.push({ kind: "device", device: d });
  }
  if (!showAll && !query && rest.length > 0) {
    rows.push({ kind: "all", count: devices.length });
  }
  if (streams.size > 0) rows.push({ kind: "detach" });
  return rows;
}

function renderMenu() {
  if (!menuOpen) return;
  els.menuSearch.hidden = devices.length <= SEARCH_THRESHOLD;

  const rows = menuRows();
  if (menuIndex >= rows.length) menuIndex = Math.max(0, rows.length - 1);

  const nodes = rows.map((row, i) => {
    const el = document.createElement("button");
    el.type = "button";
    el.className = "menu-row";
    el.setAttribute("role", "option");
    if (i === menuIndex) el.classList.add("active");

    if (row.kind === "device") {
      el.textContent = row.device.name;
      if (row.device.state !== "booted") el.classList.add("dim");
      if (active()?.device.id === row.device.id) el.classList.add("current");
      el.onclick = () => {
        closeMenu();
        void select(row.device.id);
      };
    } else if (row.kind === "all") {
      el.className += " quiet";
      el.textContent = `show all (${row.count})`;
      el.onclick = () => {
        showAll = true;
        renderMenu();
      };
    } else {
      el.className += " quiet";
      el.textContent = "detach";
      el.onclick = () => {
        closeMenu();
        void detach(activeStreamId);
      };
    }
    return el;
  });

  if (nodes.length === 0) {
    const empty = document.createElement("div");
    empty.className = "menu-empty";
    empty.textContent = devices.length ? "nothing matches" : "no simulators";
    nodes.push(empty);
  }
  els.menuList.replaceChildren(...nodes);
}

function moveMenu(delta) {
  const rows = menuRows();
  if (rows.length === 0) return;
  menuIndex = (menuIndex + delta + rows.length) % rows.length;
  renderMenu();
  els.menuList.children[menuIndex]?.scrollIntoView({ block: "nearest" });
}

els.deviceButton.onclick = () => (menuOpen ? closeMenu() : openMenu());

els.railHandle.onclick = () => {
  railOpen = !railOpen;
  localStorage.setItem(RAIL_KEY, railOpen ? "1" : "0");
  if (!railOpen) zoomPopOpen = false;
  applyRailState();
  for (const v of streams.values()) v.layout();
  renderControls();
  renderReadout();
};

applyRailState();
els.menuSearch.oninput = () => {
  menuIndex = 0;
  renderMenu();
};

addEventListener(
  "pointerdown",
  (e) => {
    if (zoomPopOpen && !(e.target instanceof Element && e.target.closest(".rail-button"))) {
      closeZoomPop();
    }
    if (menuOpen && !els.menu.contains(e.target) && !els.deviceButton.contains(e.target)) {
      closeMenu();
    }
    if (hostMenuOpen && !els.hostMenu.contains(e.target) && !els.hostButton.contains(e.target)) {
      closeHostMenu();
    }
  },
  true,
);

// ---------------------------------------------------------------------------
// Keyboard & IME text injection
// ---------------------------------------------------------------------------

const isTypingTarget = (el) =>
  el instanceof HTMLInputElement ||
  el instanceof HTMLTextAreaElement ||
  el instanceof HTMLSelectElement;

addEventListener("keydown", (e) => {
  if (e.key === "Escape" && zoomPopOpen) {
    e.preventDefault();
    closeZoomPop();
    return;
  }
  if (e.key === "Escape" && hostMenuOpen) {
    e.preventDefault();
    closeHostMenu();
    return;
  }
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    menuOpen ? closeMenu() : openMenu();
    return;
  }
  if (!menuOpen) return;
  if (e.key === "Escape") {
    e.preventDefault();
    closeMenu();
  } else if (e.key === "ArrowDown") {
    e.preventDefault();
    moveMenu(1);
  } else if (e.key === "ArrowUp") {
    e.preventDefault();
    moveMenu(-1);
  } else if (e.key === "Enter") {
    e.preventDefault();
    els.menuList.children[menuIndex]?.click();
  }
});

for (const [type, phase] of [
  ["keydown", KEY_PHASE.DOWN],
  ["keyup", KEY_PHASE.UP],
]) {
  addEventListener(type, (e) => {
    if (
      menuOpen ||
      hostMenuOpen ||
      isTypingTarget(e.target) ||
      isTypingTarget(document.activeElement)
    ) {
      return;
    }
    if (e.metaKey || e.ctrlKey) return;
    active()?.onKey(e, phase);
  });
}

{
  const input = $(".text-input", els.textRow);
  const send = () => {
    const view = active();
    if (!view || !input.value) return;
    view.send({ kind: "text", text: input.value });
    input.value = "";
  };
  $(".send-text", els.textRow).onclick = send;
  let composing = false;
  input.addEventListener("compositionstart", () => (composing = true));
  input.addEventListener("compositionend", () => (composing = false));
  input.addEventListener("keydown", (e) => {
    e.stopPropagation();
    if (e.key === "Enter" && !composing && !e.isComposing) send();
  });
}

// ---------------------------------------------------------------------------
// StreamView — 1:1 WebCodecs H.264 / JPEG renderer + input multiplexer
// ---------------------------------------------------------------------------

class StreamView {
  constructor(streamId, device, codec) {
    this.streamId = streamId;
    this.device = device;
    this.codec = codec;
    this.seq = 1;
    this.pointerDown = false;
    this.frames = 0;
    this.bytes = 0;
    this.fps = 0;
    this.kbps = 0;
    this.lastStatsAt = performance.now();
    this.attachedAt = performance.now();
    this.lastFrameAt = 0;
    this.stalled = false;
    this.decoding = false;
    this.queued = null;
    this.decoder = null;
    this.foreground = "";
    this.rafScheduled = false;
    this.switchingToJpeg = false;

    this.el = els.template.content.firstElementChild.cloneNode(true);
    this.canvas = $("canvas.screen", this.el);
    this.ctx = this.canvas.getContext("2d");
    this.sheet = $(".sheet", this.el);
    this.bezel = $(".bezel", this.el);
    this.loadingEl = $(".loading", this.el);
    this.loadingText = $(".loading-text", this.loadingEl);
    this.painted = false;
    this.sawSeed = false;
    this.gaveUp = false;
    this.waitTimer = setTimeout(() => {
      if (this.painted) return;
      this.gaveUp = true;
      this.renderLoading();
    }, FIRST_FRAME_GRACE_MS);

    const body = bezelFor(device.kind);
    this.bezel.style.setProperty("--bezel-pad", `${body.pad}px`);
    this.bezel.style.setProperty("--bezel-radius", `${body.radius}px`);

    this.applyScreen(
      device.screen ?? { width: 320, height: 640, scale: 1, orientation: "portrait" },
    );
    this.wireInput();
    this.renderLoading();
  }

  destroy() {
    clearTimeout(this.waitTimer);
    try {
      this.decoder?.close();
    } catch {}
    this.el.remove();
  }

  onScreen(screen) {
    this.applyScreen(screen);
    renderControls();
  }

  setForeground(bundleId) {
    this.foreground = bundleId ?? "";
  }

  onDialog(info) {
    const overlays = info.overlays ?? [];
    this.sheet.replaceChildren(...overlays.map((o) => this.sheetBox(o)));
    this.sheet.hidden = overlays.length === 0;
  }

  sheetBox(overlay) {
    const box = document.createElement("div");
    box.className = "sheet-box";
    const r = overlay.rect ?? { x: 0.1, y: 0.35, width: 0.8, height: 0.25 };
    const pct = (n) => `${(n * 100).toFixed(2)}%`;
    Object.assign(box.style, {
      left: pct(r.x),
      top: pct(r.y),
      width: pct(r.width),
      height: pct(r.height),
    });

    const kind = document.createElement("div");
    kind.className = "sheet-kind";
    kind.textContent = overlay.kind;
    box.append(kind);

    const body = document.createElement("div");
    body.className = "sheet-body";
    if (overlay.title) {
      const t = document.createElement("div");
      t.className = "sheet-title";
      t.textContent = overlay.title;
      body.append(t);
    }
    if (overlay.content) {
      const c = document.createElement("div");
      c.className = "sheet-content";
      c.textContent = overlay.content;
      body.append(c);
    }
    box.append(body);

    const buttons = overlay.buttons ?? [];
    if (buttons.length) {
      const row = document.createElement("div");
      row.className = "sheet-buttons";
      for (const b of buttons) {
        const el = document.createElement("button");
        el.type = "button";
        el.className = b.role ?? "";
        el.textContent = b.label || (b.role === "close" ? "✕" : b.role);
        el.onclick = () => this.press(row, b.index);
        row.append(el);
      }
      box.append(row);
    }
    return box;
  }

  async press(row, index) {
    for (const b of row.children) b.disabled = true;
    try {
      const reply = await request({
        op: "dialogPress",
        streamId: this.streamId,
        which: index,
      });
      if (!reply.result?.pressed) this.onDialog({ overlays: [] });
    } catch (err) {
      showError(err.message);
      for (const b of row.children) b.disabled = false;
    }
  }

  markStalled(message) {
    this.stalled = true;
    if (message) showError(message);
  }

  applyScreen(screen) {
    this.screen = screen;
    this.frameRotation = screen.frameRotation ?? 0;
    if (this.canvas.width !== screen.width) this.canvas.width = screen.width;
    if (this.canvas.height !== screen.height) this.canvas.height = screen.height;
    if (this.streamId === activeStreamId) sizeWindowFor(this);
    this.layout();
  }

  points() {
    const scale = this.screen?.scale || 1;
    return {
      width: Math.round((this.screen?.width ?? 0) / scale),
      height: Math.round((this.screen?.height ?? 0) / scale),
    };
  }

  layout() {
    const { width: ptW, height: ptH } = this.points();
    if (!ptW || !ptH) return;

    const room = avail();
    const body = bezelFor(this.device.kind);
    const frame = body.pad * 2 + 2;
    const fits = Math.max(
      0.1,
      Math.min(1, (room.width - frame) / ptW, (room.height - frame) / ptH),
    );
    const wanted = zoomChoice ?? autoZoom(fits);
    this.zoom = wanted === "fit" ? fits : Math.min(wanted, fits);
    this.canvas.style.width = `${Math.round(ptW * this.zoom)}px`;
    this.canvas.style.height = `${Math.round(ptH * this.zoom)}px`;
  }

  readout() {
    const s = this.screen ?? { width: 0, height: 0, scale: 1 };
    const pt = this.points();
    const percent = Math.round((this.zoom ?? 1) * 100);
    const hostLabel = hostState?.selectedComputer?.isLocal === false
      ? `${hostState.selectedComputer.name} · `
      : "";
    const parts = [
      `${hostLabel}${s.width}×${s.height} @${s.scale}x`,
      `${pt.width}×${pt.height}pt`,
    ];

    const nodes = [document.createTextNode(parts.join(" · "))];
    if (percent !== 100) {
      const warn = document.createElement("span");
      warn.className = "warn strong";
      warn.textContent = ` · ${percent}% NOT 1:1`;
      nodes.push(warn);
    } else {
      nodes.push(document.createTextNode(" · 100%"));
    }

    const tail = ` · ${this.codec} · ${this.fps.toFixed(1)} fps · ${formatRate(this.kbps)}`;
    nodes.push(document.createTextNode(tail));
    if (this.foreground) {
      nodes.push(document.createTextNode(` · ${this.foreground}`));
    }
    return nodes;
  }

  health() {
    if (this.stalled) return "stalled";
    if (this.lastFrameAt === 0) {
      return performance.now() - this.attachedAt > 5000 ? "stalled" : "idle";
    }
    return this.fps > 6 ? "live" : "idle";
  }

  onFrame(tag, data) {
    if (tag === VIDEO_TAG.SEED) this.sawSeed = true;
    this.frames++;
    this.bytes += data.length;
    this.lastFrameAt = performance.now();
    this.stalled = false;
    this.tickStats();

    if (this.codec === "jpeg" || tag === VIDEO_TAG.SEED) this.drawJpeg(data);
    else this.decodeH264(tag, data);
  }

  drawJpeg(data) {
    if (this.decoding) {
      this.queued = data;
      return;
    }
    this.decoding = true;
    createImageBitmap(new Blob([data], { type: "image/jpeg" }))
      .then((bmp) => {
        this.paint(bmp, bmp.width, bmp.height);
        bmp.close();
      })
      .catch(() => {})
      .finally(() => {
        this.decoding = false;
        const next = this.queued;
        this.queued = null;
        if (next) this.drawJpeg(next);
      });
  }

  renderLoading() {
    if (!this.loadingEl) return;
    this.loadingEl.hidden = this.painted;
    this.loadingEl.classList.toggle("gave-up", this.gaveUp);
    if (this.painted) return;

    if (!this.gaveUp) {
      this.loadingText.textContent = "waiting for the picture…";
      return;
    }
    this.loadingText.textContent = this.sawSeed
      ? "the first frame arrived but nothing since — is the simulator still running?"
      : "no picture arrived yet — check the simulator window or switch codec/browser";
  }

  paint(source, srcW, srcH) {
    if (!this.painted) {
      this.painted = true;
      clearTimeout(this.waitTimer);
      this.renderLoading();
    }
    const rot = this.frameRotation ?? 0;
    const wantW = rot === 90 || rot === 270 ? srcH : srcW;
    const wantH = rot === 90 || rot === 270 ? srcW : srcH;
    if (this.canvas.width !== wantW || this.canvas.height !== wantH) {
      this.canvas.width = wantW;
      this.canvas.height = wantH;
      this.layout();
      renderReadout();
    }

    const ctx = this.ctx;
    switch (rot) {
      case 90:
        ctx.setTransform(0, 1, -1, 0, this.canvas.width, 0);
        break;
      case 180:
        ctx.setTransform(-1, 0, 0, -1, this.canvas.width, this.canvas.height);
        break;
      case 270:
        ctx.setTransform(0, -1, 1, 0, 0, this.canvas.height);
        break;
      default:
        ctx.setTransform(1, 0, 0, 1, 0, 0);
    }
    ctx.drawImage(source, 0, 0);
    ctx.setTransform(1, 0, 0, 1, 0, 0);

    // Notify Muqun Desktop's offscreen WKWebView dirty tracker (`dirty.js`) that a
    // canvas frame has been painted without running any timer while idle.
    if (!this.rafScheduled) {
      this.rafScheduled = true;
      requestAnimationFrame(() => {
        this.rafScheduled = false;
      });
    }
  }

  fallbackToJpeg(reason) {
    if (this.switchingToJpeg) return;
    const supportsJpeg = (this.device.capabilities?.video ?? []).includes("jpeg");
    if (!supportsJpeg) {
      showError(`${reason} — click 'open in browser' in the rail for H.264 decoding`);
      return;
    }
    this.switchingToJpeg = true;
    jpegFallbackDevices.add(this.device.id);
    const id = this.device.id;
    void select(id, "jpeg");
  }

  decodeH264(tag, data) {
    if (tag === VIDEO_TAG.CONFIG) {
      this.configureDecoder(data);
      return;
    }
    if (!this.decoder || this.decoder.state !== "configured") return;
    try {
      this.decoder.decode(
        new EncodedVideoChunk({
          type: tag === VIDEO_TAG.KEY ? "key" : "delta",
          timestamp: performance.now() * 1000,
          data,
        }),
      );
    } catch {
      /* dropped delta recovers on next IDR */
    }
  }

  configureDecoder(avcC) {
    if (typeof VideoDecoder === "undefined") {
      this.fallbackToJpeg("WebCodecs unavailable");
      return;
    }
    try {
      this.decoder?.close();
    } catch {}
    const codec = `avc1.${[...avcC.slice(1, 4)].map((b) => b.toString(16).padStart(2, "0")).join("")}`;
    const config = { codec, description: avcC, optimizeForLatency: true };

    if (typeof VideoDecoder.isConfigSupported === "function") {
      VideoDecoder.isConfigSupported(config)
        .then((res) => {
          if (res && res.supported === false) {
            this.fallbackToJpeg(`H.264 (${codec}) unsupported in this WebView`);
          }
        })
        .catch(() => {});
    }

    try {
      this.decoder = new VideoDecoder({
        output: (frame) => {
          this.paint(frame, frame.displayWidth, frame.displayHeight);
          frame.close();
        },
        error: (err) => {
          this.fallbackToJpeg(String(err));
        },
      });
      this.decoder.configure(config);
    } catch (err) {
      this.fallbackToJpeg(String(err));
    }
  }

  tickStats() {
    const now = performance.now();
    const dt = now - this.lastStatsAt;
    if (dt < 1000) return;
    this.fps = (this.frames * 1000) / dt;
    this.kbps = (this.bytes * 8) / dt;
    this.frames = 0;
    this.bytes = 0;
    this.lastStatsAt = now;
    if (this.streamId === activeStreamId) {
      renderReadout();
      renderChrome();
    }
  }

  wireInput() {
    const c = this.canvas;

    c.addEventListener("pointerdown", (e) => {
      c.setPointerCapture(e.pointerId);
      this.pointerDown = true;
      c.classList.add("dragging");
      this.el.focus({ preventScroll: true });
      activeStreamId = this.streamId;
      this.sendPointer(e, TOUCH_PHASE.BEGIN);
    });
    c.addEventListener("pointermove", (e) => {
      if (!this.pointerDown) return;
      this.sendPointer(e, TOUCH_PHASE.MOVE);
    });
    const up = (e) => {
      if (!this.pointerDown) return;
      this.pointerDown = false;
      c.classList.remove("dragging");
      this.sendPointer(e, TOUCH_PHASE.END);
    };
    c.addEventListener("pointerup", up);
    c.addEventListener("pointercancel", up);

    c.addEventListener(
      "wheel",
      (e) => {
        e.preventDefault();
        if (!this.device.capabilities.scroll) return;
        const { x, y } = this.normalize(e);
        this.send({
          kind: "scroll",
          dx: -e.deltaX / Math.max(1, this.canvas.clientWidth),
          dy: -e.deltaY / Math.max(1, this.canvas.clientHeight),
          anchorX: x,
          anchorY: y,
        });
      },
      { passive: false },
    );
  }

  onKey(e, phase) {
    const usage = hidUsage(e.code);
    if (usage === undefined) return;
    e.preventDefault();
    this.send({ kind: "key", phase, usage });
  }

  normalize(e) {
    const r = this.canvas.getBoundingClientRect();
    return {
      x: clamp01((e.clientX - r.left) / Math.max(1, r.width)),
      y: clamp01((e.clientY - r.top) / Math.max(1, r.height)),
    };
  }

  sendPointer(e, phase) {
    const { x, y } = this.normalize(e);
    const seq = this.seq++ & 0xffff;

    if (e.shiftKey && this.device.capabilities.multitouch) {
      this.send({
        kind: "multitouch",
        phase,
        x1: x,
        y1: y,
        x2: clamp01(1 - x),
        y2: clamp01(1 - y),
        seq,
      });
      return;
    }

    this.send({ kind: "touch", phase, x, y, seq, edge: this.edgeFor(phase, x, y) });
  }

  edgeFor(phase, x, y) {
    if (!this.device.capabilities.edgeGesture) return TOUCH_EDGE.NONE;
    if (phase === TOUCH_PHASE.BEGIN) {
      const m = 0.03;
      this.edge =
        y > 1 - m
          ? TOUCH_EDGE.BOTTOM
          : y < m
            ? TOUCH_EDGE.TOP
            : x < m
              ? TOUCH_EDGE.LEFT
              : x > 1 - m
                ? TOUCH_EDGE.RIGHT
                : TOUCH_EDGE.NONE;
    }
    return this.edge ?? TOUCH_EDGE.NONE;
  }

  send(msg) {
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    ws.send(encodeInput(this.streamId, msg));
  }
}

// ---------------------------------------------------------------------------
// Helpers & bootstrap
// ---------------------------------------------------------------------------

function clamp01(v) {
  return v < 0 ? 0 : v > 1 ? 1 : v;
}

function formatRate(kbps) {
  return kbps >= 1000 ? `${(kbps / 1000).toFixed(1)} Mbit/s` : `${Math.round(kbps)} kbit/s`;
}

function hidUsage(code) {
  if (/^Key[A-Z]$/.test(code)) return 0x04 + (code.charCodeAt(3) - 65);
  if (/^Digit[1-9]$/.test(code)) return 0x1e + (code.charCodeAt(5) - 49);
  if (code === "Digit0") return 0x27;
  if (/^F([1-9]|1[0-2])$/.test(code)) return 0x3a + Number(code.slice(1)) - 1;
  return {
    Enter: 0x28,
    Escape: 0x29,
    Backspace: 0x2a,
    Tab: 0x2b,
    Space: 0x2c,
    Minus: 0x2d,
    Equal: 0x2e,
    BracketLeft: 0x2f,
    BracketRight: 0x30,
    Backslash: 0x31,
    Semicolon: 0x33,
    Quote: 0x34,
    Backquote: 0x35,
    Comma: 0x36,
    Period: 0x37,
    Slash: 0x38,
    CapsLock: 0x39,
    Home: 0x4a,
    PageUp: 0x4b,
    Delete: 0x4c,
    End: 0x4d,
    PageDown: 0x4e,
    ArrowRight: 0x4f,
    ArrowLeft: 0x50,
    ArrowDown: 0x51,
    ArrowUp: 0x52,
  }[code];
}

new ResizeObserver(() => {
  const view = active();
  if (!view) return;
  view.layout();
  renderReadout();
}).observe(document.body);

async function bootstrap() {
  renderAll();
  if (INSTANCE_TOKEN) {
    hostBusy = true;
    renderChrome();
    try {
      const state = await rpcCall("getState");
      hostBusy = false;
      applyHostState(state);
      syncHostConfigForm();
      if (state.running) connect();
    } catch (err) {
      hostBusy = false;
      showError(err.message);
      connect();
    }
  } else {
    connect();
  }
}

void bootstrap();

window.simfarmApplyTheme = (theme) => applyTheme(theme);

window.simfarmSetAppearance = (mode) => {
  setMode(mode);
  for (const view of streams.values()) pushAppearance(view);
};

window.simfarm = {
  attach,
  detach,
  select,
  request,
  get devices() {
    return devices;
  },
  get streams() {
    return streams;
  },
  get hostState() {
    return hostState;
  },
  connected,
  get busy() {
    return connectingTo !== null || hostBusy;
  },
  send: (streamId, msg) => streams.get(streamId)?.send(msg),
  canvasOf: (streamId) => streams.get(streamId)?.canvas ?? null,
  windowTargetFor,
};
