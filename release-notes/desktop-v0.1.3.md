# Muqun Desktop v0.1.3

Muqun Desktop v0.1.3 introduces inline native SVG and custom view code-fence plugins with zero-CPU idle worker hibernation, a GPU Visual Effects Studio with anime/light-cyberpunk focus shaders, a 3-step interactive onboarding guide, and streamlined Shepherd orchestration and clipboard attachment UX.

## Highlights

### Inline code-fence plugins & `@muqun/desktop` SDK

- **Native vector & view code-fence rendering (no WebView overhead).** Plugins can now register `codeFences` handlers in `@muqun/desktop` that render fenced blocks (such as Mermaid flowcharts, sequence/state/class/ER diagrams, and charts via Pele) directly into crisp vector SVG or native Rune view trees inline inside conversation timelines and Mobile/Desktop export actions, without spinning up a WebView per message.
- **Auto-discovery, hot reload, and 0-CPU idle hibernation.** Newly created or edited plugins under `~/.config/muqun-desktop/plugins/` are discovered and hot-reloaded automatically so coding agents inside Desktop can scaffold and test plugins live. The Bun plugin worker hibernates automatically after idle periods with bounded LRU render caches to eliminate background CPU usage and memory leaks.

### GPU Visual Effects Studio & split-pane polish

- **Visual Effects Studio (`Settings → Appearance → Visual effects`).** Customize window-wide ambient atmosphere (`Snow` with accumulating snowdrifts, `Rain`, `Stars`, `Embers`, `Particles`, `Dust`, `Bloom`, `Scanlines`), anime/light-cyberpunk GPU `Focus border` shaders (`Off` by default, plus flush inset split-pane HUD rims), and `Send burst` effects — all driven by a phase-continuous kinetic clock that drops smoothly to **0 FPS** when idle or unfocused.
- **Accurate System theme tracking & smooth split geometry.** Custom themes now follow live OS Light/Dark transitions automatically when `System` appearance is selected. Split-pane shaders preserve exact rounded-corner clipping on non-uniform docked corners and animate synchronously with the sidebar toggle without layout lag.

### Onboarding, composer attachments, and Shepherd UX

- **3-step Quick-Start Guide & `All sessions` sidebar default.** New installs open with all local CLI sessions grouped by project folder right away, auto-select a ready coding agent, and offer an interactive 3-step Welcome & Mobile App QR pairing guide (`Home → Guide` or `Settings → General`). Named Bots stay in their dedicated sidebar entry rather than duplicating into regular session lists.
- **Reliable clipboard paste & auto-send after upload.** Pasting copied images or files from Linux/macOS/Windows clipboards or file managers works even when composer text focus was momentarily lost, and pressing `Enter` while an attachment is still uploading queues and dispatches automatically the moment staging finishes.
- **Structured Shepherd review cards & pure-Gateway routing.** Shepherd review briefs, feedback, and final verdicts render as collapsible Markdown cards, and Desktop forwards Shepherd prompts and attachments cleanly to Gateway without client-side text heuristics.

## Compatibility and upgrade

- **Compatibility:** Pairs best with Muqun Gateway `v0.14.3` (bundled `herdr-core` `0.1.23` on macOS and Linux; native Win32 ConPTY on Windows) and remains compatible with earlier `v0.14.x` Gateways and the official Muqun mobile App on Google Play and iOS.
- **Upgrade:**
  - **macOS & Linux:** Run `curl -fsSL https://muqun.dev/desktop.sh | sh`, or update from the in-app update card, then relaunch Muqun Desktop.
  - **Windows (PowerShell):** Run `irm https://muqun.dev/desktop.ps1 | iex` and launch **Muqun** from your Desktop or Start Menu.
  - Existing paired computers, custom themes, plugins, and unsent drafts are preserved automatically with no manual migration required.
