import { definePluginWorker, effect, runPluginWorker } from "@muqun/desktop";

import { SimfarmController } from "./runtime.ts";

export const worker = definePluginWorker({
  async onLifecycle({ event }) {
    if (event === "disable") {
      const controller = new SimfarmController();
      await controller.stopDaemon().catch(() => {});
      return { effects: [effect.statusBadge(null)] };
    }
    return { effects: [] };
  },
});

if (import.meta.main) {
  await runPluginWorker(worker);
}
