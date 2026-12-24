import { expect, test } from "bun:test";
import { chmod, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer, type Server } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { createMockContext, validateView } from "@muqun/desktop/testing";

import { createFreefallPlugin } from "../index.ts";
import { createFreefallMcpServer } from "../mcp.ts";
import {
  DEFAULT_SETTINGS,
  validateActionLines,
  verifyTrustedExecutable,
} from "../runtime.ts";

async function startMockFreefallControlSocket(
  homeDir: string,
  port: number,
  handler: (req: Record<string, unknown>) => unknown,
): Promise<Server> {
  const ffDir = join(homeDir, ".freefall");
  await mkdir(ffDir, { recursive: true, mode: 0o700 });
  await chmod(ffDir, 0o700);
  const sockPath = join(ffDir, `control-${port}.sock`);

  const server = createServer((socket) => {
    let buf = "";
    socket.on("data", (chunk) => {
      buf += chunk.toString("utf8");
      const nl = buf.indexOf("\n");
      if (nl !== -1) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        try {
          const parsed = JSON.parse(line) as Record<string, unknown>;
          const out = handler(parsed);
          socket.end(JSON.stringify({ value: out }) + "\n");
        } catch (err) {
          const msg = err instanceof Error ? err.message : String(err);
          socket.end(JSON.stringify({ error: msg }) + "\n");
        }
      }
    });
  });

  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(sockPath, () => resolve());
  });
  return server;
}

test("verifyTrustedExecutable enforces absolute paths and rejects world-writable binaries", async () => {
  const root = await mkdtemp(join(tmpdir(), "muqun-ff-bin-"));
  try {
    expect(await verifyTrustedExecutable("freefall")).toBeNull();

    const safeBin = join(root, "freefall");
    await writeFile(safeBin, "#!/bin/sh\nexit 0\n", "utf8");
    await chmod(safeBin, 0o755);
    expect(await verifyTrustedExecutable(safeBin)).toBe(safeBin);

    if (process.platform !== "win32") {
      const unsafeBin = join(root, "world-writable-freefall");
      await writeFile(unsafeBin, "#!/bin/sh\nexit 0\n", "utf8");
      await chmod(unsafeBin, 0o777);
      expect(await verifyTrustedExecutable(unsafeBin)).toBeNull();
    }
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("validateActionLines rejects multiline or control-char injection and preserves valid commands", () => {
  expect(validateActionLines(['click 240 180', '  type "hello"  ', 'press Enter'])).toEqual([
    'click 240 180',
    'type "hello"',
    'press Enter',
  ]);
  expect(() => validateActionLines([])).toThrow();
  expect(() => validateActionLines(["click 10 20\npress Enter"])).toThrow();
  expect(() => validateActionLines(["type \u0000bad"])).toThrow();
});

test("Freefall MCP server exposes tools + computer-use skill and bridges control socket end-to-end", async () => {
  const root = await mkdtemp(join(tmpdir(), "muqun-ff-e2e-"));
  const homeDir = join(root, "home");
  const dataDir = join(root, "data");
  const binDir = join(homeDir, ".local", "bin");
  await mkdir(binDir, { recursive: true });
  await mkdir(dataDir, { recursive: true });

  const fakeBin = join(binDir, "freefall");
  await writeFile(fakeBin, "#!/bin/sh\nexit 0\n", "utf8");
  await chmod(fakeBin, 0o755);

  let currentMode = "background";
  const recordedOps: Array<Record<string, unknown>> = [];
  const server = await startMockFreefallControlSocket(
    homeDir,
    DEFAULT_SETTINGS.port,
    (req) => {
      recordedOps.push(req);
      switch (req.op) {
        case "tasks":
          return [{ id: 101, outcome: null }];
        case "observe":
          return {
            seq: 42,
            mode: currentMode,
            label: "Ready",
            jpeg: Buffer.from("fake-jpeg-bytes").toString("base64"),
          };
        case "act":
          return req.lines;
        case "set_mode":
          currentMode = String(req.mode);
          return { mode: currentMode };
        case "stop":
          return { stopped: true };
        default:
          throw new Error(`unexpected op ${String(req.op)}`);
      }
    },
  );

  try {
    const mcp = createFreefallMcpServer({ dataDir, home: homeDir, envPath: binDir });

    // 1. tools/list + skills/list + resources/read
    const toolsList = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 1,
      method: "tools/list",
    })) as { result: { tools: Array<{ name: string }> } };
    const toolNames = toolsList.result.tools.map((t) => t.name);
    expect(toolNames).toEqual([
      "freefall_status",
      "freefall_windows",
      "freefall_observe",
      "freefall_act",
      "freefall_point",
      "freefall_decide",
      "freefall_run_task",
      "freefall_task_status",
      "freefall_set_mode",
      "freefall_stop",
    ]);

    const skillsList = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 2,
      method: "skills/list",
    })) as { result: { skills: Array<{ uri: string; frontmatter: { name: string } }> } };
    expect(skillsList.result.skills[0]?.frontmatter.name).toBe("computer-use");

    const skillDoc = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 3,
      method: "resources/read",
      params: { uri: skillsList.result.skills[0]!.uri },
    })) as { result: { contents: Array<{ text: string }> } };
    expect(skillDoc.result.contents[0]?.text).toContain("freefall_observe");

    // 2. freefall_status
    const statusCall = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 4,
      method: "tools/call",
      params: { name: "freefall_status", arguments: {} },
    })) as { result: { structuredContent: Record<string, unknown> } };
    expect(statusCall.result.structuredContent).toMatchObject({
      binaryInstalled: true,
      binaryPath: fakeBin,
      running: true,
      hasFrame: true,
      activeMode: "background",
      activeTasks: 1,
    });

    // 3. freefall_observe returns both metadata JSON and image/jpeg ImageContent
    const obsCall = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 5,
      method: "tools/call",
      params: { name: "freefall_observe", arguments: {} },
    })) as {
      result: {
        content: Array<{ type: string; mimeType?: string; data?: string }>;
        structuredContent: Record<string, unknown>;
      };
    };
    expect(obsCall.result.structuredContent).toMatchObject({ seq: 42, mode: "background" });
    expect(obsCall.result.content[1]).toEqual({
      type: "image",
      mimeType: "image/jpeg",
      data: Buffer.from("fake-jpeg-bytes").toString("base64"),
    });

    // 4. freefall_act & freefall_point & freefall_set_mode
    const actCall = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 6,
      method: "tools/call",
      params: {
        name: "freefall_act",
        arguments: { lines: ["click 320 200", 'type "Muqun"'] },
      },
    })) as { result: { structuredContent: { executed: string[] } } };
    expect(actCall.result.structuredContent.executed).toEqual([
      "click 320 200",
      'type "Muqun"',
    ]);

    const modeCall = (await mcp.handleMessage({
      jsonrpc: "2.0",
      id: 7,
      method: "tools/call",
      params: { name: "freefall_set_mode", arguments: { mode: "guide" } },
    })) as { result: { structuredContent: { mode: string; appliedToRunningSession: boolean } } };
    expect(modeCall.result.structuredContent).toMatchObject({
      mode: "guide",
      appliedToRunningSession: true,
    });

    // 5. Native panel render & form save
    const uiPlugin = createFreefallPlugin({ dataDir, home: homeDir, envPath: binDir });
    const rendered = await uiPlugin("open", createMockContext({ locale: "zh-CN" }));
    validateView(rendered.view);
    expect(rendered.effects).toContainEqual({
      type: "statusBadge",
      badge: { text: "Freefall · Guide", tone: "accent" },
    });

    const saved = await uiPlugin(
      "save",
      createMockContext({
        locale: "en",
        form: {
          mode: "dry-run",
          autoStart: "true",
          maxWidth: "1600",
          privateApp: "Firefox",
          binaryPath: "",
        },
      }),
    );
    validateView(saved.view);
    expect(currentMode).toBe("dry-run");
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
    await rm(root, { recursive: true, force: true });
  }
});
