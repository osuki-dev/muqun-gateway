/**
 * Type-safe manifest definitions for Muqun Desktop plugins (`package.json#muqun` and `plugin.json`).
 * Zero runtime dependencies; safe to import in build scripts, tests, and plugin entrypoints.
 */

export type PluginSlot = "tile" | "page" | "drawer" | "modal";

export type PluginCategory = "core" | "tools" | "diagnostics" | "extensions";

/**
 * Explicit cross-boundary permissions.
 * Read-only workspace/Git/session context, plugin-owned persistent storage (`MUQUN_PLUGIN_DATA_DIR`),
 * and local UI navigation effects are available out of the box without permissions.
 */
export type PluginPermission =
  | "composer.draft.append"
  | "gateway.bridge"
  | "config.sync"
  | "mcp.provider";

export type PluginCapabilityRequirement =
  | "native-view"
  | "forms"
  | "terminal-entry"
  | "webview-entry"
  | "markdown-fences"
  | "lifecycle"
  | "worker"
  | "mcp-provider";

export type PluginBuiltinIcon =
  | "terminal"
  | "browser"
  | "globe"
  | "file"
  | "files"
  | "diff"
  | "git"
  | "activity"
  | "task"
  | "tasks"
  | "workflow"
  | "inbox"
  | "settings"
  | "info"
  | "sysinfo"
  | "notes"
  | "sparkle"
  | "code"
  | "search"
  | "play";

/** A built-in Desktop icon name or a package-relative PNG/JPEG/WebP file path. */
export type PluginIcon = PluginBuiltinIcon | (string & {});

export type PluginCommandTarget =
  | Readonly<{ surface: PluginSlot; action?: string }>
  | Readonly<{ backgroundAction: string }>;

export interface PluginCommandContribution {
  readonly id: string;
  readonly title: string;
  readonly shortcut?: string;
  /** Optional surface to open (with an optional initial action) or background action to invoke. */
  readonly target?: PluginCommandTarget;
  /** Optional relative script override for standalone command scripts. */
  readonly script?: string;
  readonly action?: string;
}

export interface PluginActionHookContribution {
  readonly id: string;
  readonly label: string;
  readonly tooltip?: string;
  /** Surface to open when clicked (`drawer` by default for contextual hooks, `modal` for quick tools). */
  readonly surface?: PluginSlot;
  /** Action dispatched to the plugin (`open` by default). */
  readonly action?: string;
}

export interface PluginStatusBadgeContribution {
  /** Initial badge label before dynamic updates; omit to stay hidden until set via `effect.statusBadge` or notifications. */
  readonly label?: string;
  /** Surface opened when the user clicks the status badge (`drawer` by default). */
  readonly surface?: PluginSlot;
  /** Action dispatched when clicked (`open` by default). */
  readonly action?: string;
}

export interface PluginMarkdownFenceContribution {
  readonly id: string;
  /** Fence language tags handled inline in timeline messages (e.g. `["mermaid", "flowchart"]`). */
  readonly languages: readonly string[];
  readonly label?: string;
  /** Optional relative script override when not handled by `workerEntry`. */
  readonly entry?: string;
  /** Optional surface opened when the user clicks "Interactive view" on the rendered block. */
  readonly surface?: PluginSlot;
  readonly action?: string;
}

export interface PluginLifecycleContribution {
  /** Optional relative script override when not handled by `workerEntry`. */
  readonly entry?: string;
  /** Run asynchronously after Desktop boots (independent of system notification settings). */
  readonly onStartup?: boolean;
  /** Run (debounced ~3s) after safe user configuration preferences change. */
  readonly onConfigChanged?: boolean;
  /** Periodic background tick interval in seconds (minimum 30s). */
  readonly intervalSeconds?: number;
}

/** Caller scope ceiling in Gateway's MCP Hub. Remote peer (`all`) scope is disallowed for Desktop plugins. */
export type PluginMcpScope = "local_only" | "tasks";

export interface PluginMcpContribution {
  /** Upstream server ID registered in Gateway's MCP Hub (`1..48` lowercase `[a-z0-9_-]`, never `"muqun"`). */
  readonly id: string;
  /** Human-readable label shown in Gateway, Desktop, and Mobile App MCP Hub listings. */
  readonly label?: string;
  /** Package-relative Bun MCP stdio entrypoint script (e.g. `"mcp.ts"`). */
  readonly entry: string;
  /** Allowed caller scope (`"tasks"` by default: local owner + local sub-tasks; never remote peers). */
  readonly scope?: PluginMcpScope;
  /** Per-call timeout in seconds (`1..=120`, default `45`). */
  readonly timeoutSeconds?: number;
}

export interface PluginContributes {
  /** Buttons added to the Home / Session composer toolbar. */
  readonly composerTools?: readonly PluginActionHookContribution[];
  /** Contextual buttons added to the Session / Split-Tile header bar. */
  readonly sessionActions?: readonly PluginActionHookContribution[];
  /** Contextual buttons added to edited-file diff cards in the conversation timeline. */
  readonly toolCardActions?: readonly PluginActionHookContribution[];
  /** Compact status pill shown in the session header when active. */
  readonly statusBadge?: PluginStatusBadgeContribution;
  /** Inline Markdown fenced code-block renderers inside the chat timeline. */
  readonly markdownFences?: readonly PluginMarkdownFenceContribution[];
  /** Independent background lifecycle hooks (startup, config sync, periodic timer, disable). */
  readonly lifecycle?: PluginLifecycleContribution;
  /** Local MCP server capability (tools + SEP-2640 skills) auto-registered into Gateway's MCP Hub while enabled. */
  readonly mcp?: PluginMcpContribution;
}

export interface MuqunPackageConfig<
  Permissions extends readonly PluginPermission[] = readonly [],
> {
  readonly displayName?: string;
  readonly icon?: PluginIcon;
  readonly category?: PluginCategory;
  readonly surfaces?: readonly PluginSlot[];
  readonly requires?: readonly PluginCapabilityRequirement[];
  readonly permissions?: Permissions;
  /** Optional idle-hibernating Bun JSON-RPC worker script (`definePluginWorker`). */
  readonly workerEntry?: string;
  readonly notificationEntry?: string;
  readonly commands?: readonly PluginCommandContribution[];
  readonly contributes?: PluginContributes;
}

export interface PluginRepositoryObject {
  readonly type?: string;
  readonly url: string;
  readonly directory?: string;
}

export interface MuqunPackageManifest<
  Permissions extends readonly PluginPermission[] = readonly [],
> {
  readonly name: string;
  readonly version: string;
  readonly main: string;
  readonly description?: string;
  readonly keywords?: readonly string[];
  readonly repository?: string | PluginRepositoryObject;
  readonly peerDependencies?: Readonly<Record<string, string>>;
  readonly muqun: MuqunPackageConfig<Permissions>;
}

export interface StandalonePluginManifest {
  readonly id: string;
  readonly name: string;
  readonly version: string;
  readonly description?: string;
  readonly category?: PluginCategory;
  readonly icon?: PluginIcon;
  readonly runtime?: "bun" | "native";
  readonly entry?: string;
  readonly surfaces?: readonly PluginSlot[];
  readonly permissions?: readonly PluginPermission[];
  readonly workerEntry?: string;
  readonly notificationEntry?: string;
  readonly commands?: readonly PluginCommandContribution[];
  readonly contributes?: PluginContributes;
  readonly tile?: Readonly<{
    kind: "native-view" | "markdown" | "webview" | "terminal-tui";
    title: string;
    entry?: string;
    command?: readonly string[];
    cwd?: string;
  }>;
}

const VALID_SLOTS = new Set<string>(["tile", "page", "drawer", "modal"]);
const VALID_PERMISSIONS = new Set<string>([
  "composer.draft.append",
  "gateway.bridge",
  "config.sync",
  "mcp.provider",
]);
const VALID_REQUIRES = new Set<string>([
  "native-view",
  "forms",
  "terminal-entry",
  "webview-entry",
  "markdown-fences",
  "lifecycle",
  "worker",
  "mcp-provider",
]);
const VALID_MCP_SCOPES = new Set<string>(["local_only", "tasks"]);

function validateMcpContribution(
  mcp: PluginMcpContribution | undefined,
  permissions: readonly string[],
): void {
  if (!mcp) return;
  if (!permissions.includes("mcp.provider")) {
    throw new Error('`contributes.mcp` requires `"mcp.provider"` in `permissions`.');
  }
  if (
    !mcp.id ||
    mcp.id === "muqun" ||
    mcp.id.length > 48 ||
    !/^[a-z0-9][a-z0-9_-]{0,47}$/.test(mcp.id)
  ) {
    throw new Error(
      `Invalid \`contributes.mcp.id\` "${String(mcp.id)}": expected 1..48 lowercase [a-z0-9_-] characters and not "muqun".`,
    );
  }
  if (!isRelativePackagePath(mcp.entry)) {
    throw new Error("`contributes.mcp.entry` must be a package-relative file path.");
  }
  if (mcp.scope !== undefined && !VALID_MCP_SCOPES.has(mcp.scope)) {
    throw new Error(
      `Invalid \`contributes.mcp.scope\` "${String(mcp.scope)}": expected "local_only" or "tasks".`,
    );
  }
  if (
    mcp.label !== undefined &&
    (!mcp.label.trim() || mcp.label.length > 120 || /[\x00-\x1f\x7f]/.test(mcp.label))
  ) {
    throw new Error("`contributes.mcp.label` must be 1..120 printable characters.");
  }
  if (
    mcp.timeoutSeconds !== undefined &&
    (!Number.isInteger(mcp.timeoutSeconds) || mcp.timeoutSeconds < 1 || mcp.timeoutSeconds > 120)
  ) {
    throw new Error("`contributes.mcp.timeoutSeconds` must be an integer between 1 and 120.");
  }
}

function isRelativePackagePath(path: string): boolean {
  if (!path || path.startsWith("/") || path.startsWith("\\") || path.includes("\0")) {
    return false;
  }
  const parts = path.split(/[\\/]+/);
  return parts.length > 0 && parts.every((part) => part.length > 0 && part !== "." && part !== "..");
}

/**
 * Validate and freeze a `package.json` Muqun plugin manifest while preserving its exact
 * `permissions` tuple type `P` for compile-time narrowing in `definePlugin<typeof manifest>(...)`.
 */
export function definePackageManifest<
  const P extends readonly PluginPermission[] = readonly [],
>(manifest: MuqunPackageManifest<P>): Readonly<MuqunPackageManifest<P>> {
  if (!manifest.name.trim()) {
    throw new Error("Plugin package manifest requires a non-empty `name`.");
  }
  if (!manifest.version.trim()) {
    throw new Error("Plugin package manifest requires a non-empty `version`.");
  }
  if (!isRelativePackagePath(manifest.main.trim())) {
    throw new Error("Plugin package `main` must be a package-relative file path.");
  }
  const { muqun } = manifest;
  if (muqun.workerEntry !== undefined && !isRelativePackagePath(muqun.workerEntry)) {
    throw new Error("`muqun.workerEntry` must be a package-relative file path.");
  }
  if (muqun.notificationEntry !== undefined && !isRelativePackagePath(muqun.notificationEntry)) {
    throw new Error("`muqun.notificationEntry` must be a package-relative file path.");
  }
  if (
    muqun.contributes?.lifecycle?.entry !== undefined &&
    !isRelativePackagePath(muqun.contributes.lifecycle.entry)
  ) {
    throw new Error("`muqun.contributes.lifecycle.entry` must be a package-relative file path.");
  }
  const intervalSecs = muqun.contributes?.lifecycle?.intervalSeconds;
  if (
    intervalSecs !== undefined &&
    (!Number.isFinite(intervalSecs) || intervalSecs < 30)
  ) {
    throw new Error("`muqun.contributes.lifecycle.intervalSeconds` must be at least 30 seconds.");
  }
  const fenceIds = new Set<string>();
  const fenceLangs = new Set<string>();
  for (const fence of muqun.contributes?.markdownFences ?? []) {
    if (!fence.id.trim()) {
      throw new Error("`markdownFences` entries require a non-empty `id`.");
    }
    if (fenceIds.has(fence.id)) {
      throw new Error(`Duplicate markdownFence id: ${fence.id}`);
    }
    fenceIds.add(fence.id);
    if (!fence.languages.length) {
      throw new Error(`markdownFence "${fence.id}" requires at least one language tag.`);
    }
    for (const lang of fence.languages) {
      const normalized = lang.trim().toLowerCase();
      if (!normalized || !/^[a-z0-9_+.-]+$/.test(normalized)) {
        throw new Error(`Invalid markdownFence language tag: ${String(lang)}`);
      }
      if (fenceLangs.has(normalized)) {
        throw new Error(`Duplicate markdownFence language tag: ${normalized}`);
      }
      fenceLangs.add(normalized);
    }
    if (fence.entry !== undefined && !isRelativePackagePath(fence.entry)) {
      throw new Error(`markdownFence "${fence.id}" entry must be a package-relative file path.`);
    }
  }
  for (const slot of muqun.surfaces ?? []) {
    if (!VALID_SLOTS.has(slot)) {
      throw new Error(`Unsupported plugin surface: ${String(slot)}`);
    }
  }
  for (const permission of muqun.permissions ?? []) {
    if (!VALID_PERMISSIONS.has(permission)) {
      throw new Error(`Unsupported plugin permission: ${String(permission)}`);
    }
  }
  for (const req of muqun.requires ?? []) {
    if (!VALID_REQUIRES.has(req)) {
      throw new Error(`Unsupported plugin capability requirement: ${String(req)}`);
    }
  }
  validateMcpContribution(muqun.contributes?.mcp, muqun.permissions ?? []);
  const commandIds = new Set<string>();
  for (const cmd of muqun.commands ?? []) {
    if (!cmd.id.trim() || !cmd.title.trim()) {
      throw new Error("Plugin commands require non-empty `id` and `title`.");
    }
    if (!commandIds.has(cmd.id)) commandIds.add(cmd.id);
    else throw new Error(`Duplicate plugin command id: ${cmd.id}`);
  }
  return Object.freeze(manifest);
}

/** Validate and freeze a standalone `plugin.json` manifest. */
export function definePluginManifest(
  manifest: StandalonePluginManifest,
): Readonly<StandalonePluginManifest> {
  if (!manifest.id.trim() || !manifest.name.trim() || !manifest.version.trim()) {
    throw new Error("Standalone plugin manifest requires non-empty `id`, `name`, and `version`.");
  }
  for (const slot of manifest.surfaces ?? []) {
    if (!VALID_SLOTS.has(slot)) {
      throw new Error(`Unsupported plugin surface: ${String(slot)}`);
    }
  }
  for (const permission of manifest.permissions ?? []) {
    if (!VALID_PERMISSIONS.has(permission)) {
      throw new Error(`Unsupported plugin permission: ${String(permission)}`);
    }
  }
  validateMcpContribution(manifest.contributes?.mcp, manifest.permissions ?? []);
  return Object.freeze(manifest);
}

/** Extract the permission tuple from a `MuqunPackageManifest` or permission list. */
export type PermissionsOf<T> =
  T extends MuqunPackageManifest<infer P>
    ? P
    : T extends MuqunPackageConfig<infer P>
      ? P
      : T extends readonly PluginPermission[]
        ? T
        : readonly [];
