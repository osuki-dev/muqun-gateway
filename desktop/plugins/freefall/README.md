# @muqun/plugin-freefall

First-party Muqun Desktop capability plugin integrating local [Freefall](https://github.com/walidboulanouar/freefall) screen observation and safety-gated desktop control into Muqun Gateway's Unified MCP Hub.

## How It Works

- **Opt-in toggle (`Settings -> Plugins -> Freefall Computer Use`)**: Starts disabled by default. When toggled **ON**, Muqun Desktop registers the `freefall` MCP capability (`tools` + `computer-use` SEP-2640 skill) into the local Gateway's MCP Hub (`scope: "tasks"`, never exposed to remote peers). When toggled **OFF**, Desktop unregisters the capability and stops any running Freefall capture client.
- **Works with any Muqun agent & model (Desktop and Mobile App)**: Because the capability is registered in Gateway's Unified MCP Hub, any multimodal agent connected to Gateway (`Claude Code`, `Codex`, `Antigravity`, `Pi`, `OpenCode`, `Copilot`, etc.) can inspect desktop screenshots (`freefall_observe`), reason with its own selected model, and execute safety-gated UI actions (`freefall_act`, `freefall_point`) without separate API keys in Freefall.
- **Built-in safety controls**: Supports `background`, `guide` (visual overlays only), and `dry-run` modes, optional `--private <app>` single-window capture, Command Palette emergency stop (`Freefall: Emergency Stop`), and Freefall's native double-`Esc` kill switch.
