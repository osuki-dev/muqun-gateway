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
} from "./rpc.ts";

export const DEFAULT_SETTINGS: SimfarmSettings = Object.freeze({
  machine: "local",
  port: 8801,
  providers: "auto",
  includeMock: true,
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

export function resolveProvidersForPlatform(
  rawProviders: string,
  includeMock: boolean,
  targetOs = process.platform === "darwin" ? "macos" : process.platform === "win32" ? "windows" : "linux",
): string[] {
  const supported =
    targetOs === "macos" || targetOs === "darwin"
      ? ["ios", "android", "wechat", "mock"]
      : targetOs === "windows" || targetOs === "win32"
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
  targetOs?: string,
): string {
  const providers = resolveProvidersForPlatform(
    settings.providers,
    settings.includeMock,
    targetOs,
  );
  const base = settings.commandPath ? settings.commandPath : "npx simfarm";
  const maxFlag =
    providers.includes("android") && settings.androidMaxSize !== "1024"
      ? ` --android-max-size ${settings.androidMaxSize}`
      : "";
  return `${base} --host 127.0.0.1 --port ${settings.port} --providers ${providers.join(",")}${maxFlag}`;
}

export function isLocalMachineId(machine: string | undefined): boolean {
  const m = (machine ?? "").trim().toLowerCase();
  return !m || m === "local" || m === "self";
}

export interface SimfarmRuntimeOptions {
  readonly dataDir?: string;
  readonly home?: string;
  readonly bridgeUrl?: string;
  readonly bridgeToken?: string;
  readonly fetch?: typeof globalThis.fetch;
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
    join(home, ".bun", "bin"),
    join(home, ".local", "bin"),
    "/opt/homebrew/bin",
    "/usr/local/bin",
  ];
  clean.PATH = [...extraPaths, clean.PATH ?? ""].filter(Boolean).join(":");
  return clean;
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

export class SimfarmController {
  private readonly store;
  private readonly obsStore;
  private readonly localPidStore;
  private readonly opts: SimfarmRuntimeOptions;
  private activeSshTunnel: ManagedSshTunnel | null = null;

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
    const localDefault: PairedComputerInfo = {
      id: "local",
      name: "This Computer",
      isLocal: true,
      reachable: true,
      os:
        process.platform === "darwin"
          ? "macos"
          : process.platform === "win32"
            ? "windows"
            : "linux",
    };
    const cred = this.bridgeCredentials();
    if (!cred) return [localDefault];

    try {
      const res = await this.bridgeJson<{ computers?: PairedComputerInfo[] }>(
        "/api/simfarm/computers",
      );
      if (Array.isArray(res.computers) && res.computers.length > 0) {
        return res.computers;
      }
    } catch {
      // Fallback to /api/peers on older Desktop builds
      try {
        const raw = await this.bridgeJson<{ peers?: Array<Record<string, unknown>> }>("/api/peers");
        const out: PairedComputerInfo[] = [localDefault];
        for (const p of raw.peers ?? []) {
          const id =
            typeof p.server_id === "string"
              ? p.server_id
              : typeof p.peer_id === "string"
                ? p.peer_id
                : "";
          const name = typeof p.name === "string" && p.name ? p.name : id;
          if (id) {
            out.push({
              id,
              name,
              isLocal: false,
              reachable: p.reachable === true,
              source: "gateway",
            });
          }
        }
        return out;
      } catch {}
    }
    return [localDefault];
  }

  private async ensureSshTunnel(settings: SimfarmSettings): Promise<ManagedSshTunnel> {
    if (
      this.activeSshTunnel &&
      this.activeSshTunnel.sshHost === settings.sshHost &&
      this.activeSshTunnel.remotePort === settings.port
    ) {
      const alive = await waitForLoopbackTcp(this.activeSshTunnel.localPort, 500);
      if (alive) return this.activeSshTunnel;
      this.closeTunnel();
    }
    this.activeSshTunnel = await openManagedSshTunnel(settings.sshHost, settings.port);
    return this.activeSshTunnel;
  }

  async inspectState(
    overrideMachine?: string,
    localViewerUrl = "",
  ): Promise<SimfarmHostState> {
    const settings = await this.getSettings();
    const effectiveMachine = overrideMachine ?? settings.machine;
    const computers = await this.listComputers();
    const selectedComputer: PairedComputerInfo =
      computers.find(
        (c) =>
          c.id === effectiveMachine ||
          c.name.toLowerCase() === effectiveMachine.toLowerCase() ||
          (isLocalMachineId(effectiveMachine) && c.isLocal),
      ) ??
      (isLocalMachineId(effectiveMachine)
        ? computers[0]!
        : {
            id: effectiveMachine,
            name: effectiveMachine,
            isLocal: false,
            reachable: false,
          });

    if (settings.connectionMode === "direct" && settings.directUrl) {
      const health = await probeDirectHttpHealth(settings.directUrl, this.fetchImpl);
      return {
        settings,
        computers,
        selectedComputer,
        running: health !== null,
        health,
        startCommandPreview: formatStartCommandPreview(settings, selectedComputer.os),
        localViewerUrl,
      };
    }

    if (settings.connectionMode === "ssh" && settings.sshHost) {
      try {
        const tunnel = await this.ensureSshTunnel(settings);
        const health = await probeDirectHttpHealth(
          `http://127.0.0.1:${tunnel.localPort}`,
          this.fetchImpl,
        );
        return {
          settings,
          computers,
          selectedComputer,
          running: health !== null,
          health,
          startCommandPreview: formatStartCommandPreview(settings, selectedComputer.os),
          localViewerUrl,
        };
      } catch (err) {
        return {
          settings,
          computers,
          selectedComputer,
          running: false,
          health: null,
          message: err instanceof Error ? err.message : String(err),
          startCommandPreview: formatStartCommandPreview(settings, selectedComputer.os),
          localViewerUrl,
        };
      }
    }

    // Fast path for local machine: probe 127.0.0.1:<port>/healthz directly if bridge is absent
    if (selectedComputer.isLocal && !this.bridgeCredentials()) {
      const health = await probeDirectHttpHealth(
        `http://127.0.0.1:${settings.port}`,
        this.fetchImpl,
      );
      return {
        settings,
        computers,
        selectedComputer,
        running: health !== null,
        os: selectedComputer.os,
        supportedProviders: resolveProvidersForPlatform("auto", true, selectedComputer.os),
        health,
        startCommandPreview: formatStartCommandPreview(settings, selectedComputer.os),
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
      const os = typeof status.os === "string" ? status.os : selectedComputer.os;
      const health = isValidHealthPayload(status.health) ? status.health : null;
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
          : {}),
        health,
        ...(status.upgrade_required === true ? { upgradeRequired: true } : {}),
        ...(typeof status.message === "string" ? { message: status.message } : {}),
        ...(typeof managedTask?.stdout_tail === "string"
          ? { stdoutTail: managedTask.stdout_tail }
          : {}),
        startCommandPreview: formatStartCommandPreview(settings, os),
        localViewerUrl,
      };
    } catch (err) {
      if (selectedComputer.isLocal) {
        const health = await probeDirectHttpHealth(
          `http://127.0.0.1:${settings.port}`,
          this.fetchImpl,
        );
        if (health) {
          return {
            settings,
            computers,
            selectedComputer,
            running: true,
            os: selectedComputer.os,
            health,
            startCommandPreview: formatStartCommandPreview(settings, selectedComputer.os),
            localViewerUrl,
          };
        }
      }
      return {
        settings,
        computers,
        selectedComputer,
        running: false,
        health: null,
        message: err instanceof Error ? err.message : String(err),
        startCommandPreview: formatStartCommandPreview(settings, selectedComputer.os),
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
    const targetMachine = options?.machine ?? settings.machine;

    if (this.bridgeCredentials() && settings.connectionMode === "gateway") {
      const providerTokens =
        settings.providers === "auto"
          ? ["auto"]
          : settings.providers
              .split(",")
              .map((s) => s.trim())
              .filter(Boolean);
      await this.bridgeJson(`/api/simfarm/${settings.port}/start`, {
        method: "POST",
        body: JSON.stringify({
          ...(isLocalMachineId(targetMachine) ? {} : { machine: targetMachine }),
          providers: providerTokens,
          no_mock: !settings.includeMock,
          android_max_size: Number(settings.androidMaxSize),
          ...(settings.commandPath ? { command_path: settings.commandPath } : {}),
        }),
      });
      return this.inspectState(targetMachine, options?.localViewerUrl ?? "");
    }

    if (!isLocalMachineId(targetMachine)) {
      throw new Error(
        `Cannot start Simfarm remotely on "${targetMachine}" without Muqun Gateway bridge.`,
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

    const deadline = Date.now() + 12_000;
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
    const targetMachine = options?.machine ?? settings.machine;

    if (this.bridgeCredentials() && settings.connectionMode === "gateway") {
      await this.bridgeJson(`/api/simfarm/${settings.port}/stop`, {
        method: "POST",
        body: JSON.stringify(
          isLocalMachineId(targetMachine) ? {} : { machine: targetMachine },
        ),
      });
    } else if (isLocalMachineId(targetMachine)) {
      const rec = await this.localPidStore.read().catch(() => null);
      if (rec && rec.pid > 0 && rec.port === settings.port) {
        try {
          process.kill(rec.pid, "SIGTERM");
        } catch {}
        await this.localPidStore.write(null).catch(() => {});
      }
    }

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
      state = await this.startDaemon({ machine: targetMachine });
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

    if (settings.connectionMode === "ssh" && settings.sshHost) {
      const tunnel = await this.ensureSshTunnel(settings);
      const qs = options?.bootedOnly ? "?booted=1" : "";
      const resp = await this.fetchImpl(`http://127.0.0.1:${tunnel.localPort}/devices${qs}`);
      const data = (await resp.json()) as { devices?: SimfarmDevice[] };
      return data.devices ?? [];
    }

    if (isLocalMachineId(targetMachine)) {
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

    const params = new URLSearchParams();
    if (options?.bootedOnly) params.set("booted", "1");
    if (!isLocalMachineId(targetMachine)) params.set("machine", targetMachine);
    const suffix = params.toString();
    const data = await this.bridgeJson<{ devices?: SimfarmDevice[] }>(
      `/api/simfarm/${settings.port}/devices${suffix ? `?${suffix}` : ""}`,
    );
    return data.devices ?? [];
  }

  async resolveUpstreamWebSocket(overrideMachine?: string): Promise<UpstreamConnectionSpec> {
    const settings = await this.getSettings();
    const machine = overrideMachine ?? settings.machine;

    if (settings.connectionMode === "direct" && settings.directUrl) {
      const valid = validateDirectUrl(settings.directUrl);
      const wsOrigin = valid.replace(/^https:/, "wss:").replace(/^http:/, "ws:");
      return { wsUrl: `${wsOrigin}/v1`, headers: {} };
    }

    if (settings.connectionMode === "ssh" && settings.sshHost) {
      const tunnel = await this.ensureSshTunnel(settings);
      return {
        wsUrl: `ws://127.0.0.1:${tunnel.localPort}/v1`,
        headers: {},
      };
    }

    if (isLocalMachineId(machine)) {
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
    }

    const cred = this.bridgeCredentials();
    if (!cred) {
      throw new Error(
        `Cannot open Simfarm WebSocket for "${machine}": local Simfarm is offline and Muqun Gateway bridge is unavailable.`,
      );
    }
    const wsBase = cred.baseUrl.replace(/^https:/, "wss:").replace(/^http:/, "ws:");
    const qs = isLocalMachineId(machine)
      ? ""
      : `?machine=${encodeURIComponent(machine)}`;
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
