/**
 * Local unit-testing and host-protocol validation utilities (`@muqun/desktop/testing`).
 * Mirrors the exact invariants enforced by `desktop/src/plugin/loader/native_view.rs`.
 */

import type {
  Plugin,
  PluginCapabilities,
  PluginContextInput,
  PluginThemeContext,
  ViewNode,
  ViewResponse,
  WebView,
} from "./index.ts";

const MAX_NODES = 4096;
const MAX_KEY_LEN = 128;
const MAX_STDOUT_BYTES = 64 * 1024;

export interface ValidationIssue {
  readonly path: string;
  readonly message: string;
}

export interface ValidationResult {
  readonly ok: boolean;
  readonly nodeCount: number;
  readonly byteLength: number;
  readonly issues: readonly ValidationIssue[];
}

function bounded(value: number | undefined, min: number, max: number): boolean {
  return value === undefined || (Number.isFinite(value) && value >= min && value <= max);
}

function validHeight(
  height: number | "fill" | undefined,
  min: number,
  max: number,
): boolean {
  if (height === undefined || height === "fill") return true;
  return bounded(height, min, max);
}

function validAnchor(anchor: string): boolean {
  return anchor.length > 0 && anchor.length <= 128 && /^[A-Za-z0-9_-]+$/.test(anchor);
}

/**
 * Validate a `ViewResponse` or root `ViewNode` against every structural and numeric limit
 * enforced by Muqun Desktop's native-view host.
 */
export function validateView(
  input: ViewResponse | ViewNode | ReturnType<typeof WebView>,
): ValidationResult {
  const response: ViewResponse =
    "version" in input && "view" in input ? input : { version: 1, view: input };
  const issues: ValidationIssue[] = [];
  const serialized = JSON.stringify(response);
  const byteLength = new TextEncoder().encode(serialized).byteLength;
  if (byteLength > MAX_STDOUT_BYTES) {
    issues.push({
      path: "$",
      message: `Serialized response (${byteLength} bytes) exceeds Desktop's 64 KiB stdout limit.`,
    });
  }
  if (response.version !== 1) {
    issues.push({ path: "$.version", message: `Unsupported view version: ${String(response.version)}` });
  }

  const keys = new Set<string>();
  const anchors = new Set<string>();
  const formFields = new Set<string>();
  let nodeCount = 0;

  const stack: Array<{
    node: ViewNode | ReturnType<typeof WebView>;
    path: string;
    isRoot: boolean;
  }> = [{ node: response.view, path: "$.view", isRoot: true }];

  while (stack.length > 0) {
    const { node, path, isRoot } = stack.pop()!;
    nodeCount += 1;
    if (nodeCount > MAX_NODES) {
      issues.push({
        path,
        message: `Native view exceeds Desktop's ${MAX_NODES}-node limit.`,
      });
      break;
    }

    let key: string | undefined;
    switch (node.type) {
      case "webview": {
        if (!isRoot) {
          issues.push({
            path,
            message: "WebView must be the root of its plugin view.",
          });
        }
        if (!node.entry.trim()) {
          issues.push({ path: `${path}.entry`, message: "WebView requires a non-empty entry." });
        }
        break;
      }
      case "column":
      case "row": {
        key = node.key;
        if (
          !bounded(node.width, 1, 4096) ||
          !validHeight(node.height, 1, 4096) ||
          !bounded(node.gap, 0, 64) ||
          !bounded(node.paddingX, 0, 64) ||
          !bounded(node.paddingY, 0, 64)
        ) {
          issues.push({
            path,
            message: "Native layout dimensions or spacing exceed Desktop's limits.",
          });
        }
        for (let i = node.children.length - 1; i >= 0; i--) {
          stack.push({
            node: node.children[i],
            path: `${path}.children[${i}]`,
            isRoot: false,
          });
        }
        break;
      }
      case "scrollarea": {
        key = node.key;
        if (!validHeight(node.height ?? 520, 32, 2048)) {
          issues.push({
            path: `${path}.height`,
            message: "Native scroll height must be between 32 and 2048 points or 'fill'.",
          });
        }
        for (let i = node.children.length - 1; i >= 0; i--) {
          stack.push({
            node: node.children[i],
            path: `${path}.children[${i}]`,
            isRoot: false,
          });
        }
        break;
      }
      case "card": {
        key = node.key;
        for (let i = node.children.length - 1; i >= 0; i--) {
          stack.push({
            node: node.children[i],
            path: `${path}.children[${i}]`,
            isRoot: false,
          });
        }
        break;
      }
      case "select": {
        key = node.key;
        const selectedCount = node.options.filter((option) => option.selected).length;
        if (selectedCount > 1) {
          issues.push({
            path: `${path}.options`,
            message: "A Select can have at most one selected option.",
          });
        }
        break;
      }
      case "markdown": {
        if (node.anchor !== undefined) {
          if (!validAnchor(node.anchor) || anchors.has(node.anchor)) {
            issues.push({
              path: `${path}.anchor`,
              message:
                "Markdown anchors require distinct ASCII [A-Za-z0-9_-] identifiers of 1..128 characters.",
            });
          } else {
            anchors.add(node.anchor);
          }
        }
        break;
      }
      case "image": {
        if (!bounded(node.width, 1, 4096) || !bounded(node.height, 1, 4096)) {
          issues.push({ path, message: "Native image dimensions exceed Desktop's limits (1..4096)." });
        }
        break;
      }
      case "avatar": {
        if (!bounded(node.size ?? 25, 16, 96)) {
          issues.push({ path: `${path}.size`, message: "Avatar size must be between 16 and 96 points." });
        }
        break;
      }
      case "text": {
        if (
          !bounded(node.width, 1, 4096) ||
          !bounded(node.height, 1, 4096) ||
          !bounded(node.rotate, -360, 360)
        ) {
          issues.push({
            path,
            message: "Native text dimensions or rotation exceed Desktop's limits.",
          });
        }
        break;
      }
      case "button": {
        if (!bounded(node.width, 1, 4096) || !bounded(node.height, 1, 4096)) {
          issues.push({ path, message: "Native button dimensions exceed Desktop's limits." });
        }
        break;
      }
      case "codeblock": {
        if (!bounded(node.maxHeight, 32, 2048)) {
          issues.push({
            path: `${path}.maxHeight`,
            message: "CodeBlock maxHeight must be between 32 and 2048 points.",
          });
        }
        break;
      }
      case "linkbutton": {
        if (!node.href && !node.file) {
          issues.push({
            path,
            message: "LinkButton requires either `href` (HTTP/HTTPS URL) or `file` (workspace path).",
          });
        }
        break;
      }
      case "form": {
        if (!node.action.trim()) {
          issues.push({ path: `${path}.action`, message: "Form requires a non-empty action." });
        }
        for (let i = 0; i < node.children.length; i++) {
          const child = node.children[i];
          const composite = `${node.action}\0${child.name}`;
          if (!child.name.trim() || formFields.has(composite)) {
            issues.push({
              path: `${path}.children[${i}].name`,
              message: "Form fields require distinct, non-empty names per form action.",
            });
          } else {
            formFields.add(composite);
          }
        }
        break;
      }
      default:
        break;
    }

    if (key !== undefined) {
      if (key.length === 0 || key.length > MAX_KEY_LEN || keys.has(key)) {
        issues.push({
          path: `${path}.key`,
          message: `Native view keys require distinct, non-empty names up to ${MAX_KEY_LEN} characters.`,
        });
      } else {
        keys.add(key);
      }
    }
  }

  return Object.freeze({
    ok: issues.length === 0,
    nodeCount,
    byteLength,
    issues: Object.freeze(issues),
  });
}

/** Build a realistic mock `PluginContextInput` for unit tests. */
export function createMockContext(
  overrides: Partial<PluginContextInput> & {
    theme?: Partial<PluginThemeContext>;
    capabilities?: Partial<PluginCapabilities>;
  } = {},
): PluginContextInput {
  return {
    locale: overrides.locale ?? "en",
    platform: overrides.platform ?? "linux",
    desktopVersion: overrides.desktopVersion ?? "0.0.8-test",
    ...(overrides.workspace ? { workspace: overrides.workspace } : {}),
    ...(overrides.session ? { session: overrides.session } : {}),
    ...(overrides.surface ? { surface: overrides.surface } : {}),
    ...(overrides.target ? { target: overrides.target } : {}),
    ...(overrides.form ? { form: overrides.form } : {}),
    capabilities: {
      webviewEntry: true,
      nativeLayout: true,
      nativePresentation: true,
      nativeImages: true,
      fillLayout: true,
      markdownAnchors: true,
      nativeSelect: true,
      nativeEffects: true,
      persistentDataDir: true,
      ...overrides.capabilities,
    },
    theme: {
      id: "default",
      colorScheme: "dark",
      preference: "system",
      reducedMotion: false,
      reducedTransparency: false,
      textScale: 1,
      ...overrides.theme,
    },
  };
}

/**
 * Invoke a `Plugin` in memory and assert that its returned view satisfies all Desktop host rules.
 * Throws a descriptive error if `validateView` reports any protocol violation.
 */
export async function renderTestPlugin(
  plugin: Plugin,
  action = "open",
  contextOverrides?: Parameters<typeof createMockContext>[0],
): Promise<ViewResponse> {
  const response = await plugin(action, createMockContext(contextOverrides));
  const validation = validateView(response);
  if (!validation.ok) {
    const details = validation.issues.map((i) => `${i.path}: ${i.message}`).join("\n");
    throw new Error(`Invalid Muqun plugin view:\n${details}`);
  }
  return response;
}
