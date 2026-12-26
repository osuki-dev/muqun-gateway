/**
 * Simfarm wire protocol v1 (`ws://<host>:<port>/v1`).
 *
 * Compatible byte-for-byte with https://github.com/BANG88/simfarm (`docs/PROTOCOL.md`).
 * Multi-byte integers and float32 coordinates are always big-endian.
 */

export const CHANNEL = Object.freeze({
  VIDEO: 0x01,
  INPUT: 0x02,
  CONTROL: 0x03,
  EVENT: 0x04,
});

export const VIDEO_TAG = Object.freeze({
  CONFIG: 0x01,
  KEY: 0x02,
  DELTA: 0x03,
  SEED: 0x04,
});

export const INPUT_KIND = Object.freeze({
  TOUCH: 0x10,
  MULTITOUCH: 0x11,
  KEY: 0x12,
  BUTTON: 0x13,
  SCROLL: 0x14,
  TEXT: 0x15,
});

export const TOUCH_PHASE = Object.freeze({
  BEGIN: 0,
  MOVE: 1,
  END: 2,
});

export const KEY_PHASE = Object.freeze({
  DOWN: 0,
  UP: 1,
});

export const TOUCH_EDGE = Object.freeze({
  NONE: 0,
  TOP: 1,
  BOTTOM: 2,
  LEFT: 3,
  RIGHT: 4,
});

export const BUTTON_ID: Readonly<Record<string, number>> = Object.freeze({
  home: 0x01,
  lock: 0x02,
  volume_up: 0x03,
  volume_down: 0x04,
  back: 0x05,
  app_switch: 0x06,
  power: 0x07,
  siri: 0x08,
  menu: 0x09,
  camera: 0x0a,
  ringer_mute: 0x0b,
  action: 0x0c,
});

export type DeviceKind = "ios" | "android" | "wechat" | "mock";
export type Orientation =
  | "portrait"
  | "portrait_upside_down"
  | "landscape_left"
  | "landscape_right";
export type Codec = "h264" | "jpeg";
export type DeviceState = "booted" | "shutdown" | "connecting" | "error";
export type FrameRotation = 0 | 90 | 180 | 270;

export interface SimfarmScreen {
  readonly width: number;
  readonly height: number;
  readonly scale: number;
  readonly orientation: Orientation;
  readonly frameRotation?: FrameRotation;
}

export interface SimfarmCapabilities {
  readonly video: readonly Codec[];
  readonly touch: boolean;
  readonly multitouch: boolean;
  readonly keyboard: boolean;
  readonly text: boolean;
  readonly scroll: boolean;
  readonly buttons: readonly string[];
  readonly rotate: boolean;
  readonly edgeGesture: boolean;
  readonly clipboard: boolean;
  readonly ax: boolean;
  readonly deeplink: boolean;
  readonly mediaDrop: boolean;
  readonly appearance: boolean;
  readonly boot?: boolean;
}

export interface SimfarmDevice {
  readonly id: string;
  readonly kind: DeviceKind;
  readonly name: string;
  readonly state: DeviceState;
  readonly screen?: SimfarmScreen;
  readonly capabilities: SimfarmCapabilities;
}

export interface SimfarmDialogButton {
  readonly label?: string;
  readonly role?: string;
  readonly index: number;
}

export interface SimfarmDialogOverlay {
  readonly kind: string;
  readonly title?: string;
  readonly content?: string;
  readonly buttons?: readonly SimfarmDialogButton[];
  readonly rect?: Readonly<{ x: number; y: number; width: number; height: number }>;
  readonly onTop?: boolean;
}

export type InputMessage =
  | {
      readonly kind: "touch";
      readonly phase: number;
      readonly x: number;
      readonly y: number;
      readonly seq: number;
      readonly edge: number;
    }
  | {
      readonly kind: "multitouch";
      readonly phase: number;
      readonly x1: number;
      readonly y1: number;
      readonly x2: number;
      readonly y2: number;
      readonly seq: number;
    }
  | {
      readonly kind: "key";
      readonly phase: number;
      readonly usage: number;
    }
  | {
      readonly kind: "button";
      readonly phase: number;
      readonly buttonId: number;
    }
  | {
      readonly kind: "scroll";
      readonly dx: number;
      readonly dy: number;
      readonly anchorX: number;
      readonly anchorY: number;
    }
  | {
      readonly kind: "text";
      readonly text: string;
    };

export type DecodedFrame =
  | {
      readonly channel: "video";
      readonly streamId: number;
      readonly tag: number;
      readonly data: Uint8Array;
    }
  | {
      readonly channel: "control";
      readonly json: Record<string, unknown>;
    }
  | {
      readonly channel: "event";
      readonly json: Record<string, unknown>;
    }
  | {
      readonly channel: "input";
      readonly streamId: number;
      readonly kind: number;
    };

export function encodeControl(payload: Record<string, unknown>): Uint8Array<ArrayBuffer> {
  return jsonFrame(CHANNEL.CONTROL, payload);
}

export function encodeEvent(payload: Record<string, unknown>): Uint8Array<ArrayBuffer> {
  return jsonFrame(CHANNEL.EVENT, payload);
}

export function encodeVideoFrame(
  streamId: number,
  tag: number,
  data: Uint8Array,
): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(3 + data.length);
  out[0] = CHANNEL.VIDEO;
  out[1] = streamId & 0xff;
  out[2] = tag & 0xff;
  out.set(data, 3);
  return out;
}

export function encodeInput(streamId: number, msg: InputMessage): Uint8Array<ArrayBuffer> {
  switch (msg.kind) {
    case "touch": {
      const b = header(streamId, INPUT_KIND.TOUCH, 12);
      const v = view(b);
      v.setUint8(3, msg.phase);
      v.setFloat32(4, msg.x);
      v.setFloat32(8, msg.y);
      v.setUint16(12, msg.seq & 0xffff);
      v.setUint8(14, msg.edge);
      return b;
    }
    case "multitouch": {
      const b = header(streamId, INPUT_KIND.MULTITOUCH, 19);
      const v = view(b);
      v.setUint8(3, msg.phase);
      v.setFloat32(4, msg.x1);
      v.setFloat32(8, msg.y1);
      v.setFloat32(12, msg.x2);
      v.setFloat32(16, msg.y2);
      v.setUint16(20, msg.seq & 0xffff);
      return b;
    }
    case "key": {
      const b = header(streamId, INPUT_KIND.KEY, 5);
      const v = view(b);
      v.setUint8(3, msg.phase);
      v.setUint32(4, msg.usage);
      return b;
    }
    case "button": {
      const b = header(streamId, INPUT_KIND.BUTTON, 2);
      const v = view(b);
      v.setUint8(3, msg.phase);
      v.setUint8(4, msg.buttonId);
      return b;
    }
    case "scroll": {
      const b = header(streamId, INPUT_KIND.SCROLL, 16);
      const v = view(b);
      v.setFloat32(3, msg.dx);
      v.setFloat32(7, msg.dy);
      v.setFloat32(11, msg.anchorX);
      v.setFloat32(15, msg.anchorY);
      return b;
    }
    case "text": {
      const bytes = new TextEncoder().encode(msg.text);
      const b = header(streamId, INPUT_KIND.TEXT, bytes.length);
      b.set(bytes, 3);
      return b;
    }
  }
}

export function decodeFrame(buf: Uint8Array): DecodedFrame {
  if (buf.length < 1) throw new Error("empty simfarm frame");
  const channel = buf[0]!;
  switch (channel) {
    case CHANNEL.VIDEO:
      if (buf.length < 3) throw new Error("simfarm video frame too short");
      return {
        channel: "video",
        streamId: buf[1]!,
        tag: buf[2]!,
        data: buf.subarray(3),
      };
    case CHANNEL.CONTROL:
      return { channel: "control", json: parseJson(buf) };
    case CHANNEL.EVENT:
      return { channel: "event", json: parseJson(buf) };
    case CHANNEL.INPUT:
      if (buf.length < 3) throw new Error("simfarm input frame too short");
      return { channel: "input", streamId: buf[1]!, kind: buf[2]! };
    default:
      throw new Error(`unknown simfarm channel 0x${channel.toString(16)}`);
  }
}

function header(streamId: number, kind: number, payloadLen: number): Uint8Array<ArrayBuffer> {
  const b = new Uint8Array(3 + payloadLen);
  b[0] = CHANNEL.INPUT;
  b[1] = streamId & 0xff;
  b[2] = kind & 0xff;
  return b;
}

function jsonFrame(channel: number, payload: Record<string, unknown>): Uint8Array<ArrayBuffer> {
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  const out = new Uint8Array(1 + bytes.length);
  out[0] = channel;
  out.set(bytes, 1);
  return out;
}

function parseJson(buf: Uint8Array): Record<string, unknown> {
  return JSON.parse(new TextDecoder().decode(buf.subarray(1))) as Record<string, unknown>;
}

function view(b: Uint8Array): DataView {
  return new DataView(b.buffer, b.byteOffset, b.byteLength);
}

export function clamp01(v: number): number {
  if (!Number.isFinite(v)) return 0;
  return v < 0 ? 0 : v > 1 ? 1 : v;
}

/**
 * Map a normalized point `(sx, sy)` from a raw JPEG image (which on iOS landscape
 * has not yet been rotated by `frameRotation`) into `simfarm`'s upright normalized
 * display coordinate space `(x, y)` (inverse of `simfarm/src/providers/ios/rotation.ts`).
 */
export function mapRawFramePointToDisplay(
  sx: number,
  sy: number,
  frameRotation: FrameRotation = 0,
): { x: number; y: number } {
  const u = clamp01(sx);
  const v = clamp01(sy);
  switch (frameRotation) {
    case 90:
      return { x: clamp01(1 - v), y: u };
    case 180:
      return { x: clamp01(1 - u), y: clamp01(1 - v) };
    case 270:
      return { x: v, y: clamp01(1 - u) };
    default:
      return { x: u, y: v };
  }
}

/**
 * Detect an iOS edge gesture (`top` | `bottom` | `left` | `right` | `none`) from
 * the starting normalized upright coordinate when `edgeGesture` is supported.
 */
export function detectTouchEdge(
  x: number,
  y: number,
  edgeGestureSupported: boolean,
  explicitEdge?: "none" | "top" | "bottom" | "left" | "right" | "auto",
): number {
  if (!edgeGestureSupported) return TOUCH_EDGE.NONE;
  if (explicitEdge && explicitEdge !== "auto") {
    switch (explicitEdge) {
      case "top":
        return TOUCH_EDGE.TOP;
      case "bottom":
        return TOUCH_EDGE.BOTTOM;
      case "left":
        return TOUCH_EDGE.LEFT;
      case "right":
        return TOUCH_EDGE.RIGHT;
      default:
        return TOUCH_EDGE.NONE;
    }
  }
  const margin = 0.03;
  if (y > 1 - margin) return TOUCH_EDGE.BOTTOM;
  if (y < margin) return TOUCH_EDGE.TOP;
  if (x < margin) return TOUCH_EDGE.LEFT;
  if (x > 1 - margin) return TOUCH_EDGE.RIGHT;
  return TOUCH_EDGE.NONE;
}

/**
 * Parse width and height directly from a JPEG byte stream (SOF0..SOF15 markers)
 * without external native dependencies.
 */
export function parseJpegDimensions(
  bytes: Uint8Array,
): { width: number; height: number } | null {
  if (bytes.length < 4 || bytes[0] !== 0xff || bytes[1] !== 0xd8) {
    return null;
  }
  let offset = 2;
  while (offset + 3 < bytes.length) {
    if (bytes[offset] !== 0xff) {
      offset++;
      continue;
    }
    while (offset < bytes.length && bytes[offset] === 0xff) {
      offset++;
    }
    if (offset >= bytes.length) break;
    const marker = bytes[offset]!;
    offset++;
    if (marker === 0xd8 || marker === 0xd9 || (marker >= 0xd0 && marker <= 0xd7) || marker === 0x01) {
      continue;
    }
    if (offset + 1 >= bytes.length) break;
    const segLen = (bytes[offset]! << 8) | bytes[offset + 1]!;
    if (segLen < 2 || offset + segLen > bytes.length) break;
    const isSof =
      (marker >= 0xc0 && marker <= 0xc3) ||
      (marker >= 0xc5 && marker <= 0xc7) ||
      (marker >= 0xc9 && marker <= 0xcb) ||
      (marker >= 0xcd && marker <= 0xcf);
    if (isSof && segLen >= 7) {
      const height = (bytes[offset + 3]! << 8) | bytes[offset + 4]!;
      const width = (bytes[offset + 5]! << 8) | bytes[offset + 6]!;
      if (width > 0 && height > 0) {
        return { width, height };
      }
    }
    offset += segLen;
  }
  return null;
}

/** USB HID Usage Page 0x07 lookup accepting `KeyboardEvent.code` or common key names. */
export function hidUsageForKey(rawKey: string): number | undefined {
  const key = rawKey.trim();
  if (!key) return undefined;
  if (/^Key[A-Z]$/.test(key)) return 0x04 + (key.charCodeAt(3) - 65);
  if (/^[a-zA-Z]$/.test(key)) return 0x04 + (key.toUpperCase().charCodeAt(0) - 65);
  if (/^Digit[1-9]$/.test(key)) return 0x1e + (key.charCodeAt(5) - 49);
  if (/^[1-9]$/.test(key)) return 0x1e + (key.charCodeAt(0) - 49);
  if (key === "Digit0" || key === "0") return 0x27;
  if (/^F([1-9]|1[0-2])$/i.test(key)) return 0x3a + Number(key.slice(1)) - 1;

  const aliases: Record<string, number> = {
    enter: 0x28,
    return: 0x28,
    escape: 0x29,
    esc: 0x29,
    backspace: 0x2a,
    tab: 0x2b,
    space: 0x2c,
    " ": 0x2c,
    minus: 0x2d,
    "-": 0x2d,
    equal: 0x2e,
    "=": 0x2e,
    bracketleft: 0x2f,
    "[": 0x2f,
    bracketright: 0x30,
    "]": 0x30,
    backslash: 0x31,
    "\\": 0x31,
    semicolon: 0x33,
    ";": 0x33,
    quote: 0x34,
    "'": 0x34,
    backquote: 0x35,
    "`": 0x35,
    comma: 0x36,
    ",": 0x36,
    period: 0x37,
    ".": 0x37,
    slash: 0x38,
    "/": 0x38,
    capslock: 0x39,
    home: 0x4a,
    pageup: 0x4b,
    delete: 0x4c,
    end: 0x4d,
    pagedown: 0x4e,
    arrowright: 0x4f,
    right: 0x4f,
    arrowleft: 0x50,
    left: 0x50,
    arrowdown: 0x51,
    down: 0x51,
    arrowup: 0x52,
    up: 0x52,
  };
  return aliases[key.toLowerCase()];
}
