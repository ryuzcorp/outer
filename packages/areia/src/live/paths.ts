/**
 * The one place that decides whether a project path is allowed. Browser
 * updates, MCP calls, seeds and imports all run through it, and the
 * website zip and the publish edge check again before writing anything,
 * so a hostile path has nowhere to enter: not `sync.update`, not
 * `agentText`/`agentCreate`, not `createWebsite`, not publish.
 *
 * A path is POSIX-relative and boring on purpose: normal segments, no
 * `..`, no empty or dot segments, nothing Windows cannot write, and no
 * `__proto__`/`constructor`/`prototype` segments (the document builds
 * plain objects out of these keys). Two paths that differ only in case
 * are refused together, because checkout on macOS/Windows would collide.
 */

import { LiveError } from "./error.ts";

/** Longest file path, page address, artboard name or connection id. */
export const MAX_PATH_LENGTH = 256;

/** Longest artboard or connection id. */
export const MAX_ID_LENGTH = 128;

/** Most artboards on one canvas: proven to 1,000. */
export const MAX_ARTBOARDS = 1000;

/** Most connections on one canvas. */
export const MAX_CONNECTIONS = 2000;

/** Largest absolute coordinate or size on the canvas. */
export const MAX_COORD = 1_000_000;

/** Names Windows cannot write, with or without an extension. */
const WINDOWS_RESERVED = new Set([
  "AUX",
  "COM1",
  "COM2",
  "COM3",
  "COM4",
  "COM5",
  "COM6",
  "COM7",
  "COM8",
  "COM9",
  "CON",
  "LPT1",
  "LPT2",
  "LPT3",
  "LPT4",
  "LPT5",
  "LPT6",
  "LPT7",
  "LPT8",
  "LPT9",
  "NUL",
  "PRN",
]);

/**
 * Prototype segments: the document builds plain objects from path keys. A
 * Set, not a Record: `__proto__` in an object literal sets the prototype
 * instead of an own key, so a Record would silently miss it.
 */
const PROTOTYPE_SEGMENTS = new Set(["__proto__", "constructor", "prototype"]);

/**
 * Code points no path, address or id may hold: backslash and colon
 * (Windows separators), double quote, star, question, angle brackets and
 * pipe (Windows wildcards), and the invisible format characters with no
 * legitimate use in a path (soft hyphen, zero-width space, word joiner,
 * byte-order mark, bidirectional overrides). ZWNJ and ZWJ stay allowed:
 * some scripts and emoji need them. C0/C1 controls and DEL are refused by
 * range below. Written as code points, not a character class, so no
 * literal control character ever sits in this source.
 */
const FORBIDDEN_CODE_POINTS = new Set([
  0x22, 0x2a, 0x3a, 0x3c, 0x3e, 0x3f, 0x5c, 0x7c, 0xad, 0x20_0b, 0x20_0e, 0x20_0f, 0x20_2a, 0x20_2b,
  0x20_2c, 0x20_2d, 0x20_2e, 0x20_60, 0x20_66, 0x20_67, 0x20_68, 0x20_69, 0xfe_ff,
]);

/** C0 controls end here; C1 controls and DEL run from 0x7F to 0x9F. */
const C0_END = 0x1f;
const C1_START = 0x7f;
const C1_END = 0x9f;

/** True when no path, address, name or id may hold `text`. */
const hasForbidden = (text: string): boolean => {
  for (const char of text) {
    const code = char.codePointAt(0) ?? 0;

    if (code <= C0_END || (code >= C1_START && code <= C1_END) || FORBIDDEN_CODE_POINTS.has(code)) {
      return true;
    }
  }

  return false;
};

/** One segment Windows refuses: reserved, or trailing space or dot. */
export const badWindowsSegment = (segment: string): boolean => {
  const [base] = segment.split(".");

  if (base !== undefined && WINDOWS_RESERVED.has(base.toUpperCase())) {
    return true;
  }

  return segment.endsWith(" ") || segment.endsWith(".");
};

/**
 * Why `path` is not an allowed project path, or null when it is. Pass the
 * already-accepted sibling paths as `taken` to also refuse a path that
 * differs from one of them only in case.
 */
export const checkProjectPath = (
  path: string,
  taken?: ReadonlySet<string> | readonly string[],
): string | null => {
  if (path.length === 0) {
    return "needs a path inside the project";
  }

  if (path.length > MAX_PATH_LENGTH) {
    return `over the ${MAX_PATH_LENGTH}-character path bound`;
  }

  if (path.startsWith("/") || hasForbidden(path)) {
    return `${path} is not a path inside the project`;
  }

  for (const segment of path.split("/")) {
    if (
      segment === "" ||
      segment === "." ||
      segment === ".." ||
      PROTOTYPE_SEGMENTS.has(segment) ||
      badWindowsSegment(segment)
    ) {
      return `${path} is not a path inside the project`;
    }
  }

  if (taken !== undefined) {
    const folded = path.toLowerCase();

    for (const other of taken) {
      if (other !== path && other.toLowerCase() === folded) {
        return `${path} differs from ${other} only in case`;
      }
    }
  }

  return null;
};

/** Throw when `path` is not an allowed project path. */
export const assertProjectPath = (
  path: string,
  taken?: ReadonlySet<string> | readonly string[],
): void => {
  const problem = checkProjectPath(path, taken);

  if (problem !== null) {
    throw new LiveError("LIVE_CHANGE", problem);
  }
};

/** Why a page address is not allowed, or null when it is. */
export const checkPagePath = (path: string): string | null => {
  if (
    path.length === 0 ||
    path.length > MAX_PATH_LENGTH ||
    !path.startsWith("/") ||
    hasForbidden(path)
  ) {
    return `${path} is not a page address in the project`;
  }

  if (path === "/") {
    return null;
  }

  for (const segment of path.slice(1).split("/")) {
    if (segment === "" || segment === "." || segment === "..") {
      return `${path} is not a page address in the project`;
    }
  }

  return null;
};

/** Why an artboard or connection id is not allowed, or null when it is. */
export const checkId = (id: string): string | null => {
  if (id.length === 0 || id.length > MAX_ID_LENGTH || hasForbidden(id)) {
    return "needs an id of at most 128 characters";
  }

  return null;
};

/**
 * Why a display name is not allowed, or null when it is. Names are shown,
 * never written to disk, so any printable characters do: paths, file names
 * and ids keep the strict rule below. An export that turns a name into a
 * file name sanitizes it there.
 */
export const checkName = (name: string): string | null => {
  if (name.length === 0 || name.length > MAX_PATH_LENGTH) {
    return "needs a printable name of at most 256 characters";
  }

  for (const char of name) {
    const code = char.codePointAt(0) ?? 0;

    if (code <= C0_END || (code >= C1_START && code <= C1_END)) {
      return "needs a printable name of at most 256 characters";
    }
  }

  return null;
};
