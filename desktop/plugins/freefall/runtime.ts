import { spawn } from "node:child_process";
import { constants as fsConstants } from "node:fs";
import { access, readFile, stat } from "node:fs/promises";
import { createConnection } from "node:net";
import { homedir } from "node:os";
import { delimiter, isAbsolute, join } from "node:path";

import { createPluginStore } from "@muqun/desktop";

import {
  captureWaylandScreen,
  detectLinuxWaylandCapabilities,
  executeWaylandActions,
  listDesktopWindows,
  type DesktopWindowInfo,
} from "./linux_wayland.ts";

export type FreefallSafetyMode = "background" | "guide" | "dry-run";
export type FreefallMaxWidth = "1280" | "1600" | "1920";

export interface FreefallSettings {
  readonly mode: FreefallSafetyMode;
  readonly autoStart: boolean;
  readonly maxWidth: FreefallMaxWidth;
  readonly privateApp: string;
  readonly binaryPath: string;
  readonly port: number;
}

export const DEFAULT_SETTINGS: FreefallSettings = Object.freeze({
  mode: "background",
  autoStart: true,
  maxWidth: "1280",
  privateApp: "",
  binaryPath: "",
  port: 8765,
});

const MAX_CONTROL_RESPONSE_BYTES = 16 * 1024 * 1024;
const MAX_ACTION_LINES = 32;
const MAX_ACTION_LINE_LENGTH = 2000;

export function normalizeSettings(raw: unknown): FreefallSettings {
  const obj =
    raw !== null && typeof raw === "object" && !Array.isArray(raw)
      ? (raw as Record<string, unknown>)
      : {};
  const mode: FreefallSafetyMode =
    obj.mode === "guide" || obj.mode === "dry-run" || obj.mode === "background"
      ? obj.mode
      : DEFAULT_SETTINGS.mode;
  const autoStart =
    typeof obj.autoStart === "boolean" ? obj.autoStart : DEFAULT_SETTINGS.autoStart;
  const maxWidth: FreefallMaxWidth =
    obj.maxWidth === "1600" || obj.maxWidth === "1920" || obj.maxWidth === "1280"
      ? obj.maxWidth
      : DEFAULT_SETTINGS.maxWidth;
  const privateApp =
    typeof obj.privateApp === "string" &&
    obj.privateApp.trim().length <= 120 &&
    !obj.privateApp.trim().startsWith("-") &&
    !/[\x00-\x1f\x7f]/.test(obj.privateApp)
      ? obj.privateApp.trim()
      : "";
  const binaryPath =
    typeof obj.binaryPath === "string" &&
    obj.binaryPath.trim().length <= 512 &&
    !/[\x00-\x1f\x7f]/.test(obj.binaryPath)
      ? obj.binaryPath.trim()
      : "";
  const port =
    typeof obj.port === "number" &&
    Number.isInteger(obj.port) &&
    obj.port >= 1024 &&
    obj.port <= 65535
      ? obj.port
      : DEFAULT_SETTINGS.port;

  return Object.freeze({
    mode,
    autoStart,
    maxWidth,
    privateApp,
    binaryPath,
    port,
  });
}

export function createSettingsStore(directory?: string) {
  return createPluginStore<FreefallSettings>({
    name: "settings",
    defaults: DEFAULT_SETTINGS,
    parse: normalizeSettings,
    ...(directory ? { directory } : {}),
  });
}

/**
 * Verify that `candidate` is an absolute, regular, executable file that is not
 * group-writable or world-writable on POSIX systems.
 */
export async function verifyTrustedExecutable(candidate: string): Promise<string | null> {
  const trimmed = candidate.trim();
  if (!trimmed || !isAbsolute(trimmed) || /[\x00-\x1f\x7f]/.test(trimmed)) {
    return null;
  }
  try {
    const info = await stat(trimmed);
    if (!info.isFile()) return null;
    if (process.platform !== "win32") {
      await access(trimmed, fsConstants.X_OK);
      const uid = typeof process.getuid === "function" ? process.getuid() : undefined;
      if (uid !== undefined && info.uid !== uid && info.uid !== 0) {
        return null;
      }
      if ((info.mode & 0o022) !== 0) {
        return null;
      }
    }
    return trimmed;
  } catch {
    return null;
  }
}

export async function resolveFreefallBinary(
  settings: Pick<FreefallSettings, "binaryPath">,
  options?: { home?: string; envPath?: string },
): Promise<string | null> {
  if (settings.binaryPath) {
    return verifyTrustedExecutable(settings.binaryPath);
  }
  const home = options?.home ?? homedir();
  const candidates: string[] = [
    join(home, ".local", "bin", "freefall"),
    join(home, ".local", "bin", "Freefall.AppImage"),
    "/usr/local/bin/freefall",
    "/usr/bin/freefall",
  ];
  if (process.platform === "darwin") {
    candidates.push("/Applications/Freefall.app/Contents/MacOS/Freefall");
  }
  const rawPath = options?.envPath ?? process.env.PATH ?? "";
  for (const dir of rawPath.split(delimiter)) {
    if (dir && isAbsolute(dir)) {
      candidates.push(join(dir, process.platform === "win32" ? "freefall.exe" : "freefall"));
    }
  }
  const seen = new Set<string>();
  for (const item of candidates) {
    if (seen.has(item)) continue;
    seen.add(item);
    const verified = await verifyTrustedExecutable(item);
    if (verified) return verified;
  }
  return null;
}

export interface ControlCallOptions {
  readonly port?: number;
  readonly home?: string;
  readonly timeoutMs?: number;
}

async function resolveControlEndpoint(
  port: number,
  home: string,
): Promise<
  | { kind: "unix"; path: string }
  | { kind: "tcp"; port: number; token: string }
  | null
> {
  const dir = join(home, ".freefall");
  try {
    const dirStat = await stat(dir);
    if (!dirStat.isDirectory()) return null;
    if (process.platform !== "win32") {
      const uid = typeof process.getuid === "function" ? process.getuid() : undefined;
      if (uid !== undefined && dirStat.uid !== uid) return null;
      if ((dirStat.mode & 0o077) !== 0) return null;
      const sockPath = join(dir, `control-${port}.sock`);
      const sockStat = await stat(sockPath);
      if (!sockStat.isSocket()) return null;
      return { kind: "unix", path: sockPath };
    }
    const endpointRaw = await readFile(join(dir, `control-${port}.json`), "utf8");
    const parsed = JSON.parse(endpointRaw) as { port?: unknown; token?: unknown };
    if (
      typeof parsed.port === "number" &&
      Number.isInteger(parsed.port) &&
      parsed.port > 0 &&
      typeof parsed.token === "string" &&
      parsed.token.length > 0
    ) {
      return { kind: "tcp", port: parsed.port, token: parsed.token };
    }
    return null;
  } catch {
    return null;
  }
}

/**
 * Send one NDJSON operation to Freefall's local owner-only control socket.
 */
export async function callControlSocket<T = unknown>(
  op: string,
  args: Record<string, unknown> = {},
  options?: ControlCallOptions,
): Promise<T> {
  const port = options?.port ?? DEFAULT_SETTINGS.port;
  const home = options?.home ?? homedir();
  const timeoutMs = options?.timeoutMs ?? 15_000;
  const endpoint = await resolveControlEndpoint(port, home);
  if (!endpoint) {
    throw new Error(
      `Freefall control socket is not running on port ${port}. Enable autoStart or click "Start Capture" in the Freefall Computer Use panel.`,
    );
  }

  const payload: Record<string, unknown> = { op };
  for (const [key, val] of Object.entries(args)) {
    if (val !== undefined) payload[key] = val;
  }
  if (endpoint.kind === "tcp") {
    payload.token = endpoint.token;
  }

  const rawLine = await new Promise<string>((resolve, reject) => {
    const socket =
      endpoint.kind === "unix"
        ? createConnection({ path: endpoint.path })
        : createConnection({ host: "127.0.0.1", port: endpoint.port });

    let settled = false;
    let totalBytes = 0;
    const chunks: Buffer[] = [];

    const finish = (err?: Error, line?: string) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      socket.destroy();
      if (err) reject(err);
      else resolve(line ?? "");
    };

    const timer = setTimeout(() => {
      finish(new Error(`Freefall control operation "${op}" timed out after ${timeoutMs}ms`));
    }, timeoutMs);

    socket.on("error", (err) => {
      finish(new Error(`Freefall control socket error (${op}): ${err.message}`));
    });

    socket.on("connect", () => {
      socket.write(JSON.stringify(payload) + "\n", (err) => {
        if (err) finish(new Error(`Failed to write "${op}" to Freefall socket: ${err.message}`));
      });
    });

    socket.on("data", (chunk: Buffer) => {
      totalBytes += chunk.length;
      if (totalBytes > MAX_CONTROL_RESPONSE_BYTES) {
        finish(new Error(`Freefall "${op}" response exceeded 16 MiB limit`));
        return;
      }
      chunks.push(chunk);
      const newlineIdx = chunk.indexOf(0x0a);
      if (newlineIdx !== -1) {
        const merged = Buffer.concat(chunks).toString("utf8");
        const firstLine = merged.split("\n")[0] ?? "";
        finish(undefined, firstLine);
      }
    });

    socket.on("end", () => {
      if (!settled) {
        const merged = Buffer.concat(chunks).toString("utf8").trim();
        if (merged) finish(undefined, merged.split("\n")[0] ?? "");
        else finish(new Error(`Freefall control socket closed without answering "${op}"`));
      }
    });
  });

  let decoded: Record<string, unknown>;
  try {
    decoded = JSON.parse(rawLine) as Record<string, unknown>;
  } catch {
    throw new Error(`Invalid JSON from Freefall control socket during "${op}"`);
  }
  if (typeof decoded.error === "string" && decoded.error.length > 0) {
    throw new Error(decoded.error);
  }
  if (decoded.offline === true) {
    throw new Error("Freefall brain has no connected live capture session (offline)");
  }
  if (!Object.prototype.hasOwnProperty.call(decoded, "value")) {
    throw new Error(`Malformed response from Freefall control socket during "${op}"`);
  }
  return decoded.value as T;
}

export interface FreefallProbeStatus {
  readonly binaryInstalled: boolean;
  readonly binaryPath: string | null;
  readonly running: boolean;
  readonly directWaylandReady: boolean;
  readonly backend: "freefall-socket" | "wayland-direct" | "offline";
  readonly hasFrame: boolean;
  readonly activeMode: string | null;
  readonly activeLabel: string | null;
  readonly activeTasks: number;
  readonly displaySession: string;
  readonly error?: string;
}

export async function probeFreefallStatus(
  settings: FreefallSettings,
  options?: { home?: string; envPath?: string },
): Promise<FreefallProbeStatus> {
  const [binaryPath, linuxCaps] = await Promise.all([
    resolveFreefallBinary(
      settings,
      options?.home !== undefined || options?.envPath !== undefined
        ? {
            ...(options?.home !== undefined ? { home: options.home } : {}),
            ...(options?.envPath !== undefined ? { envPath: options.envPath } : {}),
          }
        : undefined,
    ),
    detectLinuxWaylandCapabilities(),
  ]);
  const displaySession = process.env.WAYLAND_DISPLAY
    ? `wayland (${process.env.WAYLAND_DISPLAY})`
    : process.env.DISPLAY
      ? `x11 (${process.env.DISPLAY})`
      : process.platform === "darwin"
        ? "macos-quartz"
        : process.platform === "win32"
          ? "windows-desktop"
          : "headless";

  const sockOpts: ControlCallOptions = {
    port: settings.port,
    timeoutMs: 2500,
    ...(options?.home !== undefined ? { home: options.home } : {}),
  };

  try {
    const tasks = await callControlSocket<Array<{ state?: string; outcome?: unknown }>>(
      "tasks",
      {},
      sockOpts,
    );
    let hasFrame = false;
    let activeMode: string | null = settings.mode;
    let activeLabel: string | null = null;
    try {
      const obs = await callControlSocket<Record<string, unknown>>("observe", {}, sockOpts);
      hasFrame = typeof obs.jpeg === "string" && obs.jpeg.length > 0;
      if (typeof obs.mode === "string") activeMode = obs.mode;
      if (typeof obs.label === "string") activeLabel = obs.label;
    } catch {
      // Client connected or warming first PipeWire frame.
    }
    const activeTasks = Array.isArray(tasks)
      ? tasks.filter((t) => t && t.outcome === null).length
      : 0;
    return {
      binaryInstalled: binaryPath !== null,
      binaryPath,
      running: true,
      directWaylandReady: linuxCaps.available,
      backend: "freefall-socket",
      hasFrame,
      activeMode,
      activeLabel,
      activeTasks,
      displaySession,
    };
  } catch {
    return {
      binaryInstalled: binaryPath !== null || linuxCaps.available,
      binaryPath,
      running: linuxCaps.available,
      directWaylandReady: linuxCaps.available,
      backend: linuxCaps.available ? "wayland-direct" : "offline",
      hasFrame: linuxCaps.available,
      activeMode: linuxCaps.available ? settings.mode : null,
      activeLabel: linuxCaps.available ? "Wayland Direct" : null,
      activeTasks: 0,
      displaySession,
    };
  }
}

function buildSanitizedChildEnv(): NodeJS.ProcessEnv {
  const clean: NodeJS.ProcessEnv = {};
  for (const [key, val] of Object.entries(process.env)) {
    if (val === undefined) continue;
    // Never leak Muqun host/bridge/MCP credentials to external desktop apps.
    if (key.startsWith("MUQUN_")) continue;
    clean[key] = val;
  }
  return clean;
}

export function buildClientArgs(settings: FreefallSettings): string[] {
  // On Linux, `freefall-linux --mode background` requires `--private <APP>`;
  // use `guide` when no single-app filter is configured.
  const effectiveMode =
    process.platform === "linux" && settings.mode === "background" && !settings.privateApp
      ? "guide"
      : settings.mode;
  const args: string[] = ["--mode", effectiveMode, "--max-width", settings.maxWidth];
  if (settings.privateApp) {
    args.push("--private", settings.privateApp);
  }
  return args;
}

export async function startFreefallClient(
  settings: FreefallSettings,
  options?: { home?: string; envPath?: string; waitMs?: number },
): Promise<FreefallProbeStatus> {
  const current = await probeFreefallStatus(settings, options);
  if (current.running) {
    return current;
  }
  if (!current.binaryPath) {
    throw new Error(
      "Freefall executable was not found. Install `freefall` in `~/.local/bin/freefall` or configure its absolute path in the Freefall Computer Use panel.",
    );
  }

  const child = spawn(current.binaryPath, buildClientArgs(settings), {
    detached: true,
    stdio: "ignore",
    env: {
      ...buildSanitizedChildEnv(),
      FREEFALL_PORT: String(settings.port),
    },
  });
  child.unref();

  const deadline = Date.now() + (options?.waitMs ?? 8000);
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 250));
    const probed = await probeFreefallStatus(settings, options);
    if (probed.running) {
      return probed;
    }
  }
  return probeFreefallStatus(settings, options);
}

export async function stopFreefall(
  settings: FreefallSettings,
  options?: { closeClient?: boolean; home?: string; envPath?: string },
): Promise<{ taskStopped: boolean; clientClosed: boolean }> {
  let taskStopped = false;
  try {
    await callControlSocket(
      "stop",
      {},
      {
        port: settings.port,
        timeoutMs: 3000,
        ...(options?.home !== undefined ? { home: options.home } : {}),
      },
    );
    taskStopped = true;
  } catch {
    // Socket may already be stopped.
  }

  let clientClosed = false;
  if (options?.closeClient) {
    const binary = await resolveFreefallBinary(
      settings,
      options.home !== undefined || options.envPath !== undefined
        ? {
            ...(options.home !== undefined ? { home: options.home } : {}),
            ...(options.envPath !== undefined ? { envPath: options.envPath } : {}),
          }
        : undefined,
    );
    if (binary) {
      await new Promise<void>((resolve) => {
        const child = spawn(binary, ["stop"], {
          stdio: "ignore",
          env: buildSanitizedChildEnv(),
        });
        const timer = setTimeout(() => {
          try {
            child.kill("SIGKILL");
          } catch {}
          resolve();
        }, 4000);
        child.on("close", (code) => {
          clearTimeout(timer);
          clientClosed = code === 0;
          resolve();
        });
        child.on("error", () => {
          clearTimeout(timer);
          resolve();
        });
      });
    }
  }

  return { taskStopped, clientClosed };
}

export function validateActionLines(rawLines: unknown): string[] {
  if (!Array.isArray(rawLines) || rawLines.length === 0) {
    throw new Error("`lines` must be a non-empty array of Freefall command strings.");
  }
  if (rawLines.length > MAX_ACTION_LINES) {
    throw new Error(`At most ${MAX_ACTION_LINES} command lines may be executed per call.`);
  }
  const validated: string[] = [];
  for (const item of rawLines) {
    if (typeof item !== "string") {
      throw new Error("Every entry in `lines` must be a string.");
    }
    const line = item.trim();
    if (!line) continue;
    if (line.length > MAX_ACTION_LINE_LENGTH) {
      throw new Error(`Command line exceeds ${MAX_ACTION_LINE_LENGTH} characters.`);
    }
    if (/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]/.test(line) || line.includes("\n") || line.includes("\r")) {
      throw new Error("Each entry in `lines` must be a single printable command line.");
    }
    validated.push(line);
  }
  if (validated.length === 0) {
    throw new Error("`lines` contained no executable commands.");
  }
  return validated;
}

export interface ObserveResult {
  readonly metadata: Record<string, unknown>;
  readonly jpegBase64: string;
}

export async function observeScreen(
  settings: FreefallSettings,
  options?: {
    autoStartOverride?: boolean;
    home?: string;
    envPath?: string;
    dataDir?: string;
    appFilter?: string;
  },
): Promise<ObserveResult> {
  const shouldAutoStart = options?.autoStartOverride ?? settings.autoStart;
  const sockOpts: ControlCallOptions = {
    port: settings.port,
    timeoutMs: 12_000,
    ...(options?.home !== undefined ? { home: options.home } : {}),
  };

  let status = await probeFreefallStatus(settings, options);
  if (status.backend === "freefall-socket") {
    const data = await callControlSocket<Record<string, unknown>>("observe", {}, sockOpts);
    const jpeg = data.jpeg;
    if (typeof jpeg === "string" && jpeg.length > 0) {
      const metadata: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(data)) {
        if (k !== "jpeg") metadata[k] = v;
      }
      return { metadata, jpegBase64: jpeg };
    }
  }

  if (status.directWaylandReady) {
    return captureWaylandScreen(settings, {
      ...(options?.dataDir ?? process.env.MUQUN_PLUGIN_DATA_DIR
        ? { dataDir: options?.dataDir ?? process.env.MUQUN_PLUGIN_DATA_DIR }
        : {}),
      ...(options?.appFilter ? { appFilter: options.appFilter } : {}),
    });
  }

  if (!status.running && shouldAutoStart) {
    status = await startFreefallClient(settings, options);
  }
  if (status.backend !== "freefall-socket") {
    throw new Error(
      "Freefall screen capture is not active. Start Freefall.app (macOS/Windows) or ensure Wayland `grim` capture is available on Linux.",
    );
  }

  let lastError: unknown;
  const attempts = shouldAutoStart ? 10 : 1;
  for (let i = 0; i < attempts; i++) {
    try {
      const data = await callControlSocket<Record<string, unknown>>("observe", {}, sockOpts);
      const jpeg = data.jpeg;
      if (typeof jpeg === "string" && jpeg.length > 0) {
        const metadata: Record<string, unknown> = {};
        for (const [k, v] of Object.entries(data)) {
          if (k !== "jpeg") metadata[k] = v;
        }
        return { metadata, jpegBase64: jpeg };
      }
      lastError = new Error("Freefall returned an empty frame");
    } catch (err) {
      lastError = err;
    }
    if (i + 1 < attempts) {
      await new Promise((r) => setTimeout(r, 350));
    }
  }
  throw lastError instanceof Error
    ? lastError
    : new Error("Timed out waiting for initial screen frame from Freefall");
}

export async function runDesktopActions(
  lines: string[],
  settings: FreefallSettings,
  options?: { home?: string; envPath?: string; dataDir?: string },
): Promise<string[]> {
  const status = await probeFreefallStatus(settings, options);
  if (status.backend === "freefall-socket") {
    return callControlSocket<string[]>(
      "act",
      { lines },
      {
        port: settings.port,
        timeoutMs: 30_000,
        ...(options?.home !== undefined ? { home: options.home } : {}),
      },
    );
  }
  if (status.directWaylandReady) {
    return executeWaylandActions(lines, settings, {
      ...(options?.dataDir ?? process.env.MUQUN_PLUGIN_DATA_DIR
        ? { dataDir: options?.dataDir ?? process.env.MUQUN_PLUGIN_DATA_DIR }
        : {}),
    });
  }
  throw new Error("No active Freefall control socket or Wayland input backend is available.");
}

export async function listOpenWindows(
  settings: FreefallSettings,
  options?: { home?: string; envPath?: string },
): Promise<DesktopWindowInfo[]> {
  const status = await probeFreefallStatus(settings, options);
  if (status.directWaylandReady) {
    return listDesktopWindows();
  }
  return [];
}
