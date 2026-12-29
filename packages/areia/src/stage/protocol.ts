/* oxlint-disable anti-slop/no-runtime-typeof, eslint/complexity, eslint/no-nested-ternary, anti-slop/no-unknown-parameters, anti-slop/no-unsafe-dictionary-type -- the wire parser: narrowing untrusted postMessage payloads with typeof, one branch per message kind and dictionary reads are the job. The exported parse functions ARE the I/O boundary; every consumer branches on their typed output. */
import type { AudioTrack } from "./audio.ts";

/** One picture's memory bound: an 8k bitmap is 256 MiB of RGBA. */
export const MAX_SHOT_PIXELS = 67_108_864;

/**
 * The wire between the editor and one artboard frame.
 *
 * Frames run project code in a sandboxed iframe on an opaque origin
 * (`sandbox="allow-scripts"`, never `allow-same-origin`), so the two sides
 * only meet here: small typed messages over `postMessage`. Project code can
 * send anything, so the editor validates every frame message and checks its
 * token and its source window before acting on it.
 */

/** A rectangle in artboard pixels. */
export interface FrameBox {
  readonly height: number;
  readonly width: number;
  readonly x: number;
  readonly y: number;
}

/**
 * How a text element looks in the frame: the editor paints its in-place
 * overlay with exactly these fields, through element style properties,
 * never as raw CSS. Sizes are resolved pixels; `lineHeight` resolves the
 * `normal` keyword against the font size the same way. Padding is the
 * element's own, so the overlay's first glyph lands where the original
 * one's does.
 */
export interface FrameStyle {
  readonly fontFamily: string;
  readonly fontSize: number;
  readonly fontWeight: string;
  readonly fontStyle: string;
  readonly lineHeight: number;
  readonly letterSpacing: number;
  readonly color: string;
  readonly textAlign: string;
  readonly paddingTop: number;
  readonly paddingRight: number;
  readonly paddingBottom: number;
  readonly paddingLeft: number;
}

export const MAX_TEXT = 1024;
const MAX_MODULES = 2000;
const MAX_MODULE_BYTES = 2_000_000;
const MAX_TOTAL_BYTES = 40_000_000;

/** Imported files ride the load as data URLs: bounded in count and total,
 * like modules, so a shared project cannot flood a viewer frame by frame. */
export const MAX_ASSETS = 200;
export const MAX_ASSET_BYTES = 40_000_000;
const MAX_CSS_BYTES = 8_000_000;
const MAX_SNAPSHOT_SCALE = 4;

/** Longest side of one picture: past this a canvas stops drawing. */
export const MAX_PICTURE_SIDE = 16_384;

/** Longest timeline an artboard may have, and the latest time to draw. */
const MAX_TIME_MS = 3_600_000;

/** Sounds one artboard may bring into a video. */
const MAX_TRACKS = 64;

/** Editor to frame. `token` is a random secret minted per iframe. */
export type EditorMessage =
  | {
      readonly kind: "load";
      readonly token: string;
      readonly requestId: number;
      /** Artboard file: default-exports the component (or a composition). */
      readonly entry: string;
      /** Viewport the component fills, in artboard pixels. */
      readonly width: number;
      readonly height: number;
      /** Element to keep hidden once this build renders: the editor is
       * still editing its text, so a reload must not flash it back. */
      readonly conceal: { readonly mark: string; readonly copy: number } | null;
      /** CommonJS bodies by resolved path. */
      readonly modules: Readonly<Record<string, string>>;
      readonly css: string;
      /** Imported files by path, as data URLs. Bitmaps only for now. */
      readonly assets: Readonly<Record<string, string>>;
      readonly time: number;
    }
  | { readonly kind: "seek"; readonly token: string; readonly ms: number }
  | {
      /** Animate from `from` to `end` on the frame's own clock; `seek` stops. */
      readonly kind: "play";
      readonly token: string;
      readonly from: number;
      readonly end: number;
      readonly loop: boolean;
    }
  | { readonly kind: "freeze"; readonly token: string }
  | { readonly kind: "thaw"; readonly token: string }
  | {
      readonly kind: "hit-test";
      readonly token: string;
      readonly requestId: number;
      readonly x: number;
      readonly y: number;
    }
  | {
      readonly kind: "measure";
      readonly token: string;
      readonly requestId: number;
      /** `data-areia-source` value, `file:offset`. */
      readonly mark: string;
      readonly copy: number;
    }
  | {
      /** Hide one element's own text while the editor edits it in editor
       * DOM: `visibility` keeps every box (and the layout) exactly where
       * it was. The frame answers once the element is hidden. */
      readonly kind: "conceal";
      readonly token: string;
      readonly requestId: number;
      /** `data-areia-source` value, `file:offset`. */
      readonly mark: string;
      readonly copy: number;
    }
  | { readonly kind: "reveal"; readonly token: string }
  | {
      readonly kind: "snapshot";
      readonly token: string;
      readonly requestId: number;
      /** Device pixels per artboard pixel. */
      readonly scale: number;
    }
  | {
      /** One export frame: the artboard held at an exact time and drawn. */
      readonly kind: "render";
      readonly token: string;
      readonly requestId: number;
      /** Exact time in ms; null draws once every entrance has played. */
      readonly ms: number | null;
      /** Device pixels per artboard pixel. */
      readonly scale: number;
      /** Grow to the height of the content, not only the artboard's. */
      readonly full: boolean;
      /** Leave out the white paper behind the artboard. */
      readonly transparent: boolean;
    }
  | {
      /** List the sounds the artboard plays. */
      readonly kind: "tracks";
      readonly token: string;
      readonly requestId: number;
    }
  | {
      readonly kind: "ping";
      readonly token: string;
      readonly requestId: number;
    };

/** Frame to editor. `token` echoes the secret from `load`. */
export type FrameMessage =
  | { readonly kind: "ready" }
  | {
      readonly kind: "loaded";
      readonly token: string;
      readonly requestId: number;
      readonly ok: true;
      readonly name: string;
    }
  | {
      readonly kind: "loaded";
      readonly token: string;
      readonly requestId: number;
      readonly ok: false;
      readonly error: string;
    }
  | {
      readonly kind: "hit";
      readonly token: string;
      readonly requestId: number;
      readonly mark: string | null;
      readonly copy: number;
      readonly box: FrameBox | null;
    }
  | {
      readonly kind: "measured";
      readonly token: string;
      readonly requestId: number;
      readonly box: FrameBox | null;
      readonly style: FrameStyle | null;
    }
  | { readonly kind: "concealed"; readonly token: string; readonly requestId: number }
  | {
      readonly kind: "shot";
      readonly token: string;
      readonly requestId: number;
      /**
       * The picture, transferred, never copied. Its intrinsic size always
       * equals the claimed width and height, so a forged message cannot
       * smuggle a wrong-sized picture past the editor: anything else is
       * closed on arrival.
       */
      readonly bitmap: ImageBitmap;
      readonly width: number;
      readonly height: number;
    }
  | {
      readonly kind: "rendered";
      readonly token: string;
      readonly requestId: number;
      readonly ok: true;
      /** Transferred; its intrinsic size equals the claimed one. */
      readonly bitmap: ImageBitmap;
      readonly width: number;
      readonly height: number;
    }
  | {
      readonly kind: "rendered";
      readonly token: string;
      readonly requestId: number;
      readonly ok: false;
      readonly error: string;
    }
  | {
      readonly kind: "tracks";
      readonly token: string;
      readonly requestId: number;
      readonly ok: true;
      /** `src` is a project file's path, or the data URL the project wrote. */
      readonly tracks: readonly AudioTrack[];
    }
  | {
      readonly kind: "tracks";
      readonly token: string;
      readonly requestId: number;
      readonly ok: false;
      readonly error: string;
    }
  | {
      readonly kind: "frame-error";
      readonly token: string;
      readonly message: string;
    }
  | {
      /** First content paint after a load. Fire-and-forget: nobody awaits it. */
      readonly kind: "painted";
      readonly token: string;
    }
  | {
      readonly kind: "pong";
      readonly token: string;
      readonly requestId: number;
    };

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null;

const isString = (value: unknown, max = MAX_TEXT): value is string =>
  typeof value === "string" && value.length <= max;

const isInt = (value: unknown, min: number, max: number): value is number =>
  typeof value === "number" && Number.isInteger(value) && value >= min && value <= max;

const isMark = (value: unknown): value is string =>
  typeof value === "string" && value.length > 0 && value.length <= MAX_TEXT && value.includes(":");

/**
 * Boxes live in artboard pixels (boards top out at 16k a side), so anything
 * past a million in any direction is a lie or a bug, not a selection. NaN,
 * infinities and negatives were already rejected; 1e9 is not a box either.
 */
const MAX_BOX_EDGE = 1_000_000;

const isCoord = (value: unknown): value is number =>
  typeof value === "number" && Number.isFinite(value) && Math.abs(value) <= MAX_BOX_EDGE;

/**
 * True for a real picture. Guarded for the parser's non-browser callers
 * (unit tests run in node, where no ImageBitmap exists): there every shot
 * is rejected, and acceptance is proved by the browser suites instead.
 */
const isBitmap = (value: unknown): value is ImageBitmap =>
  typeof ImageBitmap !== "undefined" && value instanceof ImageBitmap;

/**
 * True for a style the overlay can paint: short honest strings and finite
 * pixel sizes inside a sane range. Anything else refuses the whole
 * `measured` answer, and the editor falls back to its own text style.
 */
const isPadding = (value: unknown): value is number =>
  isCoord(value) && value >= 0 && value <= 10_000;

const isStyle = (value: unknown): value is FrameStyle => {
  if (!isRecord(value)) {
    return false;
  }

  return (
    isString(value.fontFamily) &&
    isCoord(value.fontSize) &&
    value.fontSize > 0 &&
    isString(value.fontWeight, 64) &&
    isString(value.fontStyle, 32) &&
    isCoord(value.lineHeight) &&
    value.lineHeight >= 0 &&
    isCoord(value.letterSpacing) &&
    isString(value.color, 128) &&
    isString(value.textAlign, 32) &&
    isPadding(value.paddingTop) &&
    isPadding(value.paddingRight) &&
    isPadding(value.paddingBottom) &&
    isPadding(value.paddingLeft)
  );
};

const isBox = (value: unknown): value is FrameBox => {
  if (!isRecord(value)) {
    return false;
  }

  return (
    isCoord(value.x) &&
    isCoord(value.y) &&
    isCoord(value.width) &&
    isCoord(value.height) &&
    value.width >= 0 &&
    value.height >= 0
  );
};

/** Time or length inside a timeline. */
const isTime = (value: unknown): value is number =>
  typeof value === "number" && Number.isFinite(value) && value >= 0 && value <= MAX_TIME_MS;

/**
 * A picture whose claimed size is its real one, inside the memory bound.
 * The intrinsic size is the truth: a claim that disagrees with the bitmap,
 * or a product past the bound, is closed by the caller.
 */
const pictureOf = (
  data: Record<string, unknown>,
): { bitmap: ImageBitmap; height: number; width: number } | null => {
  if (
    !isBitmap(data.bitmap) ||
    !isInt(data.width, 1, MAX_PICTURE_SIDE) ||
    !isInt(data.height, 1, MAX_PICTURE_SIDE) ||
    data.bitmap.width !== data.width ||
    data.bitmap.height !== data.height ||
    data.width * data.height > MAX_SHOT_PIXELS
  ) {
    return null;
  }

  return { bitmap: data.bitmap, height: data.height, width: data.width };
};

/** The listed sounds, or null when any one is out of range. */
const tracksOf = (value: unknown): AudioTrack[] | null => {
  if (!Array.isArray(value) || value.length > MAX_TRACKS) {
    return null;
  }

  const tracks: AudioTrack[] = [];
  let total = 0;

  for (const track of value) {
    if (
      !isRecord(track) ||
      // An imported sound arrives whole, as large as the file it came from.
      !isString(track.src, MAX_ASSET_BYTES) ||
      !isTime(track.start) ||
      !isTime(track.offset) ||
      !isTime(track.fadeIn) ||
      !isTime(track.fadeOut) ||
      !(track.duration === undefined || isTime(track.duration)) ||
      !(typeof track.volume === "number" && track.volume >= 0 && track.volume <= 100)
    ) {
      return null;
    }

    total += track.src.length;
    tracks.push({
      duration: track.duration,
      fadeIn: track.fadeIn,
      fadeOut: track.fadeOut,
      offset: track.offset,
      src: track.src,
      start: track.start,
      volume: track.volume,
    });
  }

  return total > MAX_ASSET_BYTES ? null : tracks;
};

const tokenOf = (message: Record<string, unknown>): string | null =>
  isString(message.token, 256) ? message.token : null;

/** Drop-counter keys: the kinds we count separately, never raw wire input. */
const DROP_KINDS = {
  concealed: true,
  "frame-error": true,
  flood: true,
  hit: true,
  loaded: true,
  measured: true,
  other: true,
  painted: true,
  pong: true,
  ready: true,
  rendered: true,
  shot: true,
  tracks: true,
  window: true,
} satisfies Record<string, true>;

/**
 * File a rejected payload under its kind tag for the drop counters. Only
 * known kinds keep their name; everything else shares one bucket, so a
 * hostile frame cannot grow the counter map without bound.
 */
export const dropKindOf = (data: unknown): string => {
  const kind = isRecord(data) && typeof data.kind === "string" ? data.kind : null;

  return kind !== null && Object.hasOwn(DROP_KINDS, kind) ? kind : "other";
};

/**
 * Validate a message from project code. Returns it typed, or null when it is
 * forged, malformed or over any size cap. Never throws.
 */
export const parseFrameMessage = (data: unknown): FrameMessage | null => {
  if (!isRecord(data) || !isString(data.kind)) {
    return null;
  }

  try {
    switch (data.kind) {
      case "ready": {
        return { kind: "ready" };
      }

      case "loaded": {
        const token = tokenOf(data);

        if (token === null || !isInt(data.requestId, 0, 2 ** 31)) {
          return null;
        }

        if (data.ok === true && isString(data.name)) {
          return {
            kind: "loaded",
            name: data.name,
            ok: true,
            requestId: data.requestId,
            token,
          };
        }

        if (data.ok === false && isString(data.error, 4096)) {
          return {
            kind: "loaded",
            error: data.error,
            ok: false,
            requestId: data.requestId,
            token,
          };
        }

        return null;
      }

      case "hit": {
        const token = tokenOf(data);

        if (token === null || !isInt(data.requestId, 0, 2 ** 31) || !isInt(data.copy, 0, 10_000)) {
          return null;
        }

        const mark = data.mark === null ? null : isMark(data.mark) ? data.mark : undefined;

        if (mark === undefined) {
          return null;
        }

        const box = data.box === null ? null : isBox(data.box) ? data.box : undefined;

        if (box === undefined) {
          return null;
        }

        return {
          box,
          copy: data.copy,
          kind: "hit",
          mark,
          requestId: data.requestId,
          token,
        };
      }

      case "measured": {
        const token = tokenOf(data);

        if (token === null || !isInt(data.requestId, 0, 2 ** 31)) {
          return null;
        }

        const box = data.box === null ? null : isBox(data.box) ? data.box : undefined;

        if (box === undefined) {
          return null;
        }

        const style =
          data.style === null || data.style === undefined
            ? null
            : isStyle(data.style)
              ? data.style
              : undefined;

        return style === undefined
          ? null
          : { box, kind: "measured", requestId: data.requestId, style, token };
      }

      case "concealed": {
        const token = tokenOf(data);

        return token !== null && isInt(data.requestId, 0, 2 ** 31)
          ? { kind: "concealed", requestId: data.requestId, token }
          : null;
      }

      case "shot": {
        const token = tokenOf(data);
        const picture = pictureOf(data);

        return token === null || picture === null || !isInt(data.requestId, 0, 2 ** 31)
          ? null
          : { ...picture, kind: "shot", requestId: data.requestId, token };
      }

      case "rendered":
      case "tracks": {
        const token = tokenOf(data);
        const { requestId } = data;

        if (token === null || !isInt(requestId, 0, 2 ** 31)) {
          return null;
        }

        if (data.ok === false) {
          return isString(data.error, 4096)
            ? { error: data.error, kind: data.kind, ok: false, requestId, token }
            : null;
        }

        if (data.ok !== true) {
          return null;
        }

        if (data.kind === "rendered") {
          const picture = pictureOf(data);

          return picture === null
            ? null
            : { ...picture, kind: "rendered", ok: true, requestId, token };
        }

        const tracks = tracksOf(data.tracks);

        return tracks === null ? null : { kind: "tracks", ok: true, requestId, token, tracks };
      }

      case "frame-error": {
        const token = tokenOf(data);

        return token !== null && isString(data.message, 4096)
          ? { kind: "frame-error", message: data.message, token }
          : null;
      }

      case "painted": {
        const token = tokenOf(data);

        return token === null ? null : { kind: "painted", token };
      }

      case "pong": {
        const token = tokenOf(data);

        return token !== null && isInt(data.requestId, 0, 2 ** 31)
          ? { kind: "pong", requestId: data.requestId, token }
          : null;
      }

      default: {
        return null;
      }
    }
  } catch {
    return null;
  }
};

/** Validate a message from the editor. Runs inside the frame. Never throws. */
export const parseEditorMessage = (data: unknown): EditorMessage | null => {
  if (!isRecord(data) || !isString(data.kind)) {
    return null;
  }

  try {
    const token = tokenOf(data);

    if (token === null) {
      return null;
    }

    switch (data.kind) {
      case "load": {
        if (
          !isInt(data.requestId, 0, 2 ** 31) ||
          !isString(data.entry, MAX_TEXT) ||
          !isString(data.css, MAX_CSS_BYTES) ||
          !isRecord(data.modules) ||
          !isRecord(data.assets)
        ) {
          return null;
        }

        const entries = Object.entries(data.modules);

        if (entries.length === 0 || entries.length > MAX_MODULES) {
          return null;
        }

        let total = 0;
        const modules: Record<string, string> = {};

        for (const [path, body] of entries) {
          if (!isString(path) || !isString(body, MAX_MODULE_BYTES)) {
            return null;
          }

          total += body.length;
          modules[path] = body;
        }

        if (total > MAX_TOTAL_BYTES) {
          return null;
        }

        const raw = data.conceal;

        const conceal =
          raw === null || raw === undefined
            ? null
            : isRecord(raw) && isMark(raw.mark) && isInt(raw.copy, 0, 10_000)
              ? { copy: raw.copy, mark: raw.mark }
              : undefined;

        if (conceal === undefined) {
          return null;
        }

        const assetEntries = Object.entries(data.assets);

        if (assetEntries.length > MAX_ASSETS) {
          return null;
        }

        let assetTotal = 0;
        const assets: Record<string, string> = {};

        for (const [path, url] of assetEntries) {
          if (!isString(path) || !isString(url, MAX_MODULE_BYTES)) {
            return null;
          }

          assetTotal += url.length;
          assets[path] = url;
        }

        if (assetTotal > MAX_ASSET_BYTES) {
          return null;
        }

        const size =
          typeof data.width === "number" &&
          typeof data.height === "number" &&
          Number.isFinite(data.width) &&
          Number.isFinite(data.height) &&
          data.width > 0 &&
          data.width <= 16_384 &&
          data.height > 0 &&
          data.height <= 16_384
            ? { height: data.height, width: data.width }
            : null;

        if (size === null) {
          return null;
        }

        if (typeof data.time !== "number" || !Number.isFinite(data.time) || data.time < 0) {
          return null;
        }

        return {
          assets,
          conceal,
          css: data.css,
          entry: data.entry,
          height: size.height,
          kind: "load",
          modules,
          requestId: data.requestId,
          time: data.time,
          token,
          width: size.width,
        };
      }

      case "seek": {
        return typeof data.ms === "number" && Number.isFinite(data.ms) && data.ms >= 0
          ? { kind: "seek", ms: data.ms, token }
          : null;
      }

      case "play": {
        return typeof data.from === "number" &&
          Number.isFinite(data.from) &&
          data.from >= 0 &&
          typeof data.end === "number" &&
          Number.isFinite(data.end) &&
          data.end > 0 &&
          typeof data.loop === "boolean"
          ? { end: data.end, from: data.from, kind: "play", loop: data.loop, token }
          : null;
      }

      case "freeze": {
        return { kind: "freeze", token };
      }

      case "thaw": {
        return { kind: "thaw", token };
      }

      case "hit-test": {
        return isInt(data.requestId, 0, 2 ** 31) &&
          typeof data.x === "number" &&
          typeof data.y === "number" &&
          Number.isFinite(data.x) &&
          Number.isFinite(data.y)
          ? {
              kind: "hit-test",
              requestId: data.requestId,
              token,
              x: data.x,
              y: data.y,
            }
          : null;
      }

      case "measure": {
        return isInt(data.requestId, 0, 2 ** 31) && isMark(data.mark) && isInt(data.copy, 0, 10_000)
          ? {
              copy: data.copy,
              kind: "measure",
              mark: data.mark,
              requestId: data.requestId,
              token,
            }
          : null;
      }

      case "conceal": {
        return isInt(data.requestId, 0, 2 ** 31) && isMark(data.mark) && isInt(data.copy, 0, 10_000)
          ? {
              copy: data.copy,
              kind: "conceal",
              mark: data.mark,
              requestId: data.requestId,
              token,
            }
          : null;
      }

      case "reveal": {
        return { kind: "reveal", token };
      }

      case "snapshot": {
        return isInt(data.requestId, 0, 2 ** 31) &&
          typeof data.scale === "number" &&
          Number.isFinite(data.scale) &&
          data.scale > 0 &&
          data.scale <= MAX_SNAPSHOT_SCALE
          ? {
              kind: "snapshot",
              requestId: data.requestId,
              scale: data.scale,
              token,
            }
          : null;
      }

      case "render": {
        return isInt(data.requestId, 0, 2 ** 31) &&
          (data.ms === null || isTime(data.ms)) &&
          typeof data.scale === "number" &&
          Number.isFinite(data.scale) &&
          data.scale > 0 &&
          data.scale <= MAX_SNAPSHOT_SCALE &&
          typeof data.full === "boolean" &&
          typeof data.transparent === "boolean"
          ? {
              full: data.full,
              kind: "render",
              ms: data.ms,
              requestId: data.requestId,
              scale: data.scale,
              token,
              transparent: data.transparent,
            }
          : null;
      }

      case "tracks": {
        return isInt(data.requestId, 0, 2 ** 31)
          ? { kind: "tracks", requestId: data.requestId, token }
          : null;
      }

      case "ping": {
        return isInt(data.requestId, 0, 2 ** 31)
          ? { kind: "ping", requestId: data.requestId, token }
          : null;
      }

      default: {
        return null;
      }
    }
  } catch {
    return null;
  }
};
