import { defineCommand, runCommand } from "@muqun/desktop";

import { SimfarmController } from "./runtime.ts";

export const stopCommand = defineCommand(async (_cmdId, ctx) => {
  const zh = ctx.locale.toLowerCase().startsWith("zh");
  const controller = new SimfarmController();
  const state = await controller.stopDaemon();
  return {
    toast: {
      title: zh
        ? `已停止 ${state.selectedComputer.name} 上的 Simfarm`
        : `Stopped Simfarm on ${state.selectedComputer.name}`,
      level: "info",
    },
  };
});

if (import.meta.main) {
  await runCommand(stopCommand);
}
