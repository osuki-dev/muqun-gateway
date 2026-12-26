import { spawn } from "node:child_process";
import { timingSafeEqual } from "node:crypto";
import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { createWebViewRpcServer, runWebViewService } from "@muqun/desktop";

import { simfarmPanelRpc } from "./rpc.ts";
import { SimfarmController, type SimfarmRuntimeOptions } from "./runtime.ts";

const PLUGIN_DIR = dirname(fileURLToPath(import.meta.url));
const WEB_DIR = join(PLUGIN_DIR, "web");

interface WsClientData {
  upstream: WebSocket | null;
  cleanup: (() => void) | undefined;
  queue: Uint8Array<ArrayBuffer>[];
  closed: boolean;
}

function safeTokenMatch(expected: string, actual: string): boolean {
  const a = Buffer.from(expected, "utf8");
  const b = Buffer.from(actual, "utf8");
  return a.length === b.length && timingSafeEqual(a, b);
}

function openUrlInSystemBrowser(url: string): boolean {
  try {
    if (process.platform === "darwin") {
      const p = spawn("open", [url], { detached: true, stdio: "ignore" });
      p.unref();
      return true;
    }
    if (process.platform === "win32") {
      const p = spawn("cmd", ["/c", "start", "", url], {
        detached: true,
        stdio: "ignore",
      });
      p.unref();
      return true;
    }
    const p = spawn("xdg-open", [url], { detached: true, stdio: "ignore" });
    p.unref();
    return true;
  } catch {
    return false;
  }
}

export interface RunningSimfarmPanelServer {
  readonly port: number;
  readonly token: string;
  readonly viewerUrl: URL;
  readonly controller: SimfarmController;
  stop(): Promise<void>;
}

export async function startSimfarmPanelServer(
  options: SimfarmRuntimeOptions & { token?: string } = {},
): Promise<RunningSimfarmPanelServer> {
  const controller = new SimfarmController(options);
  const [indexHtml, styleCss, appJs, protocolJs] = await Promise.all([
    readFile(join(WEB_DIR, "index.html"), "utf8"),
    readFile(join(WEB_DIR, "style.css"), "utf8"),
    readFile(join(WEB_DIR, "app.js"), "utf8"),
    readFile(join(WEB_DIR, "protocol.js"), "utf8"),
  ]);

  let viewerUrlStr = "";
  const activeDownstreams = new Set<Bun.ServerWebSocket<WsClientData>>();

  const dropAllUpstreamStreams = () => {
    for (const client of activeDownstreams) {
      client.data.closed = true;
      try {
        client.data.upstream?.close();
      } catch {}
      client.data.cleanup?.();
      try {
        client.close(1012, "target changed");
      } catch {}
    }
    activeDownstreams.clear();
  };

  const rpc = createWebViewRpcServer(
    simfarmPanelRpc,
    {
      async getState() {
        const saved = await controller.getSettings();
        let current = await controller.inspectState(undefined, viewerUrlStr);
        if (
          saved.machine !== "local" &&
          saved.machine !== "self" &&
          current.selectedComputer.isLocal
        ) {
          await controller.updateSettings({ machine: "local" });
          current = await controller.inspectState("local", viewerUrlStr);
        }
        if (
          !current.running &&
          current.settings.autoStart &&
          current.canStart !== false &&
          !current.upgradeRequired
        ) {
          try {
            return await controller.startDaemon({
              machine: current.selectedComputer.id,
              localViewerUrl: viewerUrlStr,
            });
          } catch {
            return current;
          }
        }
        return current;
      },
      async selectComputer({ machine, autoStart }) {
        await controller.updateSettings({ machine });
        dropAllUpstreamStreams();
        let next = await controller.inspectState(machine, viewerUrlStr);
        if (
          !next.running &&
          (autoStart ?? next.settings.autoStart) &&
          next.canStart !== false &&
          !next.upgradeRequired
        ) {
          try {
            next = await controller.startDaemon({
              machine,
              localViewerUrl: viewerUrlStr,
            });
          } catch {}
        }
        return next;
      },
      async startDaemon(params) {
        dropAllUpstreamStreams();
        return controller.startDaemon({
          ...(params?.providers !== undefined ? { providers: params.providers } : {}),
          ...(params?.includeMock !== undefined ? { includeMock: params.includeMock } : {}),
          localViewerUrl: viewerUrlStr,
        });
      },
      async stopDaemon() {
        dropAllUpstreamStreams();
        return controller.stopDaemon({ localViewerUrl: viewerUrlStr });
      },
      async restartDaemon() {
        dropAllUpstreamStreams();
        return controller.restartDaemon(viewerUrlStr);
      },
      async updateSettings(patch) {
        await controller.updateSettings(patch);
        dropAllUpstreamStreams();
        return controller.inspectState(undefined, viewerUrlStr);
      },
      async openExternalBrowser() {
        const opened = openUrlInSystemBrowser(viewerUrlStr);
        return { opened, url: viewerUrlStr };
      },
    },
    options.token ? { token: options.token } : undefined,
  );

  const securityHeaders: Record<string, string> = {
    "cache-control": "no-store",
    "x-content-type-options": "nosniff",
    "cross-origin-resource-policy": "same-origin",
  };

  const server = Bun.serve<WsClientData>({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(req, srv) {
      const url = new URL(req.url);
      const expectedOrigin = `http://127.0.0.1:${srv.port}`;
      const origin = req.headers.get("origin");
      if (origin && origin !== expectedOrigin) {
        return new Response("Forbidden origin", { status: 403 });
      }

      const rpcResp = await rpc.handle(req);
      if (rpcResp) return rpcResp;

      if (url.pathname === "/v1") {
        const token = url.searchParams.get("token") ?? "";
        if (!safeTokenMatch(rpc.token, token)) {
          return new Response("Unauthorized", { status: 401 });
        }
        const upgraded = srv.upgrade(req, {
          data: {
            upstream: null,
            cleanup: undefined,
            queue: [],
            closed: false,
          },
        });
        if (upgraded) return undefined;
        return new Response("WebSocket upgrade failed", { status: 400 });
      }

      if (req.method === "GET") {
        switch (url.pathname) {
          case "/":
          case "/index.html":
            return new Response(indexHtml, {
              headers: {
                ...securityHeaders,
                "content-type": "text/html; charset=utf-8",
              },
            });
          case "/style.css":
            return new Response(styleCss, {
              headers: {
                ...securityHeaders,
                "content-type": "text/css; charset=utf-8",
              },
            });
          case "/app.js":
            return new Response(appJs, {
              headers: {
                ...securityHeaders,
                "content-type": "text/javascript; charset=utf-8",
              },
            });
          case "/protocol.js":
            return new Response(protocolJs, {
              headers: {
                ...securityHeaders,
                "content-type": "text/javascript; charset=utf-8",
              },
            });
          case "/healthz": {
            const auth =
              (req.headers.get("authorization") ?? "").replace(/^Bearer\s+/i, "") ||
              (url.searchParams.get("token") ?? "");
            if (!safeTokenMatch(rpc.token, auth)) {
              return Response.json({ ok: false, error: "Unauthorized" }, { status: 401 });
            }
            const state = await controller.inspectState();
            return Response.json(
              state.health ?? {
                ok: state.running,
                uptime: 0,
                devices: 0,
                booted: 0,
                sessions: 0,
              },
              { headers: securityHeaders },
            );
          }
          case "/devices": {
            const auth =
              (req.headers.get("authorization") ?? "").replace(/^Bearer\s+/i, "") ||
              (url.searchParams.get("token") ?? "");
            if (!safeTokenMatch(rpc.token, auth)) {
              return Response.json({ ok: false, error: "Unauthorized" }, { status: 401 });
            }
            const bootedOnly = url.searchParams.get("booted") === "1";
            const devices = await controller.listDevices({ bootedOnly });
            return Response.json({ devices }, { headers: securityHeaders });
          }
        }
      }

      return new Response("Not Found", { status: 404 });
    },
    websocket: {
      maxPayloadLength: 16 * 1024 * 1024,
      open(ws) {
        activeDownstreams.add(ws);
        void (async () => {
          try {
            const spec = await controller.resolveUpstreamWebSocket();
            if (ws.data.closed) {
              spec.cleanup?.();
              return;
            }
            ws.data.cleanup = spec.cleanup;
            const upstream =
              Object.keys(spec.headers).length > 0
                ? new WebSocket(spec.wsUrl, {
                    headers: spec.headers,
                  } as unknown as string[])
                : new WebSocket(spec.wsUrl);
            upstream.binaryType = "arraybuffer";
            ws.data.upstream = upstream;

            upstream.addEventListener("open", () => {
              if (ws.data.closed) {
                try {
                  upstream.close();
                } catch {}
                return;
              }
              for (const queued of ws.data.queue.splice(0)) {
                upstream.send(queued);
              }
            });

            upstream.addEventListener("message", (ev) => {
              if (ws.data.closed) return;
              if (ev.data instanceof ArrayBuffer) {
                ws.sendBinary(new Uint8Array(ev.data));
              } else if (ArrayBuffer.isView(ev.data)) {
                ws.sendBinary(
                  new Uint8Array(ev.data.buffer, ev.data.byteOffset, ev.data.byteLength),
                );
              }
            });

            const closeBoth = () => {
              if (ws.data.closed) return;
              ws.data.closed = true;
              ws.data.cleanup?.();
              ws.data.cleanup = undefined;
              try {
                ws.close();
              } catch {}
            };

            upstream.addEventListener("close", closeBoth);
            upstream.addEventListener("error", closeBoth);
          } catch {
            ws.data.closed = true;
            try {
              ws.close(1011, "upstream unavailable");
            } catch {}
          }
        })();
      },
      message(ws, message) {
        if (ws.data.closed || typeof message === "string") return;
        const copy = new Uint8Array(message);
        const upstream = ws.data.upstream;
        if (upstream && upstream.readyState === WebSocket.OPEN) {
          upstream.send(copy);
        } else if (ws.data.queue.length < 128) {
          ws.data.queue.push(copy);
        }
      },
      close(ws) {
        activeDownstreams.delete(ws);
        ws.data.closed = true;
        try {
          ws.data.upstream?.close();
        } catch {}
        ws.data.upstream = null;
        ws.data.cleanup?.();
        ws.data.cleanup = undefined;
        ws.data.queue.length = 0;
      },
    },
  });

  const port = server.port ?? 0;
  const viewerUrl = rpc.withUrlToken(`http://127.0.0.1:${port}/`);
  viewerUrlStr = viewerUrl.href;

  return {
    port,
    token: rpc.token,
    viewerUrl,
    controller,
    async stop() {
      dropAllUpstreamStreams();
      controller.closeTunnel();
      await server.stop(true);
    },
  };
}

if (import.meta.main) {
  await runWebViewService(async (ctx) => {
    const srv = await startSimfarmPanelServer();
    ctx.onClose(async () => {
      await srv.stop();
    });
    return srv.viewerUrl;
  });
}
