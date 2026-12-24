import { definePluginWorker, effect, runPluginWorker, type Tone } from "@muqun/desktop";

import { createSettingsStore, probeFreefallStatus, stopFreefall } from "./runtime.ts";

function modeBadge(mode: string | null): { text: string; tone: Tone } {
  if (mode === "dry-run") {
    return { text: "Freefall · Dry-run", tone: "info" };
  }
  if (mode === "guide") {
    return { text: "Freefall · Guide", tone: "accent" };
  }
  return { text: "Freefall · Active", tone: "success" };
}

export const worker = definePluginWorker({
  async onLifecycle({ event }) {
    const store = createSettingsStore();
    const settings = await store.read();
    if (event === "disable") {
      await stopFreefall(settings, { closeClient: true });
      return { effects: [effect.statusBadge(null)] };
    }
    const status = await probeFreefallStatus(settings);
    if (status.backend !== "freefall-socket") {
      return { effects: [effect.statusBadge(null)] };
    }
    return { effects: [effect.statusBadge(modeBadge(status.activeMode))] };
  },
});

if (import.meta.main) {
  await runPluginWorker(worker);
}
