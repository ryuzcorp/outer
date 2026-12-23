/**
 * One hostname per artboard frame, from a small fixed pool (`s01` through
 * `s32`, never random, never the artboard's name). Each live frame loads
 * from its own pool hostname so a spinning frame gets its own process
 * instead of wedging every frame in a shared renderer; the editor page's
 * `frame-src` lists exactly this pool, so a self-navigating frame is
 * refused anywhere else. The server enforces the same split
 * (middleware/01.artboard-host.ts and routes/frame.html.ts): the frame
 * page answers on pool hostnames only, and the editor never answers on
 * any artboard-class name.
 *
 * A released hostname is reusable only once its frame is gone: clean
 * unmounts recycle immediately, while a retired (wedged or killed) frame
 * quarantines its hostname until every clean and fresh name is taken, so
 * a still-dying process never shares its hostname with a new live frame.
 * Two live frames never share a hostname: the in-use set owns the
 * invariant, and the pool (32) comfortably covers the live window (a
 * handful of cards plus three picture frames).
 */

import { ARTBOARD_INFIX, parseArtboardHost, poolSlots, slotName } from "areia/stage";

/** True for pool frame hostnames; the editor refuses to boot on those. */
export const isArtboardHost = (hostname: string): boolean =>
  parseArtboardHost(hostname, artboardBases()) !== null;

const artboardBases = (): string[] => {
  const { hostname } = window.location;

  if (hostname === "localhost" || hostname.endsWith(".localhost")) {
    return ["localhost"];
  }

  const apex = import.meta.env["VITE_ARTBOARD_APEX"] ?? "outer.now";

  return [String(apex).toLowerCase()];
};

/** The frame page URL for a pool slot. Local development keeps the
 * preview server's own host and port, swapping only the hostname;
 * production frames live under Outer's artboard apex instead. */
export const frameUrl = (slot: string): string => {
  const { hostname, port, protocol } = window.location;

  if (hostname === "localhost" || hostname.endsWith(".localhost")) {
    const withPort = port === "" ? "" : `:${port}`;

    return `${protocol}//${slot}${ARTBOARD_INFIX}localhost${withPort}/frame.html`;
  }

  const apex = import.meta.env["VITE_ARTBOARD_APEX"] ?? "outer.now";

  return `https://${slot}${ARTBOARD_INFIX}${String(apex).toLowerCase()}/frame.html`;
};

/** Clean hostnames ready for reuse, most recent first. */
const free: string[] = [];

/**
 * Hostnames retired with a wedged or killed frame, oldest first. They
 * return to service only when no clean or fresh name is left, so a
 * still-dying process never shares its hostname with a new live frame.
 */
const quarantined: string[] = [];

/** Slots currently held by live frames: never handed out twice. */
const live = new Set<string>();

/**
 * Take a frame hostname: a clean one when available, else the oldest
 * quarantined one, else a fresh pool slot. Fresh slots prefer the lowest
 * free number so the active set stays small and readable.
 */
export const acquireFrameId = (): string => {
  const reused = free.pop() ?? quarantined.shift();

  if (reused !== undefined) {
    live.add(reused);

    return reused;
  }

  const taken = new Set([...live, ...free, ...quarantined]);

  for (const slot of poolSlots()) {
    if (!taken.has(slot)) {
      live.add(slot);

      return slot;
    }
  }

  // Every slot is live (32 concurrent frames): fall back to the oldest
  // quarantine rather than sharing a live hostname. The live window is a
  // handful of frames, so this is pressure relief, not a path.
  const oldest = quarantined.shift() ?? slotName(1);
  live.add(oldest);

  return oldest;
};

/**
 * Return a frame hostname once its frame is gone for good. A wedged
 * frame's name quarantines instead of recycling, so it is not reused
 * before its process is gone.
 */
export const releaseFrameId = (slot: string, wedged = false): void => {
  live.delete(slot);

  if (free.includes(slot) || quarantined.includes(slot)) {
    return;
  }

  if (wedged) {
    quarantined.push(slot);
  } else {
    free.push(slot);
  }
};

/** Pool pressure for tests: how many hostnames are live or quarantined. */
export const poolPressure = () => ({
  live: live.size,
  quarantined: quarantined.length,
});

/** The frame policy for the iframes' `csp` attribute. */
export { FRAME_POLICY as FRAME_CSP } from "areia/stage";

export { ARTBOARD_INFIX, POOL_SIZE } from "areia/stage";
