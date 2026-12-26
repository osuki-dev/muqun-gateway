import { spawn, type ChildProcess } from "node:child_process";
import { constants as fsConstants } from "node:fs";
import { access, stat } from "node:fs/promises";
import { createServer as createNetServer, Socket } from "node:net";
import { homedir } from "node:os";
import { isAbsolute, join } from "node:path";

import { createPluginStore } from "@muqun/desktop";

import {
  BUTTON_ID,
  KEY_PHASE,
  TOUCH_PHASE,
  VIDEO_TAG,
  clamp01,
  decodeFrame,
  detectTouchEdge,
  encodeControl,
  encodeInput,
  hidUsageForKey,
  mapRawFramePointToDisplay,
  parseJpegDimensions,
  type Codec,
  type FrameRotation,
  type Orientation,
  type SimfarmDevice,
  type SimfarmDialogOverlay,
  type SimfarmScreen,
} from "./protocol.ts";
import type {
  PairedComputerInfo,
  SimfarmAndroidMaxSize,
  SimfarmConnectionMode,
  SimfarmHealthSummary,
  SimfarmHostState,
  SimfarmSettings,
  SimfarmTargetOs,
  SimfarmTransportTier,
} from "./rpc.ts";

export const DEFAULT_SETTINGS: SimfarmSettings = Object.freeze({
  machine: "local",
  port: 8801,
  providers: "auto",
  includeMock: false,
  autoStart: true,
  syncAppearance: true,
  androidMaxSize: "1024",
  commandPath: "",
  connectionMode: "gateway",
  sshHost: "",
  directUrl: "",
});

const KNOWN_PROVIDERS = new Set(["mock", "ios", "android", "wechat"]);
const VALID_ORIENTATIONS = new Set<Orientation>([
  "portrait",
  "portrait_upside_down",
  "landscape_left",
  "landscape_right",
]);

export interface ObservationRecord {
  readonly machine: string;
  readonly deviceId: string;
  readonly deviceName: string;
  readonly kind: string;
  readonly imageWidth: number;
  readonly imageHeight: number;
  readonly screen: SimfarmScreen;
  readonly frameRotation: FrameRotation;
  readonly observedAtMs: number;
}

interface LocalPidRecord {
  readonly pid: number;
  readonly port: number;
  readonly startedAtMs: number;
}

export function validateSshHost(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  if (trimmed.startsWith("-") || trimmed.length > 253 || /[\x00-\x20\x7f]/.test(trimmed)) {
    throw new Error(`Invalid SSH host "${trimmed}": expected "host" or "user@host".`);
  }
  if (!/^([A-Za-z0-9._-]+@)?([A-Za-z0-9._-]+|\[[0-9A-Fa-f:]+\])$/.test(trimmed)) {
    throw new Error(`Invalid SSH host "${trimmed}": expected "host" or "user@host".`);
  }
  return trimmed;
}

export function validateDirectUrl(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    throw new Error(`Invalid Simfarm URL "${trimmed}".`);
  }
  if (parsed.username || parsed.password) {
    throw new Error("Simfarm URL must not embed credentials.");
  }
  const isHttps = parsed.protocol === "https:";
  const isLoopbackHttp =
    parsed.protocol === "http:" &&
    (parsed.hostname === "127.0.0.1" || parsed.hostname === "localhost" || parsed.hostname === "[::1]");
  if (!isHttps && !isLoopbackHttp) {
    throw new Error(
      "Direct Simfarm URL must use https:// or loopback http://127.0.0.1:<port> (plain HTTP IPs disable WebCodecs H.264). Use Gateway or SSH mode for remote HTTP hosts.",
    );
  }
  return parsed.origin;
}

export function normalizeSettings(raw: unknown): SimfarmSettings {
  const obj =
    raw !== null && typeof raw === "object" && !Array.isArray(raw)
      ? (raw as Record<string, unknown>)
      : {};
  const machine =
    typeof obj.machine === "string" &&
    obj.machine.trim().length > 0 &&
    obj.machine.trim().length <= 128 &&
    !/[\x00-\x1f\x7f]/.test(obj.machine)
      ? obj.machine.trim()
      : DEFAULT_SETTINGS.machine;
  const port =
    typeof obj.port === "number" &&
    Number.isInteger(obj.port) &&
    obj.port >= 1024 &&
    obj.port <= 65535
      ? obj.port
      : typeof obj.port === "string" &&
          /^\d+$/.test(obj.port.trim()) &&
          Number(obj.port.trim()) >= 1024 &&
          Number(obj.port.trim()) <= 65535
        ? Number(obj.port.trim())
        : DEFAULT_SETTINGS.port;
  const providers =
    typeof obj.providers === "string" &&
    obj.providers.trim().length > 0 &&
    obj.providers.trim().length <= 64 &&
    /^[A-Za-z,\s]+$/.test(obj.providers)
      ? obj.providers
          .split(",")
          .map((s) => s.trim().toLowerCase())
          .filter(Boolean)
          .join(",") || "auto"
      : DEFAULT_SETTINGS.providers;
  const includeMock =
    typeof obj.includeMock === "boolean" ? obj.includeMock : DEFAULT_SETTINGS.includeMock;
  const autoStart =
    typeof obj.autoStart === "boolean" ? obj.autoStart : DEFAULT_SETTINGS.autoStart;
  const syncAppearance =
    typeof obj.syncAppearance === "boolean"
      ? obj.syncAppearance
      : DEFAULT_SETTINGS.syncAppearance;
  const androidMaxSize: SimfarmAndroidMaxSize =
    obj.androidMaxSize === "640" ||
    obj.androidMaxSize === "1024" ||
    obj.androidMaxSize === "1440" ||
    obj.androidMaxSize === "1920"
      ? obj.androidMaxSize
      : DEFAULT_SETTINGS.androidMaxSize;
  const commandPath =
    typeof obj.commandPath === "string" &&
    obj.commandPath.trim().length <= 512 &&
    !/[\x00-\x1f\x7f]/.test(obj.commandPath)
      ? obj.commandPath.trim()
      : "";
  const connectionMode: SimfarmConnectionMode =
    obj.connectionMode === "ssh" || obj.connectionMode === "direct" || obj.connectionMode === "gateway"
      ? obj.connectionMode
      : DEFAULT_SETTINGS.connectionMode;
  let sshHost = "";
  if (typeof obj.sshHost === "string" && obj.sshHost.trim()) {
    try {
      sshHost = validateSshHost(obj.sshHost);
    } catch {
      sshHost = "";
    }
  }
  let directUrl = "";
  if (typeof obj.directUrl === "string" && obj.directUrl.trim()) {
    try {
      directUrl = validateDirectUrl(obj.directUrl);
    } catch {
      directUrl = "";
    }
  }

  return Object.freeze({
    machine,
    port,
    providers,
    includeMock,
    autoStart,
    syncAppearance,
    androidMaxSize,
    commandPath,
    connectionMode,
    sshHost,
    directUrl,
  });
}

export function createSettingsStore(directory?: string) {
  return createPluginStore<SimfarmSettings>({
    name: "settings",
    defaults: DEFAULT_SETTINGS,
    parse: normalizeSettings,
    ...(directory ? { directory } : {}),
  });
}

export function createObservationStore(directory?: string) {
  return createPluginStore<{ records: Record<string, ObservationRecord> }>({
    name: "observations",
    defaults: { records: {} },
    ...(directory ? { directory } : {}),
  });
}

function createLocalPidStore(directory?: string) {
  return createPluginStore<LocalPidRecord | null>({
    name: "local-daemon",
    defaults: null,
    ...(directory ? { directory } : {}),
  });
}

export function localPlatformOs(): SimfarmTargetOs {
  return process.platform === "darwin"
    ? "macos"
    : process.platform === "win32"
      ? "windows"
      : "linux";
}

export function normalizeTargetOs(raw: unknown): SimfarmTargetOs | null {
  if (typeof raw !== "string") return null;
  const lower = raw.trim().toLowerCase();
  if (!lower) return null;
  if (lower.includes("macos") || lower.includes("darwin")) return "macos";
  if (
    lower.includes("windows") ||
    lower === "win32" ||
    lower.includes("mingw") ||
    lower.includes("msys") ||
    lower.includes("cygwin")
  ) {
    return "windows";
  }
  if (lower.includes("linux")) return "linux";
  return null;
}

export function isPrivateOrTailscaleIpLiteral(rawHost: string): boolean {
  const host = rawHost.trim().replace(/^\[|\]$/g, "").toLowerCase();
  if (!host) return false;
  if (host === "::1") return true;
  if (host.startsWith("::ffff:")) {
    return isPrivateOrTailscaleIpLiteral(host.slice(7));
  }
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (v4) {
    const a = Number(v4[1]);
    const b = Number(v4[2]);
    const c = Number(v4[3]);
    const d = Number(v4[4]);
    if (a > 255 || b > 255 || c > 255 || d > 255) return false;
    return (
      a === 127 ||
      a === 10 ||
      (a === 172 && b >= 16 && b <= 31) ||
      (a === 192 && b === 168) ||
      (a === 100 && (b & 0xc0) === 64)
    );
  }
  if (host.includes(":")) {
    const firstGroup = host.split(":")[0] ?? "";
    if (/^[0-9a-f]{1,4}$/.test(firstGroup)) {
      const val = Number.parseInt(firstGroup, 16);
      return (val & 0xfe00) === 0xfc00;
    }
  }
  return false;
}

export function looksLikeOpaqueComputerId(raw: string): boolean {
  const trimmed = raw.trim();
  const core = trimmed.replace(/^(?:srv-|p-)/i, "");
  if (/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(core)) {
    return true;
  }
  return /^[0-9a-f]{24,}$/i.test(core);
}

function parseHostFromUrl(rawUrl: unknown): string | null {
  if (typeof rawUrl !== "string" || !rawUrl.trim()) return null;
  try {
    const parsed = new URL(rawUrl.trim());
    const h = parsed.hostname.replace(/^\[|\]$/g, "").trim();
    return h || null;
  } catch {
    return null;
  }
}

function extractExplicitFriendlyName(candidates: ReadonlyArray<unknown>): string | null {
  for (const item of candidates) {
    if (typeof item !== "string") continue;
    const cleaned = item.trim().replace(/\.local$/i, "").trim();
    if (!cleaned) continue;
    const lower = cleaned.toLowerCase();
    if (lower === "local" || lower === "self" || lower === "all") continue;
    if (looksLikeOpaqueComputerId(cleaned)) continue;
    if (/^Paired Computer \(.+\)$/i.test(cleaned)) continue;
    return cleaned;
  }
  return null;
}

function resolveFriendlyComputerName(
  candidates: ReadonlyArray<unknown>,
  host: string | null,
  fallbackId: string,
): { name: string; explicit: boolean } {
  const explicit = extractExplicitFriendlyName(candidates);
  if (explicit) {
    return { name: explicit, explicit: true };
  }
  if (host) {
    if (
      !/^\d{1,3}(?:\.\d{1,3}){3}$/.test(host) &&
      !host.includes(":") &&
      host.toLowerCase() !== "localhost"
    ) {
      const firstLabel = host.split(".")[0]?.trim() ?? "";
      if (firstLabel && !looksLikeOpaqueComputerId(firstLabel)) {
        return { name: firstLabel, explicit: true };
      }
    }
    return { name: `Paired Computer (${host})`, explicit: false };
  }
  return { name: fallbackId, explicit: false };
}

export function normalizeComputerList(rawItems: ReadonlyArray<unknown>): PairedComputerInfo[] {
  const localOs = localPlatformOs();
  const localEntry: PairedComputerInfo = {
    id: "local",
    name: "This Computer",
    isLocal: true,
    online: true,
    reachable: true,
    os: localOs,
    host: "127.0.0.1",
    capabilities: ["simfarm_loopback_v1"],
    privateNetwork: true,
    source: "local",
  };

  const merged: Array<{
    id: string;
    serverId?: string;
    name: string;
    hasExplicitName: boolean;
    online: boolean;
    os: SimfarmTargetOs | null;
    host: string | null;
    capabilities: string[];
    privateNetwork: boolean;
    source?: string;
  }> = [];

  for (const raw of rawItems) {
    if (!raw || typeof raw !== "object") continue;
    const rec = raw as Record<string, unknown>;
    if (rec.isLocal === true) continue;
    const id =
      (typeof rec.id === "string" && rec.id.trim()) ||
      (typeof rec.server_id === "string" && rec.server_id.trim()) ||
      (typeof rec.peer_id === "string" && rec.peer_id.trim()) ||
      "";
    if (!id || isLocalMachineId(id) || id.toLowerCase() === "all") continue;
    const serverId =
      typeof rec.server_id === "string" && rec.server_id.trim()
        ? rec.server_id.trim()
        : typeof rec.serverId === "string" && rec.serverId.trim()
          ? rec.serverId.trim()
          : undefined;
    const host =
      typeof rec.host === "string" && rec.host.trim()
        ? rec.host.trim().replace(/^\[|\]$/g, "")
        : parseHostFromUrl(rec.url);
    const online =
      typeof rec.online === "boolean"
        ? rec.online
        : typeof rec.reachable === "boolean"
          ? rec.reachable
          : false;
    const os = normalizeTargetOs(rec.os ?? rec.platform);
    const capabilities = Array.isArray(rec.capabilities)
      ? rec.capabilities.filter((c): c is string => typeof c === "string" && c.length > 0)
      : [];
    const { name, explicit: hasExplicitName } = resolveFriendlyComputerName(
      [rec.name, rec.label, rec.hostname],
      host,
      id,
    );
    const privateNetwork =
      typeof rec.privateNetwork === "boolean"
        ? rec.privateNetwork
        : host !== null && isPrivateOrTailscaleIpLiteral(host);
    const source = typeof rec.source === "string" ? rec.source : undefined;

    // Filter stale nameless offline loopback orphan artifacts
    const nonOpaqueId = !looksLikeOpaqueComputerId(id) && !/^[0-9a-f]{1,2}$/i.test(id);
    if (
      !online &&
      !hasExplicitName &&
      !nonOpaqueId &&
      (!host || host === "127.0.0.1" || host === "localhost" || host === "::1")
    ) {
      continue;
    }

    const existing = merged.find(
      (m) =>
        m.id === id ||
        (serverId && (m.id === serverId || m.serverId === serverId)) ||
        (m.serverId && m.serverId === id) ||
        (host &&
          m.host === host &&
          host !== "127.0.0.1" &&
          host !== "localhost" &&
          (m.name.toLowerCase() === name.toLowerCase() || !m.hasExplicitName || !hasExplicitName)),
    );
    if (existing) {
      existing.online = existing.online || online;
      if (!existing.os && os) existing.os = os;
      if (!existing.host && host) existing.host = host;
      if (!existing.hasExplicitName && hasExplicitName) {
        existing.name = name;
        existing.hasExplicitName = true;
      } else if (looksLikeOpaqueComputerId(existing.name) && !looksLikeOpaqueComputerId(name)) {
        existing.name = name;
      }
      for (const cap of capabilities) {
        if (!existing.capabilities.includes(cap)) existing.capabilities.push(cap);
      }
      existing.privateNetwork = existing.privateNetwork || privateNetwork;
      continue;
    }

    merged.push({
      id,
      ...(serverId ? { serverId } : {}),
      name,
      hasExplicitName,
      online,
      os,
      host,
      capabilities,
      privateNetwork,
      ...(source ? { source } : {}),
    });
  }

  merged.sort((a, b) => {
    if (a.online !== b.online) return a.online ? -1 : 1;
    return a.name.toLowerCase().localeCompare(b.name.toLowerCase());
  });

  return [
    localEntry,
    ...merged.map((m) => ({
      id: m.id,
      ...(m.serverId ? { serverId: m.serverId } : {}),
      name: m.name,
      isLocal: false,
      online: m.online,
      reachable: m.online,
      os: m.os,
      host: m.host,
      capabilities: m.capabilities,
      privateNetwork: m.privateNetwork,
      ...(m.source ? { source: m.source } : {}),
    })),
  ];
}

export function resolveProvidersForPlatform(
  rawProviders: string,
  includeMock: boolean,
  targetOs: string | null | undefined = localPlatformOs(),
): string[] {
  const normalizedOs = normalizeTargetOs(targetOs) ?? "linux";
  const supported =
    normalizedOs === "macos"
      ? ["ios", "android", "wechat", "mock"]
      : normalizedOs === "windows"
        ? ["android", "wechat", "mock"]
        : ["android", "mock"];
  const tokens = rawProviders
    .split(",")
    .map((p) => p.trim().toLowerCase())
    .filter(Boolean);
  let list: string[];
  if (tokens.length === 0 || tokens.includes("auto")) {
    list = supported.filter((p) => p !== "mock");
    if (includeMock || list.length === 0) list.push("mock");
  } else {
    list = tokens.filter((p) => KNOWN_PROVIDERS.has(p) && supported.includes(p));
    if (includeMock && !list.includes("mock")) list.push("mock");
    if (!includeMock && list.length > 1) list = list.filter((p) => p !== "mock");
    if (list.length === 0) list = ["mock"];
  }
  return list;
}

export function formatStartCommandPreview(
  settings: SimfarmSettings,
  targetOs?: string | null,
  options?: { bindHost?: string; isLocal?: boolean },
): string {
  const bindHost = options?.bindHost?.trim() || "127.0.0.1";
  const isLocal = options?.isLocal ?? true;
  const knownOs = normalizeTargetOs(targetOs) ?? (isLocal ? localPlatformOs() : null);
  const base = settings.commandPath ? settings.commandPath : "npx simfarm";

  if (!knownOs) {
    const rawTokens = settings.providers
      .split(",")
      .map((s) => s.trim().toLowerCase())
      .filter(Boolean);
    const previewProviders =
      rawTokens.length === 0 || rawTokens.includes("auto") ? ["auto"] : rawTokens;
    if (settings.includeMock && !previewProviders.includes("mock")) {
      previewProviders.push("mock");
    }
    return `${base} --host ${bindHost} --port ${settings.port} --providers ${previewProviders.join(",")}`;
  }

  const providers = resolveProvidersForPlatform(
    settings.providers,
    settings.includeMock,
    knownOs,
  );
  const maxFlag =
    providers.includes("android") && settings.androidMaxSize !== "1024"
      ? ` --android-max-size ${settings.androidMaxSize}`
      : "";
  return `${base} --host ${bindHost} --port ${settings.port} --providers ${providers.join(",")}${maxFlag}`;
}

export function isLocalMachineId(machine: string | undefined): boolean {
  const m = (machine ?? "").trim().toLowerCase();
  return !m || m === "local" || m === "self";
}

export interface SshExecResult {
  readonly ok: boolean;
  readonly exitCode: number;
  readonly stdout: string;
  readonly stderr: string;
}

export interface SimfarmRuntimeOptions {
  readonly dataDir?: string;
  readonly home?: string;
  readonly bridgeUrl?: string;
  readonly bridgeToken?: string;
  readonly fetch?: typeof globalThis.fetch;
  readonly sshExec?: (sshHost: string, remoteCommand: string, timeoutMs?: number) => Promise<SshExecResult>;
}

function isValidHealthPayload(raw: unknown): raw is SimfarmHealthSummary {
  if (!raw || typeof raw !== "object") return false;
  const r = raw as Record<string, unknown>;
  return (
    r.ok === true &&
    typeof r.devices === "number" &&
    typeof r.booted === "number" &&
    typeof r.sessions === "number"
  );
}

async function probeDirectHttpHealth(
  baseOrigin: string,
  fetchImpl: typeof globalThis.fetch,
  timeoutMs = 2200,
): Promise<SimfarmHealthSummary | null> {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), timeoutMs);
  try {
    const resp = await fetchImpl(`${baseOrigin.replace(/\/$/, "")}/healthz`, {
      signal: ctrl.signal,
    });
    if (!resp.ok) return null;
    const data: unknown = await resp.json();
    return isValidHealthPayload(data) ? data : null;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

async function allocateEphemeralLoopbackPort(): Promise<number> {
  return new Promise<number>((resolve, reject) => {
    const srv = createNetServer();
    srv.once("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close((err) => {
        if (err || !port) reject(err ?? new Error("Failed to allocate loopback port"));
        else resolve(port);
      });
    });
  });
}

async function waitForLoopbackTcp(port: number, timeoutMs: number): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const ok = await new Promise<boolean>((resolve) => {
      const sock = new Socket();
      const done = (val: boolean) => {
        sock.destroy();
        resolve(val);
      };
      sock.setTimeout(400);
      sock.once("connect", () => done(true));
      sock.once("error", () => done(false));
      sock.once("timeout", () => done(false));
      sock.connect(port, "127.0.0.1");
    });
    if (ok) return true;
    await new Promise((r) => setTimeout(r, 150));
  }
  return false;
}

export interface ManagedSshTunnel {
  readonly sshHost: string;
  readonly remotePort: number;
  readonly localPort: number;
  close(): void;
}

export async function openManagedSshTunnel(
  rawSshHost: string,
  remotePort: number,
  timeoutMs = 10_000,
): Promise<ManagedSshTunnel> {
  const sshHost = validateSshHost(rawSshHost);
  if (!sshHost) {
    throw new Error("SSH mode requires a non-empty `sshHost` (e.g. `mini` or `user@mini`).");
  }
  const localPort = await allocateEphemeralLoopbackPort();
  const child: ChildProcess = spawn(
    "ssh",
    [
      "-N",
      "-o",
      "BatchMode=yes",
      "-o",
      "ExitOnForwardFailure=yes",
      "-o",
      "ServerAliveInterval=20",
      "-o",
      "ServerAliveCountMax=3",
      "-L",
      `127.0.0.1:${localPort}:127.0.0.1:${remotePort}`,
      "--",
      sshHost,
    ],
    {
      stdio: ["ignore", "ignore", "pipe"],
    },
  );
  let stderrTail = "";
  child.stderr?.on("data", (chunk: Buffer) => {
    stderrTail = (stderrTail + chunk.toString("utf8")).slice(-1024);
  });
  let exited = false;
  child.once("exit", () => {
    exited = true;
  });

  const ready = await waitForLoopbackTcp(localPort, timeoutMs);
  if (!ready || exited) {
    try {
      child.kill("SIGTERM");
    } catch {}
    throw new Error(
      `Could not establish SSH tunnel to ${sshHost}:127.0.0.1:${remotePort}${stderrTail.trim() ? ` (${stderrTail.trim()})` : ""}`,
    );
  }

  return {
    sshHost,
    remotePort,
    localPort,
    close() {
      if (!exited) {
        try {
          child.kill("SIGTERM");
        } catch {}
      }
    },
  };
}

function buildSanitizedChildEnv(homeOverride?: string): NodeJS.ProcessEnv {
  const clean: NodeJS.ProcessEnv = {};
  for (const [key, val] of Object.entries(process.env)) {
    if (val === undefined) continue;
    if (key.startsWith("MUQUN_")) continue;
    clean[key] = val;
  }
  const home = homeOverride ?? homedir();
  const extraPaths = [
    join(home, ".local", "share", "mise", "shims"),
    join(home, ".volta", "bin"),
    join(home, ".asdf", "shims"),
    join(home, ".bun", "bin"),
    join(home, ".local", "bin"),
    "/opt/homebrew/bin",
    "/usr/local/bin",
    join(home, "Library", "Android", "sdk", "platform-tools"),
    join(home, "Android", "Sdk", "platform-tools"),
  ];
  clean.PATH = [...extraPaths, clean.PATH ?? ""].filter(Boolean).join(":");
  return clean;
}

function posixQuote(raw: string): string {
  return `'${raw.replace(/'/g, "'\"'\"'")}'`;
}

function buildSshDetachedStopScript(port: number): string {
  return `CACHE_DIR="$HOME/.cache/muqun-simfarm"
PIDFILE="$CACHE_DIR/simfarm-${port}.pid"
if [ -f "$PIDFILE" ]; then
  OLD_PID=$(tr -d '[:space:]' < "$PIDFILE" 2>/dev/null || true)
  case "$OLD_PID" in ''|*[!0-9]*) OLD_PID="" ;; esac
  if [ -n "$OLD_PID" ] && kill -0 "$OLD_PID" 2>/dev/null; then
    OLD_CMD=$(ps -p "$OLD_PID" -o command= 2>/dev/null || ps -p "$OLD_PID" -o args= 2>/dev/null || true)
    case "$OLD_CMD" in
      *simfarm*|*main.ts*|*main.js*|*node*|*bun*)
        kill -TERM -"$OLD_PID" 2>/dev/null || kill -TERM "$OLD_PID" 2>/dev/null || true
        i=0
        while [ "$i" -lt 15 ] && kill -0 "$OLD_PID" 2>/dev/null; do sleep 0.2; i=$((i + 1)); done
        if kill -0 "$OLD_PID" 2>/dev/null; then
          kill -KILL -"$OLD_PID" 2>/dev/null || kill -KILL "$OLD_PID" 2>/dev/null || true
        fi
        ;;
    esac
  fi
  rm -f "$PIDFILE"
fi`;
}

function buildSshDetachedStartScript(
  settings: SimfarmSettings,
  targetOs: SimfarmTargetOs,
): string {
  const providers = resolveProvidersForPlatform(
    settings.providers,
    settings.includeMock,
    targetOs,
  );
  let flagArgs = `--host '127.0.0.1' --port ${settings.port} --providers ${posixQuote(providers.join(","))}`;
  if (providers.includes("android") && settings.androidMaxSize !== "1024") {
    flagArgs += ` --android-max-size ${settings.androidMaxSize}`;
  }
  const stopOld = buildSshDetachedStopScript(settings.port);
  const customTrim = settings.commandPath.trim();
  const resolveCmd = customTrim
    ? `CUSTOM_PATH=${customTrim.startsWith("~/") ? `"$HOME"/${posixQuote(customTrim.slice(2))}` : posixQuote(customTrim)}
if [ -d "$CUSTOM_PATH" ]; then
  if [ -f "$CUSTOM_PATH/src/main.ts" ] && command -v node >/dev/null 2>&1; then
    LAUNCH_CWD="$CUSTOM_PATH"; CMD_BIN=$(command -v node); set -- src/main.ts ${flagArgs}
  elif [ -f "$CUSTOM_PATH/dist/main.js" ] && command -v node >/dev/null 2>&1; then
    LAUNCH_CWD="$CUSTOM_PATH"; CMD_BIN=$(command -v node); set -- dist/main.js ${flagArgs}
  else
    echo "Custom Simfarm directory lacks src/main.ts or dist/main.js" >&2; exit 2
  fi
else
  CMD_BIN="$CUSTOM_PATH"; set -- ${flagArgs}
fi`
    : `if command -v simfarm >/dev/null 2>&1; then
  CMD_BIN=$(command -v simfarm); set -- ${flagArgs}
elif [ -f "$HOME/Work/simfarm/src/main.ts" ] && command -v node >/dev/null 2>&1; then
  LAUNCH_CWD="$HOME/Work/simfarm"; CMD_BIN=$(command -v node); set -- src/main.ts ${flagArgs}
elif [ -f "$HOME/simfarm/src/main.ts" ] && command -v node >/dev/null 2>&1; then
  LAUNCH_CWD="$HOME/simfarm"; CMD_BIN=$(command -v node); set -- src/main.ts ${flagArgs}
elif command -v bunx >/dev/null 2>&1; then
  CMD_BIN=$(command -v bunx); set -- simfarm ${flagArgs}
elif command -v npx >/dev/null 2>&1; then
  CMD_BIN=$(command -v npx); set -- --yes simfarm ${flagArgs}
else
  echo "Simfarm requires simfarm, Node.js (npx), or Bun (bunx)." >&2; exit 127
fi`;

  return `export PATH="$HOME/.local/share/mise/shims:$HOME/.volta/bin:$HOME/.asdf/shims:$HOME/.bun/bin:$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$HOME/Library/Android/sdk/platform-tools:$HOME/Android/Sdk/platform-tools:$PATH"
if ! command -v node >/dev/null 2>&1 && [ -d "$HOME/.nvm/versions/node" ]; then
  NVM_BIN=$(ls -1d "$HOME/.nvm/versions/node"/*/bin 2>/dev/null | tail -n 1)
  [ -n "$NVM_BIN" ] && export PATH="$NVM_BIN:$PATH"
fi
CACHE_DIR="$HOME/.cache/muqun-simfarm"
mkdir -p "$CACHE_DIR"
PIDFILE="$CACHE_DIR/simfarm-${settings.port}.pid"
LOGFILE="$CACHE_DIR/simfarm-${settings.port}.log"
if command -v curl >/dev/null 2>&1 && curl -fsS --max-time 2 'http://127.0.0.1:${settings.port}/healthz' 2>/dev/null | grep -q '"booted"'; then
  echo "MGSIMFARM_ALREADY_RUNNING"
  exit 0
fi
${stopOld}
: > "$LOGFILE"
LAUNCH_CWD="$HOME"
${resolveCmd}
SPAWNER=""
if command -v node >/dev/null 2>&1; then SPAWNER=$(command -v node);
elif command -v bun >/dev/null 2>&1; then SPAWNER=$(command -v bun); fi
if [ -n "$SPAWNER" ]; then
  "$SPAWNER" -e 'const fs=require("node:fs"),{spawn}=require("node:child_process"),[pf,lf,cwd,bin,...args]=process.argv.slice(1),out=fs.openSync(lf,"a"),c=spawn(bin,args,{cwd,detached:true,stdio:["ignore",out,out]});c.unref();fs.writeFileSync(pf,String(c.pid)+"\\n");' "$PIDFILE" "$LOGFILE" "$LAUNCH_CWD" "$CMD_BIN" "$@"
else
  ( cd "$LAUNCH_CWD" && trap "" HUP && nohup "$CMD_BIN" "$@" </dev/null >>"$LOGFILE" 2>&1 & echo $! >"$PIDFILE" )
fi
exit 0`;
}

async function runBatchSshCommand(
  rawSshHost: string,
  remoteCommand: string,
  timeoutMs = 3500,
): Promise<SshExecResult> {
  const sshHost = validateSshHost(rawSshHost);
  if (!sshHost) {
    return { ok: false, exitCode: -1, stdout: "", stderr: "empty sshHost" };
  }
  return new Promise<SshExecResult>((resolve) => {
    let stdout = "";
    let stderr = "";
    let settled = false;
    const child = spawn(
      "ssh",
      [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=3",
        "--",
        sshHost,
        remoteCommand,
      ],
      {
        stdio: ["ignore", "pipe", "pipe"],
      },
    );
    const finish = (res: SshExecResult) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve(res);
    };
    const timer = setTimeout(() => {
      try {
        child.kill("SIGKILL");
      } catch {}
      finish({ ok: false, exitCode: -1, stdout, stderr: "ssh timed out" });
    }, timeoutMs);
    child.stdout?.on("data", (chunk: Buffer) => {
      stdout = (stdout + chunk.toString("utf8")).slice(-4096);
    });
    child.stderr?.on("data", (chunk: Buffer) => {
      stderr = (stderr + chunk.toString("utf8")).slice(-4096);
    });
    child.once("error", (err) => {
      finish({ ok: false, exitCode: -1, stdout, stderr: err.message });
    });
    child.once("close", (code) => {
      const exitCode = code ?? -1;
      finish({ ok: exitCode === 0, exitCode, stdout, stderr });
    });
  });
}

async function resolveLocalSimfarmSpawn(
  settings: SimfarmSettings,
  home: string,
): Promise<{ command: string; args: string[]; cwd: string }> {
  const providers = resolveProvidersForPlatform(settings.providers, settings.includeMock);
  const flags = [
    "--host",
    "127.0.0.1",
    "--port",
    String(settings.port),
    "--providers",
    providers.join(","),
  ];
  if (providers.includes("android") && settings.androidMaxSize !== "1024") {
    flags.push("--android-max-size", settings.androidMaxSize);
  }

  if (settings.commandPath) {
    const candidate = settings.commandPath.startsWith("~/")
      ? join(home, settings.commandPath.slice(2))
      : settings.commandPath;
    if (!isAbsolute(candidate)) {
      throw new Error("Custom Simfarm path must be absolute or start with ~/.");
    }
    const st = await stat(candidate);
    if (st.isDirectory()) {
      const tsMain = join(candidate, "src", "main.ts");
      const jsMain = join(candidate, "dist", "main.js");
      try {
        await access(tsMain, fsConstants.R_OK);
        return { command: "node", args: [tsMain, ...flags], cwd: candidate };
      } catch {
        await access(jsMain, fsConstants.R_OK);
        return { command: "node", args: [jsMain, ...flags], cwd: candidate };
      }
    }
    if (candidate.endsWith(".ts") || candidate.endsWith(".js")) {
      return { command: "node", args: [candidate, ...flags], cwd: home };
    }
    return { command: candidate, args: flags, cwd: home };
  }

  for (const checkout of [join(home, "Work", "simfarm"), join(home, "simfarm")]) {
    const mainTs = join(checkout, "src", "main.ts");
    try {
      await access(mainTs, fsConstants.R_OK);
      return { command: "node", args: [mainTs, ...flags], cwd: checkout };
    } catch {}
  }

  return { command: "npx", args: ["--yes", "simfarm", ...flags], cwd: home };
}

export interface UpstreamConnectionSpec {
  readonly wsUrl: string;
  readonly headers: Readonly<Record<string, string>>;
  readonly cleanup?: () => void;
}

interface Tier3UpstreamRecord {
  readonly httpOrigin: string;
  readonly wsUrl: string;
  readonly bindHost: string;
  readonly port: number;
  readonly os?: SimfarmTargetOs;
}

export class SimfarmController {
  private readonly store;
  private readonly obsStore;
  private readonly localPidStore;
  private readonly opts: SimfarmRuntimeOptions;
  private activeSshTunnel: ManagedSshTunnel | null = null;
  private readonly sshProbeCache = new Map<
    string,
    { ok: boolean; os: SimfarmTargetOs | null; checkedAtMs: number }
  >();
  private readonly tier3Upstreams = new Map<string, Tier3UpstreamRecord>();

  constructor(opts: SimfarmRuntimeOptions = {}) {
    this.opts = opts;
    this.store = createSettingsStore(opts.dataDir);
    this.obsStore = createObservationStore(opts.dataDir);
    this.localPidStore = createLocalPidStore(opts.dataDir);
  }

  private get fetchImpl(): typeof globalThis.fetch {
    return this.opts.fetch ?? globalThis.fetch;
  }

  private bridgeCredentials(): { baseUrl: string; token: string } | null {
    const baseUrl = this.opts.bridgeUrl ?? process.env.MUQUN_GATEWAY_BRIDGE_URL;
    const token = this.opts.bridgeToken ?? process.env.MUQUN_GATEWAY_BRIDGE_TOKEN;
    if (!baseUrl || !token) return null;
    return { baseUrl: baseUrl.replace(/\/$/, ""), token };
  }

  private async bridgeJson<T = Record<string, unknown>>(
    path: string,
    init?: RequestInit,
  ): Promise<T> {
    const cred = this.bridgeCredentials();
    if (!cred) {
      throw new Error("Muqun Gateway bridge is unavailable in this environment.");
    }
    const resp = await this.fetchImpl(`${cred.baseUrl}${path}`, {
      ...init,
      headers: {
        authorization: `Bearer ${cred.token}`,
        "content-type": "application/json",
        ...(init?.headers as Record<string, string> | undefined),
      },
    });
    const payload = (await resp.json().catch(() => ({}))) as Record<string, unknown>;
    if (!resp.ok) {
      const errObj =
        payload.error && typeof payload.error === "object"
          ? (payload.error as Record<string, unknown>)
          : null;
      const msg =
        (typeof errObj?.message === "string" && errObj.message) ||
        (typeof payload.error === "string" && payload.error) ||
        `Gateway bridge ${path} failed (HTTP ${resp.status})`;
      throw new Error(msg);
    }
    return payload as T;
  }

  async getSettings(): Promise<SimfarmSettings> {
    return this.store.read();
  }

  async updateSettings(patch: Partial<SimfarmSettings>): Promise<SimfarmSettings> {
    if (patch.sshHost !== undefined && patch.sshHost.trim()) {
      validateSshHost(patch.sshHost);
    }
    if (patch.directUrl !== undefined && patch.directUrl.trim()) {
      validateDirectUrl(patch.directUrl);
    }
    const prev = await this.store.read();
    const next = await this.store.update((curr) => normalizeSettings({ ...curr, ...patch }));
    if (
      this.activeSshTunnel &&
      (prev.sshHost !== next.sshHost ||
        prev.port !== next.port ||
        prev.connectionMode !== next.connectionMode)
    ) {
      this.closeTunnel();
    }
    return next;
  }

  closeTunnel(): void {
    if (this.activeSshTunnel) {
      this.activeSshTunnel.close();
      this.activeSshTunnel = null;
    }
  }

  async listComputers(): Promise<PairedComputerInfo[]> {
    const localDefault = normalizeComputerList([])[0]!;
    const cred = this.bridgeCredentials();
    if (!cred) return [localDefault];

    try {
      const res = await this.bridgeJson<{ computers?: unknown[] }>(
        "/api/simfarm/computers",
      );
      if (Array.isArray(res.computers) && res.computers.length > 0) {
        return normalizeComputerList(res.computers);
      }
    } catch {
      try {
        const raw = await this.bridgeJson<{ peers?: unknown[] }>("/api/peers");
        if (Array.isArray(raw.peers)) {
          return normalizeComputerList(raw.peers);
        }
      } catch {}
    }
    return [localDefault];
  }

  private async ensureSshTunnelForHost(
    sshHost: string,
    remotePort: number,
  ): Promise<ManagedSshTunnel> {
    if (
      this.activeSshTunnel &&
      this.activeSshTunnel.sshHost === sshHost &&
      this.activeSshTunnel.remotePort === remotePort
    ) {
      const alive = await waitForLoopbackTcp(this.activeSshTunnel.localPort, 500);
      if (alive) return this.activeSshTunnel;
      this.closeTunnel();
    }
    this.closeTunnel();
    this.activeSshTunnel = await openManagedSshTunnel(sshHost, remotePort);
    return this.activeSshTunnel;
  }

  private resolveAutoSshCandidate(
    settings: SimfarmSettings,
    comp: PairedComputerInfo,
  ): string | null {
    if (comp.isLocal) return null;
    if (settings.sshHost.trim()) {
      try {
        return validateSshHost(settings.sshHost);
      } catch {
        return null;
      }
    }
    const host = comp.host?.trim() ?? "";
    if (!host || host === "127.0.0.1" || host === "::1" || host.toLowerCase() === "localhost") {
      return null;
    }
    try {
      return validateSshHost(host);
    } catch {
      return null;
    }
  }

  private async execSsh(
    sshHost: string,
    remoteCommand: string,
    timeoutMs = 3500,
  ): Promise<SshExecResult> {
    if (this.opts.sshExec) {
      return this.opts.sshExec(sshHost, remoteCommand, timeoutMs);
    }
    return runBatchSshCommand(sshHost, remoteCommand, timeoutMs);
  }

  private async probeTier2Ssh(
    sshHost: string,
  ): Promise<{ ok: boolean; os: SimfarmTargetOs | null }> {
    const cached = this.sshProbeCache.get(sshHost);
    if (cached && Date.now() - cached.checkedAtMs < 60_000) {
      return { ok: cached.ok, os: cached.os };
    }
    const res = await this.execSsh(sshHost, "uname -s", 3500);
    const os = res.ok ? normalizeTargetOs(res.stdout) : null;
    const entry = { ok: res.ok, os, checkedAtMs: Date.now() };
    this.sshProbeCache.set(sshHost, entry);
    return { ok: entry.ok, os: entry.os };
  }

  private recordTier3Upstream(
    compId: string,
    port: number,
    payload: Record<string, unknown>,
  ): Tier3UpstreamRecord | null {
    const rawHttp = typeof payload.upstream_http === "string" ? payload.upstream_http.trim() : "";
    const rawWs = typeof payload.upstream_ws === "string" ? payload.upstream_ws.trim() : "";
    const bindHost = typeof payload.bind_host === "string" ? payload.bind_host.trim() : "";
    if (!rawHttp || !rawWs || !bindHost) return null;
    try {
      const parsedHttp = new URL(rawHttp);
      const parsedWs = new URL(rawWs);
      const httpHost = parsedHttp.hostname.replace(/^\[|\]$/g, "");
      const wsHost = parsedWs.hostname.replace(/^\[|\]$/g, "");
      if (
        parsedHttp.protocol !== "http:" ||
        parsedWs.protocol !== "ws:" ||
        !isPrivateOrTailscaleIpLiteral(httpHost) ||
        !isPrivateOrTailscaleIpLiteral(wsHost)
      ) {
        return null;
      }
      const os = normalizeTargetOs(payload.os) ?? undefined;
      const rec: Tier3UpstreamRecord = {
        httpOrigin: parsedHttp.origin,
        wsUrl: parsedWs.href,
        bindHost,
        port,
        ...(os ? { os } : {}),
      };
      this.tier3Upstreams.set(compId, rec);
      return rec;
    } catch {
      return null;
    }
  }

  private selectTargetComputer(
    computers: readonly PairedComputerInfo[],
    savedMachine: string,
    overrideMachine?: string,
  ): PairedComputerInfo {
    const localComp = computers.find((c) => c.isLocal) ?? computers[0]!;
    const wanted = (overrideMachine ?? savedMachine).trim();
    if (isLocalMachineId(wanted)) {
      return localComp;
    }
    const matched = computers.find(
      (c) =>
        c.id === wanted ||
        c.serverId === wanted ||
        c.name.toLowerCase() === wanted.toLowerCase(),
    );
    // Smart default on initial load (`overrideMachine === undefined`):
    // never strand the user on a missing or offline UUID; fall back to `This Computer`.
    if (overrideMachine === undefined) {
      if (!matched || !matched.online) {
        return localComp;
      }
      return matched;
    }
    return (
      matched ?? {
        id: wanted,
        name: looksLikeOpaqueComputerId(wanted) ? "Offline Paired Computer" : wanted,
        isLocal: false,
        online: false,
        reachable: false,
      }
    );
  }

  async inspectState(
    overrideMachine?: string,
    localViewerUrl = "",
  ): Promise<SimfarmHostState> {
    const settings = await this.getSettings();
    const computers = await this.listComputers();
    const selectedComputer = this.selectTargetComputer(
      computers,
      settings.machine,
      overrideMachine,
    );
    const knownCompOs = normalizeTargetOs(selectedComputer.os);

    if (!selectedComputer.isLocal && !selectedComputer.online && settings.connectionMode === "gateway") {
      return {
        settings,
        computers,
        selectedComputer,
        running: false,
        ...(knownCompOs ? { os: knownCompOs } : {}),
        health: null,
        canStart: false,
        message: `${selectedComputer.name} is currently offline.`,
        startCommandPreview: formatStartCommandPreview(settings, knownCompOs, {
          isLocal: false,
        }),
        localViewerUrl,
      };
    }

    if (settings.connectionMode === "direct" && settings.directUrl) {
      const health = await probeDirectHttpHealth(settings.directUrl, this.fetchImpl);
      return {
        settings,
        computers,
        selectedComputer,
        running: health !== null,
        ...(knownCompOs ? { os: knownCompOs } : {}),
        health,
        transportTier: "direct",
        canStart: selectedComputer.isLocal,
        startCommandPreview: formatStartCommandPreview(settings, knownCompOs, {
          isLocal: selectedComputer.isLocal,
        }),
        localViewerUrl,
      };
    }

    if (settings.connectionMode === "ssh" && settings.sshHost) {
      const sshHost = settings.sshHost;
      const sshProbe = await this.probeTier2Ssh(sshHost).catch(() => ({ ok: false, os: null }));
      const effectiveOs = sshProbe.os ?? knownCompOs;
      try {
        const tunnel = await this.ensureSshTunnelForHost(sshHost, settings.port);
        const health = await probeDirectHttpHealth(
          `http://127.0.0.1:${tunnel.localPort}`,
          this.fetchImpl,
        );
        return {
          settings,
          computers,
          selectedComputer,
          running: health !== null,
          ...(effectiveOs ? { os: effectiveOs } : {}),
          health,
          transportTier: "ssh",
          bindHost: "127.0.0.1",
          canStart: true,
          startCommandPreview: formatStartCommandPreview(settings, effectiveOs, {
            bindHost: "127.0.0.1",
            isLocal: selectedComputer.isLocal,
          }),
          localViewerUrl,
        };
      } catch (err) {
        return {
          settings,
          computers,
          selectedComputer,
          running: false,
          ...(effectiveOs ? { os: effectiveOs } : {}),
          health: null,
          transportTier: "ssh",
          canStart: sshProbe.ok,
          message: err instanceof Error ? err.message : String(err),
          startCommandPreview: formatStartCommandPreview(settings, effectiveOs, {
            bindHost: "127.0.0.1",
            isLocal: selectedComputer.isLocal,
          }),
          localViewerUrl,
        };
      }
    }

    // Tier 2 automatic SSH loopback tunnel when remote peer lacks `simfarm_loopback_v1`
    // and non-interactive BatchMode SSH to configured `sshHost` or `<peer_ip>` succeeds.
    const hasNativeLoopback =
      selectedComputer.isLocal ||
      (selectedComputer.capabilities?.includes("simfarm_loopback_v1") ?? false);
    if (!hasNativeLoopback && settings.connectionMode === "gateway") {
      const sshCandidate = this.resolveAutoSshCandidate(settings, selectedComputer);
      if (sshCandidate) {
        const sshProbe = await this.probeTier2Ssh(sshCandidate);
        if (sshProbe.ok) {
          const effectiveOs = sshProbe.os ?? knownCompOs ?? "macos";
          let health: SimfarmHealthSummary | null = null;
          try {
            const tunnel = await this.ensureSshTunnelForHost(sshCandidate, settings.port);
            health = await probeDirectHttpHealth(
              `http://127.0.0.1:${tunnel.localPort}`,
              this.fetchImpl,
            );
          } catch {
            health = null;
          }
          return {
            settings,
            computers,
            selectedComputer,
            running: health !== null,
            os: effectiveOs,
            supportedProviders: resolveProvidersForPlatform("auto", true, effectiveOs),
            health,
            transportTier: "ssh",
            bindHost: "127.0.0.1",
            canStart: true,
            startCommandPreview: formatStartCommandPreview(settings, effectiveOs, {
              bindHost: "127.0.0.1",
              isLocal: false,
            }),
            localViewerUrl,
          };
        }
      }
    }

    // Fast path for local machine: probe 127.0.0.1:<port>/healthz directly if bridge is absent
    if (selectedComputer.isLocal && !this.bridgeCredentials()) {
      const health = await probeDirectHttpHealth(
        `http://127.0.0.1:${settings.port}`,
        this.fetchImpl,
      );
      const localOs = localPlatformOs();
      return {
        settings,
        computers,
        selectedComputer,
        running: health !== null,
        os: localOs,
        supportedProviders: resolveProvidersForPlatform("auto", true, localOs),
        health,
        transportTier: "local",
        bindHost: "127.0.0.1",
        canStart: true,
        startCommandPreview: formatStartCommandPreview(settings, localOs, {
          bindHost: "127.0.0.1",
          isLocal: true,
        }),
        localViewerUrl,
      };
    }

    try {
      const qs = selectedComputer.isLocal
        ? ""
        : `?machine=${encodeURIComponent(selectedComputer.id)}`;
      const status = await this.bridgeJson<Record<string, unknown>>(
        `/api/simfarm/${settings.port}/status${qs}`,
      );
      const os = normalizeTargetOs(status.os) ?? knownCompOs;
      const health = isValidHealthPayload(status.health) ? status.health : null;
      const tier3 = !selectedComputer.isLocal
        ? this.recordTier3Upstream(selectedComputer.id, settings.port, status)
        : null;
      const rawTier = typeof status.transport_tier === "string" ? status.transport_tier : "";
      const transportTier: SimfarmTransportTier = selectedComputer.isLocal
        ? "local"
        : rawTier === "peer_exec_lan" || tier3 !== null
          ? "peer_exec_lan"
          : "gateway_e2ee";
      const bindHost =
        tier3?.bindHost ??
        (typeof status.bind_host === "string" && status.bind_host
          ? status.bind_host
          : "127.0.0.1");
      const upgradeRequired = status.upgrade_required === true;
      const managedTask =
        status.managed_task && typeof status.managed_task === "object"
          ? (status.managed_task as Record<string, unknown>)
          : null;
      return {
        settings,
        computers,
        selectedComputer,
        running: status.running === true,
        ...(os ? { os } : {}),
        ...(Array.isArray(status.supported_providers)
          ? { supportedProviders: status.supported_providers as string[] }
          : os
            ? { supportedProviders: resolveProvidersForPlatform("auto", true, os) }
            : {}),
        health,
        transportTier,
        bindHost,
        canStart: !upgradeRequired,
        ...(upgradeRequired ? { upgradeRequired: true } : {}),
        ...(typeof status.message === "string" ? { message: status.message } : {}),
        ...(typeof managedTask?.stdout_tail === "string"
          ? { stdoutTail: managedTask.stdout_tail }
          : {}),
        startCommandPreview: formatStartCommandPreview(settings, os, {
          bindHost,
          isLocal: selectedComputer.isLocal,
        }),
        localViewerUrl,
      };
    } catch (err) {
      if (selectedComputer.isLocal) {
        const health = await probeDirectHttpHealth(
          `http://127.0.0.1:${settings.port}`,
          this.fetchImpl,
        );
        const localOs = localPlatformOs();
        if (health) {
          return {
            settings,
            computers,
            selectedComputer,
            running: true,
            os: localOs,
            health,
            transportTier: "local",
            bindHost: "127.0.0.1",
            canStart: true,
            startCommandPreview: formatStartCommandPreview(settings, localOs, {
              bindHost: "127.0.0.1",
              isLocal: true,
            }),
            localViewerUrl,
          };
        }
      }
      return {
        settings,
        computers,
        selectedComputer,
        running: false,
        ...(knownCompOs ? { os: knownCompOs } : {}),
        health: null,
        canStart: selectedComputer.isLocal || selectedComputer.online,
        message: err instanceof Error ? err.message : String(err),
        startCommandPreview: formatStartCommandPreview(settings, knownCompOs, {
          isLocal: selectedComputer.isLocal,
        }),
        localViewerUrl,
      };
    }
  }

  async startDaemon(options?: {
    machine?: string;
    providers?: string;
    includeMock?: boolean;
    localViewerUrl?: string;
  }): Promise<SimfarmHostState> {
    let settings = await this.getSettings();
    if (options?.providers !== undefined || options?.includeMock !== undefined) {
      settings = await this.updateSettings({
        ...(options.providers !== undefined ? { providers: options.providers } : {}),
        ...(options.includeMock !== undefined ? { includeMock: options.includeMock } : {}),
      });
    }
    const computers = await this.listComputers();
    const selectedComputer = this.selectTargetComputer(
      computers,
      settings.machine,
      options?.machine,
    );
    const targetMachine = selectedComputer.isLocal ? "local" : selectedComputer.id;

    // Explicit SSH mode OR automatic Tier 2 SSH fallback when remote Gateway lacks `simfarm_loopback_v1`
    const hasNativeLoopback =
      selectedComputer.isLocal ||
      (selectedComputer.capabilities?.includes("simfarm_loopback_v1") ?? false);
    const explicitSsh = settings.connectionMode === "ssh" && Boolean(settings.sshHost.trim());
    const autoSshHost =
      !selectedComputer.isLocal && !hasNativeLoopback && settings.connectionMode === "gateway"
        ? this.resolveAutoSshCandidate(settings, selectedComputer)
        : null;
    const activeSshHost = explicitSsh ? settings.sshHost.trim() : autoSshHost;

    if (activeSshHost) {
      const sshProbe = await this.probeTier2Ssh(activeSshHost);
      if (sshProbe.ok || explicitSsh) {
        const targetOs =
          sshProbe.os ?? normalizeTargetOs(selectedComputer.os) ?? "macos";
        const startScript = buildSshDetachedStartScript(settings, targetOs);
        const execRes = await this.execSsh(activeSshHost, startScript, 15_000);
        if (!execRes.ok && explicitSsh) {
          throw new Error(
            `SSH Simfarm launch failed on ${activeSshHost}: ${execRes.stderr.trim() || execRes.stdout.trim() || `exit ${execRes.exitCode}`}`,
          );
        }
        if (execRes.ok) {
          const tunnel = await this.ensureSshTunnelForHost(activeSshHost, settings.port);
          const deadline = Date.now() + 12_000;
          while (Date.now() < deadline) {
            const h = await probeDirectHttpHealth(
              `http://127.0.0.1:${tunnel.localPort}`,
              this.fetchImpl,
              1200,
            );
            if (h) break;
            await new Promise((r) => setTimeout(r, 250));
          }
          return this.inspectState(targetMachine, options?.localViewerUrl ?? "");
        }
      }
    }

    if (this.bridgeCredentials() && settings.connectionMode === "gateway") {
      const providerTokens =
        settings.providers === "auto"
          ? ["auto"]
          : settings.providers
              .split(",")
              .map((s) => s.trim())
              .filter(Boolean);
      const startRes = await this.bridgeJson<Record<string, unknown>>(
        `/api/simfarm/${settings.port}/start`,
        {
          method: "POST",
          body: JSON.stringify({
            ...(isLocalMachineId(targetMachine) ? {} : { machine: targetMachine }),
            providers: providerTokens,
            no_mock: !settings.includeMock,
            android_max_size: Number(settings.androidMaxSize),
            ...(settings.commandPath ? { command_path: settings.commandPath } : {}),
          }),
        },
      );
      if (!selectedComputer.isLocal) {
        this.recordTier3Upstream(selectedComputer.id, settings.port, startRes);
      }
      return this.inspectState(targetMachine, options?.localViewerUrl ?? "");
    }

    if (!isLocalMachineId(targetMachine)) {
      throw new Error(
        `Cannot start Simfarm remotely on "${targetMachine}" without Muqun Gateway bridge or SSH.`,
      );
    }

    const existing = await probeDirectHttpHealth(
      `http://127.0.0.1:${settings.port}`,
      this.fetchImpl,
    );
    if (existing) {
      return this.inspectState(targetMachine, options?.localViewerUrl ?? "");
    }

    const home = this.opts.home ?? homedir();
    const spec = await resolveLocalSimfarmSpawn(settings, home);
    const child = spawn(spec.command, spec.args, {
      cwd: spec.cwd,
      detached: true,
      stdio: "ignore",
      env: buildSanitizedChildEnv(home),
    });
    child.unref();
    if (child.pid) {
      await this.localPidStore
        .write({
          pid: child.pid,
          port: settings.port,
          startedAtMs: Date.now(),
        })
        .catch(() => {});
    }

    const deadline = Date.now() + 14_000;
    while (Date.now() < deadline) {
      const health = await probeDirectHttpHealth(
        `http://127.0.0.1:${settings.port}`,
        this.fetchImpl,
        1200,
      );
      if (health) break;
      await new Promise((r) => setTimeout(r, 250));
    }
    return this.inspectState(targetMachine, options?.localViewerUrl ?? "");
  }

  async stopDaemon(options?: {
    machine?: string;
    localViewerUrl?: string;
  }): Promise<SimfarmHostState> {
    const settings = await this.getSettings();
    const computers = await this.listComputers();
    const selectedComputer = this.selectTargetComputer(
      computers,
      settings.machine,
      options?.machine,
    );
    const targetMachine = selectedComputer.isLocal ? "local" : selectedComputer.id;

    const hasNativeLoopback =
      selectedComputer.isLocal ||
      (selectedComputer.capabilities?.includes("simfarm_loopback_v1") ?? false);
    const explicitSsh = settings.connectionMode === "ssh" && Boolean(settings.sshHost.trim());
    const autoSshHost =
      !selectedComputer.isLocal && !hasNativeLoopback && settings.connectionMode === "gateway"
        ? this.resolveAutoSshCandidate(settings, selectedComputer)
        : null;
    const activeSshHost = explicitSsh ? settings.sshHost.trim() : autoSshHost;

    if (activeSshHost) {
      const sshProbe = await this.probeTier2Ssh(activeSshHost);
      if (sshProbe.ok) {
        await this.execSsh(activeSshHost, buildSshDetachedStopScript(settings.port), 8000).catch(
          () => {},
        );
      }
    }

    if (this.bridgeCredentials() && settings.connectionMode === "gateway") {
      await this.bridgeJson(`/api/simfarm/${settings.port}/stop`, {
        method: "POST",
        body: JSON.stringify(
          isLocalMachineId(targetMachine) ? {} : { machine: targetMachine },
        ),
      }).catch(() => {});
    } else if (isLocalMachineId(targetMachine)) {
      const rec = await this.localPidStore.read().catch(() => null);
      if (rec && rec.pid > 0 && rec.port === settings.port) {
        try {
          process.kill(-rec.pid, "SIGTERM");
        } catch {
          try {
            process.kill(rec.pid, "SIGTERM");
          } catch {}
        }
        const deadline = Date.now() + 3500;
        while (Date.now() < deadline) {
          const alive = await probeDirectHttpHealth(
            `http://127.0.0.1:${settings.port}`,
            this.fetchImpl,
            600,
          );
          if (!alive) break;
          await new Promise((r) => setTimeout(r, 150));
        }
        const stillUp = await probeDirectHttpHealth(
          `http://127.0.0.1:${settings.port}`,
          this.fetchImpl,
          500,
        );
        if (stillUp) {
          try {
            process.kill(-rec.pid, "SIGKILL");
          } catch {
            try {
              process.kill(rec.pid, "SIGKILL");
            } catch {}
          }
        }
        await this.localPidStore.write(null).catch(() => {});
      }
    }

    this.tier3Upstreams.delete(selectedComputer.id);
    this.closeTunnel();
    return this.inspectState(targetMachine, options?.localViewerUrl ?? "");
  }

  async restartDaemon(localViewerUrl = ""): Promise<SimfarmHostState> {
    await this.stopDaemon({ localViewerUrl });
    return this.startDaemon({ localViewerUrl });
  }

  async listDevices(options?: {
    machine?: string;
    bootedOnly?: boolean;
    autoStart?: boolean;
  }): Promise<SimfarmDevice[]> {
    const settings = await this.getSettings();
    const targetMachine = options?.machine ?? settings.machine;
    const shouldAutoStart = options?.autoStart ?? false;

    let state = await this.inspectState(targetMachine);
    if (!state.running && shouldAutoStart) {
      state = await this.startDaemon({ machine: state.selectedComputer.id });
    }
    if (!state.running) {
      throw new Error(
        state.message ??
          `Simfarm is not running on ${state.selectedComputer.name} (port ${settings.port}). Start it in the Simfarm panel or call simfarm_manage(action="start").`,
      );
    }

    if (settings.connectionMode === "direct" && settings.directUrl) {
      const qs = options?.bootedOnly ? "?booted=1" : "";
      const resp = await this.fetchImpl(`${settings.directUrl}/devices${qs}`);
      const data = (await resp.json()) as { devices?: SimfarmDevice[] };
      return data.devices ?? [];
    }

    if (
      (settings.connectionMode === "ssh" && settings.sshHost) ||
      (state.transportTier === "ssh" && this.activeSshTunnel)
    ) {
      const sshHost =
        settings.sshHost.trim() ||
        this.activeSshTunnel?.sshHost ||
        this.resolveAutoSshCandidate(settings, state.selectedComputer) ||
        "";
      const tunnel = await this.ensureSshTunnelForHost(sshHost, settings.port);
      const qs = options?.bootedOnly ? "?booted=1" : "";
      const resp = await this.fetchImpl(`http://127.0.0.1:${tunnel.localPort}/devices${qs}`);
      const data = (await resp.json()) as { devices?: SimfarmDevice[] };
      return data.devices ?? [];
    }

    if (state.selectedComputer.isLocal) {
      const directHealth = await probeDirectHttpHealth(
        `http://127.0.0.1:${settings.port}`,
        this.fetchImpl,
      );
      if (directHealth) {
        const qs = options?.bootedOnly ? "?booted=1" : "";
        const resp = await this.fetchImpl(`http://127.0.0.1:${settings.port}/devices${qs}`);
        const data = (await resp.json()) as { devices?: SimfarmDevice[] };
        return data.devices ?? [];
      }
    }

    const tier3 = this.tier3Upstreams.get(state.selectedComputer.id);
    if (tier3 && tier3.port === settings.port) {
      try {
        const qs = options?.bootedOnly ? "?booted=1" : "";
        const resp = await this.fetchImpl(`${tier3.httpOrigin}/devices${qs}`);
        if (resp.ok) {
          const data = (await resp.json()) as { devices?: SimfarmDevice[] };
          return data.devices ?? [];
        }
      } catch {}
    }

    const params = new URLSearchParams();
    if (options?.bootedOnly) params.set("booted", "1");
    if (!state.selectedComputer.isLocal) params.set("machine", state.selectedComputer.id);
    const suffix = params.toString();
    const data = await this.bridgeJson<{ devices?: SimfarmDevice[] }>(
      `/api/simfarm/${settings.port}/devices${suffix ? `?${suffix}` : ""}`,
    );
    return data.devices ?? [];
  }

  async resolveUpstreamWebSocket(overrideMachine?: string): Promise<UpstreamConnectionSpec> {
    const settings = await this.getSettings();
    const computers = await this.listComputers();
    const selectedComputer = this.selectTargetComputer(
      computers,
      settings.machine,
      overrideMachine,
    );

    if (settings.connectionMode === "direct" && settings.directUrl) {
      const valid = validateDirectUrl(settings.directUrl);
      const wsOrigin = valid.replace(/^https:/, "wss:").replace(/^http:/, "ws:");
      return { wsUrl: `${wsOrigin}/v1`, headers: {} };
    }

    if (settings.connectionMode === "ssh" && settings.sshHost) {
      const tunnel = await this.ensureSshTunnelForHost(settings.sshHost, settings.port);
      return {
        wsUrl: `ws://127.0.0.1:${tunnel.localPort}/v1`,
        headers: {},
      };
    }

    if (selectedComputer.isLocal) {
      const direct = await probeDirectHttpHealth(
        `http://127.0.0.1:${settings.port}`,
        this.fetchImpl,
      );
      if (direct) {
        return {
          wsUrl: `ws://127.0.0.1:${settings.port}/v1`,
          headers: {},
        };
      }
    } else {
      const hasNativeLoopback =
        selectedComputer.capabilities?.includes("simfarm_loopback_v1") ?? false;
      if (!hasNativeLoopback && settings.connectionMode === "gateway") {
        const autoSsh = this.resolveAutoSshCandidate(settings, selectedComputer);
        if (autoSsh) {
          const sshProbe = await this.probeTier2Ssh(autoSsh);
          if (sshProbe.ok) {
            const tunnel = await this.ensureSshTunnelForHost(autoSsh, settings.port);
            return {
              wsUrl: `ws://127.0.0.1:${tunnel.localPort}/v1`,
              headers: {},
            };
          }
        }
        let tier3 = this.tier3Upstreams.get(selectedComputer.id);
        if (!tier3 || tier3.port !== settings.port) {
          await this.inspectState(selectedComputer.id).catch(() => {});
          tier3 = this.tier3Upstreams.get(selectedComputer.id);
        }
        if (tier3 && tier3.port === settings.port) {
          return {
            wsUrl: tier3.wsUrl,
            headers: {},
          };
        }
      }
    }

    const cred = this.bridgeCredentials();
    if (!cred) {
      throw new Error(
        `Cannot open Simfarm WebSocket for "${selectedComputer.name}": local Simfarm is offline and Muqun Gateway bridge is unavailable.`,
      );
    }
    const wsBase = cred.baseUrl.replace(/^https:/, "wss:").replace(/^http:/, "ws:");
    const qs = selectedComputer.isLocal
      ? ""
      : `?machine=${encodeURIComponent(selectedComputer.id)}`;
    return {
      wsUrl: `${wsBase}/api/simfarm/${settings.port}/ws${qs}`,
      headers: {
        authorization: `Bearer ${cred.token}`,
      },
    };
  }

  async recordObservation(obs: ObservationRecord): Promise<void> {
    const key = `${obs.machine}::${obs.deviceId}`;
    await this.obsStore
      .update((curr) => ({
        records: {
          ...curr.records,
          [key]: obs,
          [`${obs.machine}::__latest__`]: obs,
        },
      }))
      .catch(() => {});
  }

  async getLastObservation(
    machine: string,
    deviceId?: string,
  ): Promise<ObservationRecord | null> {
    try {
      const data = await this.obsStore.read();
      const key = deviceId ? `${machine}::${deviceId}` : `${machine}::__latest__`;
      return data.records[key] ?? null;
    } catch {
      return null;
    }
  }
}

// ---------------------------------------------------------------------------
// Binary `WS /v1` Protocol Client (used by MCP tools & native preview)
// ---------------------------------------------------------------------------

export class SimfarmWsSession {
  private ws: WebSocket;
  private nextId = 1;
  private pending = new Map<
    number,
    {
      resolve: (val: Record<string, unknown>) => void;
      reject: (err: Error) => void;
      timer: ReturnType<typeof setTimeout>;
    }
  >();
  devices: SimfarmDevice[] = [];
  screens = new Map<number, SimfarmScreen>();
  foregrounds = new Map<number, string>();
  dialogs = new Map<number, { open: boolean; overlays: SimfarmDialogOverlay[] }>();
  private frameWaiters = new Map<
    number,
    Array<{
      resolve: (jpeg: Uint8Array) => void;
      reject: (err: Error) => void;
    }>
  >();

  private constructor(ws: WebSocket) {
    this.ws = ws;
    this.ws.binaryType = "arraybuffer";
    this.ws.addEventListener("message", (ev) => {
      if (!(ev.data instanceof ArrayBuffer) && !ArrayBuffer.isView(ev.data)) {
        return;
      }
      const bytes =
        ev.data instanceof ArrayBuffer
          ? new Uint8Array(ev.data)
          : new Uint8Array(ev.data.buffer, ev.data.byteOffset, ev.data.byteLength);
      this.onBinaryFrame(bytes);
    });
    this.ws.addEventListener("close", () => {
      for (const [, p] of this.pending) {
        clearTimeout(p.timer);
        p.reject(new Error("Simfarm WebSocket closed"));
      }
      this.pending.clear();
      for (const [, list] of this.frameWaiters) {
        for (const w of list) w.reject(new Error("Simfarm WebSocket closed"));
      }
      this.frameWaiters.clear();
    });
  }

  static async connect(
    spec: UpstreamConnectionSpec,
    timeoutMs = 10_000,
  ): Promise<SimfarmWsSession> {
    const ws =
      Object.keys(spec.headers).length > 0
        ? new WebSocket(spec.wsUrl, { headers: spec.headers } as unknown as string[])
        : new WebSocket(spec.wsUrl);
    ws.binaryType = "arraybuffer";

    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => {
        try {
          ws.close();
        } catch {}
        reject(new Error(`Timed out connecting to Simfarm WebSocket (${spec.wsUrl})`));
      }, timeoutMs);
      ws.addEventListener(
        "open",
        () => {
          clearTimeout(timer);
          resolve();
        },
        { once: true },
      );
      ws.addEventListener(
        "error",
        () => {
          clearTimeout(timer);
          reject(new Error(`Failed to connect to Simfarm WebSocket (${spec.wsUrl})`));
        },
        { once: true },
      );
    });

    return new SimfarmWsSession(ws);
  }

  private onBinaryFrame(bytes: Uint8Array): void {
    let decoded;
    try {
      decoded = decodeFrame(bytes);
    } catch {
      return;
    }
    if (decoded.channel === "control") {
      const id = typeof decoded.json.id === "number" ? decoded.json.id : -1;
      const waiter = this.pending.get(id);
      if (!waiter) return;
      this.pending.delete(id);
      clearTimeout(waiter.timer);
      if (decoded.json.ok === false) {
        waiter.reject(
          new Error(
            typeof decoded.json.error === "string"
              ? decoded.json.error
              : "Simfarm control operation failed",
          ),
        );
      } else {
        waiter.resolve(decoded.json);
      }
      return;
    }

    if (decoded.channel === "event") {
      const ev = decoded.json;
      switch (ev.ev) {
        case "devices":
          if (Array.isArray(ev.devices)) {
            this.devices = ev.devices as SimfarmDevice[];
          }
          break;
        case "screen":
          if (typeof ev.streamId === "number") {
            this.screens.set(ev.streamId, {
              width: Number(ev.width) || 0,
              height: Number(ev.height) || 0,
              scale: Number(ev.scale) || 1,
              orientation: (ev.orientation as Orientation) ?? "portrait",
              frameRotation: ((ev.frameRotation as FrameRotation | undefined) ?? 0),
            });
          }
          break;
        case "foreground":
          if (typeof ev.streamId === "number" && typeof ev.bundleId === "string") {
            this.foregrounds.set(ev.streamId, ev.bundleId);
          }
          break;
        case "dialog":
          if (typeof ev.streamId === "number") {
            this.dialogs.set(ev.streamId, {
              open: ev.open === true,
              overlays: Array.isArray(ev.overlays)
                ? (ev.overlays as SimfarmDialogOverlay[])
                : [],
            });
          }
          break;
        case "error":
          if (typeof ev.streamId === "number") {
            const list = this.frameWaiters.get(ev.streamId);
            if (list && list.length > 0) {
              this.frameWaiters.delete(ev.streamId);
              const msg =
                typeof ev.message === "string" ? ev.message : "Simfarm stream error";
              for (const w of list) w.reject(new Error(msg));
            }
          }
          break;
      }
      return;
    }

    if (decoded.channel === "video") {
      const { streamId, tag, data } = decoded;
      // Check for JPEG magic bytes (0xFF 0xD8): SEED is always JPEG; KEY is JPEG on jpeg streams.
      const isJpeg =
        (tag === VIDEO_TAG.SEED || tag === VIDEO_TAG.KEY) &&
        data.length >= 4 &&
        data[0] === 0xff &&
        data[1] === 0xd8;
      if (isJpeg) {
        const list = this.frameWaiters.get(streamId);
        if (list && list.length > 0) {
          this.frameWaiters.delete(streamId);
          const copy = new Uint8Array(data);
          for (const w of list) w.resolve(copy);
        }
      }
    }
  }

  request(
    payload: Record<string, unknown>,
    timeoutMs = 20_000,
  ): Promise<Record<string, unknown>> {
    if (this.ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new Error("Simfarm WebSocket is not open"));
    }
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        if (this.pending.delete(id)) {
          reject(new Error(`Simfarm op "${String(payload.op)}" timed out after ${timeoutMs}ms`));
        }
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      this.ws.send(encodeControl({ id, ...payload }));
    });
  }

  waitForJpegFrame(streamId: number, timeoutMs = 12_000): Promise<Uint8Array> {
    return new Promise<Uint8Array>((resolve, reject) => {
      const timer = setTimeout(() => {
        const cur = this.frameWaiters.get(streamId);
        if (cur) {
          const idx = cur.findIndex((item) => item.resolve === onResolve);
          if (idx !== -1) cur.splice(idx, 1);
        }
        reject(
          new Error(
            "Timed out waiting for JPEG frame from simulator (ensure the simulator has rendered a screen and ffmpeg is installed for Android JPEG capture).",
          ),
        );
      }, timeoutMs);
      const onResolve = (jpeg: Uint8Array) => {
        clearTimeout(timer);
        resolve(jpeg);
      };
      const onReject = (err: Error) => {
        clearTimeout(timer);
        reject(err);
      };
      const existing = this.frameWaiters.get(streamId) ?? [];
      existing.push({ resolve: onResolve, reject: onReject });
      this.frameWaiters.set(streamId, existing);
    });
  }

  sendInput(streamId: number, msg: Parameters<typeof encodeInput>[1]): void {
    if (this.ws.readyState === WebSocket.OPEN) {
      this.ws.send(encodeInput(streamId, msg));
    }
  }

  close(): void {
    try {
      this.ws.close();
    } catch {}
  }
}

function chooseTargetDevice(
  devices: readonly SimfarmDevice[],
  requestedId?: string,
  lastObservedId?: string,
): SimfarmDevice {
  if (devices.length === 0) {
    throw new Error(
      "Simfarm returned zero devices. Enable the appropriate provider (`ios`, `android`, `wechat`, or `mock`) or boot a simulator.",
    );
  }
  if (requestedId) {
    const exact =
      devices.find((d) => d.id === requestedId) ??
      devices.find((d) => d.name.toLowerCase() === requestedId.toLowerCase()) ??
      devices.find((d) => d.name.toLowerCase().includes(requestedId.toLowerCase()));
    if (!exact) {
      const summary = devices.map((d) => `${d.id} (${d.name}, ${d.state})`).join("; ");
      throw new Error(`Simulator "${requestedId}" not found. Available: ${summary}`);
    }
    return exact;
  }

  const booted = devices.filter((d) => d.state === "booted");
  if (booted.length === 0) {
    const bootable = devices.filter((d) => d.capabilities.boot);
    const hint =
      bootable.length > 0
        ? ` Boot one first with simfarm_boot_device (e.g. "${bootable[0]!.id}").`
        : "";
    throw new Error(`No simulator is currently booted.${hint}`);
  }

  if (lastObservedId) {
    const remembered = booted.find((d) => d.id === lastObservedId);
    if (remembered) return remembered;
  }

  const realBooted = booted.filter((d) => d.kind !== "mock");
  return realBooted[0] ?? booted[0]!;
}

export interface SimfarmObserveOptions {
  readonly machine?: string;
  readonly deviceId?: string;
  readonly autoStart?: boolean;
  readonly autoBoot?: boolean;
}

export interface SimfarmObserveResult {
  readonly jpegBase64: string;
  readonly metadata: Record<string, unknown>;
}

export async function observeSimulator(
  controller: SimfarmController,
  options: SimfarmObserveOptions = {},
): Promise<SimfarmObserveResult> {
  const settings = await controller.getSettings();
  const machine = options.machine ?? settings.machine;
  const shouldAutoStart = options.autoStart ?? settings.autoStart;

  const state = await controller.inspectState(machine);
  if (!state.running) {
    if (!shouldAutoStart) {
      throw new Error(
        `Simfarm is not running on ${state.selectedComputer.name}. Start it first or pass autoStart: true.`,
      );
    }
    const started = await controller.startDaemon({ machine });
    if (!started.running) {
      throw new Error(
        started.message ??
          `Failed to start Simfarm on ${started.selectedComputer.name} (port ${settings.port}).`,
      );
    }
  }

  const lastObs = await controller.getLastObservation(machine, options.deviceId);
  const spec = await controller.resolveUpstreamWebSocket(machine);
  const session = await SimfarmWsSession.connect(spec);

  try {
    const listReply = await session.request({ op: "list" });
    const devices = Array.isArray(listReply.devices)
      ? (listReply.devices as SimfarmDevice[])
      : session.devices;
    let target = chooseTargetDevice(devices, options.deviceId, lastObs?.deviceId);

    if (target.state !== "booted") {
      if (options.autoBoot && target.capabilities.boot) {
        await session.request({ op: "boot", deviceId: target.id }, 45_000);
      } else {
        throw new Error(
          `Simulator "${target.name}" (${target.id}) is currently "${target.state}".${target.capabilities.boot ? " Call simfarm_boot_device or pass autoBoot: true." : ""}`,
        );
      }
    }

    const prefersJpeg: Codec | undefined = target.capabilities.video.includes("jpeg")
      ? "jpeg"
      : undefined;
    // Register frame waiter on stream 0 proactively before attach returns so an instant SEED frame is never missed!
    const earlyWaiter = session.waitForJpegFrame(0, 12_000);
    // Prevent unhandled rejection if streamId != 0
    earlyWaiter.catch(() => {});

    const attachReply = await session.request(
      prefersJpeg
        ? { op: "attach", deviceId: target.id, codec: prefersJpeg }
        : { op: "attach", deviceId: target.id },
    );
    const streamId = Number(attachReply.streamId ?? 0);
    const attachedDevice = (attachReply.device as SimfarmDevice | undefined) ?? target;

    const jpegBytes =
      streamId === 0 ? await earlyWaiter : await session.waitForJpegFrame(streamId, 12_000);

    // Give out-of-band `screen` / `dialog` / `foreground` events a brief micro-turn to settle
    await new Promise((r) => setTimeout(r, 25));

    const screen: SimfarmScreen = session.screens.get(streamId) ??
      attachedDevice.screen ?? {
        width: 390,
        height: 844,
        scale: 1,
        orientation: "portrait",
        frameRotation: 0,
      };
    const frameRotation: FrameRotation = screen.frameRotation ?? 0;
    const parsedDims = parseJpegDimensions(jpegBytes);
    const imageWidth = parsedDims?.width ?? screen.width;
    const imageHeight = parsedDims?.height ?? screen.height;
    const scale = screen.scale || 1;
    const points = {
      width: Math.round(screen.width / scale),
      height: Math.round(screen.height / scale),
    };

    let dialogState = session.dialogs.get(streamId);
    if (!dialogState && attachedDevice.kind === "wechat") {
      try {
        const dRes = await session.request({ op: "dialog", streamId }, 3000);
        const inner = dRes.result as
          | { open?: boolean; overlays?: SimfarmDialogOverlay[] }
          | undefined;
        if (inner) {
          dialogState = {
            open: inner.open === true,
            overlays: Array.isArray(inner.overlays) ? inner.overlays : [],
          };
        }
      } catch {}
    }
    const foreground = session.foregrounds.get(streamId) ?? null;

    await session.request({ op: "detach", streamId }).catch(() => {});

    const obsRecord: ObservationRecord = {
      machine,
      deviceId: attachedDevice.id,
      deviceName: attachedDevice.name,
      kind: attachedDevice.kind,
      imageWidth,
      imageHeight,
      screen,
      frameRotation,
      observedAtMs: Date.now(),
    };
    await controller.recordObservation(obsRecord);

    const metadata: Record<string, unknown> = {
      machine,
      computerName: state.selectedComputer.name,
      device: {
        id: attachedDevice.id,
        kind: attachedDevice.kind,
        name: attachedDevice.name,
        state: "booted",
        capabilities: attachedDevice.capabilities,
      },
      image: {
        width: imageWidth,
        height: imageHeight,
        mimeType: "image/jpeg",
        frameRotation,
        note:
          frameRotation !== 0
            ? `Raw iOS framebuffer JPEG is rotated (${frameRotation} deg CW needed for upright). Pass pixel coordinates (x, y) in [0..${imageWidth}, 0..${imageHeight}] with space="image_pixels" (default) to simfarm_act and rotation is handled automatically.`
            : `Pixel coordinates (x, y) in simfarm_act default to [0..${imageWidth}, 0..${imageHeight}] of this JPEG image.`,
      },
      screen: {
        ...screen,
        points,
      },
      ...(foreground ? { foreground } : {}),
      ...(dialogState && dialogState.open ? { dialog: dialogState } : {}),
    };

    return {
      jpegBase64: Buffer.from(jpegBytes).toString("base64"),
      metadata,
    };
  } finally {
    session.close();
    spec.cleanup?.();
  }
}

export type CoordinateSpace = "image_pixels" | "points" | "normalized";

export type SimfarmActionStep =
  | {
      readonly type: "tap";
      readonly x: number;
      readonly y: number;
      readonly space?: CoordinateSpace;
      readonly durationMs?: number;
    }
  | {
      readonly type: "double_tap";
      readonly x: number;
      readonly y: number;
      readonly space?: CoordinateSpace;
    }
  | {
      readonly type: "long_press";
      readonly x: number;
      readonly y: number;
      readonly durationMs?: number;
      readonly space?: CoordinateSpace;
    }
  | {
      readonly type: "swipe";
      readonly x1: number;
      readonly y1: number;
      readonly x2: number;
      readonly y2: number;
      readonly durationMs?: number;
      readonly steps?: number;
      readonly edge?: "auto" | "none" | "top" | "bottom" | "left" | "right";
      readonly space?: CoordinateSpace;
    }
  | {
      readonly type: "pinch";
      readonly x1: number;
      readonly y1: number;
      readonly x2: number;
      readonly y2: number;
      readonly toX1: number;
      readonly toY1: number;
      readonly toX2: number;
      readonly toY2: number;
      readonly steps?: number;
      readonly durationMs?: number;
      readonly space?: CoordinateSpace;
    }
  | {
      readonly type: "scroll";
      readonly x: number;
      readonly y: number;
      readonly dx: number;
      readonly dy: number;
      readonly space?: CoordinateSpace;
    }
  | {
      readonly type: "text";
      readonly text: string;
    }
  | {
      readonly type: "key";
      readonly key: string;
    }
  | {
      readonly type: "button";
      readonly button: string;
      readonly holdMs?: number;
    }
  | {
      readonly type: "rotate";
      readonly orientation: Orientation;
    }
  | {
      readonly type: "appearance";
      readonly mode: "light" | "dark";
    }
  | {
      readonly type: "launch";
      readonly target: string;
    }
  | {
      readonly type: "dialog";
    }
  | {
      readonly type: "dialog_press";
      readonly which: "confirm" | "cancel" | "close" | number;
    }
  | {
      readonly type: "wait";
      readonly ms: number;
    };

function resolveNormalizedPoint(
  rawX: number,
  rawY: number,
  space: CoordinateSpace | undefined,
  obs: ObservationRecord | null,
  screen: SimfarmScreen,
): { x: number; y: number } {
  const effectiveSpace: CoordinateSpace =
    space ??
    (rawX >= 0 && rawX <= 1 && rawY >= 0 && rawY <= 1 && (!obs || (rawX < 1 && rawY < 1))
      ? "normalized"
      : "image_pixels");

  if (effectiveSpace === "normalized") {
    return { x: clamp01(rawX), y: clamp01(rawY) };
  }
  if (effectiveSpace === "points") {
    const scale = screen.scale || 1;
    const ptW = Math.max(1, screen.width / scale);
    const ptH = Math.max(1, screen.height / scale);
    return { x: clamp01(rawX / ptW), y: clamp01(rawY / ptH) };
  }
  // `image_pixels`: relative to the latest observed JPEG (`imageWidth` x `imageHeight`),
  // mapping raw rotated iOS framebuffer coordinates back into upright display space!
  if (obs && obs.imageWidth > 0 && obs.imageHeight > 0) {
    const sx = clamp01(rawX / obs.imageWidth);
    const sy = clamp01(rawY / obs.imageHeight);
    return mapRawFramePointToDisplay(sx, sy, obs.frameRotation);
  }
  const w = Math.max(1, screen.width);
  const h = Math.max(1, screen.height);
  return { x: clamp01(rawX / w), y: clamp01(rawY / h) };
}

export async function actOnSimulator(
  controller: SimfarmController,
  options: {
    readonly machine?: string;
    readonly deviceId?: string;
    readonly actions: readonly SimfarmActionStep[];
  },
): Promise<Record<string, unknown>> {
  if (!Array.isArray(options.actions) || options.actions.length === 0) {
    throw new Error("`actions` must be a non-empty array of simulator action steps.");
  }
  if (options.actions.length > 32) {
    throw new Error("At most 32 simulator action steps may be executed per call.");
  }

  const settings = await controller.getSettings();
  const machine = options.machine ?? settings.machine;
  const lastObs = await controller.getLastObservation(machine, options.deviceId);
  const spec = await controller.resolveUpstreamWebSocket(machine);
  const session = await SimfarmWsSession.connect(spec);

  try {
    const listReply = await session.request({ op: "list" });
    const devices = Array.isArray(listReply.devices)
      ? (listReply.devices as SimfarmDevice[])
      : session.devices;
    const target = chooseTargetDevice(devices, options.deviceId, lastObs?.deviceId);
    if (target.state !== "booted") {
      throw new Error(
        `Simulator "${target.name}" (${target.id}) is "${target.state}". Boot it first with simfarm_boot_device.`,
      );
    }

    const attachReply = await session.request({
      op: "attach",
      deviceId: target.id,
    });
    const streamId = Number(attachReply.streamId ?? 0);
    const device = (attachReply.device as SimfarmDevice | undefined) ?? target;
    await new Promise((r) => setTimeout(r, 20));

    let screen: SimfarmScreen = session.screens.get(streamId) ??
      device.screen ??
      lastObs?.screen ?? {
        width: 390,
        height: 844,
        scale: 1,
        orientation: "portrait",
        frameRotation: 0,
      };
    const obsForDevice =
      lastObs && lastObs.deviceId === device.id ? lastObs : null;

    let seq = 1;
    const nextSeq = () => {
      const cur = seq & 0xffff;
      seq = (seq + 1) & 0xffff;
      return cur;
    };

    const executed: string[] = [];
    const stepResults: Record<string, unknown>[] = [];

    const performSingleTap = async (
      nx: number,
      ny: number,
      holdMs: number,
    ) => {
      session.sendInput(streamId, {
        kind: "touch",
        phase: TOUCH_PHASE.BEGIN,
        x: nx,
        y: ny,
        seq: nextSeq(),
        edge: 0,
      });
      await new Promise((r) => setTimeout(r, Math.max(15, Math.min(5000, holdMs))));
      session.sendInput(streamId, {
        kind: "touch",
        phase: TOUCH_PHASE.END,
        x: nx,
        y: ny,
        seq: nextSeq(),
        edge: 0,
      });
    };

    for (const step of options.actions) {
      switch (step.type) {
        case "tap": {
          const p = resolveNormalizedPoint(step.x, step.y, step.space, obsForDevice, screen);
          await performSingleTap(p.x, p.y, step.durationMs ?? 35);
          executed.push(`tap (${p.x.toFixed(3)}, ${p.y.toFixed(3)})`);
          break;
        }
        case "double_tap": {
          const p = resolveNormalizedPoint(step.x, step.y, step.space, obsForDevice, screen);
          await performSingleTap(p.x, p.y, 30);
          await new Promise((r) => setTimeout(r, 70));
          await performSingleTap(p.x, p.y, 30);
          executed.push(`double_tap (${p.x.toFixed(3)}, ${p.y.toFixed(3)})`);
          break;
        }
        case "long_press": {
          const p = resolveNormalizedPoint(step.x, step.y, step.space, obsForDevice, screen);
          const hold = Math.max(200, Math.min(8000, step.durationMs ?? 650));
          await performSingleTap(p.x, p.y, hold);
          executed.push(`long_press (${p.x.toFixed(3)}, ${p.y.toFixed(3)}) ${hold}ms`);
          break;
        }
        case "swipe": {
          const p1 = resolveNormalizedPoint(
            step.x1,
            step.y1,
            step.space,
            obsForDevice,
            screen,
          );
          const p2 = resolveNormalizedPoint(
            step.x2,
            step.y2,
            step.space,
            obsForDevice,
            screen,
          );
          const edge = detectTouchEdge(
            p1.x,
            p1.y,
            device.capabilities.edgeGesture,
            step.edge ?? "none",
          );
          const stepsCount = Math.max(2, Math.min(60, Math.round(step.steps ?? 12)));
          const totalMs = Math.max(40, Math.min(5000, step.durationMs ?? 240));
          const delayMs = Math.max(8, Math.round(totalMs / stepsCount));

          session.sendInput(streamId, {
            kind: "touch",
            phase: TOUCH_PHASE.BEGIN,
            x: p1.x,
            y: p1.y,
            seq: nextSeq(),
            edge,
          });
          for (let i = 1; i < stepsCount; i++) {
            await new Promise((r) => setTimeout(r, delayMs));
            const t = i / stepsCount;
            session.sendInput(streamId, {
              kind: "touch",
              phase: TOUCH_PHASE.MOVE,
              x: clamp01(p1.x + (p2.x - p1.x) * t),
              y: clamp01(p1.y + (p2.y - p1.y) * t),
              seq: nextSeq(),
              edge,
            });
          }
          await new Promise((r) => setTimeout(r, delayMs));
          session.sendInput(streamId, {
            kind: "touch",
            phase: TOUCH_PHASE.END,
            x: p2.x,
            y: p2.y,
            seq: nextSeq(),
            edge,
          });
          executed.push(
            `swipe (${p1.x.toFixed(3)},${p1.y.toFixed(3)}) -> (${p2.x.toFixed(3)},${p2.y.toFixed(3)})`,
          );
          break;
        }
        case "pinch": {
          if (!device.capabilities.multitouch) {
            throw new Error(`Device "${device.name}" does not support multitouch pinch.`);
          }
          const a1 = resolveNormalizedPoint(step.x1, step.y1, step.space, obsForDevice, screen);
          const b1 = resolveNormalizedPoint(step.x2, step.y2, step.space, obsForDevice, screen);
          const a2 = resolveNormalizedPoint(step.toX1, step.toY1, step.space, obsForDevice, screen);
          const b2 = resolveNormalizedPoint(step.toX2, step.toY2, step.space, obsForDevice, screen);
          const stepsCount = Math.max(2, Math.min(40, Math.round(step.steps ?? 10)));
          const delayMs = Math.max(8, Math.round((step.durationMs ?? 240) / stepsCount));

          session.sendInput(streamId, {
            kind: "multitouch",
            phase: TOUCH_PHASE.BEGIN,
            x1: a1.x,
            y1: a1.y,
            x2: b1.x,
            y2: b1.y,
            seq: nextSeq(),
          });
          for (let i = 1; i < stepsCount; i++) {
            await new Promise((r) => setTimeout(r, delayMs));
            const t = i / stepsCount;
            session.sendInput(streamId, {
              kind: "multitouch",
              phase: TOUCH_PHASE.MOVE,
              x1: clamp01(a1.x + (a2.x - a1.x) * t),
              y1: clamp01(a1.y + (a2.y - a1.y) * t),
              x2: clamp01(b1.x + (b2.x - b1.x) * t),
              y2: clamp01(b1.y + (b2.y - b1.y) * t),
              seq: nextSeq(),
            });
          }
          await new Promise((r) => setTimeout(r, delayMs));
          session.sendInput(streamId, {
            kind: "multitouch",
            phase: TOUCH_PHASE.END,
            x1: a2.x,
            y1: a2.y,
            x2: b2.x,
            y2: b2.y,
            seq: nextSeq(),
          });
          executed.push("pinch");
          break;
        }
        case "scroll": {
          if (!device.capabilities.scroll) {
            throw new Error(`Device "${device.name}" does not support scroll events.`);
          }
          const anchor = resolveNormalizedPoint(
            step.x,
            step.y,
            step.space,
            obsForDevice,
            screen,
          );
          const normDx =
            step.space === "normalized" || (Math.abs(step.dx) <= 1 && Math.abs(step.dy) <= 1)
              ? step.dx
              : step.dx / Math.max(1, obsForDevice?.imageWidth ?? screen.width);
          const normDy =
            step.space === "normalized" || (Math.abs(step.dx) <= 1 && Math.abs(step.dy) <= 1)
              ? step.dy
              : step.dy / Math.max(1, obsForDevice?.imageHeight ?? screen.height);
          session.sendInput(streamId, {
            kind: "scroll",
            dx: normDx,
            dy: normDy,
            anchorX: anchor.x,
            anchorY: anchor.y,
          });
          executed.push(`scroll (${normDx.toFixed(3)}, ${normDy.toFixed(3)})`);
          break;
        }
        case "text": {
          if (!device.capabilities.text) {
            throw new Error(`Device "${device.name}" does not support whole-string text injection.`);
          }
          if (typeof step.text !== "string" || step.text.length === 0) {
            throw new Error("`text` action requires a non-empty string.");
          }
          session.sendInput(streamId, { kind: "text", text: step.text });
          executed.push(`text (${step.text.length} chars)`);
          break;
        }
        case "key": {
          if (!device.capabilities.keyboard) {
            throw new Error(`Device "${device.name}" does not support HID keyboard events.`);
          }
          const usage = hidUsageForKey(step.key);
          if (usage === undefined) {
            throw new Error(
              `Unknown key "${step.key}". Supported keys include Enter, Backspace, Tab, Escape, Space, ArrowUp/Down/Left/Right, Home, End, PageUp/Down, F1..F12, KeyA..KeyZ, Digit0..Digit9.`,
            );
          }
          session.sendInput(streamId, { kind: "key", phase: KEY_PHASE.DOWN, usage });
          await new Promise((r) => setTimeout(r, 25));
          session.sendInput(streamId, { kind: "key", phase: KEY_PHASE.UP, usage });
          executed.push(`key ${step.key}`);
          break;
        }
        case "button": {
          const btnName = step.button.trim().toLowerCase();
          const buttonId = BUTTON_ID[btnName];
          if (buttonId === undefined) {
            throw new Error(
              `Unknown hardware button "${step.button}" (valid: ${Object.keys(BUTTON_ID).join(", ")}).`,
            );
          }
          if (!device.capabilities.buttons.includes(btnName)) {
            throw new Error(
              `Device "${device.name}" does not declare button "${btnName}" (supported: ${device.capabilities.buttons.join(", ") || "none"}).`,
            );
          }
          session.sendInput(streamId, { kind: "button", phase: KEY_PHASE.DOWN, buttonId });
          await new Promise((r) =>
            setTimeout(r, Math.max(25, Math.min(3000, step.holdMs ?? 60))),
          );
          session.sendInput(streamId, { kind: "button", phase: KEY_PHASE.UP, buttonId });
          executed.push(`button ${btnName}`);
          break;
        }
        case "rotate": {
          if (!device.capabilities.rotate) {
            throw new Error(`Device "${device.name}" does not support rotation.`);
          }
          if (!VALID_ORIENTATIONS.has(step.orientation)) {
            throw new Error(
              `Invalid orientation "${String(step.orientation)}" (expected portrait, landscape_left, portrait_upside_down, or landscape_right).`,
            );
          }
          await session.request({
            op: "rotate",
            streamId,
            orientation: step.orientation,
          });
          await new Promise((r) => setTimeout(r, 40));
          screen = session.screens.get(streamId) ?? screen;
          executed.push(`rotate ${step.orientation}`);
          break;
        }
        case "appearance": {
          if (!device.capabilities.appearance) {
            throw new Error(`Device "${device.name}" does not support appearance switching.`);
          }
          if (step.mode !== "light" && step.mode !== "dark") {
            throw new Error('`appearance.mode` must be "light" or "dark".');
          }
          const res = await session.request({
            op: "appearance",
            streamId,
            mode: step.mode,
          });
          stepResults.push({ appearance: res.result });
          executed.push(`appearance ${step.mode}`);
          break;
        }
        case "launch": {
          if (!step.target || typeof step.target !== "string") {
            throw new Error("`launch.target` must be a non-empty URL, bundleId, or route.");
          }
          const res = await session.request({
            op: "launch",
            streamId,
            target: step.target,
          });
          stepResults.push({ launch: res.result });
          executed.push(`launch ${step.target}`);
          break;
        }
        case "dialog": {
          const res = await session.request({ op: "dialog", streamId });
          stepResults.push({ dialog: res.result });
          executed.push("dialog");
          break;
        }
        case "dialog_press": {
          const res = await session.request({
            op: "dialogPress",
            streamId,
            which: step.which,
          });
          stepResults.push({ dialogPress: res.result });
          executed.push(`dialog_press ${String(step.which)}`);
          break;
        }
        case "wait": {
          const ms = Math.max(1, Math.min(10_000, Math.round(step.ms)));
          await new Promise((r) => setTimeout(r, ms));
          executed.push(`wait ${ms}ms`);
          break;
        }
        default:
          throw new Error(
            `Unknown action type "${String((step as { type?: unknown }).type)}".`,
          );
      }
      await new Promise((r) => setTimeout(r, 25));
    }

    await session.request({ op: "detach", streamId }).catch(() => {});

    return {
      machine,
      deviceId: device.id,
      deviceName: device.name,
      executed,
      ...(stepResults.length > 0 ? { results: stepResults } : {}),
    };
  } finally {
    session.close();
    spec.cleanup?.();
  }
}

export async function bootOrShutdownSimulator(
  controller: SimfarmController,
  options: {
    readonly machine?: string;
    readonly deviceId: string;
    readonly action: "boot" | "shutdown";
  },
): Promise<Record<string, unknown>> {
  const settings = await controller.getSettings();
  const machine = options.machine ?? settings.machine;
  const state = await controller.inspectState(machine);
  if (!state.running && options.action === "boot" && settings.autoStart) {
    await controller.startDaemon({ machine });
  }

  const spec = await controller.resolveUpstreamWebSocket(machine);
  const session = await SimfarmWsSession.connect(spec);
  try {
    const listReply = await session.request({ op: "list" });
    const devices = Array.isArray(listReply.devices)
      ? (listReply.devices as SimfarmDevice[])
      : session.devices;
    const target = chooseTargetDevice(devices, options.deviceId);
    if (options.action === "boot" && target.state === "booted") {
      return {
        machine,
        deviceId: target.id,
        deviceName: target.name,
        action: "boot",
        alreadyBooted: true,
        state: target.state,
      };
    }
    if (options.action === "shutdown" && target.state === "shutdown") {
      return {
        machine,
        deviceId: target.id,
        deviceName: target.name,
        action: "shutdown",
        alreadyShutdown: true,
        state: target.state,
      };
    }
    const reply = await session.request(
      { op: options.action, deviceId: target.id },
      45_000,
    );
    return {
      machine,
      deviceId: target.id,
      deviceName: target.name,
      action: options.action,
      result: reply.result ?? null,
    };
  } finally {
    session.close();
    spec.cleanup?.();
  }
}
