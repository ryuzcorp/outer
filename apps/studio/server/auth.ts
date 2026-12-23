/**
 * Who may use Studio, and the cookies that prove it. Pure helpers with no
 * I/O: the routes and the room pass in what they already hold, and the
 * store functions in accounts.ts do the reads. Nothing here imports
 * worker-only modules, so the unit tests run it under plain Node.
 */
import { Schema } from "effect";

export const SESSION_TTL_MS = 30 * 86_400_000;
const LOGIN_TTL_S = 600;

/** The worker vars Studio reads. Routes cast `context.env` to this once. */
export interface StudioEnv {
  readonly OUTER_URL?: string;
  readonly STUDIO_ACCOUNTS?: string;
  readonly STUDIO_ORIGIN?: string;
}

/** What a sign-in attempt carries across the trip to Outer and back. */
const LoginStateSchema = Schema.Struct({
  next: Schema.String,
  state: Schema.String,
  verifier: Schema.String,
});

export type LoginState = typeof LoginStateSchema.Type;

const decodeLogin = Schema.decodeUnknownSync(LoginStateSchema);
const decodeSessionId = Schema.decodeUnknownSync(Schema.String.check(Schema.isMinLength(1)));

/** 256 bits of randomness, cookie- and URL-safe. */
export const randomId = (): string => {
  const bytes = crypto.getRandomValues(new Uint8Array(32));

  let binary = "";

  for (const byte of bytes) {
    binary += String.fromCodePoint(byte);
  }

  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
};

/** The SHA-256 of a session id, hex: what the database stores. */
export const hashId = async (id: string): Promise<string> => {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(id));

  return [...new Uint8Array(digest)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
};

/** PKCE S256: the challenge the authorize page carries for a verifier. */
export const pkceChallenge = async (verifier: string): Promise<string> => {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(verifier));

  let binary = "";

  for (const byte of new Uint8Array(digest)) {
    binary += String.fromCodePoint(byte);
  }

  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
};

/**
 * With this prefix a browser only accepts the cookie from this exact
 * host, so a sibling subdomain cannot plant its own session. It needs
 * HTTPS, so plain http (localhost) uses the bare name. The origin is
 * always STUDIO_ORIGIN, never the request URL.
 */
const cookieName = (origin: string, base: string): string =>
  (origin.startsWith("https:") ? "__Host-" : "") + base;

const cookieValue = (headers: Headers, origin: string, base: string): string | null => {
  const name = cookieName(origin, base);

  const pair = headers
    .get("cookie")
    ?.split("; ")
    .find((entry) => entry.startsWith(`${name}=`));

  if (pair === undefined) {
    return null;
  }

  try {
    return decodeURIComponent(pair.slice(name.length + 1));
  } catch {
    return null;
  }
};

/** Read the login attempt a callback must complete, if it parses. */
export const readLogin = (origin: string, req: Request): LoginState | null => {
  const raw = cookieValue(req.headers, origin, "studio_login");

  if (raw === null) {
    return null;
  }

  try {
    return decodeLogin(JSON.parse(raw));
  } catch {
    return null;
  }
};

/** Read the session id the browser presents, if any. */
export const readSessionId = (origin: string, req: Request): string | null => {
  const raw = cookieValue(req.headers, origin, "studio_session");

  if (raw === null) {
    return null;
  }

  try {
    return decodeSessionId(JSON.parse(raw));
  } catch {
    return null;
  }
};

/** A `Set-Cookie` value for the login attempt; null clears it. */
export const loginCookie = (origin: string, login: LoginState | null): string =>
  bakeCookie(origin, "studio_login", login === null ? null : JSON.stringify(login), LOGIN_TTL_S);

/** A `Set-Cookie` value for the session; null clears it. */
export const sessionCookie = (origin: string, id: string | null): string =>
  bakeCookie(
    origin,
    "studio_session",
    id === null ? null : JSON.stringify(id),
    SESSION_TTL_MS / 1000,
  );

const bakeCookie = (origin: string, base: string, value: string | null, maxAge: number): string => {
  const secure = origin.startsWith("https:");

  return [
    `${cookieName(origin, base)}=${value === null ? "" : encodeURIComponent(value)}`,
    `Max-Age=${value === null ? 0 : maxAge}`,
    "Path=/",
    "HttpOnly",
    "SameSite=Lax",
    ...(secure ? ["Secure"] : []),
  ].join("; ");
};

/**
 * Where sign-in may return: a path on this origin only, normalized the
 * way the browser would request it. Anything else — absolute URLs,
 * protocol-relative `//evil`, backslashes — falls back to `/`, so a
 * crafted `next` can never carry the session elsewhere.
 */
export const safeNext = (raw: string | null): string => {
  if (raw === null || !raw.startsWith("/") || raw.startsWith("//") || raw.includes("\\")) {
    return "/";
  }

  try {
    const parsed = new URL(raw, "https://studio.invalid");

    return parsed.pathname + parsed.search + parsed.hash;
  } catch {
    return "/";
  }
};

/** The configured Outer account ids, or `*` for everyone. Unset: nobody. */
export const accountAllowed = (env: StudioEnv, accountId: string): boolean => {
  const raw = env.STUDIO_ACCOUNTS;

  if (raw === undefined) {
    return false;
  }

  const ids = new Set(
    raw
      .split(",")
      .map((entry) => entry.trim())
      .filter((entry) => entry !== ""),
  );

  if (ids.has("*")) {
    return true;
  }

  return ids.has(accountId);
};

/** This request comes from our own origin (browsers always send it). */
export const isSameOrigin = (origin: string, req: Request): boolean =>
  req.headers.get("origin") === origin;
