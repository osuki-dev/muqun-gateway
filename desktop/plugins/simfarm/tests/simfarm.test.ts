import { expect, test } from "bun:test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { createWebViewRpcClient } from "@muqun/desktop";
import { createMockContext, validateView } from "@muqun/desktop/testing";

import { createSimfarmPlugin, simfarmActions } from "../index.ts";
import { createSimfarmMcpServer } from "../mcp.ts";
import { startSimfarmPanelServer } from "../panel.ts";
import {
  CHANNEL,
  INPUT_KIND,
  KEY_PHASE,
  TOUCH_EDGE,
  TOUCH_PHASE,
  VIDEO_TAG,
  decodeFrame,
  detectTouchEdge,
  encodeControl,
  encodeEvent,
  encodeInput,
  encodeVideoFrame,
  hidUsageForKey,
  mapRawFramePointToDisplay,
  parseJpegDimensions,
  type SimfarmDevice,
} from "../protocol.ts";
import { simfarmPanelRpc } from "../rpc.ts";
import {
  DEFAULT_SETTINGS,
  SimfarmController,
  formatStartCommandPreview,
  isPrivateOrTailscaleIpLiteral,
  normalizeComputerList,
  resolveProvidersForPlatform,
  validateDirectUrl,
  validateSshHost,
} from "../runtime.ts";
import * as browserProto from "../web/protocol.js";

/** Build a minimal syntactically valid JPEG byte array with a custom SOF0 width x height. */
function makeSyntheticJpeg(width: number, height: number): Uint8Array {
  return new Uint8Array([
    0xff,
    0xd8, // SOI
    0xff,
    0xe0,
    0x00,
    0x10, // APP0 length 16
    0x4a,
    0x46,
    0x49,
    0x46,
    0x00,
    0x01,
    0x01,
    0x00,
    0x00,
    0x01,
    0x00,
    0x01,
    0x00,
    0x00,
    0xff,
    0xc0, // SOF0
    0x00,
    0x0b, // length 11
    0x08, // precision
    (height >> 8) & 0xff,
    height & 0xff,
    (width >> 8) & 0xff,
    width & 0xff,
    0x01,
    0x01,
    0x11,
    0x00,
    0xff,
    0xd9, // EOI
  ]);
}

interface RecordedSimfarmInput {
  readonly streamId: number;
  readonly kind: number;
  readonly raw: Uint8Array;
}

function startMockSimfarmAndGatewayBridge() {
  const sampleJpeg = makeSyntheticJpeg(640, 320); // Landscape raw portrait-rotated buffer (640x320)
  const recordedOps: Array<Record<string, unknown>> = [];
  const recordedInputs: RecordedSimfarmInput[] = [];
  let miniRunning = false;

  const miniDevices: SimfarmDevice[] = [
    {
      id: "ios:iphone-17-pro",
      kind: "ios",
      name: "iPhone 17 Pro",
      state: "shutdown",
      screen: {
        width: 640,
        height: 320,
        scale: 2,
        orientation: "landscape_left",
        frameRotation: 90,
      },
      capabilities: {
        video: ["h264", "jpeg"],
        touch: true,
        multitouch: true,
        keyboard: true,
        text: true,
        scroll: true,
        buttons: ["home", "lock", "volume_up", "volume_down"],
        rotate: true,
        edgeGesture: true,
        clipboard: false,
        ax: false,
        deeplink: true,
        mediaDrop: false,
        appearance: true,
        boot: true,
      },
    },
    {
      id: "wechat:shop-miniapp",
      kind: "wechat",
      name: "WeChat Shop MiniProgram",
      state: "booted",
      screen: {
        width: 375,
        height: 667,
        scale: 1,
        orientation: "portrait",
        frameRotation: 0,
      },
      capabilities: {
        video: ["h264", "jpeg"],
        touch: true,
        multitouch: false,
        keyboard: true,
        text: true,
        scroll: true,
        buttons: ["back", "home"],
        rotate: false,
        edgeGesture: false,
        clipboard: false,
        ax: false,
        deeplink: true,
        mediaDrop: false,
        appearance: false,
        boot: true,
      },
    },
  ];

  const bridgeToken = "test-bridge-secret-token";

  const server = Bun.serve<{ machine: string }>({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(req, srv) {
      const url = new URL(req.url);
      const auth = req.headers.get("authorization");
      if (auth !== `Bearer ${bridgeToken}`) {
        return Response.json({ error: "Unauthorized" }, { status: 401 });
      }

      if (req.method === "GET" && url.pathname === "/api/simfarm/computers") {
        return Response.json({
          computers: [
            {
              id: "local",
              name: "This Computer",
              isLocal: true,
              reachable: true,
              os: "linux",
            },
            {
              id: "srv-mini",
              name: "mini",
              isLocal: false,
              reachable: true,
              os: "macos",
              source: "gateway",
            },
          ],
        });
      }

      const simMatch = url.pathname.match(/^\/api\/simfarm\/(\d+)\/(status|devices|start|stop|ws)$/);
      if (!simMatch) {
        return new Response("Not Found", { status: 404 });
      }
      const port = Number(simMatch[1]);
      const op = simMatch[2]!;

      if (op === "ws") {
        const machine = url.searchParams.get("machine") ?? "local";
        if (machine === "srv-mini" && !miniRunning) {
          return Response.json({ error: "simfarm not running on mini" }, { status: 502 });
        }
        if (srv.upgrade(req, { data: { machine } })) return undefined;
        return new Response("Upgrade failed", { status: 400 });
      }

      if (req.method === "GET" && op === "status") {
        const machine = url.searchParams.get("machine") ?? "local";
        const isMini = machine === "srv-mini" || machine === "mini";
        const running = isMini ? miniRunning : true;
        return Response.json({
          ok: true,
          machine,
          port,
          os: isMini ? "macos" : "linux",
          supported_providers: isMini
            ? ["ios", "android", "wechat", "mock"]
            : ["android", "mock"],
          running,
          health: running
            ? {
                ok: true,
                uptime: 42,
                devices: miniDevices.length,
                booted: miniDevices.filter((d) => d.state === "booted").length,
                sessions: 0,
              }
            : null,
        });
      }

      if (req.method === "POST" && op === "start") {
        const body = (await req.json().catch(() => ({}))) as Record<string, unknown>;
        recordedOps.push({ httpOp: "start", ...body });
        miniRunning = true;
        return Response.json({
          ok: true,
          port,
          running: true,
          health: {
            ok: true,
            uptime: 1,
            devices: miniDevices.length,
            booted: miniDevices.filter((d) => d.state === "booted").length,
            sessions: 0,
          },
        });
      }

      if (req.method === "POST" && op === "stop") {
        const body = (await req.json().catch(() => ({}))) as Record<string, unknown>;
        recordedOps.push({ httpOp: "stop", ...body });
        miniRunning = false;
        return Response.json({ ok: true, port, running: false });
      }

      if (req.method === "GET" && op === "devices") {
        const bootedOnly = url.searchParams.get("booted") === "1";
        return Response.json({
          devices: bootedOnly
            ? miniDevices.filter((d) => d.state === "booted")
            : miniDevices,
        });
      }

      return new Response("Not Found", { status: 404 });
    },
    websocket: {
      open(ws) {
        ws.sendBinary(encodeEvent({ ev: "devices", devices: miniDevices }));
      },
      message(ws, msg) {
        if (typeof msg === "string") return;
        const bytes = msg instanceof Uint8Array ? msg : new Uint8Array(msg);
        const frame = decodeFrame(bytes);

        if (frame.channel === "input") {
          recordedInputs.push({
            streamId: frame.streamId,
            kind: frame.kind,
            raw: new Uint8Array(bytes),
          });
          return;
        }

        if (frame.channel === "control") {
          const req = frame.json;
          const id = Number(req.id);
          recordedOps.push(req);

          switch (req.op) {
            case "list":
              ws.sendBinary(encodeControl({ id, ok: true, devices: miniDevices }));
              break;
            case "boot": {
              const dev = miniDevices.find((d) => d.id === req.deviceId);
              if (!dev) {
                ws.sendBinary(encodeControl({ id, ok: false, error: "not found" }));
                break;
              }
              (dev as { state: string }).state = "booted";
              ws.sendBinary(encodeControl({ id, ok: true, result: { booted: true } }));
              ws.sendBinary(encodeEvent({ ev: "devices", devices: miniDevices }));
              break;
            }
            case "shutdown": {
              const dev = miniDevices.find((d) => d.id === req.deviceId);
              if (dev) (dev as { state: string }).state = "shutdown";
              ws.sendBinary(encodeControl({ id, ok: true, result: { shutdown: true } }));
              break;
            }
            case "attach": {
              const dev = miniDevices.find((d) => d.id === req.deviceId) ?? miniDevices[0]!;
              const codec = (req.codec as string | undefined) ?? "h264";
              const streamId = 0;
              ws.sendBinary(
                encodeControl({
                  id,
                  ok: true,
                  streamId,
                  codec,
                  device: dev,
                }),
              );
              if (dev.screen) {
                ws.sendBinary(
                  encodeEvent({
                    ev: "screen",
                    streamId,
                    ...dev.screen,
                  }),
                );
              }
              ws.sendBinary(
                encodeEvent({
                  ev: "foreground",
                  streamId,
                  bundleId: dev.kind === "wechat" ? "pages/shop/index" : "com.muqun.app",
                }),
              );
              if (dev.kind === "wechat") {
                ws.sendBinary(
                  encodeEvent({
                    ev: "dialog",
                    streamId,
                    open: true,
                    overlays: [
                      {
                        kind: "modal",
                        title: "Authorize Login",
                        content: "Allow profile access?",
                        buttons: [
                          { label: "Cancel", role: "cancel", index: 0 },
                          { label: "Allow", role: "confirm", index: 1 },
                        ],
                      },
                    ],
                  }),
                );
              }
              ws.sendBinary(
                encodeVideoFrame(
                  streamId,
                  codec === "jpeg" ? VIDEO_TAG.KEY : VIDEO_TAG.SEED,
                  sampleJpeg,
                ),
              );
              break;
            }
            case "detach":
              ws.sendBinary(encodeControl({ id, ok: true }));
              break;
            case "rotate":
              ws.sendBinary(encodeControl({ id, ok: true }));
              break;
            case "appearance":
              ws.sendBinary(
                encodeControl({ id, ok: true, result: { applied: req.mode } }),
              );
              break;
            case "launch":
              ws.sendBinary(
                encodeControl({ id, ok: true, result: { launched: req.target } }),
              );
              break;
            case "dialog":
              ws.sendBinary(
                encodeControl({
                  id,
                  ok: true,
                  result: {
                    open: true,
                    overlays: [{ kind: "modal", title: "Authorize Login" }],
                  },
                }),
              );
              break;
            case "dialogPress":
              ws.sendBinary(
                encodeControl({
                  id,
                  ok: true,
                  result: { pressed: String(req.which) },
                }),
              );
              break;
            default:
              ws.sendBinary(
                encodeControl({ id, ok: false, error: `unknown op ${String(req.op)}` }),
              );
          }
        }
      },
    },
  });

  return {
    bridgeUrl: `http://127.0.0.1:${server.port}`,
    bridgeToken,
    recordedOps,
    recordedInputs,
    miniDevices,
    stop: () => server.stop(true),
  };
}

test("Simfarm binary protocol v1 matches browser web/protocol.js byte-for-byte", () => {
  const ctrlTs = encodeControl({ id: 7, op: "attach", deviceId: "ios:1" });
  const ctrlJs = browserProto.encodeControl({ id: 7, op: "attach", deviceId: "ios:1" });
  expect(Array.from(ctrlTs)).toEqual(Array.from(ctrlJs));
  expect(decodeFrame(ctrlJs)).toEqual({
    channel: "control",
    json: { id: 7, op: "attach", deviceId: "ios:1" },
  });

  const touchMsg = {
    kind: "touch" as const,
    phase: TOUCH_PHASE.BEGIN,
    x: 0.25,
    y: 0.75,
    seq: 42,
    edge: TOUCH_EDGE.BOTTOM,
  };
  const touchTs = encodeInput(3, touchMsg);
  const touchJs = browserProto.encodeInput(3, touchMsg);
  expect(touchTs.byteLength).toBe(15);
  expect(Array.from(touchTs)).toEqual(Array.from(touchJs));
  expect(touchTs[0]).toBe(CHANNEL.INPUT);
  expect(touchTs[1]).toBe(3);
  expect(touchTs[2]).toBe(INPUT_KIND.TOUCH);

  const textTs = encodeInput(1, { kind: "text", text: "你好 Simfarm" });
  const textJs = browserProto.encodeInput(1, { kind: "text", text: "你好 Simfarm" });
  expect(Array.from(textTs)).toEqual(Array.from(textJs));

  const vid = encodeVideoFrame(2, VIDEO_TAG.KEY, new Uint8Array([0x00, 0x00, 0x01, 0x65]));
  const decodedVid = browserProto.decodeFrame(vid);
  expect(decodedVid.channel).toBe("video");
  expect(decodedVid.streamId).toBe(2);
  expect(decodedVid.tag).toBe(VIDEO_TAG.KEY);
  expect(Array.from(decodedVid.data)).toEqual([0x00, 0x00, 0x01, 0x65]);
});

test("JPEG dimension parser, iOS frameRotation coordinate mapping, and security validators work accurately", () => {
  expect(parseJpegDimensions(makeSyntheticJpeg(1206, 2622))).toEqual({
    width: 1206,
    height: 2622,
  });
  expect(parseJpegDimensions(new Uint8Array([1, 2, 3]))).toBeNull();

  // iOS landscape_left (frameRotation = 90 CW):
  // Raw portrait top-right (sx=1, sy=0) rotates 90 deg CW to upright bottom-right (x=1, y=1)
  const p90 = mapRawFramePointToDisplay(1, 0, 90);
  expect(p90.x).toBeCloseTo(1, 5);
  expect(p90.y).toBeCloseTo(1, 5);

  // iOS landscape_right (frameRotation = 270 CW):
  // Raw portrait bottom-left (sx=0, sy=1) rotates 270 deg CW to upright bottom-right (x=1, y=1)
  const p270 = mapRawFramePointToDisplay(0, 1, 270);
  expect(p270.x).toBeCloseTo(1, 5);
  expect(p270.y).toBeCloseTo(1, 5);

  expect(detectTouchEdge(0.5, 0.99, true, "auto")).toBe(TOUCH_EDGE.BOTTOM);
  expect(detectTouchEdge(0.5, 0.99, false, "auto")).toBe(TOUCH_EDGE.NONE);
  expect(hidUsageForKey("Enter")).toBe(0x28);
  expect(hidUsageForKey("KeyA")).toBe(0x04);

  expect(validateSshHost("ryu@mini.local")).toBe("ryu@mini.local");
  expect(() => validateSshHost("-oProxyCommand=evil")).toThrow();
  expect(() => validateSshHost("mini;rm -rf /")).toThrow();

  expect(validateDirectUrl("https://mini.tailnet.ts.net:8801/")).toBe(
    "https://mini.tailnet.ts.net:8801",
  );
  expect(validateDirectUrl("http://127.0.0.1:8801/")).toBe("http://127.0.0.1:8801");
  // Non-loopback plain HTTP disables WebCodecs VideoDecoder and must be rejected
  expect(() => validateDirectUrl("http://10.0.0.25:8801/")).toThrow();
  expect(() => validateDirectUrl("https://user:secret@mini.ts.net:8801/")).toThrow();

  expect(resolveProvidersForPlatform("auto", false, "macos")).toEqual([
    "ios",
    "android",
    "wechat",
  ]);
  expect(resolveProvidersForPlatform("auto", true, "linux")).toEqual([
    "android",
    "mock",
  ]);
});

test("Loopback WebView panel server enforces Origin + token security and proxies paired-computer binary WS /v1 frames", async () => {
  const root = await mkdtemp(join(tmpdir(), "muqun-simfarm-panel-"));
  const mockEnv = startMockSimfarmAndGatewayBridge();
  const panel = await startSimfarmPanelServer({
    dataDir: root,
    bridgeUrl: mockEnv.bridgeUrl,
    bridgeToken: mockEnv.bridgeToken,
  });

  try {
    expect(panel.viewerUrl.hostname).toBe("127.0.0.1");
    expect(panel.viewerUrl.hash).toContain(`muqun_token=${panel.token}`);

    // 1. Cross-origin request is blocked with 403
    const evilOriginResp = await fetch(`http://127.0.0.1:${panel.port}/__muqun_rpc`, {
      method: "POST",
      headers: {
        origin: "http://evil.example",
        authorization: `Bearer ${panel.token}`,
        "content-type": "application/json",
      },
      body: JSON.stringify({ method: "getState", params: null }),
    });
    expect(evilOriginResp.status).toBe(403);

    // 2. Unauthenticated /devices and /v1 upgrade are rejected with 401
    const unauthDevices = await fetch(`http://127.0.0.1:${panel.port}/devices`);
    expect(unauthDevices.status).toBe(401);
    const unauthWs = await fetch(`http://127.0.0.1:${panel.port}/v1`);
    expect(unauthWs.status).toBe(401);

    // 3. Static viewer bundle loads cleanly on 127.0.0.1 Secure Context
    const indexRes = await fetch(`http://127.0.0.1:${panel.port}/`);
    expect(indexRes.status).toBe(200);
    expect(await indexRes.text()).toContain('id="host-button"');

    // 4. Typed WebView RPC selects paired computer `srv-mini` and auto-starts remote Simfarm
    const rpcClient = createWebViewRpcClient(simfarmPanelRpc, {
      baseUrl: `http://127.0.0.1:${panel.port}`,
      token: panel.token,
    });
    const switched = await rpcClient.call("selectComputer", {
      machine: "srv-mini",
      autoStart: true,
    });
    expect(switched.selectedComputer.name).toBe("mini");
    expect(switched.running).toBe(true);

    // 5. Raw binary WS /v1 relay streams attach reply + SEED JPEG frame + binary touch input
    const ws = new WebSocket(
      `ws://127.0.0.1:${panel.port}/v1?token=${encodeURIComponent(panel.token)}`,
    );
    ws.binaryType = "arraybuffer";

    const receivedSeed = new Promise<Uint8Array>((resolve, reject) => {
      const timeout = setTimeout(() => reject(new Error("timed out waiting for SEED")), 5000);
      ws.addEventListener("open", () => {
        ws.send(encodeControl({ id: 99, op: "attach", deviceId: "wechat:shop-miniapp" }));
      });
      ws.addEventListener("message", (ev) => {
        if (!(ev.data instanceof ArrayBuffer)) return;
        const decoded = decodeFrame(new Uint8Array(ev.data));
        if (decoded.channel === "video" && decoded.tag === VIDEO_TAG.SEED) {
          clearTimeout(timeout);
          resolve(decoded.data);
        }
      });
    });

    const seedBytes = await receivedSeed;
    expect(parseJpegDimensions(seedBytes)).toEqual({ width: 640, height: 320 });

    ws.send(
      encodeInput(0, {
        kind: "touch",
        phase: TOUCH_PHASE.BEGIN,
        x: 0.5,
        y: 0.5,
        seq: 1,
        edge: 0,
      }),
    );
    await new Promise((r) => setTimeout(r, 40));
    expect(mockEnv.recordedInputs.some((i) => i.kind === INPUT_KIND.TOUCH)).toBe(true);
    ws.close();
  } finally {
    await panel.stop();
    await mockEnv.stop();
    await rm(root, { recursive: true, force: true });
  }
});

test("Simfarm MCP server & Desktop plugin views drive paired-computer simulators end-to-end", async () => {
  const root = await mkdtemp(join(tmpdir(), "muqun-simfarm-mcp-"));
  const mockEnv = startMockSimfarmAndGatewayBridge();

  try {
    const mcp = createSimfarmMcpServer({
      dataDir: root,
      bridgeUrl: mockEnv.bridgeUrl,
      bridgeToken: mockEnv.bridgeToken,
    });

    // 1. tools/list + SEP-2640 SKILL.md resource
    const toolsList = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 1,
      method: "tools/list",
    })) as { result: { tools: Array<{ name: string }> } };
    expect(toolsList.result.tools.map((t) => t.name)).toEqual([
      "simfarm_status",
      "simfarm_manage",
      "simfarm_list_devices",
      "simfarm_boot_device",
      "simfarm_observe",
      "simfarm_act",
    ]);

    const skillsList = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 2,
      method: "skills/list",
    })) as { result: { skills: Array<{ uri: string; frontmatter: { name: string } }> } };
    expect(skillsList.result.skills[0]?.frontmatter.name).toBe("simfarm");

    const skillDoc = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 3,
      method: "resources/read",
      params: { uri: skillsList.result.skills[0]!.uri },
    })) as { result: { contents: Array<{ text: string }> } };
    expect(skillDoc.result.contents[0]?.text).toContain("simfarm_observe");

    // 2. Select paired computer `srv-mini` & start remote Simfarm
    const manageRes = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 4,
      method: "tools/call",
      params: {
        name: "simfarm_manage",
        arguments: {
          action: "start",
          machine: "srv-mini",
          providers: "ios,wechat",
          includeMock: false,
        },
      },
    })) as { result: { structuredContent: { running: boolean; selectedComputer: { name: string } } } };
    expect(manageRes.result.structuredContent.running).toBe(true);
    expect(manageRes.result.structuredContent.selectedComputer.name).toBe("mini");

    // 3. Boot shut-down iOS Simulator on `mini`
    const bootRes = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 5,
      method: "tools/call",
      params: {
        name: "simfarm_boot_device",
        arguments: { deviceId: "iPhone 17 Pro" },
      },
    })) as { result: { structuredContent: { deviceId: string; action: string } } };
    expect(bootRes.result.structuredContent).toMatchObject({
      deviceId: "ios:iphone-17-pro",
      action: "boot",
    });

    // 4. Observe iOS Simulator (returns image/jpeg + 640x320 + frameRotation: 90)
    const obsRes = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 6,
      method: "tools/call",
      params: {
        name: "simfarm_observe",
        arguments: { deviceId: "ios:iphone-17-pro" },
      },
    })) as {
      result: {
        content: Array<{ type: string; mimeType?: string; data?: string }>;
        structuredContent: Record<string, unknown>;
      };
    };
    expect(obsRes.result.content[1]?.type).toBe("image");
    expect(obsRes.result.content[1]?.mimeType).toBe("image/jpeg");
    expect(obsRes.result.structuredContent).toMatchObject({
      computerName: "mini",
      foreground: "com.muqun.app",
      image: {
        width: 640,
        height: 320,
        frameRotation: 90,
      },
    });

    // 5. Act on rotated iOS Simulator using raw observed JPEG pixel coordinates (x=640, y=0 -> upright (1, 1))
    mockEnv.recordedInputs.length = 0;
    const actRes = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 7,
      method: "tools/call",
      params: {
        name: "simfarm_act",
        arguments: {
          deviceId: "ios:iphone-17-pro",
          actions: [
            { type: "tap", x: 640, y: 0 },
            { type: "text", text: "你好 Muqun" },
            { type: "button", button: "home" },
            { type: "appearance", mode: "dark" },
          ],
        },
      },
    })) as { result: { structuredContent: { executed: string[] } } };
    expect(actRes.result.structuredContent.executed).toEqual([
      "tap (1.000, 1.000)",
      "text (8 chars)",
      "button home",
      "appearance dark",
    ]);

    const firstTouch = mockEnv.recordedInputs.find((i) => i.kind === INPUT_KIND.TOUCH)!;
    const dv = new DataView(
      firstTouch.raw.buffer,
      firstTouch.raw.byteOffset,
      firstTouch.raw.byteLength,
    );
    expect(dv.getFloat32(4)).toBeCloseTo(1.0, 4);
    expect(dv.getFloat32(8)).toBeCloseTo(1.0, 4);

    // Verify WeChat dialog observation & dialog_press
    const wxObs = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 8,
      method: "tools/call",
      params: {
        name: "simfarm_observe",
        arguments: { deviceId: "wechat:shop-miniapp" },
      },
    })) as { result: { structuredContent: { dialog?: { open: boolean } } } };
    expect(wxObs.result.structuredContent.dialog?.open).toBe(true);

    const wxPress = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 9,
      method: "tools/call",
      params: {
        name: "simfarm_act",
        arguments: {
          deviceId: "wechat:shop-miniapp",
          actions: [{ type: "dialog_press", which: "confirm" }],
        },
      },
    })) as { result: { structuredContent: { executed: string[] } } };
    expect(wxPress.result.structuredContent.executed).toEqual(["dialog_press confirm"]);

    // 6. Desktop Plugin UI: WebView mode (`webviewEntry: true`) + Native control/preview fallback (`webviewEntry: false`)
    const plugin = createSimfarmPlugin({
      dataDir: root,
      bridgeUrl: mockEnv.bridgeUrl,
      bridgeToken: mockEnv.bridgeToken,
    });

    const webviewRendered = await plugin(
      "open",
      createMockContext({
        capabilities: {
          webviewEntry: true,
          nativeLayout: true,
          nativePresentation: true,
          nativeImages: true,
          fillLayout: true,
          markdownAnchors: true,
          nativeSelect: true,
        },
      }),
    );
    validateView(webviewRendered.view);
    expect(webviewRendered.view).toEqual({ type: "webview", entry: "panel.ts" });

    const nativeRendered = await plugin(
      simfarmActions.previewDevice({ deviceId: "wechat:shop-miniapp" }),
      createMockContext({
        locale: "en-US",
        capabilities: {
          webviewEntry: false,
          nativeLayout: true,
          nativePresentation: true,
          nativeImages: true,
          fillLayout: true,
          markdownAnchors: true,
          nativeSelect: true,
        },
      }),
    );
    validateView(nativeRendered.view);
    expect(nativeRendered.effects).toContainEqual({
      type: "statusBadge",
      badge: { text: "Simfarm · mini", tone: "success" },
    });
  } finally {
    await mockEnv.stop();
    await rm(root, { recursive: true, force: true });
  }
});

test("Computer normalization deduplicates raw UUIDs, smart-defaults offline UUIDs to local, and computes target-OS providers without mock by default", async () => {
  expect(DEFAULT_SETTINGS.includeMock).toBe(false);

  expect(isPrivateOrTailscaleIpLiteral("127.0.0.1")).toBe(true);
  expect(isPrivateOrTailscaleIpLiteral("10.0.0.25")).toBe(true);
  expect(isPrivateOrTailscaleIpLiteral("172.20.1.5")).toBe(true);
  expect(isPrivateOrTailscaleIpLiteral("192.168.1.8")).toBe(true);
  expect(isPrivateOrTailscaleIpLiteral("100.84.12.9")).toBe(true);
  expect(isPrivateOrTailscaleIpLiteral("fd7a:115c:a1e0::1")).toBe(true);
  expect(isPrivateOrTailscaleIpLiteral("8.8.8.8")).toBe(false);
  expect(isPrivateOrTailscaleIpLiteral("100.128.0.1")).toBe(false);

  const normalized = normalizeComputerList([
    {
      id: "8a91ab04-10a5-48df-944c-b2ca15ee2442",
      name: "8a91ab04-10a5-48df-944c-b2ca15ee2442",
      online: false,
      url: "http://10.0.0.25:23847",
    },
    {
      server_id: "8a91ab04-10a5-48df-944c-b2ca15ee2442",
      name: "mini",
      reachable: true,
      os: "darwin",
      url: "http://10.0.0.25:23847",
    },
    // Dead nameless loopback orphan -> filtered out
    {
      id: "f47ac10b-58cc-4372-a567-0e02b2c3d479",
      name: "f47ac10b-58cc-4372-a567-0e02b2c3d479",
      online: false,
      url: "http://127.0.0.1:59999",
    },
    // Offline named computer -> sorted below online peers
    {
      id: "srv-studio",
      name: "Mac Studio",
      online: false,
      os: "macos",
      url: "http://10.0.0.99:23847",
    },
  ]);

  expect(normalized.map((c) => c.name)).toEqual(["This Computer", "mini", "Mac Studio"]);
  expect(normalized[1]?.online).toBe(true);
  expect(normalized[1]?.os).toBe("macos");
  expect(normalized[1]?.host).toBe("10.0.0.25");
  expect(normalized[2]?.online).toBe(false);

  // Target-OS CLI preview never leaks local Linux `android,mock` onto a macOS peer
  const macPreview = formatStartCommandPreview(DEFAULT_SETTINGS, "macos", {
    bindHost: "10.0.0.25",
    isLocal: false,
  });
  expect(macPreview).toBe(
    "npx simfarm --host 10.0.0.25 --port 8801 --providers ios,android,wechat",
  );

  // Smart default: when persisted `machine` is an offline UUID, initial inspectState() & panel getState() fall back to `This Computer` (`local`)
  const root = await mkdtemp(join(tmpdir(), "muqun-simfarm-smart-default-"));
  const bridgeToken = "tok-smart";
  const bridgeSrv = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(req) {
      const url = new URL(req.url);
      if (url.pathname === "/api/simfarm/computers") {
        return Response.json({
          computers: [
            { id: "local", name: "This Computer", isLocal: true, online: true, os: "linux" },
            {
              id: "8a91ab04-10a5-48df-944c-b2ca15ee2442",
              name: "Mac Studio",
              isLocal: false,
              online: false,
              os: "macos",
              host: "10.0.0.99",
            },
          ],
        });
      }
      return Response.json({
        ok: true,
        machine: "local",
        os: "linux",
        port: 8801,
        running: false,
        health: null,
      });
    },
  });

  try {
    const ctrl = new SimfarmController({
      dataDir: root,
      bridgeUrl: `http://127.0.0.1:${bridgeSrv.port}`,
      bridgeToken,
    });
    await ctrl.updateSettings({
      machine: "8a91ab04-10a5-48df-944c-b2ca15ee2442",
      autoStart: false,
    });
    const state = await ctrl.inspectState();
    expect(state.selectedComputer.isLocal).toBe(true);
    expect(state.selectedComputer.id).toBe("local");
    expect(state.selectedComputer.name).toBe("This Computer");
  } finally {
    await bridgeSrv.stop(true);
    await rm(root, { recursive: true, force: true });
  }
});

test("Tier 3 zero-upgrade fallback streams directly from private-network simfarm to 127.0.0.1 Secure Context panel", async () => {
  const root = await mkdtemp(join(tmpdir(), "muqun-simfarm-tier3-"));
  const sampleJpeg = makeSyntheticJpeg(390, 844);

  // Simulated remote `simfarm --host 127.0.0.1 --port <ephemeral>` started via Tier 3 peer command
  const remoteSim = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    fetch(req, srv) {
      const u = new URL(req.url);
      if (u.pathname === "/healthz") {
        return Response.json({ ok: true, uptime: 3, devices: 1, booted: 1, sessions: 0 });
      }
      if (u.pathname === "/devices") {
        return Response.json({
          devices: [
            {
              id: "ios:mini-direct",
              kind: "ios",
              name: "iPhone 17 Pro (mini)",
              state: "booted",
              capabilities: {
                video: ["h264", "jpeg"],
                touch: true,
                multitouch: true,
                keyboard: true,
                text: true,
                scroll: true,
                buttons: ["home"],
                rotate: true,
                edgeGesture: true,
                clipboard: false,
                ax: false,
                deeplink: true,
                mediaDrop: false,
                appearance: true,
                boot: true,
              },
            },
          ],
        });
      }
      if (u.pathname === "/v1") {
        if (srv.upgrade(req)) return undefined;
      }
      return new Response("Not Found", { status: 404 });
    },
    websocket: {
      open(ws) {
        ws.sendBinary(
          encodeEvent({
            ev: "devices",
            devices: [{ id: "ios:mini-direct", kind: "ios", name: "iPhone 17 Pro (mini)", state: "booted" }],
          }),
        );
      },
      message(ws, msg) {
        if (typeof msg === "string") return;
        const frame = decodeFrame(new Uint8Array(msg));
        if (frame.channel === "control" && frame.json.op === "attach") {
          ws.sendBinary(
            encodeControl({
              id: frame.json.id,
              ok: true,
              streamId: 0,
              codec: "h264",
              device: { id: "ios:mini-direct", kind: "ios", name: "iPhone 17 Pro (mini)", state: "booted" },
            }),
          );
          ws.sendBinary(encodeVideoFrame(0, VIDEO_TAG.SEED, sampleJpeg));
        }
      },
    },
  });

  const bridgeToken = "tier3-bridge-token";
  let startedOnMini = false;
  const bridge = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(req) {
      const u = new URL(req.url);
      if (u.pathname === "/api/simfarm/computers") {
        return Response.json({
          computers: [
            { id: "local", name: "This Computer", isLocal: true, online: true, os: "linux" },
            {
              id: "8a91ab04-10a5-48df-944c-b2ca15ee2442",
              name: "mini",
              isLocal: false,
              online: true,
              os: "macos",
              host: "127.0.0.1",
              capabilities: [], // Legacy Gateway without simfarm_loopback_v1!
              privateNetwork: true,
            },
          ],
        });
      }
      if (u.pathname.endsWith("/status")) {
        return Response.json({
          ok: true,
          machine: "mini",
          os: "macos",
          port: remoteSim.port,
          running: startedOnMini,
          transport_tier: "peer_exec_lan",
          bind_host: "127.0.0.1",
          upstream_http: `http://127.0.0.1:${remoteSim.port}`,
          upstream_ws: `ws://127.0.0.1:${remoteSim.port}/v1`,
          health: startedOnMini
            ? { ok: true, uptime: 3, devices: 1, booted: 1, sessions: 0 }
            : null,
        });
      }
      if (u.pathname.endsWith("/start")) {
        startedOnMini = true;
        return Response.json({
          ok: true,
          machine: "mini",
          os: "macos",
          port: remoteSim.port,
          providers: ["ios", "android", "wechat"],
          transport_tier: "peer_exec_lan",
          bind_host: "127.0.0.1",
          upstream_http: `http://127.0.0.1:${remoteSim.port}`,
          upstream_ws: `ws://127.0.0.1:${remoteSim.port}/v1`,
        });
      }
      return new Response("Not Found", { status: 404 });
    },
  });

  const panel = await startSimfarmPanelServer({
    dataDir: root,
    bridgeUrl: `http://127.0.0.1:${bridge.port}`,
    bridgeToken,
  });

  try {
    await panel.controller.updateSettings({ port: remoteSim.port });

    // Verify stylesheet keeps html/body/stage transparent for Muqun Desktop glass
    const cssText = await (await fetch(`http://127.0.0.1:${panel.port}/style.css`)).text();
    expect(cssText).toContain("background: transparent !important;");

    const rpcClient = createWebViewRpcClient(simfarmPanelRpc, {
      baseUrl: `http://127.0.0.1:${panel.port}`,
      token: panel.token,
    });
    const state = await rpcClient.call("selectComputer", {
      machine: "8a91ab04-10a5-48df-944c-b2ca15ee2442",
      autoStart: true,
    });
    expect(state.selectedComputer.name).toBe("mini");
    expect(state.upgradeRequired).toBeUndefined();
    expect(state.canStart).toBe(true);
    expect(state.transportTier).toBe("peer_exec_lan");
    expect(state.running).toBe(true);

    // Panel's `ws://127.0.0.1:<panel.port>/v1` connects directly upstream to `ws://127.0.0.1:<remoteSim.port>/v1`
    const ws = new WebSocket(
      `ws://127.0.0.1:${panel.port}/v1?token=${encodeURIComponent(panel.token)}`,
    );
    ws.binaryType = "arraybuffer";
    const gotSeed = new Promise<Uint8Array>((resolve, reject) => {
      const t = setTimeout(() => reject(new Error("timeout waiting for Tier 3 SEED")), 5000);
      ws.addEventListener("open", () => {
        ws.send(encodeControl({ id: 1, op: "attach", deviceId: "ios:mini-direct" }));
      });
      ws.addEventListener("message", (ev) => {
        if (!(ev.data instanceof ArrayBuffer)) return;
        const decoded = decodeFrame(new Uint8Array(ev.data));
        if (decoded.channel === "video" && decoded.tag === VIDEO_TAG.SEED) {
          clearTimeout(t);
          resolve(decoded.data);
        }
      });
    });
    const seed = await gotSeed;
    expect(parseJpegDimensions(seed)).toEqual({ width: 390, height: 844 });
    ws.close();
  } finally {
    await panel.stop();
    await bridge.stop(true);
    await remoteSim.stop(true);
    await rm(root, { recursive: true, force: true });
  }
});
