import { mkdir, rename, writeFile as fsWriteFile, readFile as fsReadFile } from "node:fs/promises";
import { randomBytes, timingSafeEqual } from "node:crypto";
import { join } from "node:path";

export {
  MUQUN_CSS_VARS,
  appendToDraft,
  createWebViewRpcClient,
  defineWebViewRpc,
  getWebViewContext,
  muqunCssVar,
  onWebViewContextChange,
} from "./webview-context.ts";
export type {
  WebViewContext,
  WebViewGitSummary,
  WebViewPullRequestSummary,
  WebViewRpcClient,
  WebViewRpcClientOptions,
  WebViewRpcDefinition,
  WebViewRpcMethods,
  WebViewSessionContext,
  WebViewSurfaceContext,
  WebViewTargetContext,
  WebViewThemeColorToken,
  WebViewThemeColors,
  WebViewThemeSnapshot,
  WebViewWorkspaceContext,
} from "./webview-context.ts";
export { definePackageManifest, definePluginManifest } from "./manifest.ts";
export type {
  MuqunPackageConfig,
  MuqunPackageManifest,
  PermissionsOf,
  PluginActionHookContribution,
  PluginBuiltinIcon,
  PluginCapabilityRequirement,
  PluginCategory,
  PluginCommandContribution,
  PluginCommandTarget,
  PluginContributes,
  PluginIcon,
  PluginLifecycleContribution,
  PluginMarkdownFenceContribution,
  PluginMcpContribution,
  PluginMcpScope,
  PluginPermission,
  PluginRepositoryObject,
  PluginSlot,
  PluginStatusBadgeContribution,
  StandalonePluginManifest,
} from "./manifest.ts";

import type {
  MuqunPackageConfig,
  MuqunPackageManifest,
  PermissionsOf,
  PluginPermission,
} from "./manifest.ts";
import type {
  WebViewGitSummary,
  WebViewPullRequestSummary,
  WebViewRpcDefinition,
  WebViewRpcMethods,
  WebViewSessionContext,
  WebViewSurfaceContext,
  WebViewTargetContext,
  WebViewWorkspaceContext,
} from "./webview-context.ts";

/** Native view descriptions for the local one-shot Bun protocol. */
export type Tone = "muted" | "accent" | "info" | "success" | "warning" | "danger";

export type LayoutProps = {
  key?: string;
  width?: number;
  height?: number | "fill";
  gap?: number;
  wrap?: boolean;
  align?: "start" | "center" | "end";
  justify?: "start" | "center" | "end";
  surface?: "subtle";
  tone?: Tone;
  paddingX?: number;
  paddingY?: number;
  grow?: boolean;
};
export type ContainerProps = LayoutProps & { children: readonly ViewNode[] };
export type TextProps = {
  text: string;
  font?: "body" | "ui" | "small";
  tone?: Tone;
  width?: number;
  height?: number;
  rotate?: number;
  truncate?: boolean;
  grow?: boolean;
};
export type HeadingProps = {
  text: string;
  tone?: Tone;
  level?: 1 | 2 | 3;
};
export type ButtonProps = {
  label: string;
  action: string;
  variant?: "outline" | "ghost";
  size?: "regular" | "small";
  ariaLabel?: string;
  width?: number;
  height?: number;
};

export const Column = (props: ContainerProps) => ({ ...props, type: "column" as const });
export const Row = (props: ContainerProps) => ({ ...props, type: "row" as const });
export type ScrollAreaProps = {
  key: string;
  axis: "horizontal" | "vertical";
  height?: number | "fill";
  children: readonly ViewNode[];
};
export const ScrollArea = (props: ScrollAreaProps) => ({ ...props, type: "scrollarea" as const });
export type CardProps = {
  key: string;
  label: string;
  action?: string;
  variant?: "raised" | "elevated" | "ghost";
  tone?: Tone;
  children: readonly ViewNode[];
};
export const Card = (props: CardProps) => ({ ...props, type: "card" as const });
/** Inline PNG/JPEG/WebP thumbnail; URLs are never fetched by Desktop. */
export type AvatarProps = { name: string; image?: string; size?: number };
export const Avatar = (props: AvatarProps) => ({ ...props, type: "avatar" as const });

/** Branded media URI produced by `writePluginMedia` or an inline PNG/JPEG/WebP data URI. */
export type MediaSrc =
  | `media:${string}`
  | `data:image/${"png" | "jpeg" | "webp" | "svg+xml"};base64,${string}`
  | (string & {});

/** Original aspect ratio is preserved. Pass a `media:filename` written for this view
 * in `MUQUN_PLUGIN_MEDIA_DIR`, or an inline PNG/JPEG/WebP data URI. */
export type ImageProps = { src: MediaSrc; alt: string; width?: number; height?: number };
export const Image = (props: ImageProps) => ({ ...props, type: "image" as const });
export type BadgeProps = { text: string; tone?: Tone };
export const Badge = (props: BadgeProps) => ({ ...props, type: "badge" as const });
export const Text = (props: TextProps) => ({ ...props, type: "text" as const });
export const Heading = ({ text, tone, level }: HeadingProps) => ({
  type: "heading" as const,
  text,
  ...(tone !== undefined ? { tone } : {}),
  ...(level !== undefined ? { level } : {}),
});
export type MarkdownProps = { text: string; anchor?: string };
export const Markdown = (props: MarkdownProps) => ({ ...props, type: "markdown" as const });
export const Button = (props: ButtonProps) => ({ ...props, type: "button" as const });

export type DividerProps = { tone?: Tone };
export const Divider = (props: DividerProps = {}) => ({ ...props, type: "divider" as const });

export type CodeBlockProps = {
  code: string;
  language?: string;
  label?: string;
  maxHeight?: number;
};
export const CodeBlock = (props: CodeBlockProps) => ({ ...props, type: "codeblock" as const });

export type KeyValueItem = {
  label: string;
  value: string;
  tone?: Tone;
  mono?: boolean;
};
export type KeyValueProps = { items: readonly KeyValueItem[] };
export const KeyValue = (props: KeyValueProps) => ({ ...props, type: "keyvalue" as const });

export type EmptyStateProps = {
  title: string;
  description?: string;
  action?: { label: string; action: string };
};
export const EmptyState = (props: EmptyStateProps) => ({ ...props, type: "emptystate" as const });

export type LinkButtonProps = {
  label: string;
  /** External `https://` or `http://` URL opened in the system browser. */
  href?: string;
  /** Workspace-relative or absolute file path opened in Desktop's built-in Viewer. */
  file?: string;
  /** Optional 1-based line number when opening `file`. */
  line?: number;
  variant?: "outline" | "ghost";
  size?: "regular" | "small";
};
export const LinkButton = (props: LinkButtonProps) => ({ ...props, type: "linkbutton" as const });

export type SelectProps = {
  key: string;
  label: string;
  options: readonly { label: string; action: string; selected?: boolean }[];
};
export const Select = (props: SelectProps) => ({ ...props, type: "select" as const });

export type TextFieldProps = {
  name: string;
  label: string;
  value?: string;
  multiline?: boolean;
  placeholder?: string;
};
export const TextField = (props: TextFieldProps) => ({ ...props, type: "textfield" as const });

export type CheckboxFieldProps = {
  name: string;
  label: string;
  checked?: boolean;
  description?: string;
};
export const CheckboxField = (props: CheckboxFieldProps) => ({
  ...props,
  type: "checkboxfield" as const,
});

export type SelectFieldOption = { value: string; label: string };
export type SelectFieldProps = {
  name: string;
  label: string;
  value?: string;
  options: readonly SelectFieldOption[];
};
export const SelectField = (props: SelectFieldProps) => ({
  ...props,
  type: "selectfield" as const,
});

export type FormFieldNode =
  | ReturnType<typeof TextField>
  | ReturnType<typeof CheckboxField>
  | ReturnType<typeof SelectField>;

export type TerminalButtonProps = { label: string; entry: string };
export const TerminalButton = (props: TerminalButtonProps) => ({
  ...props,
  type: "terminalbutton" as const,
});
export type FormProps = {
  action: string;
  submitLabel: string;
  inline?: boolean;
  showLabels?: boolean;
  children: readonly FormFieldNode[];
};
export const Form = (props: FormProps) => ({ ...props, type: "form" as const });

/** A root view backed by an instance-owned loopback service. */
export type WebViewProps = { entry: string };
export const WebView = ({ entry }: WebViewProps) => ({ type: "webview" as const, entry });

export type ViewNode =
  | ReturnType<typeof Select>
  | ReturnType<typeof TerminalButton>
  | ReturnType<typeof Form>
  | ({ type: "scrollarea" } & ScrollAreaProps)
  | ({ type: "card" } & CardProps)
  | ReturnType<typeof Avatar>
  | ReturnType<typeof Image>
  | ReturnType<typeof Badge>
  | ReturnType<typeof Divider>
  | ReturnType<typeof CodeBlock>
  | ReturnType<typeof KeyValue>
  | ReturnType<typeof EmptyState>
  | ReturnType<typeof LinkButton>
  | ({ type: "column" | "row" } & ContainerProps)
  | ReturnType<typeof Markdown>
  | ({ type: "text" } & TextProps)
  | ({ type: "heading" } & HeadingProps)
  | ({ type: "button" } & ButtonProps);

/** Host side-effects returned alongside a native view render. */
export type BaseViewEffect =
  | Readonly<{
      type: "toast";
      title: string;
      detail?: string;
      level?: "info" | "success" | "warning" | "error";
    }>
  | Readonly<{ type: "copyText"; text: string }>
  | Readonly<{ type: "openExternalUrl"; url: string }>
  | Readonly<{ type: "openFile"; path: string; line?: number }>
  | Readonly<{ type: "openTerminal"; entry: string }>
  | Readonly<{
      type: "statusBadge";
      badge: Readonly<{ text: string; tone?: Tone }> | null;
    }>;

export type DraftViewEffect =
  | Readonly<{ type: "appendDraft"; text: string }>
  | Readonly<{
      type: "prefillNewSession";
      prompt: string;
      cwd?: string;
      title?: string;
    }>;

/** Sanitized, credential-free Desktop preferences snapshot used by `"config.sync"` plugins. */
export type ConfigSyncSnapshot = Readonly<{
  schemaVersion: 1;
  exportedAtMs: number;
  userConfig: Readonly<Record<string, unknown>>;
  installedPlugins: Readonly<Record<string, string>>;
  digest: string;
}>;

export type ConfigSyncEffectPayload = Readonly<{
  userConfig: Readonly<Record<string, unknown>>;
}>;

export type ConfigSyncViewEffect = Readonly<{
  type: "applyConfigSync";
  snapshot: ConfigSyncEffectPayload;
}>;

export type ViewEffectFor<
  Permissions extends readonly PluginPermission[] = readonly PluginPermission[],
> =
  | BaseViewEffect
  | ("composer.draft.append" extends Permissions[number] ? DraftViewEffect : never)
  | ("config.sync" extends Permissions[number] ? ConfigSyncViewEffect : never);

export type ViewEffect = BaseViewEffect | DraftViewEffect | ConfigSyncViewEffect;

/** Convenience constructors for host side-effects returned from `definePlugin` or lifecycle hooks. */
export const effect = Object.freeze({
  toast(options: {
    title: string;
    detail?: string;
    level?: "info" | "success" | "warning" | "error";
  }): BaseViewEffect {
    return { type: "toast", ...options };
  },
  copyText(text: string): BaseViewEffect {
    return { type: "copyText", text };
  },
  openExternalUrl(url: string): BaseViewEffect {
    return { type: "openExternalUrl", url };
  },
  openFile(path: string, line?: number): BaseViewEffect {
    return line !== undefined ? { type: "openFile", path, line } : { type: "openFile", path };
  },
  openTerminal(entry: string): BaseViewEffect {
    return { type: "openTerminal", entry };
  },
  statusBadge(badge: { text: string; tone?: Tone } | null): BaseViewEffect {
    return { type: "statusBadge", badge };
  },
  appendDraft(text: string): DraftViewEffect {
    return { type: "appendDraft", text };
  },
  prefillNewSession(options: {
    prompt: string;
    cwd?: string;
    title?: string;
  }): DraftViewEffect {
    return { type: "prefillNewSession", ...options };
  },
  applyConfigSync(snapshot: ConfigSyncEffectPayload): ConfigSyncViewEffect {
    return { type: "applyConfigSync", snapshot };
  },
});

export type ViewResult<
  Permissions extends readonly PluginPermission[] = readonly PluginPermission[],
> =
  | ViewNode
  | ReturnType<typeof WebView>
  | Readonly<{
      view: ViewNode | ReturnType<typeof WebView>;
      effects?: readonly ViewEffectFor<Permissions>[];
    }>;

export type ViewResponse = {
  version: 1;
  view: ViewNode | ReturnType<typeof WebView>;
  effects?: readonly ViewEffect[];
};

/** Desktop settings for this invocation; native views inherit colors from the host. */
export type PluginThemeContext = Readonly<{
  id: string;
  colorScheme: "light" | "dark";
  preference: "system" | "light" | "dark";
  reducedMotion: boolean;
  reducedTransparency: boolean;
  textScale: number;
  /** Custom global window opacity (`0..=1`) when configured by the user. */
  windowOpacity?: number;
}>;

export type PluginCapabilities = Readonly<{
  webviewEntry: boolean;
  nativeLayout: boolean;
  nativePresentation: boolean;
  nativeImages: boolean;
  fillLayout: boolean;
  markdownAnchors: boolean;
  nativeSelect: boolean;
  nativeEffects?: boolean;
  persistentDataDir?: boolean;
  gatewayBridge?: boolean;
}>;

export type PluginContext<
  Spec = readonly PluginPermission[],
> = Readonly<{
  locale: string;
  workspace?: WebViewWorkspaceContext;
  session?: WebViewSessionContext;
  surface?: WebViewSurfaceContext;
  target?: WebViewTargetContext;
  capabilities: PluginCapabilities;
  theme: PluginThemeContext;
  form: Readonly<Record<string, string>>;
  platform: "linux" | "macos" | "windows";
  desktopVersion: string;
}> &
  ("gateway.bridge" extends PermissionsOf<Spec>[number]
    ? Readonly<{ gateway?: GatewayBridgeClient }>
    : Readonly<Record<never, never>>);

export type PluginContextInput = Omit<PluginContext, "form" | "capabilities"> &
  Partial<Pick<PluginContext, "form" | "capabilities">>;

export type Plugin = (action?: string, context?: PluginContextInput) => Promise<ViewResponse>;

function isViewEnvelope(
  value: ViewResult<readonly PluginPermission[]>,
): value is Readonly<{
  view: ViewNode | ReturnType<typeof WebView>;
  effects?: readonly ViewEffect[];
}> {
  return (
    value !== null &&
    typeof value === "object" &&
    "view" in value &&
    !("type" in value)
  );
}

export function definePlugin<
  Spec extends
    | MuqunPackageManifest<readonly PluginPermission[]>
    | MuqunPackageConfig<readonly PluginPermission[]>
    | readonly PluginPermission[] = readonly PluginPermission[],
>(
  render: (
    action: string,
    context: PluginContext<Spec>,
  ) => ViewResult<PermissionsOf<Spec>> | Promise<ViewResult<PermissionsOf<Spec>>>,
): Plugin {
  return async (action = "open", context) => {
    const snap = snapshot(context) as PluginContext<Spec>;
    const resolved = await render(action, snap);
    if (isViewEnvelope(resolved)) {
      return resolved.effects && resolved.effects.length > 0
        ? { version: 1, view: resolved.view, effects: resolved.effects }
        : { version: 1, view: resolved.view };
    }
    return { version: 1, view: resolved };
  };
}

// ---------------------------------------------------------------------------
// 100% Type-Safe Action Router (`defineActions` & `createPluginRouter`)
// ---------------------------------------------------------------------------

const MAX_ACTION_BYTES = 4096;

/** A branded string token produced by a typed action creator; directly assignable to `string` props. */
export type ActionToken<Name extends string = string, Payload = unknown> = string & {
  readonly __actionName?: Name;
  readonly __actionPayload?: Payload;
};

export interface ActionCodec<Payload> {
  readonly kind: "void" | "json";
  encode(name: string, payload: Payload): string;
  decode(raw: string): { ok: true; value: Payload } | { ok: false };
}

export const action = Object.freeze({
  /** An action taking no parameters (encoded as the bare route name, e.g. `"open"`). */
  void(): ActionCodec<void> {
    return {
      kind: "void",
      encode(name) {
        return assertBoundedAction(name);
      },
      decode(raw) {
        return raw === "" ? { ok: true, value: undefined } : { ok: false };
      },
    };
  },
  /** An action carrying a JSON-serializable typed payload (`"<name>:<json>"`). */
  json<T>(validate?: (value: unknown) => value is T): ActionCodec<T> {
    return {
      kind: "json",
      encode(name, payload) {
        const serialized = `${name}:${JSON.stringify(payload)}`;
        return assertBoundedAction(serialized);
      },
      decode(raw) {
        if (!raw.startsWith(":")) return { ok: false };
        try {
          const parsed: unknown = JSON.parse(raw.slice(1));
          if (validate && !validate(parsed)) return { ok: false };
          return { ok: true, value: parsed as T };
        } catch {
          return { ok: false };
        }
      },
    };
  },
});

function assertBoundedAction(encoded: string): string {
  if (encoded.length === 0 || Buffer.byteLength(encoded) > MAX_ACTION_BYTES) {
    throw new Error(`Encoded plugin action must be between 1 and ${MAX_ACTION_BYTES} bytes.`);
  }
  return encoded;
}

export type ActionSchemaMap = Record<string, ActionCodec<any>>;

export type ActionPayloadOf<C> = C extends ActionCodec<infer P> ? P : never;

export type ActionCreator<Name extends string, Payload> = [Payload] extends [void]
  ? () => ActionToken<Name, void>
  : (payload: Payload) => ActionToken<Name, Payload>;

export type DecodedAction<Schemas extends ActionSchemaMap> = {
  [K in keyof Schemas & string]: Readonly<{
    name: K;
    payload: ActionPayloadOf<Schemas[K]>;
  }>;
}[keyof Schemas & string];

export type DefinedActions<Schemas extends ActionSchemaMap> = Readonly<{
  [K in keyof Schemas & string]: ActionCreator<K, ActionPayloadOf<Schemas[K]>>;
}> &
  Readonly<{
    match(rawAction: string): DecodedAction<Schemas> | null;
  }>;

/** Define a strongly-typed action table shared across buttons, cards, selects, notifications, and handlers. */
export function defineActions<Schemas extends ActionSchemaMap>(
  schemas: Schemas,
): DefinedActions<Schemas> {
  const creators: Record<string, unknown> = {};
  for (const [name, codec] of Object.entries(schemas)) {
    if (!name.trim() || name.includes(":")) {
      throw new Error(`Invalid action route name "${name}": must be non-empty and not contain ":".`);
    }
    creators[name] = (payload?: unknown) => codec.encode(name, payload);
  }
  creators.match = (rawAction: string): DecodedAction<Schemas> | null => {
    const colon = rawAction.indexOf(":");
    const head = colon === -1 ? rawAction : rawAction.slice(0, colon);
    const tail = colon === -1 ? "" : rawAction.slice(colon);
    const codec = schemas[head];
    if (!codec) return null;
    const decoded = codec.decode(tail);
    if (!decoded.ok) return null;
    return { name: head, payload: decoded.value } as DecodedAction<Schemas>;
  };
  return Object.freeze(creators) as DefinedActions<Schemas>;
}

export type PluginRouteHandlers<
  Schemas extends ActionSchemaMap,
  Spec extends
    | MuqunPackageManifest<readonly PluginPermission[]>
    | MuqunPackageConfig<readonly PluginPermission[]>
    | readonly PluginPermission[] = readonly PluginPermission[],
> = {
  readonly [K in keyof Schemas & string]: (
    payload: ActionPayloadOf<Schemas[K]>,
    context: PluginContext<Spec>,
  ) => ViewResult<PermissionsOf<Spec>> | Promise<ViewResult<PermissionsOf<Spec>>>;
};

export interface PluginRouterOptions<
  Spec extends
    | MuqunPackageManifest<readonly PluginPermission[]>
    | MuqunPackageConfig<readonly PluginPermission[]>
    | readonly PluginPermission[] = readonly PluginPermission[],
> {
  readonly fallback?: (
    rawAction: string,
    context: PluginContext<Spec>,
  ) => ViewResult<PermissionsOf<Spec>> | Promise<ViewResult<PermissionsOf<Spec>>>;
}

/** Build a type-safe `Plugin` that dispatches every declared route to its strongly-typed handler. */
export function createPluginRouter<
  Schemas extends ActionSchemaMap,
  Spec extends
    | MuqunPackageManifest<readonly PluginPermission[]>
    | MuqunPackageConfig<readonly PluginPermission[]>
    | readonly PluginPermission[] = readonly PluginPermission[],
>(
  actions: DefinedActions<Schemas>,
  handlers: PluginRouteHandlers<Schemas, Spec>,
  options: PluginRouterOptions<Spec> = {},
): Plugin {
  return definePlugin<Spec>((rawAction, context) => {
    const matched = actions.match(rawAction);
    if (matched) {
      const handler = handlers[matched.name];
      return handler(matched.payload, context);
    }
    if (options.fallback) {
      return options.fallback(rawAction, context);
    }
    throw new Error(`Unhandled plugin action: ${rawAction}`);
  });
}

// ---------------------------------------------------------------------------
// 100% Type-Safe Form Schema (`defineForm` & `field`)
// ---------------------------------------------------------------------------

export interface FormFieldDescriptor<Value> {
  readonly defaultValue: Value;
  toNode(name: string, currentValue: Value | undefined): FormFieldNode;
  parse(raw: string | undefined): Value;
}

export const field = Object.freeze({
  text(options: {
    label: string;
    default?: string;
    multiline?: boolean;
    placeholder?: string;
  }): FormFieldDescriptor<string> {
    const fallback = options.default ?? "";
    return {
      defaultValue: fallback,
      toNode(name, current) {
        return TextField({
          name,
          label: options.label,
          value: current ?? fallback,
          ...(options.multiline !== undefined ? { multiline: options.multiline } : {}),
          ...(options.placeholder !== undefined ? { placeholder: options.placeholder } : {}),
        });
      },
      parse(raw) {
        return raw ?? fallback;
      },
    };
  },
  checkbox(options: {
    label: string;
    default?: boolean;
    description?: string;
  }): FormFieldDescriptor<boolean> {
    const fallback = options.default ?? false;
    return {
      defaultValue: fallback,
      toNode(name, current) {
        return CheckboxField({
          name,
          label: options.label,
          checked: current ?? fallback,
          ...(options.description !== undefined ? { description: options.description } : {}),
        });
      },
      parse(raw) {
        if (raw === undefined) return fallback;
        return raw === "true" || raw === "1" || raw === "on";
      },
    };
  },
  select<const Value extends string>(options: {
    label: string;
    options: readonly Value[] | readonly { value: Value; label: string }[];
    default: Value;
  }): FormFieldDescriptor<Value> {
    const normalized: SelectFieldOption[] = options.options.map((entry) =>
      typeof entry === "string" ? { value: entry, label: entry } : entry,
    );
    const allowed = new Set<string>(normalized.map((item) => item.value));
    return {
      defaultValue: options.default,
      toNode(name, current) {
        const chosen = current !== undefined && allowed.has(current) ? current : options.default;
        return SelectField({
          name,
          label: options.label,
          value: chosen,
          options: normalized,
        });
      },
      parse(raw) {
        return raw !== undefined && allowed.has(raw) ? (raw as Value) : options.default;
      },
    };
  },
});

export type FormSchemaMap = Record<string, FormFieldDescriptor<any>>;

export type FormValuesOf<Schema extends FormSchemaMap> = Readonly<{
  [K in keyof Schema]: Schema[K] extends FormFieldDescriptor<infer V> ? V : never;
}>;

export interface DefinedForm<Schema extends FormSchemaMap> {
  readonly action: string;
  render(options: {
    submitLabel: string;
    values?: Partial<FormValuesOf<Schema>>;
    action?: string;
    inline?: boolean;
    showLabels?: boolean;
  }): ReturnType<typeof Form>;
  parse(source: Pick<PluginContext, "form"> | Readonly<Record<string, string>>): FormValuesOf<Schema>;
}

/** Define a form whose field names and parsed `context.form` types stay 100% synchronized. */
export function defineForm<Schema extends FormSchemaMap>(
  formAction: string,
  schema: Schema,
): DefinedForm<Schema> {
  if (!formAction.trim()) {
    throw new Error("`defineForm` requires a non-empty action string.");
  }
  const entries = Object.entries(schema);
  if (entries.length === 0) {
    throw new Error("`defineForm` requires at least one field.");
  }
  for (const [name] of entries) {
    if (!name.trim()) throw new Error("Form field names must be non-empty.");
  }
  return Object.freeze<DefinedForm<Schema>>({
    action: formAction,
    render({ submitLabel, values, action: overrideAction, inline, showLabels }) {
      const children = entries.map(([name, descriptor]) =>
        descriptor.toNode(name, values?.[name as keyof Schema]),
      );
      return Form({
        action: overrideAction ?? formAction,
        submitLabel,
        ...(inline !== undefined ? { inline } : {}),
        ...(showLabels !== undefined ? { showLabels } : {}),
        children,
      });
    },
    parse(source) {
      const rawMap =
        "form" in source &&
        source.form !== null &&
        typeof source.form === "object" &&
        !("parse" in source)
          ? (source as Pick<PluginContext, "form">).form
          : (source as Readonly<Record<string, string>>);
      const parsed: Record<string, unknown> = {};
      for (const [name, descriptor] of entries) {
        parsed[name] = descriptor.parse(rawMap[name]);
      }
      return Object.freeze(parsed) as FormValuesOf<Schema>;
    },
  });
}

// ---------------------------------------------------------------------------
// Plugin Runtime, Media, Persistent Store, Notifications, Commands & Gateway Bridge
// ---------------------------------------------------------------------------

function withProtectedStdout<T>(work: () => Promise<T>): Promise<T> {
  const { log, info, debug } = console;
  const diagnostic = console.error.bind(console);
  console.log = console.info = console.debug = diagnostic;
  return work().finally(() => {
    console.log = log;
    console.info = info;
    console.debug = debug;
  });
}

/** Run once from the Bun entry point; keep render diagnostics out of the response. */
export async function runPlugin(plugin: Plugin): Promise<void> {
  await withProtectedStdout(async () => {
    let context: unknown;
    try {
      context = JSON.parse(process.env.MUQUN_PLUGIN_CONTEXT || "null");
    } catch {
      context = undefined;
    }
    const response = await plugin(
      process.env.MUQUN_PLUGIN_ACTION,
      snapshot(context, process.env.MUQUN_PLUGIN_LOCALE),
    );
    process.stdout.write(JSON.stringify(response) + "\n");
  });
}

export interface PluginNotice {
  readonly title: string;
  readonly body: string;
  readonly action: string;
}

export type NotificationPoller = (context: PluginContext) =>
  | readonly PluginNotice[]
  | Promise<readonly PluginNotice[]>;

/** Define a background `notificationEntry` poller with typed context and notice validation. */
export function defineNotificationPoller(poller: NotificationPoller): NotificationPoller {
  return poller;
}

/** Execute a `notificationEntry` poller safely without stdout console contamination. */
export async function runNotificationPoller(poller: NotificationPoller): Promise<void> {
  await withProtectedStdout(async () => {
    let rawContext: unknown;
    try {
      rawContext = JSON.parse(process.env.MUQUN_PLUGIN_CONTEXT || "null");
    } catch {
      rawContext = undefined;
    }
    const notices = (await poller(snapshot(rawContext, process.env.MUQUN_PLUGIN_LOCALE)))
      .filter(
        (item) =>
          typeof item.title === "string" &&
          item.title.trim().length > 0 &&
          typeof item.action === "string" &&
          item.action.length > 0 &&
          Buffer.byteLength(item.action) <= MAX_ACTION_BYTES,
      )
      .slice(0, 5)
      .map((item) => ({
        title: item.title.slice(0, 240),
        body: String(item.body ?? "").slice(0, 500),
        action: item.action,
      }));
    process.stdout.write(JSON.stringify({ notices }) + "\n");
  });
}

export interface CommandScriptResponse {
  readonly toast?: Readonly<{
    title: string;
    detail?: string;
    level?: "info" | "success" | "warning" | "error";
  }>;
  readonly openUrl?: string;
  readonly markdown?: string;
  readonly composerText?: string;
}

export type CommandHandler = (
  commandId: string,
  context: PluginContext,
) => CommandScriptResponse | Promise<CommandScriptResponse>;

export function defineCommand(handler: CommandHandler): CommandHandler {
  return handler;
}

/** Run a standalone command script and emit a structured `BunScriptResponse` on stdout. */
export async function runCommand(handler: CommandHandler): Promise<void> {
  await withProtectedStdout(async () => {
    let rawContext: unknown;
    try {
      rawContext = JSON.parse(process.env.MUQUN_PLUGIN_CONTEXT || "null");
    } catch {
      rawContext = undefined;
    }
    const result = await handler(
      process.env.MUQUN_COMMAND_ID || "default",
      snapshot(rawContext, process.env.MUQUN_PLUGIN_LOCALE),
    );
    const wire: Record<string, unknown> = {};
    if (result.toast) wire.toast = result.toast;
    if (result.openUrl) wire.open_url = result.openUrl;
    if (result.markdown !== undefined) wire.markdown = result.markdown;
    if (result.composerText) wire.composer_text = result.composerText;
    process.stdout.write(JSON.stringify(wire) + "\n");
  });
}

/** Write a PNG/JPEG/WebP image into `MUQUN_PLUGIN_MEDIA_DIR` and return its `media:<filename>` URI. */
export async function writePluginMedia(
  filename: string,
  bytes: Uint8Array | ArrayBuffer | string,
): Promise<`media:${string}`> {
  const dir = process.env.MUQUN_PLUGIN_MEDIA_DIR;
  if (!dir) {
    throw new Error("`MUQUN_PLUGIN_MEDIA_DIR` is unavailable outside a native view render.");
  }
  if (
    !filename ||
    filename.length > 128 ||
    filename.startsWith(".") ||
    !/^[A-Za-z0-9._-]+$/.test(filename)
  ) {
    throw new Error(
      `Invalid media filename "${filename}": expected 1..128 ASCII [A-Za-z0-9._-] characters not starting with a dot.`,
    );
  }
  const content =
    typeof bytes === "string"
      ? Buffer.from(bytes, "base64")
      : bytes instanceof ArrayBuffer
        ? new Uint8Array(bytes)
        : bytes;
  await fsWriteFile(join(dir, filename), content);
  return `media:${filename}`;
}

/**
 * Return the per-plugin persistent data directory (`MUQUN_PLUGIN_DATA_DIR`), which survives
 * plugin package updates and Desktop restarts.
 */
export function getPluginDataDir(): string {
  const dir = process.env.MUQUN_PLUGIN_DATA_DIR;
  if (!dir) {
    throw new Error("`MUQUN_PLUGIN_DATA_DIR` is not set in this environment.");
  }
  return dir;
}

export interface PluginStore<T> {
  read(): Promise<T>;
  write(value: T): Promise<void>;
  update(updater: (current: T) => T | Promise<T>): Promise<T>;
}

/**
 * Create a crash-safe, atomically persisted JSON store inside `MUQUN_PLUGIN_DATA_DIR`.
 */
export function createPluginStore<T>(options: {
  name: string;
  defaults: T;
  parse?: (raw: unknown) => T;
  directory?: string;
}): PluginStore<T> {
  const fileKey = options.name.replace(/\.json$/i, "");
  if (!fileKey || !/^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/.test(fileKey) || fileKey.includes("..")) {
    throw new Error(`Invalid store name "${options.name}".`);
  }
  const resolveDir = () => options.directory ?? getPluginDataDir();

  async function read(): Promise<T> {
    const file = join(resolveDir(), `${fileKey}.json`);
    try {
      const raw = await fsReadFile(file, "utf8");
      const decoded: unknown = JSON.parse(raw);
      return options.parse ? options.parse(decoded) : (decoded as T);
    } catch {
      return structuredClone(options.defaults);
    }
  }

  async function write(value: T): Promise<void> {
    const dir = resolveDir();
    await mkdir(dir, { recursive: true });
    const target = join(dir, `${fileKey}.json`);
    const temp = join(dir, `.${fileKey}.${randomBytes(6).toString("hex")}.tmp`);
    await fsWriteFile(temp, JSON.stringify(value, null, 2) + "\n", "utf8");
    await rename(temp, target);
  }

  return Object.freeze<PluginStore<T>>({
    read,
    write,
    async update(updater) {
      const next = await updater(await read());
      await write(next);
      return next;
    },
  });
}

// ---------------------------------------------------------------------------
// Scoped Gateway Bridge Client (`permissions: ["gateway.bridge"]`)
// ---------------------------------------------------------------------------

export interface GatewayBridgeClient {
  getMeta(): Promise<Record<string, unknown>>;
  getCapabilities(): Promise<Record<string, unknown>>;
  getFleetSelf(): Promise<Record<string, unknown>>;
  listPeers(): Promise<unknown>;
  listAgents(): Promise<unknown>;
  getAgentCatalog(agentId?: string): Promise<unknown>;
  listAgentSessions(params?: { limit?: number; cursor?: string }): Promise<unknown>;
  listOrchestrations(): Promise<unknown>;
  listMcpUpstreams(): Promise<unknown>;
  callMcpTool(
    upstreamId: string,
    tool: string,
    args?: Record<string, unknown>,
  ): Promise<unknown>;
}

/**
 * Connect to Desktop's ephemeral loopback Gateway bridge (`MUQUN_GATEWAY_BRIDGE_URL`).
 * Requires `"gateway.bridge"` in `muqun.permissions`. Raw Gateway pairing credentials are never exposed.
 */
export function createGatewayBridgeClient(options?: {
  baseUrl?: string;
  token?: string;
  fetch?: typeof globalThis.fetch;
}): GatewayBridgeClient | undefined {
  const baseUrl = options?.baseUrl ?? process.env.MUQUN_GATEWAY_BRIDGE_URL;
  const token = options?.token ?? process.env.MUQUN_GATEWAY_BRIDGE_TOKEN;
  if (!baseUrl || !token) return undefined;
  const fetchImpl = options?.fetch ?? globalThis.fetch;

  async function request(path: string, init?: RequestInit): Promise<unknown> {
    const url = new URL(path, baseUrl);
    const res = await fetchImpl(url.toString(), {
      ...init,
      headers: {
        authorization: `Bearer ${token}`,
        "content-type": "application/json",
        ...(init?.headers as Record<string, string> | undefined),
      },
    });
    if (!res.ok) {
      const detail = await res.text().catch(() => "");
      throw new Error(`Gateway bridge ${path} failed (${res.status}): ${detail || res.statusText}`);
    }
    return res.json();
  }

  return Object.freeze<GatewayBridgeClient>({
    getMeta: () => request("/api/meta") as Promise<Record<string, unknown>>,
    getCapabilities: () => request("/api/capabilities") as Promise<Record<string, unknown>>,
    getFleetSelf: () => request("/api/fleet/self") as Promise<Record<string, unknown>>,
    listPeers: () => request("/api/peers"),
    listAgents: () => request("/api/agent-status"),
    getAgentCatalog(agentId) {
      const qs = new URLSearchParams();
      if (agentId) qs.set("agent_id", agentId);
      const suffix = qs.toString();
      return request(`/api/agent-catalog${suffix ? `?${suffix}` : ""}`);
    },
    listAgentSessions(params) {
      const qs = new URLSearchParams();
      if (params?.limit !== undefined) qs.set("limit", String(params.limit));
      if (params?.cursor) qs.set("cursor", params.cursor);
      const suffix = qs.toString();
      return request(`/api/agent-sessions/page${suffix ? `?${suffix}` : ""}`);
    },
    listOrchestrations: () => request("/api/orchestrations"),
    listMcpUpstreams: () => request("/api/mcp/upstreams"),
    callMcpTool(upstreamId, tool, args = {}) {
      return request(`/api/mcp/upstreams/${encodeURIComponent(upstreamId)}/call`, {
        method: "POST",
        body: JSON.stringify({ tool, arguments: args }),
      });
    },
  });
}

// ---------------------------------------------------------------------------
// Local WebView Service & Server-Side Typed RPC
// ---------------------------------------------------------------------------

/** A service entry runs once per mounted view. Register owned resources before awaiting startup. */
export interface WebViewServiceContext {
  readonly signal: AbortSignal;
  onClose(cleanup: () => void | Promise<void>): void;
}

export class WebViewServiceError extends Error {
  constructor(
    readonly code: "runtime-unavailable" | "backend-unavailable" | "invalid-endpoint",
  ) {
    super(code);
  }
}

export type WebViewRpcServerHandlers<Contract extends WebViewRpcMethods> = {
  readonly [M in keyof Contract & string]: (
    params: Contract[M]["params"],
    request: Request,
  ) => Contract[M]["result"] | Promise<Contract[M]["result"]>;
};

export interface WebViewRpcServer<Contract extends WebViewRpcMethods> {
  readonly token: string;
  readonly metaTag: string;
  withUrlToken(url: string | URL): URL;
  handle(request: Request): Promise<Response | null>;
  readonly __contract?: Contract;
}

function safeTokenEquals(expected: string, actual: string): boolean {
  const left = Buffer.from(expected, "utf8");
  const right = Buffer.from(actual, "utf8");
  return left.length === right.length && timingSafeEqual(left, right);
}

/**
 * Create a per-instance authenticated RPC dispatcher for `Bun.serve` inside `runWebViewService`.
 * Rejects unauthenticated cross-origin loopback requests automatically.
 */
export function createWebViewRpcServer<Contract extends WebViewRpcMethods>(
  definition: WebViewRpcDefinition<Contract>,
  handlers: WebViewRpcServerHandlers<Contract>,
  options?: { token?: string },
): WebViewRpcServer<Contract> {
  const token = options?.token ?? randomBytes(24).toString("base64url");
  const expectedAuth = `Bearer ${token}`;
  return Object.freeze({
    token,
    metaTag: `<meta name="muqun-rpc-token" content="${token}">`,
    withUrlToken(rawUrl: string | URL): URL {
      const next = new URL(String(rawUrl));
      next.hash = `muqun_token=${encodeURIComponent(token)}`;
      return next;
    },
    async handle(request: Request): Promise<Response | null> {
      const url = new URL(request.url);
      if (url.pathname !== definition.path) return null;
      if (request.method !== "POST") {
        return Response.json({ ok: false, error: "Method not allowed" }, { status: 405 });
      }
      const auth = request.headers.get("authorization") ?? "";
      if (!safeTokenEquals(expectedAuth, auth)) {
        return Response.json({ ok: false, error: "Unauthorized" }, { status: 401 });
      }
      let body: unknown;
      try {
        body = await request.json();
      } catch {
        return Response.json({ ok: false, error: "Invalid JSON body" }, { status: 400 });
      }
      const envelope = record(body);
      const method = typeof envelope.method === "string" ? envelope.method : "";
      const handler = Object.prototype.hasOwnProperty.call(handlers, method)
        ? handlers[method as keyof Contract & string]
        : undefined;
      if (!handler) {
        return Response.json({ ok: false, error: `Unknown RPC method: ${method}` }, { status: 404 });
      }
      try {
        const result = await handler(
          envelope.params as Contract[keyof Contract & string]["params"],
          request,
        );
        return Response.json({ ok: true, result });
      } catch (error) {
        const message = error instanceof Error ? error.message : "RPC execution failed";
        return Response.json({ ok: false, error: message }, { status: 500 });
      }
    },
  });
}

export async function runWebViewService(
  start: (context: WebViewServiceContext) => URL | string | Promise<URL | string>,
): Promise<void> {
  const lifetime = new AbortController();
  const cleanups: Array<() => void | Promise<void>> = [];
  const { stdin, stdout } = process;
  const close = () => lifetime.abort();
  const closed = new Promise<void>((resolve) => {
    lifetime.signal.addEventListener("abort", () => resolve(), { once: true });
  });
  const { log, info, debug } = console;
  console.log = console.info = console.debug = console.error.bind(console);
  stdin.once("end", close).once("close", close).once("error", close);
  stdin.resume();
  if (stdin.readableEnded || stdin.destroyed) close();
  try {
    if (lifetime.signal.aborted) return;
    const endpoint = await Promise.race([
      closed,
      start({
        signal: lifetime.signal,
        onClose(cleanup) {
          if (lifetime.signal.aborted) void Promise.resolve().then(cleanup).catch(() => {});
          else cleanups.push(cleanup);
        },
      }),
    ]);
    if (lifetime.signal.aborted) return;
    let url: URL;
    try {
      url = new URL(String(endpoint));
      if (
        url.protocol !== "http:" ||
        url.hostname !== "127.0.0.1" ||
        !url.port ||
        url.username ||
        url.password ||
        Buffer.byteLength(url.href) + 1 > 8192
      ) {
        throw new Error();
      }
    } catch {
      throw new WebViewServiceError("invalid-endpoint");
    }
    stdout.write(url.href + "\n");
    await closed;
  } catch (error) {
    if (!lifetime.signal.aborted) {
      const allowed = ["runtime-unavailable", "backend-unavailable", "invalid-endpoint"];
      const code =
        error instanceof WebViewServiceError && allowed.includes(error.code)
          ? error.code
          : "startup-failed";
      stdout.write("!muqun:webview:error:" + code + "\n");
      process.exitCode = 1;
    }
  } finally {
    close();
    stdin.off("end", close).off("close", close).off("error", close);
    stdin.pause();
    for (const cleanup of cleanups.reverse()) {
      try {
        await cleanup();
      } catch {
        process.exitCode = 1;
      }
    }
    Object.assign(console, { log, info, debug });
  }
}

// ---------------------------------------------------------------------------
// Context Snapshot Normalization
// ---------------------------------------------------------------------------

function record(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

function text(value: unknown, fallback: string): string {
  return typeof value === "string" && value.trim().length > 0 && value.length <= 128
    ? value
    : fallback;
}

function optionalText(value: unknown): string | undefined {
  return typeof value === "string" && value.length > 0 ? value : undefined;
}

function finiteCount(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

function parsePullRequest(raw: unknown): WebViewPullRequestSummary | undefined {
  const pr = record(raw);
  if (typeof pr.number !== "number" || !Number.isInteger(pr.number) || pr.number <= 0) {
    return undefined;
  }
  const url = optionalText(pr.url);
  if (!url) return undefined;
  const state = optionalText(pr.state);
  const title = optionalText(pr.title);
  return Object.freeze({
    number: pr.number,
    url,
    ...(state ? { state } : {}),
    ...(title ? { title } : {}),
    draft: pr.draft === true,
  });
}

function parseGitSummary(gitRaw: Record<string, unknown>): WebViewGitSummary {
  const optional: Record<string, string> = {};
  for (const key of ["repoRoot", "repoName", "branch", "sha", "worktree", "upstream", "remoteUrl", "host"]) {
    const value = optionalText(gitRaw[key]);
    if (value) optional[key] = value;
  }
  const pullRequest = parsePullRequest(gitRaw.pullRequest);
  return Object.freeze({
    ...optional,
    isWorktree: gitRaw.isWorktree === true,
    ahead: finiteCount(gitRaw.ahead),
    behind: finiteCount(gitRaw.behind),
    detached: gitRaw.detached === true,
    changedFiles: gitRaw.changedFiles as number,
    ...(pullRequest ? { pullRequest } : {}),
  });
}

function parseWorkspace(raw: unknown): WebViewWorkspaceContext | undefined {
  const ws = record(raw);
  if (typeof ws.path !== "string" || ws.path.length === 0) return undefined;
  const gitRaw = record(ws.git);
  const hasGit =
    ws.git !== null &&
    typeof ws.git === "object" &&
    !Array.isArray(ws.git) &&
    typeof gitRaw.changedFiles === "number";
  const git: WebViewGitSummary | undefined = hasGit ? parseGitSummary(gitRaw) : undefined;
  return Object.freeze({
    path: ws.path,
    ...(typeof ws.computer === "string" && ws.computer.length > 0 ? { computer: ws.computer } : {}),
    ...(typeof ws.isRemote === "boolean" ? { isRemote: ws.isRemote } : {}),
    ...(git ? { git } : {}),
  });
}

function parseSession(raw: unknown): WebViewSessionContext | undefined {
  const session = record(raw);
  if (typeof session.id !== "string" || session.id.length === 0) return undefined;
  return Object.freeze({
    id: session.id,
    title: typeof session.title === "string" ? session.title : "",
    agentId: typeof session.agentId === "string" ? session.agentId : "",
    status: typeof session.status === "string" ? session.status : "idle",
    ...(typeof session.model === "string" && session.model.length > 0
      ? { model: session.model }
      : {}),
  });
}

function parseSurface(raw: unknown): WebViewSurfaceContext | undefined {
  const surface = record(raw);
  const slot = surface.slot;
  if (
    (slot !== "tile" && slot !== "page" && slot !== "drawer" && slot !== "modal") ||
    typeof surface.instance !== "string" ||
    surface.instance.length === 0
  ) {
    return undefined;
  }
  return Object.freeze({ slot, instance: surface.instance });
}

function parseTarget(raw: unknown): WebViewTargetContext | undefined {
  const target = record(raw);
  const source = target.source;
  const validSource =
    source === "command" ||
    source === "composer" ||
    source === "session" ||
    source === "tool-card" ||
    source === "notification" ||
    source === "status-badge"
      ? source
      : undefined;
  const sessionId =
    typeof target.sessionId === "string" && target.sessionId.length > 0
      ? target.sessionId
      : undefined;
  const diffPath =
    typeof target.diffPath === "string" && target.diffPath.length > 0
      ? target.diffPath
      : undefined;
  if (!validSource && !sessionId && !diffPath) return undefined;
  return Object.freeze({
    ...(sessionId ? { sessionId } : {}),
    ...(diffPath ? { diffPath } : {}),
    ...(validSource ? { source: validSource } : {}),
  });
}

function snapshot(value: unknown, fallbackLocale = "en"): PluginContext {
  const context = record(value);
  const theme = record(context.theme);
  const caps = record(context.capabilities);
  const workspace = parseWorkspace(context.workspace);
  const session = parseSession(context.session);
  const surface = parseSurface(context.surface);
  const target = parseTarget(context.target);
  const gateway = createGatewayBridgeClient();
  const platform =
    process.platform === "darwin"
      ? "macos"
      : process.platform === "win32"
        ? "windows"
        : "linux";

  const capabilities: Record<string, boolean> = {
    webviewEntry: caps.webviewEntry === true,
    nativeLayout: caps.nativeLayout === true,
    nativePresentation: caps.nativePresentation === true,
    nativeImages: caps.nativeImages === true,
    fillLayout: caps.fillLayout === true,
    markdownAnchors: caps.markdownAnchors === true,
    nativeSelect: caps.nativeSelect === true,
  };
  if (typeof caps.nativeEffects === "boolean") capabilities.nativeEffects = caps.nativeEffects;
  if (typeof caps.persistentDataDir === "boolean") {
    capabilities.persistentDataDir = caps.persistentDataDir;
  }
  if (typeof caps.gatewayBridge === "boolean") capabilities.gatewayBridge = caps.gatewayBridge;

  return Object.freeze({
    locale: text(context.locale, text(fallbackLocale, "en")),
    ...(workspace ? { workspace } : {}),
    ...(session ? { session } : {}),
    ...(surface ? { surface } : {}),
    ...(target ? { target } : {}),
    ...(gateway ? { gateway } : {}),
    capabilities: Object.freeze(capabilities) as PluginCapabilities,
    form: Object.freeze(
      Object.fromEntries(
        Object.entries(record(context.form)).filter(([, entry]) => typeof entry === "string"),
      ),
    ) as Readonly<Record<string, string>>,
    theme: Object.freeze({
      id: text(theme.id, "default"),
      colorScheme: theme.colorScheme === "light" ? "light" : "dark",
      preference:
        theme.preference === "light" || theme.preference === "dark" ? theme.preference : "system",
      reducedMotion: theme.reducedMotion === true,
      reducedTransparency: theme.reducedTransparency === true,
      textScale:
        typeof theme.textScale === "number" &&
        Number.isFinite(theme.textScale) &&
        theme.textScale > 0
          ? theme.textScale
          : 1,
      ...(typeof theme.windowOpacity === "number" &&
      Number.isFinite(theme.windowOpacity) &&
      theme.windowOpacity >= 0 &&
      theme.windowOpacity <= 1
        ? { windowOpacity: theme.windowOpacity }
        : {}),
    }),
    platform:
      context.platform === "linux" ||
      context.platform === "macos" ||
      context.platform === "windows"
        ? context.platform
        : platform,
    desktopVersion: text(context.desktopVersion, "unknown"),
  });
}

export type PickPathOptions = Readonly<{
  kind: "file" | "directory";
  startDirectory?: string;
  title?: string;
}>;

/** Open the native picker from a user action. Cancellation resolves to null. */
export async function pickPath({
  kind,
  startDirectory,
  title,
}: PickPathOptions): Promise<string | null> {
  const executable = process.env.MUQUN_DESKTOP_EXECUTABLE;
  if (!executable) throw new Error("The Desktop file picker is unavailable.");
  const args = [executable, "--plugin-pick-path", kind];
  if (startDirectory !== undefined) args.push("--start-directory", startDirectory);
  if (title !== undefined) args.push("--title", title);
  const child = Bun.spawn(args, { stdin: "ignore", stdout: "pipe", stderr: "ignore" });
  const [status, raw] = await Promise.all([child.exited, new Response(child.stdout).text()]);
  if (status !== 0) throw new Error("The native file picker could not open.");
  const result: unknown = JSON.parse(raw);
  if (result !== null && (typeof result !== "string" || !result.length)) {
    throw new Error("The native file picker returned an invalid selection.");
  }
  return result;
}

// ---------------------------------------------------------------------------
// Inline Markdown Fence Renderers, Background Lifecycle & Idle-Hibernating Worker
// ---------------------------------------------------------------------------

export type FenceRenderInput = Readonly<{
  fenceId?: string;
  language: string;
  code: string;
  theme: PluginThemeContext & Readonly<{ colors?: Readonly<Record<string, string>> }>;
}>;

export type FenceRenderOutput =
  | Readonly<{ kind: "view"; view: ViewNode }>
  | Readonly<{
      kind: "svg";
      svg: string;
      alt?: string;
      width?: number;
      height?: number;
    }>
  | Readonly<{
      kind: "image";
      src: MediaSrc;
      alt?: string;
      width?: number;
      height?: number;
    }>
  | Readonly<{ kind: "markdown"; text: string }>;

export type LifecycleTrigger = "startup" | "configChanged" | "interval" | "disable";

export type LifecycleInput = Readonly<{
  event: LifecycleTrigger;
  syncSnapshot?: ConfigSyncSnapshot;
}>;

export type LifecycleResult<
  Permissions extends readonly PluginPermission[] = readonly PluginPermission[],
> = Readonly<{
  effects?: readonly ViewEffectFor<Permissions>[];
}>;

/** Read the sanitized config-sync snapshot provided to `"config.sync"` plugins. */
export async function readConfigSyncSnapshot(): Promise<ConfigSyncSnapshot | null> {
  const path = process.env.MUQUN_CONFIG_SYNC_FILE;
  if (!path) return null;
  try {
    const raw = await fsReadFile(path, "utf8");
    const parsed = JSON.parse(raw) as ConfigSyncSnapshot;
    return parsed && typeof parsed === "object" && parsed.userConfig ? parsed : null;
  } catch {
    return null;
  }
}

export interface PluginWorkerHandlers<
  Spec extends
    | MuqunPackageManifest<readonly PluginPermission[]>
    | MuqunPackageConfig<readonly PluginPermission[]>
    | readonly PluginPermission[] = readonly PluginPermission[],
> {
  renderFence?: (
    input: FenceRenderInput,
    context: PluginContext<Spec>,
  ) => FenceRenderOutput | Promise<FenceRenderOutput>;
  onLifecycle?: (
    input: LifecycleInput,
    context: PluginContext<Spec>,
  ) => LifecycleResult<PermissionsOf<Spec>> | void | Promise<LifecycleResult<PermissionsOf<Spec>> | void>;
  renderView?: (
    action: string,
    context: PluginContext<Spec>,
  ) => ViewResult<PermissionsOf<Spec>> | Promise<ViewResult<PermissionsOf<Spec>>>;
}

export interface PluginWorker {
  handle(method: string, params: unknown): Promise<unknown>;
}

/**
 * Define an on-demand resident Bun worker (`muqun.workerEntry`) that handles
 * inline Markdown code-fence rendering, background lifecycle/config-sync ticks,
 * and optional panel views over one multiplexed NDJSON stdio pipe (auto-hibernated
 * by Desktop after 60 seconds of inactivity).
 */
export function definePluginWorker<
  Spec extends
    | MuqunPackageManifest<readonly PluginPermission[]>
    | MuqunPackageConfig<readonly PluginPermission[]>
    | readonly PluginPermission[] = readonly PluginPermission[],
>(handlers: PluginWorkerHandlers<Spec>): PluginWorker {
  return Object.freeze({
    async handle(method: string, params: unknown): Promise<unknown> {
      const p = record(params);
      const ctx = snapshot(p.context, process.env.MUQUN_PLUGIN_LOCALE) as PluginContext<Spec>;
      if (method === "ping") {
        return {
          ok: true,
          capabilities: {
            fence: typeof handlers.renderFence === "function",
            lifecycle: typeof handlers.onLifecycle === "function",
            view: typeof handlers.renderView === "function",
          },
        };
      }
      if (method === "fence") {
        if (!handlers.renderFence) {
          throw new Error("Worker does not implement `renderFence`.");
        }
        const themeRaw = record(p.theme);
        const input: FenceRenderInput = {
          ...(typeof p.fenceId === "string" ? { fenceId: p.fenceId } : {}),
          language: typeof p.language === "string" ? p.language : "",
          code: typeof p.code === "string" ? p.code : "",
          theme: {
            ...ctx.theme,
            ...(themeRaw.colors && typeof themeRaw.colors === "object"
              ? { colors: themeRaw.colors as Readonly<Record<string, string>> }
              : {}),
          },
        };
        return await handlers.renderFence(input, ctx);
      }
      if (method === "lifecycle") {
        if (!handlers.onLifecycle) {
          return { effects: [] };
        }
        const rawEvent = p.event;
        const event: LifecycleTrigger =
          rawEvent === "configChanged" || rawEvent === "interval" || rawEvent === "disable"
            ? rawEvent
            : "startup";
        const syncSnapshot =
          p.syncSnapshot && typeof p.syncSnapshot === "object"
            ? (p.syncSnapshot as ConfigSyncSnapshot)
            : (await readConfigSyncSnapshot()) ?? undefined;
        const out = await handlers.onLifecycle(
          { event, ...(syncSnapshot ? { syncSnapshot } : {}) },
          ctx,
        );
        return { effects: out?.effects ?? [] };
      }
      if (method === "view") {
        if (!handlers.renderView) {
          throw new Error("Worker does not implement `renderView`.");
        }
        const action = typeof p.action === "string" && p.action.length > 0 ? p.action : "open";
        const rendered = await handlers.renderView(action, ctx);
        if (isViewEnvelope(rendered as ViewResult<readonly PluginPermission[]>)) {
          const env = rendered as Readonly<{
            view: ViewNode | ReturnType<typeof WebView>;
            effects?: readonly ViewEffect[];
          }>;
          return {
            version: 1,
            view: env.view,
            ...(env.effects ? { effects: env.effects } : {}),
          };
        }
        return { version: 1, view: rendered };
      }
      throw new Error(`Unknown worker method: ${method}`);
    },
  });
}

/** Run the NDJSON request/response worker loop on `stdin` -> `stdout`. */
export async function runPluginWorker(worker: PluginWorker): Promise<void> {
  await withProtectedStdout(async () => {
    const decoder = new TextDecoder();
    let buffer = "";
    for await (const chunk of process.stdin) {
      buffer += typeof chunk === "string" ? chunk : decoder.decode(chunk, { stream: true });
      let newline: number;
      while ((newline = buffer.indexOf("\n")) !== -1) {
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        if (!line) continue;
        let id: number | string | null = null;
        try {
          const msg = JSON.parse(line) as { id?: number | string; method?: string; params?: unknown };
          id = msg.id ?? null;
          if (msg.method === "shutdown") {
            process.stdout.write(JSON.stringify({ id, ok: true, result: null }) + "\n");
            return;
          }
          const result = await worker.handle(String(msg.method ?? ""), msg.params);
          process.stdout.write(JSON.stringify({ id, ok: true, result }) + "\n");
        } catch (err) {
          const message = err instanceof Error ? err.message : String(err);
          process.stdout.write(JSON.stringify({ id, ok: false, error: message }) + "\n");
        }
      }
    }
  });
}

// ---------------------------------------------------------------------------
// Zero-Dependency MCP Stdio Server (`contributes.mcp` + `permissions: ["mcp.provider"]`)
// ---------------------------------------------------------------------------

export type McpContentBlock =
  | Readonly<{ type: "text"; text: string }>
  | Readonly<{ type: "image"; data: string; mimeType: string }>
  | Readonly<{
      type: "resource";
      resource: Readonly<{ uri: string; mimeType?: string; text?: string; blob?: string }>;
    }>;

export interface McpToolCallResult {
  readonly content: readonly McpContentBlock[];
  readonly structuredContent?: Readonly<Record<string, unknown>>;
  readonly isError?: boolean;
}

export type McpToolReturnValue =
  | McpToolCallResult
  | string
  | Readonly<Record<string, unknown>>;

export interface McpToolDefinition<
  Args extends Record<string, unknown> = Record<string, unknown>,
> {
  readonly name: string;
  readonly description: string;
  readonly inputSchema: Readonly<{
    type: "object";
    properties?: Readonly<Record<string, unknown>>;
    required?: readonly string[];
    additionalProperties?: boolean;
  }>;
  readonly annotations?: Readonly<{
    title?: string;
    readOnlyHint?: boolean;
    destructiveHint?: boolean;
    idempotentHint?: boolean;
    openWorldHint?: boolean;
  }>;
  execute(args: Args): McpToolReturnValue | Promise<McpToolReturnValue>;
}

export interface McpSkillDefinition {
  readonly name: string;
  readonly description: string;
  readonly uri?: string;
  readonly content: string | (() => string | Promise<string>);
}

export interface McpServerOptions {
  readonly name: string;
  readonly version?: string;
  readonly instructions?: string;
  readonly tools: readonly McpToolDefinition<any>[];
  readonly skills?: readonly McpSkillDefinition[];
}

export interface McpServer {
  handleMessage(message: unknown): Promise<Record<string, unknown> | null>;
}

function isMcpToolCallResult(value: McpToolReturnValue): value is McpToolCallResult {
  return (
    typeof value === "object" &&
    value !== null &&
    Array.isArray((value as McpToolCallResult).content)
  );
}

function normalizeMcpToolOutput(output: McpToolReturnValue): McpToolCallResult {
  if (typeof output === "string") {
    return { content: [{ type: "text", text: output }] };
  }
  if (isMcpToolCallResult(output)) {
    return output;
  }
  return {
    content: [{ type: "text", text: JSON.stringify(output) }],
    structuredContent: output,
  };
}

/**
 * Define a zero-dependency MCP (`2025-03-26` + SEP-2640 skills) server for a Desktop
 * capability plugin (`contributes.mcp`). Automatically exposed to both Desktop and
 * Mobile App sessions through Gateway's Unified MCP Hub.
 */
export function defineMcpServer(options: McpServerOptions): McpServer {
  const serverName = options.name.trim();
  if (!serverName) {
    throw new Error("`defineMcpServer` requires a non-empty `name`.");
  }
  const serverVersion = options.version?.trim() || "0.1.0";
  const toolMap = new Map<string, McpToolDefinition<any>>();
  for (const tool of options.tools) {
    const toolName = tool.name.trim();
    if (!toolName || !/^[A-Za-z0-9_.-]{1,64}$/.test(toolName)) {
      throw new Error(`Invalid MCP tool name "${tool.name}".`);
    }
    if (toolMap.has(toolName)) {
      throw new Error(`Duplicate MCP tool name "${toolName}".`);
    }
    toolMap.set(toolName, tool);
  }
  const normalizedSkills = (options.skills ?? []).map((skill) => {
    const name = skill.name.trim();
    if (!name || !/^[A-Za-z0-9_.-]{1,64}$/.test(name)) {
      throw new Error(`Invalid MCP skill name "${skill.name}".`);
    }
    const uri = skill.uri?.trim() || `skill://${serverName}/${name}/SKILL.md`;
    return {
      name,
      description: skill.description.trim(),
      uri,
      content: skill.content,
    };
  });

  return Object.freeze<McpServer>({
    async handleMessage(message: unknown): Promise<Record<string, unknown> | null> {
      const msg = record(message);
      const hasId = Object.prototype.hasOwnProperty.call(msg, "id") && msg.id !== undefined;
      const id = msg.id ?? null;
      const method = typeof msg.method === "string" ? msg.method : "";
      const params = record(msg.params);

      // Notifications carry no `id` and expect no JSON-RPC response frame.
      if (!hasId) {
        return null;
      }

      const ok = (result: unknown) => ({ jsonrpc: "2.0", id, result });
      const fail = (code: number, errorMessage: string) => ({
        jsonrpc: "2.0",
        id,
        error: { code, message: errorMessage },
      });

      try {
        if (method === "initialize") {
          return ok({
            protocolVersion: "2025-03-26",
            capabilities: {
              tools: {},
              ...(normalizedSkills.length > 0 ? { skills: {}, resources: {} } : {}),
            },
            serverInfo: {
              name: serverName,
              version: serverVersion,
            },
            ...(options.instructions ? { instructions: options.instructions } : {}),
          });
        }
        if (method === "ping") {
          return ok({});
        }
        if (method === "tools/list") {
          return ok({
            tools: Array.from(toolMap.values()).map((tool) => ({
              name: tool.name,
              description: tool.description,
              inputSchema: tool.inputSchema,
              ...(tool.annotations ? { annotations: tool.annotations } : {}),
            })),
          });
        }
        if (method === "tools/call") {
          const toolName = typeof params.name === "string" ? params.name.trim() : "";
          const tool = toolMap.get(toolName);
          if (!tool) {
            return fail(-32602, `Unknown tool: ${toolName}`);
          }
          const rawArgs =
            params.arguments !== null &&
            typeof params.arguments === "object" &&
            !Array.isArray(params.arguments)
              ? (params.arguments as Record<string, unknown>)
              : {};
          try {
            const output = await tool.execute(rawArgs);
            return ok(normalizeMcpToolOutput(output));
          } catch (err) {
            const detail = err instanceof Error ? err.message : String(err);
            return ok({
              content: [{ type: "text", text: detail }],
              isError: true,
            });
          }
        }
        if (method === "skills/list") {
          return ok({
            skills: normalizedSkills.map((s) => ({
              uri: s.uri,
              frontmatter: {
                name: s.name,
                description: s.description,
              },
            })),
          });
        }
        if (method === "resources/list") {
          return ok({
            resources: normalizedSkills.map((s) => ({
              uri: s.uri,
              name: s.name,
              description: s.description,
              mimeType: "text/markdown",
            })),
          });
        }
        if (method === "resources/read") {
          const uri = typeof params.uri === "string" ? params.uri.trim() : "";
          const matched = normalizedSkills.find((s) => s.uri === uri || s.name === uri);
          if (!matched) {
            return fail(-32602, `Unknown resource URI: ${uri}`);
          }
          const text =
            typeof matched.content === "function"
              ? await matched.content()
              : matched.content;
          return ok({
            contents: [
              {
                uri: matched.uri,
                mimeType: "text/markdown",
                text,
              },
            ],
          });
        }
        return fail(-32601, `Method not found: ${method}`);
      } catch (err) {
        const detail = err instanceof Error ? err.message : String(err);
        return fail(-32603, detail);
      }
    },
  });
}

/** Run an MCP stdio JSON-RPC loop on `stdin` -> `stdout` while redirecting `console.log` to `stderr`. */
export async function runMcpServer(server: McpServer): Promise<void> {
  await withProtectedStdout(async () => {
    const decoder = new TextDecoder();
    let buffer = "";
    for await (const chunk of process.stdin) {
      buffer += typeof chunk === "string" ? chunk : decoder.decode(chunk, { stream: true });
      let newline: number;
      while ((newline = buffer.indexOf("\n")) !== -1) {
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        if (!line) continue;
        let parsed: unknown;
        try {
          parsed = JSON.parse(line);
        } catch {
          process.stdout.write(
            JSON.stringify({
              jsonrpc: "2.0",
              id: null,
              error: { code: -32700, message: "Parse error" },
            }) + "\n",
          );
          continue;
        }
        const reply = await server.handleMessage(parsed);
        if (reply !== null) {
          process.stdout.write(JSON.stringify(reply) + "\n");
        }
      }
    }
  });
}
