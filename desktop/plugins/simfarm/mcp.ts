import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { defineMcpServer, runMcpServer } from "@muqun/desktop";

import {
  SimfarmController,
  actOnSimulator,
  bootOrShutdownSimulator,
  observeSimulator,
  type SimfarmActionStep,
  type SimfarmRuntimeOptions,
} from "./runtime.ts";

const PLUGIN_DIR = dirname(fileURLToPath(import.meta.url));
const SKILL_PATH = join(PLUGIN_DIR, "SKILL.md");

export function createSimfarmMcpServer(envOpts: SimfarmRuntimeOptions = {}) {
  const controller = new SimfarmController(envOpts);

  return defineMcpServer({
    name: "simfarm",
    version: "0.1.0",
    instructions:
      "Inspect, boot, observe, and control iOS Simulator, Android Emulator/adb, and WeChat DevTools mini-program simulators on this computer or any paired computer (e.g. `mini`) via Simfarm. Always call `simfarm_observe` before sending coordinate-based `simfarm_act` gestures.",
    skills: [
      {
        name: "simfarm",
        description:
          "Manage local or paired-computer mobile/mini-program simulators (iOS, Android, WeChat) and drive UI verification loops via `simfarm_observe` and `simfarm_act`.",
        content: () => readFile(SKILL_PATH, "utf8"),
      },
    ],
    tools: [
      {
        name: "simfarm_status",
        description:
          "Inspect paired computers (`This Computer`, `mini`, etc.), Simfarm daemon health (`running`, `devices`, `booted`, `sessions`), supported providers, and active plugin configuration.",
        inputSchema: {
          type: "object",
          properties: {
            machine: {
              type: "string",
              description:
                'Optional target computer ID or name (e.g. `"local"` or `"mini"`). Defaults to the currently selected computer.',
            },
          },
          additionalProperties: false,
        },
        annotations: {
          title: "Inspect Simfarm status and paired computers",
          readOnlyHint: true,
          openWorldHint: false,
        },
        async execute(args: { machine?: string }) {
          const machine =
            typeof args.machine === "string" && args.machine.trim()
              ? args.machine.trim()
              : undefined;
          const state = await controller.inspectState(machine);
          return {
            selectedComputer: state.selectedComputer,
            computers: state.computers,
            running: state.running,
            health: state.health ?? null,
            ...(state.os ? { os: state.os } : {}),
            ...(state.supportedProviders ? { supportedProviders: state.supportedProviders } : {}),
            ...(state.upgradeRequired ? { upgradeRequired: true } : {}),
            ...(state.message ? { message: state.message } : {}),
            startCommandPreview: state.startCommandPreview,
            settings: state.settings,
          };
        },
      },
      {
        name: "simfarm_manage",
        description:
          "Select the active paired computer (`local` or a linked peer like `mini`) and start, stop, or restart the loopback `simfarm` daemon on that computer.",
        inputSchema: {
          type: "object",
          properties: {
            action: {
              type: "string",
              enum: ["start", "stop", "restart", "select_computer"],
              description: "Daemon lifecycle or computer-selection operation.",
            },
            machine: {
              type: "string",
              description:
                'Optional paired computer ID or name (e.g. `"local"` or `"mini"`). When passed, persists as the active target computer if `action` is `"select_computer"`.',
            },
            providers: {
              type: "string",
              description:
                'Optional comma-separated provider list (`"auto"`, `"ios,android,wechat"`, `"ios"`, `"android"`, `"wechat"`, `"mock"`).',
            },
            includeMock: {
              type: "boolean",
              description: "Whether to include the synthetic 60fps `mock` simulator.",
            },
            port: {
              type: "integer",
              minimum: 1024,
              maximum: 65535,
              description: "Optional loopback port override on the target computer (default 8801).",
            },
          },
          required: ["action"],
          additionalProperties: false,
        },
        annotations: {
          title: "Manage Simfarm daemon & target computer",
          readOnlyHint: false,
          idempotentHint: true,
          openWorldHint: false,
        },
        async execute(args: {
          action: "start" | "stop" | "restart" | "select_computer";
          machine?: string;
          providers?: string;
          includeMock?: boolean;
          port?: number;
        }) {
          const machine =
            typeof args.machine === "string" && args.machine.trim()
              ? args.machine.trim()
              : undefined;
          if (args.port !== undefined) {
            await controller.updateSettings({ port: args.port });
          }
          if (args.action === "select_computer") {
            if (!machine) {
              throw new Error('`machine` is required when `action` is "select_computer".');
            }
            await controller.updateSettings({
              machine,
              ...(args.providers !== undefined ? { providers: args.providers } : {}),
              ...(args.includeMock !== undefined ? { includeMock: args.includeMock } : {}),
            });
            return { ...(await controller.inspectState(machine)) };
          }
          if (args.action === "start") {
            if (machine) {
              await controller.updateSettings({ machine });
            }
            const next = await controller.startDaemon({
              ...(machine ? { machine } : {}),
              ...(args.providers !== undefined ? { providers: args.providers } : {}),
              ...(args.includeMock !== undefined ? { includeMock: args.includeMock } : {}),
            });
            return { ...next };
          }
          if (args.action === "stop") {
            return { ...(await controller.stopDaemon(machine ? { machine } : undefined)) };
          }
          if (args.action === "restart") {
            if (machine) {
              await controller.updateSettings({ machine });
            }
            return { ...(await controller.restartDaemon()) };
          }
          throw new Error(`Unsupported action "${String(args.action)}".`);
        },
      },
      {
        name: "simfarm_list_devices",
        description:
          "List all discovered simulators (`ios`, `android`, `wechat`, `mock`) on the target computer, including boot state, screen pixel/point dimensions, and supported input capabilities.",
        inputSchema: {
          type: "object",
          properties: {
            machine: {
              type: "string",
              description: 'Optional target computer ID or name (e.g. `"local"` or `"mini"`).',
            },
            bootedOnly: {
              type: "boolean",
              description: "When true, return only simulators currently in `booted` state.",
            },
            autoStart: {
              type: "boolean",
              description:
                "Automatically start the Simfarm daemon on the target computer if it is not running yet (default true).",
            },
          },
          additionalProperties: false,
        },
        annotations: {
          title: "List simulators on target computer",
          readOnlyHint: false,
          openWorldHint: false,
        },
        async execute(args: { machine?: string; bootedOnly?: boolean; autoStart?: boolean }) {
          const machine =
            typeof args.machine === "string" && args.machine.trim()
              ? args.machine.trim()
              : undefined;
          const devices = await controller.listDevices({
            ...(machine ? { machine } : {}),
            bootedOnly: args.bootedOnly === true,
            autoStart: args.autoStart ?? true,
          });
          return {
            count: devices.length,
            bootedCount: devices.filter((d) => d.state === "booted").length,
            devices,
          };
        },
      },
      {
        name: "simfarm_boot_device",
        description:
          "Cold-boot a shut-down simulator (iOS `simctl` or WeChat DevTools project) or shut down a running simulator on the target computer.",
        inputSchema: {
          type: "object",
          properties: {
            deviceId: {
              type: "string",
              description:
                'Simulator ID or exact/partial name from `simfarm_list_devices` (e.g. `"ios:..."` or `"iPhone 17 Pro"`).',
            },
            action: {
              type: "string",
              enum: ["boot", "shutdown"],
              description: 'Lifecycle action to perform (defaults to `"boot"`).',
            },
            machine: {
              type: "string",
              description: 'Optional target computer ID or name (e.g. `"mini"`).',
            },
          },
          required: ["deviceId"],
          additionalProperties: false,
        },
        annotations: {
          title: "Boot or shut down simulator",
          readOnlyHint: false,
          openWorldHint: false,
        },
        async execute(args: {
          deviceId: string;
          action?: "boot" | "shutdown";
          machine?: string;
        }) {
          if (!args.deviceId || typeof args.deviceId !== "string") {
            throw new Error("`deviceId` is required.");
          }
          const machine =
            typeof args.machine === "string" && args.machine.trim()
              ? args.machine.trim()
              : undefined;
          return bootOrShutdownSimulator(controller, {
            deviceId: args.deviceId.trim(),
            action: args.action === "shutdown" ? "shutdown" : "boot",
            ...(machine ? { machine } : {}),
          });
        },
      },
      {
        name: "simfarm_observe",
        description:
          "Capture a live JPEG screenshot (`image/jpeg`) from a simulator on the target computer, returning the image alongside screen dimensions, foreground app bundleId, and any open WeChat modal/dialog overlays.",
        inputSchema: {
          type: "object",
          properties: {
            deviceId: {
              type: "string",
              description:
                "Optional simulator ID or name. Defaults to the most recently observed booted simulator (preferring real iOS/Android/WeChat devices over `mock`).",
            },
            machine: {
              type: "string",
              description: 'Optional target computer ID or name (e.g. `"mini"`).',
            },
            autoStart: {
              type: "boolean",
              description: "Auto-start the Simfarm daemon if offline.",
            },
            autoBoot: {
              type: "boolean",
              description:
                "Auto-boot `deviceId` if it is currently shut down and declares `capabilities.boot`.",
            },
          },
          additionalProperties: false,
        },
        annotations: {
          title: "Observe simulator screen",
          readOnlyHint: false,
          openWorldHint: false,
        },
        async execute(args: {
          deviceId?: string;
          machine?: string;
          autoStart?: boolean;
          autoBoot?: boolean;
        }) {
          const { jpegBase64, metadata } = await observeSimulator(controller, {
            ...(typeof args.deviceId === "string" && args.deviceId.trim()
              ? { deviceId: args.deviceId.trim() }
              : {}),
            ...(typeof args.machine === "string" && args.machine.trim()
              ? { machine: args.machine.trim() }
              : {}),
            ...(typeof args.autoStart === "boolean" ? { autoStart: args.autoStart } : {}),
            ...(typeof args.autoBoot === "boolean" ? { autoBoot: args.autoBoot } : {}),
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
        name: "simfarm_act",
        description:
          "Execute an ordered batch of touch, gesture, text, key, hardware button, rotation, appearance, deep-link/route launch, or WeChat dialog actions on a simulator. Coordinates default to `image_pixels` of the latest `simfarm_observe` JPEG.",
        inputSchema: {
          type: "object",
          properties: {
            deviceId: {
              type: "string",
              description: "Optional simulator ID or name (defaults to the last observed device).",
            },
            machine: {
              type: "string",
              description: 'Optional target computer ID or name (e.g. `"mini"`).',
            },
            actions: {
              type: "array",
              description:
                '1..32 ordered action objects: `{ type: "tap", x, y }`, `{ type: "double_tap", x, y }`, `{ type: "long_press", x, y, durationMs? }`, `{ type: "swipe", x1, y1, x2, y2, edge? }`, `{ type: "scroll", x, y, dx, dy }`, `{ type: "text", text }`, `{ type: "key", key }`, `{ type: "button", button }`, `{ type: "rotate", orientation }`, `{ type: "appearance", mode }`, `{ type: "launch", target }`, `{ type: "dialog" }`, `{ type: "dialog_press", which }`, `{ type: "wait", ms }`.',
              items: {
                type: "object",
                properties: {
                  type: {
                    type: "string",
                    enum: [
                      "tap",
                      "double_tap",
                      "long_press",
                      "swipe",
                      "pinch",
                      "scroll",
                      "text",
                      "key",
                      "button",
                      "rotate",
                      "appearance",
                      "launch",
                      "dialog",
                      "dialog_press",
                      "wait",
                    ],
                  },
                  x: { type: "number" },
                  y: { type: "number" },
                  x1: { type: "number" },
                  y1: { type: "number" },
                  x2: { type: "number" },
                  y2: { type: "number" },
                  toX1: { type: "number" },
                  toY1: { type: "number" },
                  toX2: { type: "number" },
                  toY2: { type: "number" },
                  dx: { type: "number" },
                  dy: { type: "number" },
                  space: {
                    type: "string",
                    enum: ["image_pixels", "points", "normalized"],
                  },
                  edge: {
                    type: "string",
                    enum: ["auto", "none", "top", "bottom", "left", "right"],
                  },
                  durationMs: { type: "number" },
                  steps: { type: "integer" },
                  text: { type: "string" },
                  key: { type: "string" },
                  button: { type: "string" },
                  holdMs: { type: "number" },
                  orientation: {
                    type: "string",
                    enum: [
                      "portrait",
                      "landscape_left",
                      "portrait_upside_down",
                      "landscape_right",
                    ],
                  },
                  mode: { type: "string", enum: ["light", "dark"] },
                  target: { type: "string" },
                  which: {
                    description: '"confirm", "cancel", "close", or numeric button index',
                  },
                  ms: { type: "number" },
                },
                required: ["type"],
              },
            },
          },
          required: ["actions"],
          additionalProperties: false,
        },
        annotations: {
          title: "Interact with simulator",
          readOnlyHint: false,
          destructiveHint: false,
          openWorldHint: true,
        },
        async execute(args: {
          deviceId?: string;
          machine?: string;
          actions: SimfarmActionStep[];
        }) {
          return actOnSimulator(controller, {
            ...(typeof args.deviceId === "string" && args.deviceId.trim()
              ? { deviceId: args.deviceId.trim() }
              : {}),
            ...(typeof args.machine === "string" && args.machine.trim()
              ? { machine: args.machine.trim() }
              : {}),
            actions: args.actions,
          });
        },
      },
    ],
  });
}

if (import.meta.main) {
  await runMcpServer(createSimfarmMcpServer());
}
