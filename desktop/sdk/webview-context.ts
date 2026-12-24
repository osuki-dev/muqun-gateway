/**
 * Browser-safe WebView helpers (`@muqun/desktop/webview`).
 * Zero Node/Bun globals — safe to bundle directly with Vite, Esbuild, or Bun for browser targets.
 */

export type WebViewThemeColorToken =
  | "background"
  | "surface"
  | "surfaceRaised"
  | "border"
  | "text"
  | "textMuted"
  | "accent"
  | "onAccent"
  | "danger";

export type WebViewThemeColors = Readonly<Record<WebViewThemeColorToken, string>>;

/** CSS custom properties injected on `:root` by Desktop's embedded WebView host. */
export const MUQUN_CSS_VARS = Object.freeze({
  background: "--muqun-background",
  surface: "--muqun-surface",
  surfaceRaised: "--muqun-surface-raised",
  border: "--muqun-border",
  text: "--muqun-text",
  textMuted: "--muqun-text-muted",
  accent: "--muqun-accent",
  onAccent: "--muqun-on-accent",
  danger: "--muqun-danger",
} as const satisfies Record<WebViewThemeColorToken, `--muqun-${string}`>);

/** Return a `var(--muqun-...)` CSS expression with an optional fallback value. */
export function muqunCssVar(token: WebViewThemeColorToken, fallback?: string): string {
  const name = MUQUN_CSS_VARS[token];
  return fallback !== undefined ? `var(${name}, ${fallback})` : `var(${name})`;
}

export type WebViewPullRequestSummary = Readonly<{
  number: number;
  url: string;
  state?: string;
  title?: string;
  draft: boolean;
}>;

export type WebViewGitSummary = Readonly<{
  repoRoot?: string;
  repoName?: string;
  branch?: string;
  sha?: string;
  worktree?: string;
  isWorktree: boolean;
  upstream?: string;
  ahead: number;
  behind: number;
  detached: boolean;
  changedFiles: number;
  remoteUrl?: string;
  host?: string;
  pullRequest?: WebViewPullRequestSummary;
}>;

export type WebViewWorkspaceContext = Readonly<{
  path: string;
  computer?: string;
  isRemote?: boolean;
  git?: WebViewGitSummary;
}>;

export type WebViewSessionContext = Readonly<{
  id: string;
  title: string;
  agentId: string;
  status: string;
  model?: string;
}>;

export type WebViewSurfaceContext = Readonly<{
  slot: "tile" | "page" | "drawer" | "modal";
  instance: string;
}>;

export type WebViewTargetContext = Readonly<{
  sessionId?: string;
  diffPath?: string;
  source?: "command" | "composer" | "session" | "tool-card" | "notification" | "status-badge";
}>;

export type WebViewThemeSnapshot = Readonly<{
  id: string;
  colorScheme: "light" | "dark";
  preference: "system" | "light" | "dark";
  reducedMotion: boolean;
  reducedTransparency: boolean;
  textScale: number;
  /** Custom global window opacity (`0..=1`) when configured by the user. */
  windowOpacity?: number;
  colors: WebViewThemeColors;
}>;

export type WebViewContext = Readonly<{
  locale: string;
  platform: "linux" | "macos" | "windows";
  desktopVersion: string;
  theme: WebViewThemeSnapshot;
  workspace?: WebViewWorkspaceContext;
  session?: WebViewSessionContext;
  surface?: WebViewSurfaceContext;
  target?: WebViewTargetContext;
}>;

declare global {
  interface Window {
    readonly muqunDesktop?: Readonly<{
      context: WebViewContext;
      appendToDraft?: (text: string) => Promise<void>;
    }>;
  }
}

function hostWindow(): Window | undefined {
  if (typeof window === "undefined") return undefined;
  if (window.muqunDesktop) return window;
  // Same-origin subframes can consume the owning page's context.
  try {
    return window.top?.muqunDesktop ? window.top : undefined;
  } catch {
    return undefined;
  }
}

/** The current snapshot in a Muqun plugin page, or undefined in a standalone browser. */
export function getWebViewContext(): WebViewContext | undefined {
  return hostWindow()?.muqunDesktop?.context;
}

/** Subscribe to subsequent Desktop theme, locale, and workspace changes. */
export function onWebViewContextChange(listener: (value: WebViewContext) => void): () => void {
  const owner = hostWindow();
  if (!owner) return () => {};
  const notify = () => {
    const context = getWebViewContext();
    if (context) listener(context);
  };
  owner.addEventListener("muqun:contextchange", notify);
  return () => owner.removeEventListener("muqun:contextchange", notify);
}

/** Append to the opening conversation after a user gesture. Only granted in an owned service with `composer.draft.append`. */
export async function appendToDraft(text: string): Promise<void> {
  const append = hostWindow()?.muqunDesktop?.appendToDraft;
  if (!append) throw new Error("Desktop did not grant access to the conversation draft.");
  await append(text);
}

/**
 * Type-level RPC contract shared between a `runWebViewService` Bun server and its browser frontend.
 * Each key maps to `{ params: ..., result: ... }`.
 */
export type WebViewRpcMethods = Record<string, { params: unknown; result: unknown }>;

export interface WebViewRpcDefinition<Contract extends WebViewRpcMethods> {
  readonly path: string;
  readonly __contract?: Contract;
}

/** Declare a shared RPC contract between a WebView frontend and its local Bun service. */
export function defineWebViewRpc<Contract extends WebViewRpcMethods>(
  path = "/__muqun_rpc",
): WebViewRpcDefinition<Contract> {
  if (!path.startsWith("/")) {
    throw new Error("WebView RPC path must start with `/`.");
  }
  return Object.freeze({ path });
}

export interface WebViewRpcClientOptions {
  /** Base URL (defaults to `window.location.origin`). */
  readonly baseUrl?: string | URL;
  /** Explicit per-instance token; defaults to reading `<meta name="muqun-rpc-token">` or `#muqun_token=...`. */
  readonly token?: string;
  /** Custom `fetch` implementation for tests. */
  readonly fetch?: typeof globalThis.fetch;
}

function discoverBrowserRpcToken(): string | undefined {
  if (typeof document !== "undefined") {
    const meta = document.querySelector('meta[name="muqun-rpc-token"]');
    const content = meta?.getAttribute("content")?.trim();
    if (content) return content;
  }
  if (typeof location !== "undefined" && location.hash.length > 1) {
    const params = new URLSearchParams(location.hash.slice(1));
    const hashToken = params.get("muqun_token")?.trim();
    if (hashToken) return hashToken;
  }
  return undefined;
}

export interface WebViewRpcClient<Contract extends WebViewRpcMethods> {
  call<M extends keyof Contract & string>(
    method: M,
    ...args: undefined extends Contract[M]["params"]
      ? [params?: Contract[M]["params"]]
      : [params: Contract[M]["params"]]
  ): Promise<Contract[M]["result"]>;
}

/** Create a browser-safe, end-to-end typed RPC client for a `defineWebViewRpc` contract. */
export function createWebViewRpcClient<Contract extends WebViewRpcMethods>(
  definition: WebViewRpcDefinition<Contract>,
  options: WebViewRpcClientOptions = {},
): WebViewRpcClient<Contract> {
  const fetchImpl = options.fetch ?? globalThis.fetch;
  return {
    async call(method, ...args) {
      const origin =
        options.baseUrl !== undefined
          ? String(options.baseUrl)
          : typeof location !== "undefined"
            ? location.origin
            : "http://127.0.0.1";
      const endpoint = new URL(definition.path, origin);
      const token = options.token ?? discoverBrowserRpcToken();
      const headers: Record<string, string> = {
        "content-type": "application/json",
      };
      if (token) {
        headers["authorization"] = `Bearer ${token}`;
      }
      const response = await fetchImpl(endpoint.toString(), {
        method: "POST",
        headers,
        body: JSON.stringify({ method, params: args[0] ?? null }),
      });
      const payload = (await response.json().catch(() => null)) as
        | { ok: true; result: unknown }
        | { ok: false; error: string }
        | null;
      if (!response.ok || !payload || payload.ok !== true) {
        const message =
          payload && "error" in payload && typeof payload.error === "string"
            ? payload.error
            : `WebView RPC ${method} failed with HTTP ${response.status}`;
        throw new Error(message);
      }
      return payload.result as Contract[typeof method]["result"];
    },
  };
}
