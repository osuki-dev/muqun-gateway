import {
  Badge,
  Button,
  Card,
  Column,
  Divider,
  EmptyState,
  Heading,
  Image,
  KeyValue,
  Row,
  ScrollArea,
  Text,
  defineForm,
  definePlugin,
  effect,
  field,
  runPlugin,
  writePluginMedia,
  type BaseViewEffect,
  type PluginContext,
  type Tone,
} from "@muqun/desktop";

import {
  type FreefallMaxWidth,
  type FreefallSafetyMode,
  type FreefallSettings,
  callControlSocket,
  createSettingsStore,
  observeScreen,
  probeFreefallStatus,
  startFreefallClient,
  stopFreefall,
} from "./runtime.ts";

type FreefallPermissions = readonly ["mcp.provider", "gateway.bridge"];

const settingsForm = defineForm("save", {
  mode: field.select<FreefallSafetyMode>({
    label: "Default Safety Mode",
    default: "background",
    options: [
      { value: "background", label: "Background (Routine actions auto-run, sensitive gated)" },
      { value: "guide", label: "Guide (Visual overlay guidance only, never clicks/types)" },
      { value: "dry-run", label: "Dry-run (Validate commands without OS input)" },
    ],
  }),
  autoStart: field.checkbox({
    label: "Auto-start capture client when an agent calls freefall_observe",
    default: true,
    description:
      "Lets any Desktop or Mobile App agent wake Freefall on demand without opening this panel.",
  }),
  maxWidth: field.select<FreefallMaxWidth>({
    label: "Max Screenshot Width",
    default: "1280",
    options: [
      { value: "1280", label: "1280 px (Fastest across multimodal models)" },
      { value: "1600", label: "1600 px (Balanced)" },
      { value: "1920", label: "1920 px (Full HD detail)" },
    ],
  }),
  privateApp: field.text({
    label: "Single-App Privacy Filter (optional)",
    default: "",
    placeholder: "Leave blank for full screen, or enter an app/window name (--private)",
  }),
  binaryPath: field.text({
    label: "Custom Freefall Binary Path (optional)",
    default: "",
    placeholder: "Auto-detected (~/.local/bin/freefall)",
  }),
});

function statusBadgeEffect(running: boolean, mode: string | null): BaseViewEffect {
  if (!running) return effect.statusBadge(null);
  if (mode === "dry-run") {
    return effect.statusBadge({ text: "Freefall · Dry-run", tone: "info" });
  }
  if (mode === "guide") {
    return effect.statusBadge({ text: "Freefall · Guide", tone: "accent" });
  }
  return effect.statusBadge({ text: "Freefall · Active", tone: "success" });
}

async function listOnlineAgentNames(ctx: PluginContext<FreefallPermissions>): Promise<string[]> {
  if (!ctx.gateway) return [];
  try {
    const raw = (await ctx.gateway.listAgents()) as Record<string, unknown>;
    const list = Array.isArray(raw.agents)
      ? raw.agents
      : Array.isArray(raw.data)
        ? raw.data
        : [];
    const names: string[] = [];
    for (const item of list) {
      if (item && typeof item === "object") {
        const rec = item as Record<string, unknown>;
        const installed = rec.installed !== false && rec.enabled !== false;
        const label =
          typeof rec.name === "string"
            ? rec.name
            : typeof rec.label === "string"
              ? rec.label
              : typeof rec.id === "string"
                ? rec.id
                : "";
        if (installed && label) names.push(label);
      }
    }
    return names.slice(0, 12);
  } catch {
    return [];
  }
}

export function createFreefallPlugin(envOpts?: {
  dataDir?: string;
  home?: string;
  envPath?: string;
}) {
  const runtimeOpts = () => ({
    ...(envOpts?.home !== undefined ? { home: envOpts.home } : {}),
    ...(envOpts?.envPath !== undefined ? { envPath: envOpts.envPath } : {}),
  });

  return definePlugin<FreefallPermissions>(async (rawAction, ctx) => {
    const zh = ctx.locale.toLowerCase().startsWith("zh");
    const store = createSettingsStore(envOpts?.dataDir);
    let settings: FreefallSettings = await store.read();
    const effects: BaseViewEffect[] = [];
    let previewMedia: `media:${string}` | null = null;
    let previewSummary: string | null = null;

    const act = rawAction || "open";

    if (act === "save") {
      const parsed = settingsForm.parse(ctx);
      settings = await store.update((prev) => ({
        ...prev,
        mode: parsed.mode,
        autoStart: parsed.autoStart,
        maxWidth: parsed.maxWidth,
        privateApp: parsed.privateApp.trim(),
        binaryPath: parsed.binaryPath.trim(),
      }));
      const live = await probeFreefallStatus(settings, runtimeOpts());
      if (live.running) {
        try {
          await callControlSocket(
            "set_mode",
            { mode: settings.mode },
            {
              port: settings.port,
              timeoutMs: 4000,
              ...(envOpts?.home !== undefined ? { home: envOpts.home } : {}),
            },
          );
        } catch {
          // Active task may refuse live mode switch until idle.
        }
      }
      effects.push(
        effect.toast({
          title: zh ? "已保存 Freefall 配置" : "Saved Freefall settings",
          level: "success",
        }),
      );
    } else if (act === "start") {
      try {
        await startFreefallClient(settings, runtimeOpts());
        effects.push(
          effect.toast({
            title: zh ? "已启动 Freefall 屏幕捕获" : "Started Freefall capture client",
            level: "success",
          }),
        );
      } catch (err) {
        effects.push(
          effect.toast({
            title: zh ? "启动 Freefall 失败" : "Failed to start Freefall",
            detail: err instanceof Error ? err.message : String(err),
            level: "error",
          }),
        );
      }
    } else if (act === "stop") {
      await stopFreefall(settings, { ...runtimeOpts(), closeClient: true });
      effects.push(
        effect.toast({
          title: zh ? "已停止 Freefall 客户端" : "Stopped Freefall capture client",
          level: "info",
        }),
      );
    } else if (act === "preview") {
      try {
        const frame = await observeScreen(settings, {
          ...runtimeOpts(),
          ...(envOpts?.dataDir ?? process.env.MUQUN_PLUGIN_DATA_DIR
            ? { dataDir: envOpts?.dataDir ?? process.env.MUQUN_PLUGIN_DATA_DIR }
            : {}),
          autoStartOverride: true,
        });
        if (process.env.MUQUN_PLUGIN_MEDIA_DIR) {
          previewMedia = await writePluginMedia("latest-frame.jpg", frame.jpegBase64);
        }
        const seq = frame.metadata.seq ?? "?";
        const mode = frame.metadata.mode ?? settings.mode;
        const dims =
          typeof frame.metadata.width === "number" && typeof frame.metadata.height === "number"
            ? ` · ${frame.metadata.width}×${frame.metadata.height}`
            : "";
        previewSummary = zh
          ? `帧 #${String(seq)}${dims} · 模式: ${String(mode)}`
          : `Frame #${String(seq)}${dims} · Mode: ${String(mode)}`;
      } catch (err) {
        effects.push(
          effect.toast({
            title: zh ? "截图预览失败" : "Screen preview failed",
            detail: err instanceof Error ? err.message : String(err),
            level: "error",
          }),
        );
      }
    }

    const [status, agentNames] = await Promise.all([
      probeFreefallStatus(settings, runtimeOpts()),
      listOnlineAgentNames(ctx),
    ]);
    effects.push(statusBadgeEffect(status.running, status.activeMode));

    const stateTone: Tone = !status.binaryInstalled
      ? "warning"
      : status.running
        ? "success"
        : "muted";
    const stateText = !status.binaryInstalled
      ? zh
        ? "未检测到二进制"
        : "Binary Missing"
      : status.running
        ? zh
          ? `运行中 (${status.activeMode ?? settings.mode})`
          : `Running (${status.activeMode ?? settings.mode})`
        : settings.autoStart
          ? zh
            ? "待命（Agent 调用时自动唤醒）"
            : "Standby (Auto-wakes on agent call)"
          : zh
            ? "已停止"
            : "Stopped";

    const bodyChildren = [
      Row({
        key: "header-row",
        gap: 8,
        align: "center",
        children: [
          Heading({
            text: zh ? "Freefall 电脑控制能力" : "Freefall Computer Use",
            level: 2,
          }),
          Badge({ text: stateText, tone: stateTone }),
        ],
      }),
      Text({
        tone: "muted",
        font: "small",
        text: zh
          ? "已作为统一 MCP 能力（server: freefall）注入本机 Gateway。无论是桌面端还是手机 App 发起的任意 Agent 与任意模型，均可自动发现并安全调用电脑截屏与键鼠控制。"
          : "Registered in Gateway's Unified MCP Hub (`freefall`). Any agent and model—started from Desktop or Mobile App—can observe the screen and drive desktop apps safely.",
      }),
      !status.binaryInstalled
        ? EmptyState({
            title: zh ? "未找到本机 Freefall 可执行文件" : "Freefall executable not found",
            description: zh
              ? "请将 Freefall 安装到 ~/.local/bin/freefall，或在下方配置自定义绝对路径。"
              : "Install Freefall at ~/.local/bin/freefall or specify its absolute path below.",
            action: { label: zh ? "重新检测" : "Re-check", action: "open" },
          })
        : Card({
            key: "runtime-card",
            label: zh ? "运行状态与安全控制" : "Runtime & Safety Controls",
            children: [
              Column({
                gap: 10,
                children: [
                  KeyValue({
                    items: [
                      {
                        label: zh ? "捕获引擎" : "Capture Backend",
                        value:
                          status.backend === "wayland-direct"
                            ? zh
                              ? "Wayland 直连 (grim + hyprctl + wtype/uinput)"
                              : "Wayland Direct (grim + hyprctl + wtype/uinput)"
                            : status.backend === "freefall-socket"
                              ? "Freefall Control Socket"
                              : "Offline",
                        tone: status.running ? "success" : "muted",
                        mono: true,
                      },
                      {
                        label: zh ? "可执行文件" : "Executable",
                        value: status.binaryPath ?? (status.directWaylandReady ? "/usr/bin/grim" : "—"),
                        mono: true,
                      },
                      {
                        label: zh ? "显示会话" : "Display Session",
                        value: status.displaySession,
                        mono: true,
                      },
                      {
                        label: zh ? "MCP 能力标识" : "MCP Hub Server",
                        value: "freefall (scope: tasks · local only)",
                        tone: "accent",
                        mono: true,
                      },
                      {
                        label: zh ? "活动子任务" : "Active Tasks",
                        value: String(status.activeTasks),
                      },
                      ...(agentNames.length > 0
                        ? [
                            {
                              label: zh ? "已就绪 Agent" : "Compatible Agents",
                              value: agentNames.join(", "),
                            },
                          ]
                        : []),
                    ],
                  }),
                  Row({
                    key: "control-buttons",
                    gap: 8,
                    wrap: true,
                    children: [
                      ...(status.backend === "offline"
                        ? [
                            Button({
                              label: zh ? "启动屏幕捕获" : "Start Capture",
                              action: "start",
                              variant: "outline",
                            }),
                          ]
                        : status.backend === "freefall-socket"
                          ? [
                              Button({
                                label: zh ? "急停并关闭客户端" : "Emergency Stop",
                                action: "stop",
                                variant: "outline",
                              }),
                            ]
                          : []),
                      Button({
                        label: zh ? "测试截屏预览" : "Capture Preview",
                        action: "preview",
                        variant: "outline",
                      }),
                      Button({
                        label: zh ? "刷新状态" : "Refresh",
                        action: "open",
                        variant: "ghost",
                      }),
                    ],
                  }),
                ],
              }),
            ],
          }),
      ...(previewMedia
        ? [
            Card({
              key: "preview-card",
              label: previewSummary ?? (zh ? "最新屏幕预览" : "Latest Screen Frame"),
              children: [
                Image({
                  src: previewMedia,
                  alt: "Freefall screen preview",
                }),
              ],
            }),
          ]
        : []),
      Divider(),
      Card({
        key: "config-card",
        label: zh ? "能力参数配置" : "Capability Configuration",
        children: [
          settingsForm.render({
            submitLabel: zh ? "保存配置" : "Save Settings",
            values: {
              mode: settings.mode,
              autoStart: settings.autoStart,
              maxWidth: settings.maxWidth,
              privateApp: settings.privateApp,
              binaryPath: settings.binaryPath,
            },
          }),
        ],
      }),
      Text({
        tone: "muted",
        font: "small",
        text: zh
          ? "安全提示：随时可连按两次 Esc 触发 Freefall 系统级硬件急停，或在「设置 -> 插件」中一键关闭本能力（关闭后将立即从 Gateway MCP Hub 卸载工具并终止捕获进程）。"
          : "Safety tip: Double-press Esc at any time for Freefall's OS-wide kill switch, or toggle this plugin off in Settings -> Plugins to immediately unregister its MCP tools and stop capture.",
      }),
    ];

    return {
      view: ScrollArea({
        key: "freefall-scroll",
        axis: "vertical",
        height: "fill",
        children: [
          Column({
            paddingX: 14,
            paddingY: 12,
            gap: 12,
            children: bodyChildren,
          }),
        ],
      }),
      effects,
    };
  });
}

export const plugin = createFreefallPlugin();

if (import.meta.main) {
  await runPlugin(plugin);
}
