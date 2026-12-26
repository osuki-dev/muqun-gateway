# @muqun/plugin-simfarm

Official Muqun Desktop & Gateway plugin integrating [BANG88/simfarm](https://github.com/BANG88/simfarm) so you can select **This Computer** or any **paired remote computer** (such as a Mac mini `mini`), manage `simfarm` on that machine, and interact with remote **iOS Simulator**, **Android Emulator / adb**, and **WeChat DevTools Mini Program** screens at **1:1 CSS logical points and 60fps hardware H.264**.

## Key Architecture Highlights

1. **60fps Hardware WebCodecs H.264 via Loopback Secure Context (`127.0.0.1`)**:
   - Browsers expose WebCodecs `VideoDecoder` only inside a Secure Context (`http://127.0.0.1:<port>/` or `https://`). Opening a plain LAN/Tailscale IP (`http://10.x.x.x:8801/`) disables `VideoDecoder` and degrades to 20fps JPEG at ~7× bandwidth.
   - `panel.ts` serves the viewer from an ephemeral `http://127.0.0.1:<local_port>/#muqun_token=<secret>` service (protected by constant-time token + loopback `Origin` verification) and forwards raw binary `WS /v1` frames with zero transcoding overhead.
2. **Zero-Exposure Loopback Security + E2EE Gateway Binary Streaming**:
   - On both local and paired remote computers, `simfarm` always binds exclusively to `--host 127.0.0.1` (never `0.0.0.0`).
   - Muqun Gateway's `simfarm_loopback_v1` capability verifies that `127.0.0.1:<port>/healthz` is a genuine `simfarm` server before proxying `/devices` or upgrading `/v1`, and relays raw binary frames over Muqun's authenticated, replay-protected AES-256-GCM binary WebSocket stream (`BinaryStreamServerCodec` / `BinaryStreamClientCodec`).
   - Also supports optional `SSH Local Port Forward (-L)` and `Direct HTTPS` transport overrides.
3. **Unified Agent MCP Tools (`mcp.ts` + `SKILL.md`)**:
   - Registers the `simfarm` MCP server (`scope: "tasks"`) in Muqun Gateway's Unified MCP Hub (`simfarm_status`, `simfarm_manage`, `simfarm_list_devices`, `simfarm_boot_device`, `simfarm_observe`, `simfarm_act`), enabling any Desktop or Mobile App AI agent to inspect screenshots and drive remote simulators—including automatic iOS landscape `frameRotation` coordinate mapping and WeChat `wx.showModal` dialog handling.
