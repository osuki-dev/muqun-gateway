import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { defineMcpServer, runMcpServer } from "@muqun/desktop";

import {
  type ControlCallOptions,
  callControlSocket,
  createSettingsStore,
  listOpenWindows,
  observeScreen,
  probeFreefallStatus,
  runDesktopActions,
  stopFreefall,
  validateActionLines,
} from "./runtime.ts";

const PLUGIN_DIR = dirname(fileURLToPath(import.meta.url));
const SKILL_PATH = join(PLUGIN_DIR, "SKILL.md");

export interface FreefallMcpEnvOptions {
  readonly dataDir?: string;
  readonly home?: string;
  readonly envPath?: string;
}

export function createFreefallMcpServer(envOpts?: FreefallMcpEnvOptions) {
  const store = createSettingsStore(envOpts?.dataDir);
  const runtimeOpts = () => ({
    ...(envOpts?.home !== undefined ? { home: envOpts.home } : {}),
    ...(envOpts?.envPath !== undefined ? { envPath: envOpts.envPath } : {}),
  });
  const sockOpts = (port: number, timeoutMs = 20_000): ControlCallOptions => ({
    port,
    timeoutMs,
    ...(envOpts?.home !== undefined ? { home: envOpts.home } : {}),
  });

  return defineMcpServer({
    name: "freefall",
    version: "0.1.0",
    instructions:
      "Desktop computer-use capability powered by Freefall. Use `freefall_windows` to inspect open desktop windows, `freefall_observe` to capture live JPEG screenshots, and `freefall_act` to click/type/focus windows in screenshot pixel coordinates.",
    skills: [
      {
        name: "computer-use",
        description:
          "Observe the desktop screen, list open windows, and control native GUI applications safely through Freefall.",
        content: () => readFile(SKILL_PATH, "utf8"),
      },
    ],
    tools: [
      {
        name: "freefall_status",
        description:
          "Inspect Freefall installation health, screen-capture daemon status, active safety mode (`dry-run` | `guide` | `background`), and current plugin configuration.",
        inputSchema: {
          type: "object",
          properties: {},
          additionalProperties: false,
        },
        annotations: {
          title: "Freefall status",
          readOnlyHint: true,
          openWorldHint: false,
        },
        async execute() {
          const settings = await store.read();
          const status = await probeFreefallStatus(settings, runtimeOpts());
          return {
            ...status,
            configuredMode: settings.mode,
            autoStart: settings.autoStart,
            maxWidth: Number(settings.maxWidth),
            ...(settings.privateApp ? { privateApp: settings.privateApp } : {}),
          };
        },
      },
      {
        name: "freefall_windows",
        description:
          "List currently open desktop windows (application class, window title, workspace, geometry, and focus state, with password managers automatically redacted).",
        inputSchema: {
          type: "object",
          properties: {},
          additionalProperties: false,
        },
        annotations: {
          title: "List open desktop windows",
          readOnlyHint: true,
          openWorldHint: false,
        },
        async execute() {
          const settings = await store.read();
          const windows = await listOpenWindows(settings, runtimeOpts());
          return {
            count: windows.length,
            windows,
          };
        },
      },
      {
        name: "freefall_observe",
        description:
          "Capture and return the latest desktop or single-window JPEG screenshot along with frame dimensions, open windows summary, active window, and safety mode.",
        inputSchema: {
          type: "object",
          properties: {
            autoStart: {
              type: "boolean",
              description:
                "Optional override for auto-starting the capture backend if not already running.",
            },
            app: {
              type: "string",
              description:
                "Optional application class or window title substring to capture only that window instead of the full monitor.",
            },
          },
          additionalProperties: false,
        },
        annotations: {
          title: "Observe desktop screen",
          readOnlyHint: false,
          openWorldHint: false,
        },
        async execute(args: { autoStart?: boolean; app?: string }) {
          const settings = await store.read();
          const { metadata, jpegBase64 } = await observeScreen(settings, {
            ...runtimeOpts(),
            ...(envOpts?.dataDir ? { dataDir: envOpts.dataDir } : {}),
            ...(typeof args.autoStart === "boolean"
              ? { autoStartOverride: args.autoStart }
              : {}),
            ...(typeof args.app === "string" && args.app.trim()
              ? { appFilter: args.app.trim() }
              : {}),
          });
          return {
            content: [
              { type: "text", text: JSON.stringify(metadata) },
              { type: "image", data: jpegBase64, mimeType: "image/jpeg" },
            ],
            structuredContent: metadata,
          };
        },
      },
      {
        name: "freefall_act",
        description:
          'Execute validated Freefall command lines in JPEG screenshot pixel coordinates through the active safety gate (e.g. `["click 420 180", "type \\"hello\\"", "press Enter"]`). Always call `freefall_observe` first.',
        inputSchema: {
          type: "object",
          properties: {
            lines: {
              type: "array",
              items: { type: "string" },
              description:
                'Ordered command lines: `click X Y [left|right|middle]`, `double X Y`, `move X Y`, `drag X1 Y1 X2 Y2`, `scroll X Y DX DY`, `type "text"`, `press KEY[+KEY]`, `wait MS`, `open "App"`, `highlight X Y W H`, `point X Y "label"`, `clear`.',
            },
          },
          required: ["lines"],
          additionalProperties: false,
        },
        annotations: {
          title: "Execute desktop GUI actions",
          readOnlyHint: false,
          destructiveHint: false,
          openWorldHint: true,
        },
        async execute(args: { lines?: unknown }) {
          const lines = validateActionLines(args.lines);
          const settings = await store.read();
          const executed = await runDesktopActions(lines, settings, {
            ...runtimeOpts(),
            ...(envOpts?.dataDir ? { dataDir: envOpts.dataDir } : {}),
          });
          return { executed };
        },
      },
      {
        name: "freefall_point",
        description:
          'Hand one short natural-language mouse step (e.g. `Click the "Apply" button`) to Freefall\'s pointer lane through the active safety gate.',
        inputSchema: {
          type: "object",
          properties: {
            instruction: {
              type: "string",
              description: 'Short pointer instruction, e.g. `Click the "Apply" button`.',
            },
          },
          required: ["instruction"],
          additionalProperties: false,
        },
        annotations: {
          title: "Point and act on UI target",
          readOnlyHint: false,
          openWorldHint: true,
        },
        async execute(args: { instruction?: unknown }) {
          const instruction =
            typeof args.instruction === "string" ? args.instruction.trim() : "";
          if (!instruction || instruction.length > 200 || /[\x00-\x1f\x7f]/.test(instruction)) {
            throw new Error(
              '`instruction` must be 1..200 printable characters, e.g. `Click the "Apply" button`.',
            );
          }
          const settings = await store.read();
          const status = await probeFreefallStatus(settings, runtimeOpts());
          if (status.backend === "wayland-direct") {
            throw new Error(
              "On Linux Wayland Direct backend, your own session model locates UI coordinates: call `freefall_observe` to inspect the JPEG screenshot and then call `freefall_act` with `[\"click X Y\"]`.",
            );
          }
          const quoted = instruction.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
          const executed = await callControlSocket<string[]>(
            "act",
            { lines: [`point "${quoted}"`] },
            sockOpts(settings.port, 30_000),
          );
          return { executed };
        },
      },
      {
        name: "freefall_decide",
        description:
          "Evaluate structured predicate, multiple-choice, or numeric-score questions against the current screen without performing any input actions.",
        inputSchema: {
          type: "object",
          properties: {
            questions: {
              type: "array",
              description: "Visual questions to evaluate on the latest frame.",
              items: {
                type: "object",
                properties: {
                  name: { type: "string" },
                  kind: { type: "string", enum: ["predicate", "choice", "score"] },
                  instructions: { type: "string" },
                  options: { type: "array", items: { type: "string" } },
                  levels: { type: "integer", minimum: 2, maximum: 10 },
                },
                required: ["name", "kind", "instructions"],
              },
            },
          },
          required: ["questions"],
          additionalProperties: false,
        },
        annotations: {
          title: "Decide visual checkpoint",
          readOnlyHint: true,
          openWorldHint: false,
        },
        async execute(args: { questions?: unknown }) {
          if (!Array.isArray(args.questions) || args.questions.length === 0) {
            throw new Error("`questions` must be a non-empty array.");
          }
          const settings = await store.read();
          const status = await probeFreefallStatus(settings, runtimeOpts());
          if (status.backend === "wayland-direct") {
            const { metadata, jpegBase64 } = await observeScreen(settings, {
              ...runtimeOpts(),
              ...(envOpts?.dataDir ? { dataDir: envOpts.dataDir } : {}),
            });
            const summary = {
              backend: "wayland-direct",
              note: "Evaluate `questions` directly using your session model against the attached JPEG screenshot and `openWindows` metadata.",
              questions: args.questions,
              frame: metadata,
            };
            return {
              content: [
                { type: "text", text: JSON.stringify(summary) },
                { type: "image", data: jpegBase64, mimeType: "image/jpeg" },
              ],
              structuredContent: summary,
            };
          }
          const answers = await callControlSocket<unknown[]>(
            "decide",
            { questions: args.questions },
            sockOpts(settings.port, 30_000),
          );
          return { answers };
        },
      },
      {
        name: "freefall_run_task",
        description:
          "Delegate an autonomous multi-step GUI goal to Freefall's internal planner loop (macOS/Windows Freefall.app daemon), returning a numeric `task_id` that can be polled via `freefall_task_status`.",
        inputSchema: {
          type: "object",
          properties: {
            text: {
              type: "string",
              description: "Goal description for Freefall to execute.",
            },
            mode: {
              type: "string",
              enum: ["dry-run", "guide", "background"],
              description: "Optional mode override for this task.",
            },
            provider: {
              type: "string",
              description:
                "Optional Freefall provider spec (e.g. `chatgpt:` when Codex CLI is signed in).",
            },
          },
          required: ["text"],
          additionalProperties: false,
        },
        annotations: {
          title: "Run autonomous Freefall task",
          readOnlyHint: false,
          openWorldHint: true,
        },
        async execute(args: { text?: unknown; mode?: unknown; provider?: unknown }) {
          const text = typeof args.text === "string" ? args.text.trim() : "";
          if (!text) {
            throw new Error("`text` goal is required.");
          }
          const mode =
            args.mode === "dry-run" || args.mode === "guide" || args.mode === "background"
              ? args.mode
              : undefined;
          const provider =
            typeof args.provider === "string" && args.provider.trim().length > 0
              ? args.provider.trim()
              : undefined;
          const settings = await store.read();
          const status = await probeFreefallStatus(settings, runtimeOpts());
          if (status.backend === "wayland-direct") {
            throw new Error(
              "On Linux Wayland Direct backend, execute the closed-loop GUI goal directly with your own session model using `freefall_windows`, `freefall_observe`, and `freefall_act`.",
            );
          }
          if (!status.running && settings.autoStart) {
            await observeScreen(settings, runtimeOpts());
          }
          const started = await callControlSocket<Record<string, unknown>>(
            "run_task",
            { text, mode, provider },
            sockOpts(settings.port, 30_000),
          );
          return started;
        },
      },
      {
        name: "freefall_task_status",
        description:
          "Check the status, notes, and outcome (`completed`, `needs_input`, `stopped`, or `null` while active) of a numeric `id` returned by `freefall_run_task`.",
        inputSchema: {
          type: "object",
          properties: {
            id: {
              type: "integer",
              description: "Numeric task ID returned by `freefall_run_task`.",
            },
          },
          required: ["id"],
          additionalProperties: false,
        },
        annotations: {
          title: "Check Freefall task status",
          readOnlyHint: true,
          openWorldHint: false,
        },
        async execute(args: { id?: unknown }) {
          if (typeof args.id !== "number" || !Number.isInteger(args.id) || args.id <= 0) {
            throw new Error("`id` must be a positive integer task ID.");
          }
          const settings = await store.read();
          return await callControlSocket<Record<string, unknown>>(
            "task_status",
            { id: args.id },
            sockOpts(settings.port, 10_000),
          );
        },
      },
      {
        name: "freefall_set_mode",
        description:
          "Switch Freefall's input safety mode while idle (`dry-run`, `guide`, or `background`).",
        inputSchema: {
          type: "object",
          properties: {
            mode: {
              type: "string",
              enum: ["dry-run", "guide", "background"],
            },
          },
          required: ["mode"],
          additionalProperties: false,
        },
        annotations: {
          title: "Set Freefall safety mode",
          readOnlyHint: false,
          idempotentHint: true,
          openWorldHint: false,
        },
        async execute(args: { mode?: unknown }) {
          if (args.mode !== "dry-run" && args.mode !== "guide" && args.mode !== "background") {
            throw new Error('`mode` must be "dry-run", "guide", or "background".');
          }
          const mode = args.mode;
          const settings = await store.update((prev) => ({ ...prev, mode }));
          const status = await probeFreefallStatus(settings, runtimeOpts());
          if (status.backend !== "freefall-socket") {
            return {
              mode,
              appliedToRunningSession: status.directWaylandReady,
              backend: status.backend,
            };
          }
          const updated = await callControlSocket<Record<string, unknown>>(
            "set_mode",
            { mode },
            sockOpts(settings.port, 10_000),
          );
          return { ...updated, appliedToRunningSession: true, backend: status.backend };
        },
      },
      {
        name: "freefall_stop",
        description:
          "Immediately halt any running Freefall task and pending commands. Pass `closeClient: true` to also shut down the screen-capture client.",
        inputSchema: {
          type: "object",
          properties: {
            closeClient: {
              type: "boolean",
              description: "Also terminate the local Freefall screen-capture client process.",
            },
          },
          additionalProperties: false,
        },
        annotations: {
          title: "Emergency stop Freefall",
          readOnlyHint: false,
          idempotentHint: true,
          openWorldHint: false,
        },
        async execute(args: { closeClient?: boolean }) {
          const settings = await store.read();
          return await stopFreefall(settings, {
            ...runtimeOpts(),
            closeClient: args.closeClient === true,
          });
        },
      },
    ],
  });
}

if (import.meta.main) {
  await runMcpServer(createFreefallMcpServer());
}
