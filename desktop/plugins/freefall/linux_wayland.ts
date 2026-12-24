import { spawn, spawnSync } from "node:child_process";
import { constants as fsConstants } from "node:fs";
import { access, mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { randomBytes } from "node:crypto";
import { join } from "node:path";

import type { FreefallSettings } from "./runtime.ts";

const PASSWORD_MANAGER_PATTERNS = [
  "1password",
  "bitwarden",
  "keepassxc",
  "dashlane",
  "lastpass",
  "proton-pass",
  "protonmail.pass",
  "seahorse",
  "keychain",
];

export interface DesktopWindowInfo {
  readonly address: string;
  readonly app: string;
  readonly title: string;
  readonly workspace: string;
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
  readonly pid: number;
  readonly focused: boolean;
  readonly redacted: boolean;
}

export interface MonitorGeometry {
  readonly name: string;
  readonly x: number;
  readonly y: number;
  readonly physicalWidth: number;
  readonly physicalHeight: number;
  readonly scale: number;
  readonly logicalWidth: number;
  readonly logicalHeight: number;
  readonly focused: boolean;
}

export interface FrameMapping {
  readonly seq: number;
  readonly capturedAtMs: number;
  readonly monitor: string;
  readonly jpegWidth: number;
  readonly jpegHeight: number;
  readonly logicalRegion: {
    readonly x: number;
    readonly y: number;
    readonly width: number;
    readonly height: number;
  };
}

export interface LinuxCapabilities {
  readonly available: boolean;
  readonly waylandDisplay: string | null;
  readonly hasGrim: boolean;
  readonly hasHyprctl: boolean;
  readonly hasWtype: boolean;
  readonly hasUinput: boolean;
}

function isPasswordManager(appClass: string, title = ""): boolean {
  const hay = `${appClass} ${title}`.toLowerCase();
  return PASSWORD_MANAGER_PATTERNS.some((pat) => hay.includes(pat));
}

function hasCommand(name: string): boolean {
  const res = spawnSync("sh", ["-c", `command -v ${name} >/dev/null 2>&1`], {
    stdio: "ignore",
    timeout: 1500,
  });
  return res.status === 0;
}

export async function detectLinuxWaylandCapabilities(): Promise<LinuxCapabilities> {
  if (process.platform !== "linux") {
    return {
      available: false,
      waylandDisplay: null,
      hasGrim: false,
      hasHyprctl: false,
      hasWtype: false,
      hasUinput: false,
    };
  }
  const waylandDisplay = process.env.WAYLAND_DISPLAY?.trim() || null;
  const hasGrim = Boolean(waylandDisplay) && hasCommand("grim");
  const hasHyprctl = Boolean(waylandDisplay) && hasCommand("hyprctl");
  const hasWtype = Boolean(waylandDisplay) && hasCommand("wtype");
  let hasUinput = false;
  try {
    await access("/dev/uinput", fsConstants.R_OK | fsConstants.W_OK);
    hasUinput = true;
  } catch {
    hasUinput = false;
  }
  return {
    available: hasGrim,
    waylandDisplay,
    hasGrim,
    hasHyprctl,
    hasWtype,
    hasUinput,
  };
}

async function execCapture(
  cmd: string,
  args: string[],
  timeoutMs = 8000,
): Promise<{ code: number; stdout: Buffer; stderr: string }> {
  return new Promise((resolve, reject) => {
    const child = spawn(cmd, args, {
      stdio: ["ignore", "pipe", "pipe"],
    });
    const outChunks: Buffer[] = [];
    const errChunks: Buffer[] = [];
    let settled = false;

    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      try {
        child.kill("SIGKILL");
      } catch {}
      reject(new Error(`${cmd} timed out after ${timeoutMs}ms`));
    }, timeoutMs);

    child.stdout.on("data", (c: Buffer) => outChunks.push(c));
    child.stderr.on("data", (c: Buffer) => errChunks.push(c));
    child.on("error", (err) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      reject(err);
    });
    child.on("close", (code) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve({
        code: code ?? 1,
        stdout: Buffer.concat(outChunks),
        stderr: Buffer.concat(errChunks).toString("utf8").trim(),
      });
    });
  });
}

export async function listHyprlandMonitors(): Promise<MonitorGeometry[]> {
  try {
    const { code, stdout } = await execCapture("hyprctl", ["monitors", "-j"], 3000);
    if (code !== 0) return [];
    const parsed = JSON.parse(stdout.toString("utf8")) as Array<Record<string, unknown>>;
    return parsed
      .map((m) => {
        const physicalWidth = typeof m.width === "number" && m.width > 0 ? m.width : 1920;
        const physicalHeight = typeof m.height === "number" && m.height > 0 ? m.height : 1080;
        const scale = typeof m.scale === "number" && m.scale > 0 ? m.scale : 1;
        return {
          name: typeof m.name === "string" ? m.name : "default",
          x: typeof m.x === "number" ? m.x : 0,
          y: typeof m.y === "number" ? m.y : 0,
          physicalWidth,
          physicalHeight,
          scale,
          logicalWidth: Math.max(1, Math.round(physicalWidth / scale)),
          logicalHeight: Math.max(1, Math.round(physicalHeight / scale)),
          focused: m.focused === true,
        };
      })
      .filter((m) => m.logicalWidth > 0 && m.logicalHeight > 0);
  } catch {
    return [];
  }
}

export async function listDesktopWindows(): Promise<DesktopWindowInfo[]> {
  try {
    const [clientsRes, activeRes] = await Promise.all([
      execCapture("hyprctl", ["clients", "-j"], 3000),
      execCapture("hyprctl", ["activewindow", "-j"], 3000).catch(() => ({
        code: 1,
        stdout: Buffer.alloc(0),
        stderr: "",
      })),
    ]);
    if (clientsRes.code !== 0) return [];
    const activeAddr = (() => {
      if (activeRes.code !== 0) return "";
      try {
        const a = JSON.parse(activeRes.stdout.toString("utf8")) as Record<string, unknown>;
        return typeof a.address === "string" ? a.address : "";
      } catch {
        return "";
      }
    })();

    const raw = JSON.parse(clientsRes.stdout.toString("utf8")) as Array<Record<string, unknown>>;
    const out: DesktopWindowInfo[] = [];
    for (const c of raw) {
      if (c.mapped === false || c.hidden === true) continue;
      const app = typeof c.class === "string" ? c.class : "";
      const rawTitle = typeof c.title === "string" ? c.title : "";
      const at = Array.isArray(c.at) ? c.at : [0, 0];
      const size = Array.isArray(c.size) ? c.size : [0, 0];
      const width = typeof size[0] === "number" ? size[0] : 0;
      const height = typeof size[1] === "number" ? size[1] : 0;
      if (width <= 0 || height <= 0) continue;
      const ws =
        c.workspace && typeof c.workspace === "object"
          ? String((c.workspace as Record<string, unknown>).name ?? "")
          : "";
      const address = typeof c.address === "string" ? c.address : "";
      const redacted = isPasswordManager(app, rawTitle);
      out.push({
        address,
        app,
        title: redacted ? "[Redacted Password Manager]" : rawTitle,
        workspace: ws,
        x: typeof at[0] === "number" ? at[0] : 0,
        y: typeof at[1] === "number" ? at[1] : 0,
        width,
        height,
        pid: typeof c.pid === "number" ? c.pid : 0,
        focused: Boolean(address && address === activeAddr),
        redacted,
      });
    }
    out.sort((a, b) => Number(b.focused) - Number(a.focused));
    return out;
  } catch {
    return [];
  }
}

export function parseJpegDimensions(buf: Buffer): { width: number; height: number } | null {
  if (buf.length < 12 || buf[0] !== 0xff || buf[1] !== 0xd8) return null;
  let i = 2;
  while (i < buf.length - 9) {
    if (buf[i] !== 0xff) {
      i++;
      continue;
    }
    const marker = buf[i + 1]!;
    if (marker === 0xff) {
      i++;
      continue;
    }
    if (marker === 0xc0 || marker === 0xc1 || marker === 0xc2) {
      const height = (buf[i + 5]! << 8) | buf[i + 6]!;
      const width = (buf[i + 7]! << 8) | buf[i + 8]!;
      return width > 0 && height > 0 ? { width, height } : null;
    }
    if (marker === 0xd8 || marker === 0xd9 || (marker >= 0xd0 && marker <= 0xd7)) {
      i += 2;
    } else {
      const segLen = (buf[i + 2]! << 8) | buf[i + 3]!;
      if (segLen < 2) return null;
      i += 2 + segLen;
    }
  }
  return null;
}

async function writePrivateFile(targetPath: string, content: Buffer | string): Promise<void> {
  const dir = join(targetPath, "..");
  await mkdir(dir, { recursive: true, mode: 0o700 });
  const tmp = `${targetPath}.${randomBytes(6).toString("hex")}.tmp`;
  await writeFile(tmp, content, { mode: 0o600 });
  await rename(tmp, targetPath);
}

export async function captureWaylandScreen(
  settings: FreefallSettings,
  options?: { dataDir?: string; appFilter?: string },
): Promise<{ metadata: Record<string, unknown>; jpegBase64: string }> {
  const monitors = await listHyprlandMonitors();
  const windows = await listDesktopWindows();
  const activeMonitor = monitors.find((m) => m.focused) ?? monitors[0];
  const maxWidth = Number(settings.maxWidth) || 1280;
  const targetApp = (options?.appFilter ?? settings.privateApp).trim();

  let logicalRegion = activeMonitor
    ? {
        x: activeMonitor.x,
        y: activeMonitor.y,
        width: activeMonitor.logicalWidth,
        height: activeMonitor.logicalHeight,
      }
    : { x: 0, y: 0, width: maxWidth, height: Math.round((maxWidth * 9) / 16) };

  const grimArgs: string[] = ["-c"];
  let matchedWindow: DesktopWindowInfo | undefined;

  if (targetApp) {
    const needle = targetApp.toLowerCase();
    matchedWindow = windows.find((w) => {
      if (needle.startsWith("pid:")) {
        return String(w.pid) === needle.slice(4);
      }
      return w.app.toLowerCase().includes(needle) || w.title.toLowerCase().includes(needle);
    });
    if (!matchedWindow) {
      throw new Error(
        `No visible desktop window matched "${targetApp}". Call freefall_windows to inspect open window classes/titles.`,
      );
    }
    if (matchedWindow.redacted) {
      throw new Error("Refusing to capture a password manager window.");
    }
    logicalRegion = {
      x: matchedWindow.x,
      y: matchedWindow.y,
      width: matchedWindow.width,
      height: matchedWindow.height,
    };
    const monScale = activeMonitor?.scale ?? 1;
    const scaleFactor = Math.min(monScale, maxWidth / Math.max(1, matchedWindow.width));
    grimArgs.push(
      "-g",
      `${matchedWindow.x},${matchedWindow.y} ${matchedWindow.width}x${matchedWindow.height}`,
      "-s",
      scaleFactor.toFixed(4),
    );
  } else if (activeMonitor) {
    const scaleFactor = Math.min(
      activeMonitor.scale,
      maxWidth / Math.max(1, activeMonitor.logicalWidth),
    );
    grimArgs.push("-o", activeMonitor.name, "-s", scaleFactor.toFixed(4));
  } else {
    grimArgs.push("-s", "1");
  }

  grimArgs.push("-t", "jpeg", "-q", "82", "-");
  const { code, stdout, stderr } = await execCapture("grim", grimArgs, 8000);
  if (code !== 0 || stdout.length === 0) {
    throw new Error(`Wayland screenshot capture failed: ${stderr || `grim exited ${code}`}`);
  }

  const dims = parseJpegDimensions(stdout) ?? {
    width: maxWidth,
    height: Math.round((maxWidth * logicalRegion.height) / Math.max(1, logicalRegion.width)),
  };

  let seq = Date.now();
  let screenshotPath: string | undefined;
  if (options?.dataDir) {
    const metaPath = join(options.dataDir, "latest-frame-meta.json");
    try {
      const prev = JSON.parse(await readFile(metaPath, "utf8")) as { seq?: number };
      seq = typeof prev.seq === "number" ? prev.seq + 1 : 1;
    } catch {
      seq = 1;
    }
    const imgPath = join(options.dataDir, "latest-screen.jpg");
    await writePrivateFile(imgPath, stdout);
    const frameMap: FrameMapping = {
      seq,
      capturedAtMs: Date.now(),
      monitor: activeMonitor?.name ?? "wayland",
      jpegWidth: dims.width,
      jpegHeight: dims.height,
      logicalRegion,
    };
    await writePrivateFile(metaPath, JSON.stringify(frameMap, null, 2) + "\n");
    screenshotPath = imgPath;
  }

  const focusedWin = windows.find((w) => w.focused);
  const metadata: Record<string, unknown> = {
    seq,
    backend: "wayland-grim",
    mode: settings.mode,
    width: dims.width,
    height: dims.height,
    coordinateSpace: "jpeg-pixels",
    monitor: activeMonitor?.name ?? "wayland",
    logicalRegion,
    ...(matchedWindow
      ? { targetWindow: { app: matchedWindow.app, title: matchedWindow.title } }
      : {}),
    ...(focusedWin
      ? { activeWindow: { app: focusedWin.app, title: focusedWin.title, workspace: focusedWin.workspace } }
      : {}),
    openWindows: windows.slice(0, 16).map((w) => ({
      app: w.app,
      title: w.title,
      workspace: w.workspace,
      focused: w.focused,
    })),
    ...(screenshotPath ? { screenshotPath } : {}),
  };

  return {
    metadata,
    jpegBase64: stdout.toString("base64"),
  };
}

function unquoteArg(raw: string): string {
  const s = raw.trim();
  if (s.length >= 2 && s.startsWith('"') && s.endsWith('"')) {
    return s
      .slice(1, -1)
      .replace(/\\n/g, "\n")
      .replace(/\\t/g, "\t")
      .replace(/\\"/g, '"')
      .replace(/\\\\/g, "\\");
  }
  return s;
}

const KEY_NAME_MAP: Readonly<Record<string, string>> = {
  enter: "Return",
  return: "Return",
  esc: "Escape",
  escape: "Escape",
  tab: "Tab",
  space: "space",
  backspace: "BackSpace",
  delete: "Delete",
  del: "Delete",
  up: "Up",
  down: "Down",
  left: "Left",
  right: "Right",
  home: "Home",
  end: "End",
  pageup: "Prior",
  page_up: "Prior",
  pgup: "Prior",
  pagedown: "Next",
  page_down: "Next",
  pgdn: "Next",
};

const MOD_NAME_MAP: Readonly<Record<string, string>> = {
  ctrl: "ctrl",
  control: "ctrl",
  alt: "alt",
  option: "alt",
  shift: "shift",
  super: "logo",
  meta: "logo",
  cmd: "logo",
  command: "logo",
  win: "logo",
};

async function uinputMouseOp(op: {
  kind: "click" | "scroll" | "button";
  button?: "left" | "right" | "middle";
  count?: number;
  down?: boolean;
  dx?: number;
  dy?: number;
}): Promise<void> {
  const script = `
import fcntl, os, struct, sys, time
p = ${JSON.stringify(op)}
UI_SET_EVBIT = 0x40045564
UI_SET_KEYBIT = 0x40045565
UI_SET_RELBIT = 0x40045566
UI_DEV_CREATE = 0x5501
UI_DEV_DESTROY = 0x5502
EV_SYN, EV_KEY, EV_REL = 0x00, 0x01, 0x02
BTN_LEFT, BTN_RIGHT, BTN_MIDDLE = 0x110, 0x111, 0x112
REL_X, REL_Y, REL_HWHEEL, REL_WHEEL = 0x00, 0x01, 0x06, 0x08
btn_map = {"left": BTN_LEFT, "right": BTN_RIGHT, "middle": BTN_MIDDLE}

fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
try:
    fcntl.ioctl(fd, UI_SET_EVBIT, EV_KEY)
    for b in (BTN_LEFT, BTN_RIGHT, BTN_MIDDLE):
        fcntl.ioctl(fd, UI_SET_KEYBIT, b)
    fcntl.ioctl(fd, UI_SET_EVBIT, EV_REL)
    for r in (REL_X, REL_Y, REL_WHEEL, REL_HWHEEL):
        fcntl.ioctl(fd, UI_SET_RELBIT, r)
    name = b"muqun-freefall-pointer".ljust(80, b"\\x00")
    uidev = name + struct.pack("HHHHi", 0x03, 0x1234, 0x5678, 1, 0) + (b"\\x00" * (1116 - 92))
    os.write(fd, uidev)
    fcntl.ioctl(fd, UI_DEV_CREATE)
    time.sleep(0.035)

    def emit(ev_type, code, val):
        os.write(fd, struct.pack("llHHi", 0, 0, ev_type, code, val))
        os.write(fd, struct.pack("llHHi", 0, 0, EV_SYN, 0, 0))

    if p["kind"] == "click":
        btn = btn_map.get(p.get("button", "left"), BTN_LEFT)
        for idx in range(int(p.get("count", 1))):
            if idx > 0:
                time.sleep(0.055)
            emit(EV_KEY, btn, 1)
            time.sleep(0.02)
            emit(EV_KEY, btn, 0)
    elif p["kind"] == "button":
        btn = btn_map.get(p.get("button", "left"), BTN_LEFT)
        emit(EV_KEY, btn, 1 if p.get("down") else 0)
    elif p["kind"] == "scroll":
        dy = int(p.get("dy", 0))
        dx = int(p.get("dx", 0))
        if dy:
            emit(EV_REL, REL_WHEEL, -1 if dy > 0 else 1)
        if dx:
            emit(EV_REL, REL_HWHEEL, 1 if dx > 0 else -1)
    time.sleep(0.02)
    fcntl.ioctl(fd, UI_DEV_DESTROY)
finally:
    os.close(fd)
`;
  const { code, stderr } = await execCapture("python3", ["-c", script], 5000);
  if (code !== 0) {
    throw new Error(`Virtual pointer injection failed: ${stderr || `exit ${code}`}`);
  }
}

async function assertNotPasswordManagerFocused(): Promise<void> {
  const wins = await listDesktopWindows();
  const active = wins.find((w) => w.focused);
  if (active?.redacted) {
    throw new Error("Safety gate: refusing to inject input while a password manager window is focused.");
  }
}

async function loadLastFrameMapping(dataDir?: string): Promise<FrameMapping | null> {
  if (!dataDir) return null;
  try {
    const raw = await readFile(join(dataDir, "latest-frame-meta.json"), "utf8");
    return JSON.parse(raw) as FrameMapping;
  } catch {
    return null;
  }
}

export async function executeWaylandActions(
  lines: string[],
  settings: FreefallSettings,
  options?: { dataDir?: string },
): Promise<string[]> {
  if (settings.mode === "dry-run") {
    return lines.map((l) => `[dry-run] ${l}`);
  }

  const mapping = await loadLastFrameMapping(options?.dataDir);
  const toLogical = (px: number, py: number): { lx: number; ly: number } => {
    if (!mapping) {
      throw new Error(
        "No recent screen frame mapping found. Call `freefall_observe` first before executing coordinate actions.",
      );
    }
    const clampedX = Math.max(0, Math.min(mapping.jpegWidth - 1, px));
    const clampedY = Math.max(0, Math.min(mapping.jpegHeight - 1, py));
    const lx =
      mapping.logicalRegion.x +
      Math.round((clampedX * mapping.logicalRegion.width) / Math.max(1, mapping.jpegWidth));
    const ly =
      mapping.logicalRegion.y +
      Math.round((clampedY * mapping.logicalRegion.height) / Math.max(1, mapping.jpegHeight));
    return { lx, ly };
  };

  const executed: string[] = [];

  for (const rawLine of lines) {
    const trimmed = rawLine.trim().replace(/^[-*]\s+/, "");
    const spaceIdx = trimmed.search(/\s/);
    const rawVerb = (spaceIdx === -1 ? trimmed : trimmed.slice(0, spaceIdx)).toLowerCase();
    const rest = spaceIdx === -1 ? "" : trimmed.slice(spaceIdx + 1).trim();

    if (settings.mode === "guide") {
      if (!["wait", "sleep", "point", "highlight", "circle", "arrow", "clear", "note", "done"].includes(rawVerb)) {
        throw new Error(
          `Safety gate: guide mode never performs "${rawVerb}". Switch mode to "background" to click or type.`,
        );
      }
    }

    if (rawVerb === "wait" || rawVerb === "sleep") {
      const ms = Math.max(1, Math.min(10_000, Number.parseInt(rest, 10) || 250));
      await new Promise((r) => setTimeout(r, ms));
      executed.push(`wait ${ms}`);
      continue;
    }

    if (["point", "highlight", "circle", "arrow", "clear", "note", "done"].includes(rawVerb)) {
      const nums = rest.match(/^-?\d+(?:\.\d+)?\s+-?\d+(?:\.\d+)?/);
      if (nums && rawVerb === "point") {
        const [xStr, yStr] = nums[0].trim().split(/\s+/);
        const { lx, ly } = toLogical(Number(xStr), Number(yStr));
        await execCapture("hyprctl", ["dispatch", "movecursor", String(lx), String(ly)], 3000);
      }
      executed.push(trimmed);
      continue;
    }

    await assertNotPasswordManagerFocused();

    if (rawVerb === "move" || rawVerb === "hover" || rawVerb === "mouse_move") {
      const parts = rest.split(/[\s,]+/);
      const { lx, ly } = toLogical(Number(parts[0]), Number(parts[1]));
      await execCapture("hyprctl", ["dispatch", "movecursor", String(lx), String(ly)], 3000);
      executed.push(`move ${lx} ${ly}`);
      continue;
    }

    if (
      rawVerb === "click" ||
      rawVerb === "double" ||
      rawVerb === "double_click" ||
      rawVerb === "doubleclick" ||
      rawVerb === "right_click" ||
      rawVerb === "rightclick"
    ) {
      const parts = rest.split(/[\s,]+/).filter(Boolean);
      const { lx, ly } = toLogical(Number(parts[0]), Number(parts[1]));
      let button: "left" | "right" | "middle" =
        rawVerb === "right_click" || rawVerb === "rightclick" ? "right" : "left";
      let count = rawVerb.startsWith("double") ? 2 : 1;
      for (const extra of parts.slice(2)) {
        const lc = extra.toLowerCase();
        if (lc === "left" || lc === "right" || lc === "middle") button = lc;
        else if (/^x\d+$/.test(lc)) count = Math.min(3, Math.max(1, Number(lc.slice(1))));
      }
      await execCapture("hyprctl", ["dispatch", "movecursor", String(lx), String(ly)], 3000);
      await new Promise((r) => setTimeout(r, 25));
      await assertNotPasswordManagerFocused();
      await uinputMouseOp({ kind: "click", button, count });
      executed.push(`${rawVerb} (${lx}, ${ly}) ${button} x${count}`);
      continue;
    }

    if (rawVerb === "drag") {
      const parts = rest.split(/[\s,]+/).filter(Boolean);
      const start = toLogical(Number(parts[0]), Number(parts[1]));
      const end = toLogical(Number(parts[2]), Number(parts[3]));
      await execCapture("hyprctl", ["dispatch", "movecursor", String(start.lx), String(start.ly)], 3000);
      await uinputMouseOp({ kind: "button", button: "left", down: true });
      const steps = 8;
      for (let s = 1; s <= steps; s++) {
        const ix = Math.round(start.lx + ((end.lx - start.lx) * s) / steps);
        const iy = Math.round(start.ly + ((end.ly - start.ly) * s) / steps);
        await execCapture("hyprctl", ["dispatch", "movecursor", String(ix), String(iy)], 2000);
        await new Promise((r) => setTimeout(r, 15));
      }
      await uinputMouseOp({ kind: "button", button: "left", down: false });
      executed.push(`drag (${start.lx},${start.ly}) -> (${end.lx},${end.ly})`);
      continue;
    }

    if (rawVerb === "scroll") {
      const parts = rest.split(/[\s,]+/).filter(Boolean);
      const { lx, ly } = toLogical(Number(parts[0]), Number(parts[1]));
      const dx = Number(parts[2] ?? 0);
      const dy = Number(parts[3] ?? 0);
      await execCapture("hyprctl", ["dispatch", "movecursor", String(lx), String(ly)], 3000);
      const ticks = Math.min(10, Math.max(1, Math.round(Math.max(Math.abs(dx), Math.abs(dy)) / 120) || 1));
      for (let t = 0; t < ticks; t++) {
        await uinputMouseOp({ kind: "scroll", dx, dy });
      }
      executed.push(`scroll (${lx},${ly}) dx=${dx} dy=${dy}`);
      continue;
    }

    if (rawVerb === "type" || rawVerb === "write") {
      const textToType = unquoteArg(rest);
      if (!textToType) continue;
      const { code, stderr } = await execCapture("wtype", ["--", textToType], 6000);
      if (code !== 0) {
        throw new Error(`wtype failed: ${stderr || `exit ${code}`}`);
      }
      executed.push(`type (${textToType.length} chars)`);
      continue;
    }

    if (rawVerb === "press" || rawVerb === "key" || rawVerb === "hotkey" || rawVerb === "keypress") {
      const combo = unquoteArg(rest);
      const segments = combo.split("+").map((p) => p.trim()).filter(Boolean);
      if (segments.length === 0) continue;
      const rawKey = segments[segments.length - 1]!;
      const mods = segments.slice(0, -1).map((m) => {
        const mapped = MOD_NAME_MAP[m.toLowerCase()];
        if (!mapped) throw new Error(`Unsupported modifier "${m}" in "${combo}"`);
        return mapped;
      });
      const keyName =
        KEY_NAME_MAP[rawKey.toLowerCase()] ??
        (/^f([1-9]|1[0-2])$/i.test(rawKey) ? rawKey.toUpperCase() : rawKey);
      const wtypeArgs: string[] = [];
      for (const mod of mods) wtypeArgs.push("-M", mod);
      wtypeArgs.push("-k", keyName);
      for (const mod of [...mods].reverse()) wtypeArgs.push("-m", mod);
      const { code, stderr } = await execCapture("wtype", wtypeArgs, 4000);
      if (code !== 0) {
        throw new Error(`wtype key "${combo}" failed: ${stderr || `exit ${code}`}`);
      }
      executed.push(`press ${combo}`);
      continue;
    }

    if (rawVerb === "open") {
      const appTarget = unquoteArg(rest);
      if (!appTarget) continue;
      const windows = await listDesktopWindows();
      const needle = appTarget.toLowerCase();
      const existing = windows.find(
        (w) => w.app.toLowerCase().includes(needle) || w.title.toLowerCase().includes(needle),
      );
      if (existing && existing.address) {
        await execCapture(
          "hyprctl",
          ["dispatch", "focuswindow", `address:${existing.address}`],
          3000,
        );
        executed.push(`focus ${existing.app} (${existing.title})`);
      } else {
        throw new Error(
          `Window "${appTarget}" is not currently open. Open windows can be listed with freefall_windows.`,
        );
      }
      continue;
    }

    throw new Error(`Unsupported Freefall command verb "${rawVerb}" in line: ${rawLine}`);
  }

  return executed;
}
