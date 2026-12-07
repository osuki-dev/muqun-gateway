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
export type PluginPermission = "composer.draft.append" | "gateway.bridge";

export type PluginCapabilityRequirement =
  | "native-view"
  | "forms"
  | "terminal-entry"
  | "webview-entry";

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

export interface PluginContributes {
  /** Buttons added to the Home / Session composer toolbar. */
  readonly composerTools?: readonly PluginActionHookContribution[];
  /** Contextual buttons added to the Session / Split-Tile header bar. */
  readonly sessionActions?: readonly PluginActionHookContribution[];
  /** Contextual buttons added to edited-file diff cards in the conversation timeline. */
  readonly toolCardActions?: readonly PluginActionHookContribution[];
  /** Compact status pill shown in the session header when active. */
  readonly statusBadge?: PluginStatusBadgeContribution;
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
const VALID_PERMISSIONS = new Set<string>(["composer.draft.append", "gateway.bridge"]);
const VALID_REQUIRES = new Set<string>([
  "native-view",
  "forms",
  "terminal-entry",
  "webview-entry",
]);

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
  if (muqun.notificationEntry !== undefined && !isRelativePackagePath(muqun.notificationEntry)) {
    throw new Error("`muqun.notificationEntry` must be a package-relative file path.");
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
