---
name: simfarm
description: Inspect, boot, observe, and drive iOS Simulator, Android Emulator/adb, and WeChat DevTools mini-program simulators on this computer or any paired computer (such as `mini`) through Simfarm.
---

# Muqun Mobile & Mini-Program Simulator Control (`simfarm`)

Use the `simfarm` MCP capability whenever you need to visually inspect, test, or interact with an **iOS Simulator**, **Android Emulator / USB adb device**, or **WeChat DevTools Mini Program simulator** running either locally or on a paired remote computer (for example, a paired Mac mini named `mini`).

## 1. Discovering and Targeting Paired Computers
- Discover schemas via `hub.search_tools(server="simfarm", detail="schema")` and call tools via `hub.call_tool(server="simfarm", tool="<tool>", arguments={...})`.
- Call `simfarm_status` first to see `computers` (e.g. `This Computer`, `mini`), whether `simfarm` is already running, and which simulator providers (`ios`, `android`, `wechat`, `mock`) are available.
- Pass `machine: "mini"` (or call `simfarm_manage(action="select_computer", machine="mini")`) to target a paired Mac from Linux, macOS, Windows, or Mobile App.
- `simfarm` always binds strictly to `127.0.0.1` on the target computer and streams over Muqun Gateway's authenticated E2EE binary WebSocket relay—no public ports or Tailscale TLS setup required.

## 2. Listing and Booting Simulators
1. Call `simfarm_list_devices(machine="mini")` to list booted and shut-down simulators.
2. If the desired iOS Simulator or WeChat project is `"shutdown"` and has `capabilities.boot: true`, call `simfarm_boot_device(deviceId="<id>", machine="mini")` (or pass `autoBoot: true` to `simfarm_observe`).

## 3. Closed-Loop `simfarm_observe -> simfarm_act -> simfarm_observe`
1. **Always observe before tapping**: Call `simfarm_observe` to receive a live `image/jpeg` screenshot plus structured metadata:
   - `image.width`, `image.height`, `image.frameRotation`
   - `screen.width`, `screen.height`, `screen.scale`, `screen.points`
   - `foreground` (active bundle/package/route when reported)
   - `dialog` (open WeChat `wx.showModal` / actionSheet / toast / auth / payment overlays that WeChat DevTools renders outside the page framebuffer!)
2. **Coordinate space (`image_pixels` default)**:
   - Pass `(x, y)` directly in **pixel coordinates of the JPEG returned by `simfarm_observe`** (`[0..image.width, 0..image.height]`, top-left origin).
   - Even when an iOS Simulator is in landscape (`image.frameRotation` is `90` or `270`), `simfarm_act` automatically maps `(x, y)` from the observed JPEG into Simfarm's upright normalized display space.
   - You may also pass `space: "points"` (device logical points) or `space: "normalized"` (`[0..1]`).
3. **Keep batches concise (1–5 steps)** and call `simfarm_observe` afterwards to verify UI transitions.

## 4. Supported `simfarm_act` Steps
- **Touch & Gestures**:
  - `{ "type": "tap", "x": 540, "y": 1120 }`
  - `{ "type": "double_tap", "x": 540, "y": 1120 }`
  - `{ "type": "long_press", "x": 540, "y": 1120, "durationMs": 700 }`
  - `{ "type": "swipe", "x1": 540, "y1": 1800, "x2": 540, "y2": 600, "durationMs": 260 }`
  - iOS system edge swipe (Home indicator / Back swipe): set `"edge": "auto"` (or `"bottom"` / `"left"`) and start within 3% of the screen edge.
  - `{ "type": "scroll", "x": 540, "y": 1000, "dx": 0, "dy": -300 }`
- **Text, Keyboard & Hardware Buttons**:
  - `{ "type": "text", "text": "Hello 世界" }` (supports full Unicode / CJK on iOS, Android, and WeChat)
  - `{ "type": "key", "key": "Enter" }` (`Enter`, `Backspace`, `Tab`, `Escape`, `ArrowUp/Down/Left/Right`, `KeyA..KeyZ`, `Digit0..Digit9`)
  - `{ "type": "button", "button": "home" }` (only buttons listed in `device.capabilities.buttons`, e.g. `home`, `lock`, `back`, `app_switch`, `volume_up`, `volume_down`)
- **Device Environment & Navigation**:
  - `{ "type": "rotate", "orientation": "landscape_left" }`
  - `{ "type": "appearance", "mode": "dark" }` (`"light"` or `"dark"`)
  - `{ "type": "launch", "target": "myapp://home" }` (URL / bundleId on iOS & Android, or `/pages/index/index` route on WeChat)
  - `{ "type": "dialog" }` / `{ "type": "dialog_press", "which": "confirm" }` (inspect or dismiss WeChat native IDE modals by role `"confirm"` | `"cancel"` | `"close"` or numeric button index `0`, `1`, ...)
  - `{ "type": "wait", "ms": 500 }`
