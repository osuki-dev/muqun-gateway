---
name: computer-use
description: Observe the desktop screen and control native GUI applications safely through the Freefall MCP capability.
---

# Muqun Computer Use with Freefall

Use this playbook when a task requires inspecting or interacting with native desktop applications, OS dialogs, or GUI windows outside terminal/code/browser APIs.

## 1. Prefer direct code, CLI, or browser tools first
- Do **not** use screen-level mouse/keyboard automation for tasks that can be solved cleanly via shell commands, unit tests, HTTP requests, or DOM-level browser tools.
- Use `freefall_*` tools when you need to verify real visual rendering on the desktop, interact with a native GUI application, dismiss or inspect OS/window dialogs, or drive a desktop workflow requested by the user.

## 2. How to discover and call Freefall through Muqun MCP Hub
- Discover tools with `hub.search_tools(server="freefall", detail="schema")`.
- Invoke tools with `hub.call_tool(server="freefall", tool="<tool_name>", arguments={...})`.
- To quickly check which applications or windows are open on the desktop (titles, app classes, workspaces, focus, geometry), call `freefall_windows`.
- Your own session model is the reasoning brain: call `freefall_observe` (optionally with `app: "<window name>"` for a single window) to receive the latest JPEG screenshot (`image/jpeg`) plus `openWindows` and `screenshotPath`, decide the next UI step yourself, and execute it with `freefall_act`.

## 3. Closed-loop `observe -> act -> observe` protocol
1. **Check status or observe first**: Call `freefall_observe` before issuing any coordinate-based action. Never guess coordinates without a fresh frame.
2. **Coordinate space**: All `X Y` coordinates in `freefall_act` are **pixel coordinates of the JPEG image returned by the latest `freefall_observe` call** (`(0, 0)` is top-left).
3. **Keep batches small**: Send 1 to 4 deterministic lines per `freefall_act` call (for example: click an input field, type text, press Enter), then call `freefall_observe` again to confirm the UI responded as expected.
4. **Respect the active safety mode**:
   - `background`: routine UI actions execute through Freefall's safety gate.
   - `guide`: visual overlays (`point X Y "label"`, `highlight X Y W H`, `circle X Y R`, `arrow X1 Y1 X2 Y2`, `clear`) show guidance on screen without clicking or typing.
   - `dry-run`: validates and logs commands without injecting OS input.

## 4. `freefall_act` command line grammar
Pass an array of single-line commands (`lines: string[]`), one command per element:
- Pointer:
  - `click X Y` (or `click X Y right`, `click X Y middle`)
  - `double X Y`
  - `move X Y`
  - `drag X1 Y1 X2 Y2`
  - `scroll X Y DX DY`
- Keyboard:
  - `type "exact text to type"` (escape `"` as `\"` and `\` as `\\`)
  - `press Enter` / `press Tab` / `press Escape` / `press ctrl+s` / `press ctrl+shift+p`
  - `hold Shift` / `release Shift`
- Timing & App focus:
  - `wait 400` (milliseconds, `1..10000`)
  - `open "Application Name"`
- Visual guidance overlays (works in `guide` and `background` modes):
  - `point X Y "Click here"`
  - `highlight X Y W H`
  - `circle X Y R`
  - `arrow X1 Y1 X2 Y2`
  - `clear`

## 5. Safety boundaries
- **Never** type passwords, API keys, payment confirmations, or destructive account-deletion confirmations via `freefall_act`; stop and ask the user instead.
- If an unexpected window pops up or the target application loses focus, call `freefall_observe` (or `freefall_stop`) immediately rather than retrying blind clicks.
