import { defineCommand, runCommand } from "@muqun/desktop";

import { isLocalMachineId, SimfarmController } from "./runtime.ts";

export const openBrowserCommand = defineCommand(async (_cmdId, ctx) => {
  const zh = ctx.locale.toLowerCase().startsWith("zh");
  const controller = new SimfarmController();
  const settings = await controller.getSettings();

  if (settings.connectionMode === "direct" && settings.directUrl) {
    return {
      openUrl: settings.directUrl,
      toast: {
        title: zh ? "已在浏览器中打开 Simfarm" : "Opened Simfarm in external browser",
        level: "info",
      },
    };
  }

  if (isLocalMachineId(settings.machine)) {
    const state = await controller.inspectState("local");
    if (!state.running) {
      await controller.startDaemon({ machine: "local" });
    }
    return {
      openUrl: `http://127.0.0.1:${settings.port}/`,
      toast: {
        title: zh ? "已在浏览器打开本机 1:1 模拟器面板" : "Opened local 1:1 Simfarm stream in browser",
        level: "success",
      },
    };
  }

  return {
    toast: {
      title: zh
        ? "请先打开 Simfarm 面板，点击右上角工具栏中的「浏览器打开」以复用安全隧道"
        : "Open the Simfarm panel and click 'Open in Browser' in the side rail to use its active loopback tunnel",
      level: "info",
    },
  };
});

if (import.meta.main) {
  await runCommand(openBrowserCommand);
}
