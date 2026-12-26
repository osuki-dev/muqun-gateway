import { defineCommand, runCommand } from "@muqun/desktop";

import { createSettingsStore, stopFreefall } from "./runtime.ts";

export const stopCommand = defineCommand(async (_commandId, ctx) => {
  const zh = ctx.locale.toLowerCase().startsWith("zh");
  const settings = await createSettingsStore().read();
  const res = await stopFreefall(settings, { closeClient: true });
  return {
    toast: {
      title: zh ? "Freefall 已急停" : "Freefall stopped",
      detail:
        res.clientClosed || res.taskStopped
          ? zh
            ? "已终止所有电脑控制任务与屏幕捕获客户端。"
            : "Halted active tasks and closed the screen-capture client."
          : zh
            ? "当前没有正在运行的 Freefall 客户端。"
            : "No active Freefall client was running.",
      level: "info",
    },
  };
});

if (import.meta.main) {
  await runCommand(stopCommand);
}
