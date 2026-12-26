import { expect, test } from "bun:test";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  Badge,
  Button,
  CodeBlock,
  Column,
  Divider,
  EmptyState,
  Heading,
  Image,
  KeyValue,
  LinkButton,
  Row,
  Text,
  action,
  createGatewayBridgeClient,
  createPluginRouter,
  createPluginStore,
  createWebViewRpcServer,
  defineActions,
  defineCommand,
  defineForm,
  defineMcpServer,
  defineNotificationPoller,
  definePlugin,
  definePluginWorker,
  effect,
  field,
  runCommand,
  runNotificationPoller,
  writePluginMedia,
} from "../index.ts";
import { definePackageManifest, definePluginManifest } from "../manifest.ts";
import { createMockContext, renderTestPlugin, validateView } from "../testing.ts";
import { MUQUN_CSS_VARS, createWebViewRpcClient, defineWebViewRpc, muqunCssVar } from "../webview-context.ts";

test("definePackageManifest preserves literal permissions and narrows PluginContext and ViewEffects", async () => {
  const readonlyManifest = definePackageManifest({
    name: "pr-radar",
    version: "0.2.0",
    main: "src/main.ts",
    muqun: {
      displayName: "PR Radar",
      surfaces: ["drawer", "page", "modal"],
      commands: [
        { id: "radar.open", title: "Open PR Radar", shortcut: "Ctrl+Shift+R", target: { surface: "drawer" } },
      ],
      contributes: {
        composerTools: [{ id: "insert-pr", label: "Attach PR", surface: "modal", action: "pick-pr" }],
        sessionActions: [{ id: "session-prs", label: "PRs" }],
        toolCardActions: [{ id: "inspect-diff", label: "Inspect in Radar", action: "inspect-diff" }],
        statusBadge: { label: "2 PRs", surface: "drawer" },
      },
    },
  });

  // Verify compile-time rejection of appendDraft when "composer.draft.append" is omitted:
  if (false) {
    definePlugin<typeof readonlyManifest>(() => ({
      view: Text({ text: "nope" }),
      effects: [
        // @ts-expect-error appendDraft requires "composer.draft.append" permission
        effect.appendDraft("blocked at compile time"),
      ],
    }));
  }

  const readOnlyPlugin = definePlugin<typeof readonlyManifest>((_action, ctx) => {
    // @ts-expect-error gateway bridge is not available without "gateway.bridge" permission
    void ctx.gateway;
    return {
      view: Heading({ text: ctx.locale, tone: "danger", level: 2 }),
      effects: [
        effect.toast({ title: "Loaded", level: "success" }),
        effect.copyText("copied"),
      ],
    };
  });

  const res = await renderTestPlugin(readOnlyPlugin);
  expect(res.view).toEqual({ type: "heading", text: "en", tone: "danger", level: 2 });
  expect(res.effects?.length).toBe(2);

  const privilegedManifest = definePackageManifest({
    name: "orchestrator-helper",
    version: "1.0.0",
    main: "index.ts",
    muqun: {
      permissions: ["composer.draft.append", "gateway.bridge"],
    },
  });

  const privilegedPlugin = definePlugin<typeof privilegedManifest>((_action, ctx) => {
    const hasBridge = Boolean(ctx.gateway);
    return {
      view: Text({ text: String(hasBridge) }),
      effects: [
        effect.appendDraft("Added review notes"),
        effect.prefillNewSession({ prompt: "Fix failing checks", title: "CI Fix" }),
      ],
    };
  });

  const privRes = await renderTestPlugin(privilegedPlugin);
  expect(privRes.effects).toEqual([
    { type: "appendDraft", text: "Added review notes" },
    { type: "prefillNewSession", prompt: "Fix failing checks", title: "CI Fix" },
  ]);
});

test("definePackageManifest and definePluginManifest reject invalid declarations", () => {
  expect(() =>
    definePackageManifest({
      name: "bad-path",
      version: "1.0.0",
      main: "../escape.ts",
      muqun: {},
    }),
  ).toThrow();

  expect(() =>
    definePackageManifest({
      name: "dup-cmd",
      version: "1.0.0",
      main: "main.ts",
      muqun: {
        commands: [
          { id: "same", title: "First" },
          { id: "same", title: "Second" },
        ],
      },
    }),
  ).toThrow();

  expect(
    definePluginManifest({
      id: "valid-standalone",
      name: "Standalone",
      version: "1.0.0",
      surfaces: ["tile", "modal"],
      permissions: ["composer.draft.append"],
    }).id,
  ).toBe("valid-standalone");
});

test("defineActions and createPluginRouter provide end-to-end typed routing", async () => {
  const routes = defineActions({
    open: action.void(),
    filter: action.json<{ state: "open" | "merged"; page: number }>(),
    inspectPr: action.json<{ number: number; repo: string }>(),
  });

  expect(String(routes.open())).toBe("open");
  const inspectToken = routes.inspectPr({ number: 42, repo: "muqun/desktop" });
  expect(routes.match(inspectToken)).toEqual({
    name: "inspectPr",
    payload: { number: 42, repo: "muqun/desktop" },
  });

  const router = createPluginRouter(
    routes,
    {
      open: () =>
        Column({
          key: "root",
          children: [
            Button({ label: "Filter", action: routes.filter({ state: "merged", page: 2 }) }),
            LinkButton({ label: "Source", file: "src/main.rs", line: 18 }),
          ],
        }),
      filter: ({ state, page }) =>
        KeyValue({
          items: [
            { label: "State", value: state, tone: "accent" },
            { label: "Page", value: String(page), mono: true },
          ],
        }),
      inspectPr: ({ number, repo }, ctx) =>
        Column({
          children: [
            Heading({ text: `${repo}#${number}` }),
            Divider({ tone: "muted" }),
            CodeBlock({ code: `gh pr checkout ${number}`, language: "sh", maxHeight: 160 }),
            Badge({ text: ctx.workspace?.git?.branch ?? "detached", tone: "info" }),
          ],
        }),
    },
    {
      fallback: (unknownAction) => EmptyState({ title: `Unknown: ${unknownAction}` }),
    },
  );

  const openRes = await renderTestPlugin(router, routes.open());
  expect(openRes.view.type).toBe("column");

  const filterRes = await renderTestPlugin(router, routes.filter({ state: "merged", page: 2 }));
  expect(filterRes.view).toEqual({
    type: "keyvalue",
    items: [
      { label: "State", value: "merged", tone: "accent" },
      { label: "Page", value: "2", mono: true },
    ],
  });

  const prRes = await renderTestPlugin(router, inspectToken, {
    workspace: {
      path: "/work/repo",
      computer: "mini",
      isRemote: true,
      git: {
        branch: "feat/sdk",
        isWorktree: false,
        ahead: 1,
        behind: 0,
        detached: false,
        changedFiles: 3,
      },
    },
  });
  expect(prRes.view.type).toBe("column");

  const fallbackRes = await renderTestPlugin(router, "legacy:raw");
  expect(fallbackRes.view).toEqual({ type: "emptystate", title: "Unknown: legacy:raw" });
});

test("defineForm binds TextField, CheckboxField, and SelectField to strongly-typed parsed values", () => {
  const prefsForm = defineForm("savePrefs", {
    query: field.text({ label: "Search", default: "is:open", placeholder: "Filter query" }),
    includeDrafts: field.checkbox({ label: "Include drafts", default: false }),
    sort: field.select({
      label: "Sort by",
      options: [
        { value: "updated", label: "Recently updated" },
        { value: "created", label: "Newest" },
      ] as const,
      default: "updated",
    }),
  });

  const formNode = prefsForm.render({
    submitLabel: "Apply",
    values: { includeDrafts: true, sort: "created" },
  });
  expect(validateView(formNode).ok).toBe(true);
  expect(formNode.children).toEqual([
    { type: "textfield", name: "query", label: "Search", value: "is:open", placeholder: "Filter query" },
    { type: "checkboxfield", name: "includeDrafts", label: "Include drafts", checked: true },
    {
      type: "selectfield",
      name: "sort",
      label: "Sort by",
      value: "created",
      options: [
        { value: "updated", label: "Recently updated" },
        { value: "created", label: "Newest" },
      ],
    },
  ]);

  const parsed = prefsForm.parse({
    form: {
      query: "author:ryu",
      includeDrafts: "true",
      sort: "created",
    },
  });
  expect(parsed).toEqual({
    query: "author:ryu",
    includeDrafts: true,
    sort: "created",
  });

  // Invalid select value falls back safely to declared default
  const defaulted = prefsForm.parse({ form: { sort: "invalid" } });
  expect(defaulted).toEqual({
    query: "is:open",
    includeDrafts: false,
    sort: "updated",
  });
});

test("validateView enforces Desktop host limits in unit tests", () => {
  const bad = validateView(
    Row({
      key: "dup",
      paddingX: 96,
      children: [
        Column({ key: "dup", children: [] }),
        LinkButton({ label: "Broken link" }),
      ],
    }),
  );
  expect(bad.ok).toBe(false);
  expect(bad.issues.length).toBe(3);
});

test("writePluginMedia, createPluginStore, notification poller, and command runner work end-to-end", async () => {
  const dir = await mkdtemp(join(tmpdir(), "muqun-sdk-store-"));
  try {
    process.env.MUQUN_PLUGIN_MEDIA_DIR = dir;
    const src = await writePluginMedia("preview_1.png", new Uint8Array([137, 80, 78, 71]));
    expect(src).toBe("media:preview_1.png");
    expect((await readFile(join(dir, "preview_1.png"))).byteLength).toBe(4);
    expect(validateView(Image({ src, alt: "Preview", width: 320 })).ok).toBe(true);

    const store = createPluginStore<{ seenIds: number[]; count: number }>({
      name: "state",
      directory: dir,
      defaults: { seenIds: [], count: 0 },
    });
    expect(await store.read()).toEqual({ seenIds: [], count: 0 });
    const updated = await store.update((prev) => ({
      seenIds: [...prev.seenIds, 101],
      count: prev.count + 1,
    }));
    expect(updated).toEqual({ seenIds: [101], count: 1 });
    expect(await store.read()).toEqual({ seenIds: [101], count: 1 });
  } finally {
    delete process.env.MUQUN_PLUGIN_MEDIA_DIR;
    await rm(dir, { recursive: true, force: true });
  }

  // Test notification poller & command runner stdout hygiene
  const chunks: string[] = [];
  const origWrite = process.stdout.write.bind(process.stdout);
  process.stdout.write = ((chunk: string | Uint8Array) => {
    chunks.push(typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8"));
    return true;
  }) as typeof process.stdout.write;
  try {
    await runNotificationPoller(
      defineNotificationPoller(() => [
        { title: "Review ready", body: "PR #88 passed CI", action: "inspect:88" },
      ]),
    );
    await runCommand(
      defineCommand((cmdId) => ({
        toast: { title: `Ran ${cmdId}`, level: "success" },
        composerText: "Summarize this diff",
      })),
    );
  } finally {
    process.stdout.write = origWrite;
  }
  expect(JSON.parse(chunks[0])).toEqual({
    notices: [{ title: "Review ready", body: "PR #88 passed CI", action: "inspect:88" }],
  });
  expect(JSON.parse(chunks[1])).toEqual({
    toast: { title: "Ran default", level: "success" },
    composer_text: "Summarize this diff",
  });
});

test("typed WebView RPC and GatewayBridgeClient enforce auth and types", async () => {
  expect(MUQUN_CSS_VARS.accent).toBe("--muqun-accent");
  expect(muqunCssVar("danger", "#ef4444")).toBe("var(--muqun-danger, #ef4444)");

  type Api = {
    ping: { params: void; result: { pong: boolean } };
    sum: { params: { a: number; b: number }; result: number };
  };
  const contract = defineWebViewRpc<Api>("/api/rpc");
  const server = createWebViewRpcServer(contract, {
    ping: () => ({ pong: true }),
    sum: ({ a, b }) => a + b,
  });

  const bunServer = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(req) {
      return (await server.handle(req)) ?? new Response("not found", { status: 404 });
    },
  });

  try {
    const unauthorizedClient = createWebViewRpcClient(contract, {
      baseUrl: bunServer.url,
      token: "wrong-token",
    });
    await expect(unauthorizedClient.call("ping")).rejects.toThrow("Unauthorized");

    const client = createWebViewRpcClient(contract, {
      baseUrl: bunServer.url,
      token: server.token,
    });
    expect(await client.call("ping")).toEqual({ pong: true });
    expect(await client.call("sum", { a: 19, b: 23 })).toBe(42);
  } finally {
    await bunServer.stop(true);
  }

  // Gateway bridge client test with mock fetch
  const seenRequests: Array<{ url: string; auth: string | null }> = [];
  const bridge = createGatewayBridgeClient({
    baseUrl: "http://127.0.0.1:43110",
    token: "ephemeral-secret",
    fetch: (async (input: RequestInfo | URL, init?: RequestInit) => {
      const headers = new Headers(init?.headers);
      seenRequests.push({ url: String(input), auth: headers.get("authorization") });
      return Response.json({ ok: true, peers: ["mini"] });
    }) as unknown as typeof fetch,
  });
  expect(bridge).toBeDefined();
  expect(await bridge!.listPeers()).toEqual({ ok: true, peers: ["mini"] });
  expect(seenRequests).toEqual([
    { url: "http://127.0.0.1:43110/api/peers", auth: "Bearer ephemeral-secret" },
  ]);
});

test("definePackageManifest supports markdownFences, lifecycle, config.sync, and definePluginWorker handles NDJSON RPC", async () => {
  const workerManifest = definePackageManifest({
    name: "arch-sync",
    version: "1.0.0",
    main: "index.ts",
    muqun: {
      workerEntry: "worker.ts",
      permissions: ["config.sync"],
      contributes: {
        markdownFences: [{ id: "arch-card", languages: ["arch", "flowcard"], label: "Arch Card" }],
        lifecycle: { onStartup: true, onConfigChanged: true, intervalSeconds: 60 },
      },
    },
  });

  expect(workerManifest.muqun?.contributes?.markdownFences?.[0]?.languages).toEqual(["arch", "flowcard"]);

  // Duplicate fence languages (case-insensitive) and intervals below 30s must be rejected
  expect(() =>
    definePackageManifest({
      name: "dup-fence",
      version: "1.0.0",
      main: "index.ts",
      muqun: {
        contributes: {
          markdownFences: [{ id: "f1", languages: ["arch", "ARCH"] }],
        },
      },
    }),
  ).toThrow();
  expect(() =>
    definePackageManifest({
      name: "too-fast",
      version: "1.0.0",
      main: "index.ts",
      muqun: {
        contributes: {
          lifecycle: { intervalSeconds: 10 },
        },
      },
    }),
  ).toThrow();

  const worker = definePluginWorker<typeof workerManifest>({
    renderFence: ({ language, code, theme }) =>
      language === "flowcard"
        ? {
            kind: "svg",
            svg: `<svg xmlns="http://www.w3.org/2000/svg" width="120" height="40"><text x="10" y="24">${code.trim()}</text></svg>`,
            width: 120,
            height: 40,
          }
        : {
            kind: "view",
            view: Badge({ text: `${language.toUpperCase()} (${theme.colorScheme}): ${code.trim()}`, tone: "accent" }),
          },
    onLifecycle: ({ event, syncSnapshot }) => ({
      effects: [
        effect.toast({ title: `Event ${event}`, level: "info" }),
        ...(syncSnapshot
          ? [effect.applyConfigSync({ userConfig: syncSnapshot.userConfig })]
          : []),
      ],
    }),
    renderView: (act) => ({
      view: Text({ text: `Panel: ${act}` }),
    }),
  });

  const ctx = createMockContext();

  const pingRes = await worker.handle("ping", { context: ctx });
  expect(pingRes).toEqual({
    ok: true,
    capabilities: { fence: true, lifecycle: true, view: true },
  });

  const longDiagram = "flowchart LR\n" + Array.from({ length: 12 }, (_, i) => `  Node_${i}[Step ${i}] --> Node_${i + 1}[Step ${i + 1}]`).join("\n");
  expect(longDiagram.length).toBeGreaterThan(256);
  const fenceRes = await worker.handle("fence", {
    context: ctx,
    fenceId: "arch-card",
    language: "arch",
    code: longDiagram,
    theme: { colors: { accent: "#22c55e" } },
  });
  expect(fenceRes).toEqual({
    kind: "view",
    view: { type: "badge", text: `ARCH (dark): ${longDiagram}`, tone: "accent" },
  });

  const lifeRes = await worker.handle("lifecycle", {
    context: ctx,
    event: "startup",
    syncSnapshot: {
      schemaVersion: 1,
      digest: "abc123",
      exportedAtMs: 1700000000000,
      userConfig: { general: { language: "en" } },
      installedPlugins: {},
    },
  });
  expect(lifeRes).toEqual({
    effects: [
      { type: "toast", title: "Event startup", level: "info" },
      { type: "applyConfigSync", snapshot: { userConfig: { general: { language: "en" } } } },
    ],
  });

  const disableRes = await worker.handle("lifecycle", {
    context: ctx,
    event: "disable",
  });
  expect(disableRes).toEqual({
    effects: [{ type: "toast", title: "Event disable", level: "info" }],
  });
});

test("definePackageManifest validates contributes.mcp security rules and defineMcpServer serves tools, images, and SEP-2640 skills", async () => {
  const mcpManifest = definePackageManifest({
    name: "@muqun/plugin-freefall",
    version: "0.1.0",
    main: "index.ts",
    muqun: {
      requires: ["native-view", "mcp-provider"],
      permissions: ["mcp.provider", "gateway.bridge"],
      contributes: {
        mcp: {
          id: "freefall",
          label: "Freefall Computer Use",
          entry: "mcp.ts",
          scope: "tasks",
          timeoutSeconds: 60,
        },
      },
    },
  });
  expect(mcpManifest.muqun.contributes?.mcp?.id).toBe("freefall");

  expect(() =>
    definePackageManifest({
      name: "missing-mcp-perm",
      version: "0.1.0",
      main: "index.ts",
      muqun: {
        permissions: [],
        contributes: { mcp: { id: "freefall", entry: "mcp.ts" } },
      },
    }),
  ).toThrow("mcp.provider");

  expect(() =>
    definePackageManifest({
      name: "reserved-mcp-id",
      version: "0.1.0",
      main: "index.ts",
      muqun: {
        permissions: ["mcp.provider"],
        contributes: { mcp: { id: "muqun", entry: "mcp.ts" } },
      },
    }),
  ).toThrow();

  expect(() =>
    definePackageManifest({
      name: "escape-mcp-entry",
      version: "0.1.0",
      main: "index.ts",
      muqun: {
        permissions: ["mcp.provider"],
        contributes: { mcp: { id: "freefall", entry: "../outside.ts" } },
      },
    }),
  ).toThrow();

  const server = defineMcpServer({
    name: "freefall",
    version: "0.1.0",
    tools: [
      {
        name: "freefall_observe",
        description: "Capture screen frame",
        inputSchema: { type: "object" },
        execute: async () => ({
          content: [
            { type: "text", text: JSON.stringify({ mode: "guide", seq: 7 }) },
            { type: "image", data: "ZmFrZS1qcGVn", mimeType: "image/jpeg" },
          ],
        }),
      },
      {
        name: "freefall_fail",
        description: "Failing tool",
        inputSchema: { type: "object" },
        execute: () => {
          throw new Error("no screen frame");
        },
      },
    ],
    skills: [
      {
        name: "computer-use",
        description: "Control desktop apps safely with Freefall",
        content: "# Computer Use Playbook\nAlways observe before acting.",
      },
    ],
  });

  expect(
    await server.handleMessage({ jsonrpc: "2.0", method: "notifications/initialized" }),
  ).toBeNull();

  const init = await server.handleMessage({
    jsonrpc: "2.0",
    id: 1,
    method: "initialize",
    params: { protocolVersion: "2025-03-26" },
  });
  expect(init).toMatchObject({
    jsonrpc: "2.0",
    id: 1,
    result: {
      protocolVersion: "2025-03-26",
      capabilities: { tools: {}, skills: {}, resources: {} },
    },
  });

  const toolsList = (await server.handleMessage({
    jsonrpc: "2.0",
    id: 2,
    method: "tools/list",
  })) as { result: { tools: Array<{ name: string }> } };
  expect(toolsList.result.tools.map((t) => t.name)).toEqual([
    "freefall_observe",
    "freefall_fail",
  ]);

  const callOk = (await server.handleMessage({
    jsonrpc: "2.0",
    id: 3,
    method: "tools/call",
    params: { name: "freefall_observe", arguments: {} },
  })) as { result: { content: Array<{ type: string }> } };
  expect(callOk.result.content).toHaveLength(2);
  expect(callOk.result.content[1]?.type).toBe("image");

  const callErr = (await server.handleMessage({
    jsonrpc: "2.0",
    id: 4,
    method: "tools/call",
    params: { name: "freefall_fail", arguments: {} },
  })) as { result: { isError: boolean; content: Array<{ text: string }> } };
  expect(callErr.result.isError).toBe(true);
  expect(callErr.result.content[0]?.text).toBe("no screen frame");

  const skillsList = (await server.handleMessage({
    jsonrpc: "2.0",
    id: 5,
    method: "skills/list",
  })) as {
    result: { skills: Array<{ uri: string; frontmatter: { name: string; description: string } }> };
  };
  expect(skillsList.result.skills).toEqual([
    {
      uri: "skill://freefall/computer-use/SKILL.md",
      frontmatter: {
        name: "computer-use",
        description: "Control desktop apps safely with Freefall",
      },
    },
  ]);

  const skillRead = (await server.handleMessage({
    jsonrpc: "2.0",
    id: 6,
    method: "resources/read",
    params: { uri: "skill://freefall/computer-use/SKILL.md" },
  })) as { result: { contents: Array<{ text: string }> } };
  expect(skillRead.result.contents[0]?.text).toContain("Always observe before acting.");
});
