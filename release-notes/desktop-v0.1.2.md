# Muqun Desktop v0.1.2

Muqun Desktop v0.1.2 expands the native GPU-rendered Muqun workspace to **Windows 10 (1809+) and Windows 11 (`x86_64`)** alongside macOS (Apple silicon, signed and notarized) and Linux (`x86_64`), and introduces a responsive compact composer for multi-pane split views.

## Highlights

### Official native Windows release

- **One-line Windows installation with automatic Gateway setup.** Install Muqun Desktop on Windows 10 (1809 / Build 17763+) and Windows 11 (`x86_64`) with `irm https://muqun.dev/desktop.ps1 | iex`. Desktop registers a Desktop and Start Menu shortcut (`Muqun`), opens cleanly without a console window, and automatically installs, starts, and updates the matching Windows Gateway in the background.
- **Frameless rounded-panel window design.** Uses DirectComposition transparency with rounded floating panels, custom sidebar window controls, top-toolbar drag regions across Home, Settings, split sessions, and plugin views, interactive resize borders, and an automatic DWM rounded-corner fallback on opaque display drivers.
- **Built-in `libghostty-vt` terminal across every platform.** Uses the same built-in GPU-rendered terminal panel on Windows, macOS, and Linux — connecting natively to local Windows ConPTY shells as well as remote persistent `herdr-core` kept terminals on linked Linux and macOS machines.

### Split-pane workspace polish

- **Responsive compact composer in split tiles.** When two or more panes are visible side by side, each tile's composer automatically switches to a compact single-row inline-growing layout (`Attach` + auto-growing input up to 6 rows + `Voice / Send`) with a slimmer 26 pt control footer and smooth `Model · Effort` folding, freeing vertical space for conversation timelines while restoring the full layout automatically when zoomed or returned to a single pane.

## Compatibility and upgrade

- **Compatibility:** Pairs with Muqun Gateway `v0.14.2` (native Win32 ConPTY on Windows; bundled `herdr-core` `0.1.23` on macOS and Linux) and the official Muqun mobile App on Google Play and iOS.
- **Upgrade:**
  - **Windows (PowerShell):** Run `irm https://muqun.dev/desktop.ps1 | iex` and launch **Muqun** from your Desktop or Start Menu.
  - **macOS & Linux:** Run `curl -fsSL https://muqun.dev/desktop.sh | sh` or update from the in-app update card, then reopen Desktop once.
  - Existing settings, paired computers, themes, and unsent drafts are preserved automatically.
