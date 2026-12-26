import {
  Badge,
  Button,
  Card,
  CodeBlock,
  Column,
  Divider,
  EmptyState,
  Heading,
  Image,
  KeyValue,
  Row,
  ScrollArea,
  Select,
  Text,
  WebView,
  action,
  defineActions,
  defineForm,
  definePlugin,
  effect,
  field,
  runPlugin,
  writePluginMedia,
  type BaseViewEffect,
  type MediaSrc,
  type Tone,
} from "@muqun/desktop";

import type { SimfarmDevice } from "./protocol.ts";
import type { SimfarmAndroidMaxSize, SimfarmConnectionMode } from "./rpc.ts";
import {
  SimfarmController,
  bootOrShutdownSimulator,
  observeSimulator,
  validateDirectUrl,
  validateSshHost,
  type SimfarmRuntimeOptions,
} from "./runtime.ts";

type SimfarmPermissions = readonly ["mcp.provider", "gateway.bridge"];

export const simfarmActions = defineActions({
  open: action.void(),
  settings: action.void(),
  native: action.void(),
  save: action.void(),
  start: action.void(),
  stop: action.void(),
  restart: action.void(),
  selectComputer: action.json<{ machine: string }>(
    (v): v is { machine: string } =>
      Boolean(v && typeof v === "object" && typeof (v as { machine?: unknown }).machine === "string"),
  ),
  bootDevice: action.json<{ deviceId: string }>(
    (v): v is { deviceId: string } =>
      Boolean(v && typeof v === "object" && typeof (v as { deviceId?: unknown }).deviceId === "string"),
  ),
  shutdownDevice: action.json<{ deviceId: string }>(
    (v): v is { deviceId: string } =>
      Boolean(v && typeof v === "object" && typeof (v as { deviceId?: unknown }).deviceId === "string"),
  ),
  previewDevice: action.json<{ deviceId: string }>(
    (v): v is { deviceId: string } =>
      Boolean(v && typeof v === "object" && typeof (v as { deviceId?: unknown }).deviceId === "string"),
  ),
});

const settingsForm = defineForm("save", {
  providers: field.select({
    label: "Simulator Providers",
    default: "auto",
    options: [
      { value: "auto", label: "Auto (Detect all providers supported on target OS)" },
      { value: "ios,android,wechat", label: "iOS Simulator + Android (adb) + WeChat DevTools" },
      { value: "ios", label: "iOS Simulator only (macOS)" },
      { value: "android", label: "Android Emulator / adb device only" },
      { value: "wechat", label: "WeChat DevTools Mini Program only" },
      { value: "mock", label: "Synthetic 60fps Mock Device only" },
    ],
  }),
  includeMock: field.checkbox({
    label: "Include synthetic mock simulator alongside real providers",
    default: false,
    description: "Useful for verifying 60fps streaming and touch latency before booting an emulator.",
  }),
  autoStart: field.checkbox({
    label: "Auto-start Simfarm when opening the panel or calling simfarm_observe",
    default: true,
    description:
      "Automatically launches loopback-only simfarm (127.0.0.1) on the selected paired computer.",
  }),
  syncAppearance: field.checkbox({
    label: "Sync Muqun Desktop light/dark theme to simulator appearance",
    default: true,
  }),
  port: field.text({
    label: "Remote Loopback Simfarm Port (1024..65535)",
    default: "8801",
    placeholder: "8801",
  }),
  androidMaxSize: field.select<SimfarmAndroidMaxSize>({
    label: "Android scrcpy H.264 Max Dimension",
    default: "1024",
    options: [
      { value: "640", label: "640 px (Lowest bandwidth)" },
      { value: "1024", label: "1024 px (Default — balanced sharpness & 60fps)" },
      { value: "1440", label: "1440 px (High DPI)" },
      { value: "1920", label: "1920 px (Native Full HD)" },
    ],
  }),
  connectionMode: field.select<SimfarmConnectionMode>({
    label: "Remote Transport Mode",
    default: "gateway",
    options: [
      {
        value: "gateway",
        label: "Muqun Gateway E2EE Binary Stream (Recommended — zero SSH/ports needed)",
      },
      {
        value: "ssh",
        label: "SSH Local Port Forward (ssh -L 127.0.0.1:<ephemeral>:127.0.0.1:<port>)",
      },
      {
        value: "direct",
        label: "Direct HTTPS / Loopback URL (e.g. https://mini.tailnet.ts.net:8801)",
      },
    ],
  }),
  sshHost: field.text({
    label: "SSH Host Override (used when Transport Mode is SSH)",
    default: "",
    placeholder: "e.g. mini or ryu@mini",
  }),
  directUrl: field.text({
    label: "Direct HTTPS / Loopback URL (used when Transport Mode is Direct)",
    default: "",
    placeholder: "e.g. https://mini.tailnet.ts.net:8801",
  }),
  commandPath: field.text({
    label: "Custom Simfarm Binary or Checkout Path on Target Computer (optional)",
    default: "",
    placeholder: "Auto-detected (~/Work/simfarm, simfarm, bunx/npx simfarm)",
  }),
});

function statusBadgeFor(running: boolean, computerName: string): BaseViewEffect {
  if (!running) return effect.statusBadge(null);
  return effect.statusBadge({
    text: `Simfarm · ${computerName}`,
    tone: "success",
  });
}

export function createSimfarmPlugin(envOpts: SimfarmRuntimeOptions = {}) {
  return definePlugin<SimfarmPermissions>(async (rawAction, ctx) => {
    const zh = ctx.locale.toLowerCase().startsWith("zh");
    const matched = simfarmActions.match(rawAction || "open");
    const routeName = matched?.name ?? (rawAction === "settings" ? "settings" : "open");

    // Fast path: launch the 1:1 60fps loopback WebCodecs viewer immediately when supported.
    if (routeName === "open" && ctx.capabilities.webviewEntry) {
      return {
        view: WebView({ entry: "panel.ts" }),
      };
    }

    const controller = new SimfarmController(envOpts);
    const effects: BaseViewEffect[] = [];
    let previewMedia: MediaSrc | null = null;
    let previewCaption: string | null = null;

    try {
      if (matched?.name === "selectComputer") {
        await controller.updateSettings({ machine: matched.payload.machine });
        const inspected = await controller.inspectState(matched.payload.machine);
        if (!inspected.running && inspected.settings.autoStart && !inspected.upgradeRequired) {
          await controller.startDaemon({ machine: matched.payload.machine }).catch(() => {});
        }
      } else if (matched?.name === "save") {
        const parsed = settingsForm.parse(ctx);
        const portNum = Number(parsed.port.trim());
        if (!Number.isInteger(portNum) || portNum < 1024 || portNum > 65535) {
          throw new Error(
            zh ? "端口必须是 1024 到 65535 之间的整数。" : "Port must be an integer between 1024 and 65535.",
          );
        }
        if (parsed.sshHost.trim()) validateSshHost(parsed.sshHost);
        if (parsed.directUrl.trim()) validateDirectUrl(parsed.directUrl);

        await controller.updateSettings({
          providers: parsed.providers,
          includeMock: parsed.includeMock,
          autoStart: parsed.autoStart,
          syncAppearance: parsed.syncAppearance,
          port: portNum,
          androidMaxSize: parsed.androidMaxSize,
          connectionMode: parsed.connectionMode,
          sshHost: parsed.sshHost.trim(),
          directUrl: parsed.directUrl.trim(),
          commandPath: parsed.commandPath.trim(),
        });
        effects.push(
          effect.toast({
            title: zh ? "已保存 Simfarm 配置" : "Saved Simfarm configuration",
            level: "success",
          }),
        );
      } else if (matched?.name === "start") {
        const started = await controller.startDaemon();
        effects.push(
          effect.toast({
            title: started.running
              ? zh
                ? `已在 ${started.selectedComputer.name} 启动 Simfarm`
                : `Started Simfarm on ${started.selectedComputer.name}`
              : zh
                ? "Simfarm 启动未就绪"
                : "Simfarm did not become healthy yet",
            ...(started.message ? { detail: started.message } : {}),
            level: started.running ? "success" : "warning",
          }),
        );
      } else if (matched?.name === "stop") {
        const stopped = await controller.stopDaemon();
        effects.push(
          effect.toast({
            title: zh
              ? `已停止 ${stopped.selectedComputer.name} 上的 Simfarm`
              : `Stopped Simfarm on ${stopped.selectedComputer.name}`,
            level: "info",
          }),
        );
      } else if (matched?.name === "restart") {
        const restarted = await controller.restartDaemon();
        effects.push(
          effect.toast({
            title: zh
              ? `已重启 ${restarted.selectedComputer.name} 上的 Simfarm`
              : `Restarted Simfarm on ${restarted.selectedComputer.name}`,
            level: restarted.running ? "success" : "warning",
          }),
        );
      } else if (matched?.name === "bootDevice") {
        await bootOrShutdownSimulator(controller, {
          deviceId: matched.payload.deviceId,
          action: "boot",
        });
        effects.push(
          effect.toast({
            title: zh ? "已启动模拟器" : "Booted simulator",
            level: "success",
          }),
        );
      } else if (matched?.name === "shutdownDevice") {
        await bootOrShutdownSimulator(controller, {
          deviceId: matched.payload.deviceId,
          action: "shutdown",
        });
        effects.push(
          effect.toast({
            title: zh ? "已关闭模拟器" : "Shut down simulator",
            level: "info",
          }),
        );
      } else if (matched?.name === "previewDevice") {
        const obs = await observeSimulator(controller, {
          deviceId: matched.payload.deviceId,
          autoStart: true,
        });
        if (process.env.MUQUN_PLUGIN_MEDIA_DIR) {
          previewMedia = await writePluginMedia("simfarm-preview.jpg", obs.jpegBase64);
        } else {
          previewMedia = `data:image/jpeg;base64,${obs.jpegBase64}`;
        }
        const dev = obs.metadata.device as { name?: string; kind?: string } | undefined;
        const img = obs.metadata.image as { width?: number; height?: number } | undefined;
        previewCaption = `${dev?.name ?? matched.payload.deviceId} (${dev?.kind ?? "sim"}) · ${img?.width ?? "?"}×${img?.height ?? "?"} px`;
      }
    } catch (err) {
      effects.push(
        effect.toast({
          title: zh ? "Simfarm 操作失败" : "Simfarm operation failed",
          detail: err instanceof Error ? err.message : String(err),
          level: "error",
        }),
      );
    }

    const state = await controller.inspectState();
    let devices: SimfarmDevice[] = [];
    if (state.running) {
      devices = await controller.listDevices().catch(() => []);
    }
    effects.push(statusBadgeFor(state.running, state.selectedComputer.name));

    const badgeTone: Tone = state.upgradeRequired
      ? "danger"
      : state.running
        ? "success"
        : "muted";
    const badgeText = state.upgradeRequired
      ? zh
        ? "需升级远端 Gateway"
        : "Gateway Upgrade Required"
      : state.running
        ? zh
          ? `运行中 · ${state.selectedComputer.name}`
          : `Running · ${state.selectedComputer.name}`
        : zh
          ? "未运行"
          : "Stopped";

    const validProviderValues = new Set([
      "auto",
      "ios,android,wechat",
      "ios",
      "android",
      "wechat",
      "mock",
    ]);
    const formProviders = validProviderValues.has(state.settings.providers)
      ? state.settings.providers
      : "auto";

    const bodyChildren = [
      Row({
        key: "simfarm-header",
        gap: 8,
        align: "center",
        wrap: true,
        children: [
          Heading({
            text: zh ? "Simfarm 远端与本机模拟器" : "Simfarm Remote & Local Simulators",
            level: 2,
          }),
          Badge({ text: badgeText, tone: badgeTone }),
          ...(ctx.capabilities.webviewEntry
            ? [
                Button({
                  label: zh ? "打开 1:1 60fps 交互画面" : "Open 1:1 60fps Stream",
                  action: simfarmActions.open(),
                  variant: "outline",
                  size: "small",
                }),
              ]
            : []),
        ],
      }),
      Text({
        tone: "muted",
        font: "small",
        text: zh
          ? "通过本机 127.0.0.1 WebCodecs 安全上下文与配对电脑 E2EE 二进制隧道，以 1:1 物理逻辑点与 60fps 硬件解码流式操控 iOS Simulator、Android Emulator/adb 与微信开发者工具小程序模拟器；同时向所有 Muqun AI Agent 暴露统一 MCP 工具（server: simfarm）。"
          : "Streams iOS Simulator, Android Emulator/adb, and WeChat DevTools mini-program simulators from this computer or any paired computer at 1:1 60fps H.264 via a loopback WebCodecs tunnel, while exposing unified MCP tools (`simfarm`) to Muqun AI agents.",
      }),
      Card({
        key: "computer-card",
        label: zh ? "目标配对电脑与守护进程" : "Paired Computer & Daemon",
        children: [
          Column({
            gap: 10,
            children: [
              Select({
                key: "paired-computer-select",
                label: zh ? "选择运行模拟器的电脑" : "Target Computer",
                options: state.computers.map((c) => ({
                  label: `${c.name}${c.isLocal ? (zh ? "（本机）" : " (Local)") : c.online ? (c.os ? ` (${c.os})` : "") : zh ? "（离线）" : " (Offline)"}`,
                  action: simfarmActions.selectComputer({ machine: c.id }),
                  selected: c.id === state.selectedComputer.id,
                })),
              }),
              KeyValue({
                items: [
                  {
                    label: zh ? "当前目标电脑" : "Selected Computer",
                    value: `${state.selectedComputer.name}${state.os ? ` · ${state.os}` : ""}`,
                    tone: state.selectedComputer.online ? "accent" : "warning",
                    mono: true,
                  },
                  {
                    label: zh ? "远端监听绑定" : "Daemon Bind",
                    value: `${state.bindHost ?? "127.0.0.1"}:${state.settings.port}`,
                    mono: true,
                  },
                  {
                    label: zh ? "传输通道" : "Transport",
                    value:
                      state.transportTier === "peer_exec_lan"
                        ? "Paired Gateway Exec + Private LAN 60fps Stream"
                        : state.transportTier === "ssh" || state.settings.connectionMode === "ssh"
                          ? `SSH Loopback Tunnel (${state.settings.sshHost || state.selectedComputer.host || "auto"})`
                          : state.settings.connectionMode === "direct"
                            ? `Direct (${state.settings.directUrl || "unset"})`
                            : "Muqun Gateway E2EE Loopback Stream",
                    mono: true,
                  },
                  ...(state.health
                    ? [
                        {
                          label: zh ? "设备与会话状态" : "Daemon Health",
                          value: `${state.health.devices} devices (${state.health.booted} booted) · ${state.health.sessions} active stream(s)`,
                          tone: "success" as const,
                        },
                      ]
                    : []),
                  {
                    label: zh ? "MCP 能力标识" : "MCP Hub Server",
                    value: "simfarm (scope: tasks · observe + act)",
                    tone: "accent",
                    mono: true,
                  },
                  ...(state.message
                    ? [
                        {
                          label: zh ? "状态说明" : "Detail",
                          value: state.message,
                          tone: (state.upgradeRequired ? "danger" : "warning") as Tone,
                        },
                      ]
                    : []),
                ],
              }),
              CodeBlock({
                label: zh ? "守护进程启动命令" : "Managed Launch Command",
                code: state.startCommandPreview,
                language: "sh",
                maxHeight: 64,
              }),
              Row({
                key: "daemon-buttons",
                gap: 8,
                wrap: true,
                children: [
                  ...(!state.running
                    ? [
                        Button({
                          label: zh ? "启动 Simfarm" : "Start Simfarm",
                          action: simfarmActions.start(),
                          variant: "outline",
                        }),
                      ]
                    : [
                        Button({
                          label: zh ? "重启 Simfarm" : "Restart Simfarm",
                          action: simfarmActions.restart(),
                          variant: "outline",
                        }),
                        Button({
                          label: zh ? "停止 Simfarm" : "Stop Simfarm",
                          action: simfarmActions.stop(),
                          variant: "outline",
                        }),
                      ]),
                  Button({
                    label: zh ? "刷新状态" : "Refresh",
                    action: simfarmActions.settings(),
                    variant: "ghost",
                  }),
                ],
              }),
            ],
          }),
        ],
      }),
      ...(state.running
        ? [
            Card({
              key: "devices-card",
              label: zh
                ? `已发现的模拟器 (${devices.length})`
                : `Discovered Simulators (${devices.length})`,
              children:
                devices.length === 0
                  ? [
                      EmptyState({
                        title: zh ? "暂无可用模拟器" : "No simulators reported",
                        description: zh
                          ? "请确认目标电脑已安装 Xcode iOS Simulator、Android adb 或微信开发者工具，或在下方开启 Mock 测试设备。"
                          : "Ensure Xcode iOS Simulator, Android adb, or WeChat DevTools is available on the target computer, or enable the synthetic mock device below.",
                      }),
                    ]
                  : [
                      Column({
                        gap: 8,
                        children: devices.map((dev) =>
                          Row({
                            key: `dev-${dev.id}`,
                            gap: 8,
                            align: "center",
                            wrap: true,
                            surface: "subtle",
                            paddingX: 10,
                            paddingY: 8,
                            children: [
                              Badge({
                                text: dev.kind.toUpperCase(),
                                tone: dev.state === "booted" ? "accent" : "muted",
                              }),
                              Text({
                                text: dev.name,
                                grow: true,
                              }),
                              Badge({
                                text: dev.state,
                                tone: dev.state === "booted" ? "success" : "muted",
                              }),
                              ...(dev.screen
                                ? [
                                    Text({
                                      text: `${dev.screen.width}×${dev.screen.height} @${dev.screen.scale}x`,
                                      font: "small",
                                      tone: "muted",
                                    }),
                                  ]
                                : []),
                              ...(dev.state !== "booted" && dev.capabilities.boot
                                ? [
                                    Button({
                                      label: zh ? "启动" : "Boot",
                                      action: simfarmActions.bootDevice({ deviceId: dev.id }),
                                      variant: "outline",
                                      size: "small",
                                    }),
                                  ]
                                : []),
                              ...(dev.state === "booted"
                                ? [
                                    Button({
                                      label: zh ? "抓帧预览" : "Capture Frame",
                                      action: simfarmActions.previewDevice({ deviceId: dev.id }),
                                      variant: "outline",
                                      size: "small",
                                    }),
                                    ...(dev.capabilities.boot
                                      ? [
                                          Button({
                                            label: zh ? "关机" : "Shutdown",
                                            action: simfarmActions.shutdownDevice({
                                              deviceId: dev.id,
                                            }),
                                            variant: "ghost",
                                            size: "small",
                                          }),
                                        ]
                                      : []),
                                  ]
                                : []),
                            ],
                          }),
                        ),
                      }),
                    ],
            }),
          ]
        : []),
      ...(previewMedia
        ? [
            Card({
              key: "preview-frame-card",
              label: previewCaption ?? (zh ? "模拟器画面预览" : "Simulator Frame Preview"),
              children: [
                Image({
                  src: previewMedia,
                  alt: previewCaption ?? "Simfarm simulator frame",
                }),
              ],
            }),
          ]
        : []),
      Divider(),
      Card({
        key: "settings-card",
        label: zh ? "Provider 与通道配置" : "Providers & Transport Settings",
        children: [
          settingsForm.render({
            submitLabel: zh ? "保存配置" : "Save Settings",
            values: {
              providers: formProviders,
              includeMock: state.settings.includeMock,
              autoStart: state.settings.autoStart,
              syncAppearance: state.settings.syncAppearance,
              port: String(state.settings.port),
              androidMaxSize: state.settings.androidMaxSize,
              connectionMode: state.settings.connectionMode,
              sshHost: state.settings.sshHost,
              directUrl: state.settings.directUrl,
              commandPath: state.settings.commandPath,
            },
          }),
        ],
      }),
    ];

    return {
      view: ScrollArea({
        key: "simfarm-scroll",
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

export const plugin = createSimfarmPlugin();

if (import.meta.main) {
  await runPlugin(plugin);
}
