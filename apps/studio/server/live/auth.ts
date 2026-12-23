import { createHash, randomBytes, timingSafeEqual } from "node:crypto";

/**
 * The live proof authenticates with a random per-project token, required by
 * both the WebSocket and the MCP endpoint. Real Outer sign-in (passkeys via
 * the session cookie, operator grants, break-glass) replaces this before
 * Studio ships: see the handoff note, this file stays a bearer token.
 */

/** A fresh 256-bit token, hex. Stored beside the project, never logged. */
export const createToken = (): string => randomBytes(32).toString("hex");

const digest = (token: string): Buffer => createHash("sha256").update(token, "utf-8").digest();

/**
 * Constant-time comparison: hash both sides first so the length cannot leak
 * which prefix is wrong, then compare the digests.
 */
export const tokensEqual = (have: string, want: string): boolean =>
  timingSafeEqual(digest(have), digest(want));

/**
 * Check the WebSocket's Origin: a browser tab must come from the page that
 * serves it. Non-browser clients (agents, scripts) send no Origin and pass on
 * the token alone.
 */
export const originAllowed = (requestUrl: string, origin: string | null): boolean => {
  if (origin === null || origin === "") {
    return true;
  }

  try {
    return new URL(origin).origin === new URL(requestUrl).origin;
  } catch {
    return false;
  }
};

/** Read a `Bearer` token from an Authorization header, if that is all it is. */
export const bearerToken = (header: string | null): string | null => {
  const match = /^Bearer (?<token>[A-Za-z0-9]+)$/u.exec(header?.trim() ?? "");

  return match?.groups?.token ?? null;
};
