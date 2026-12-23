/**
 * Who may use Studio, and the cookies that prove it. Pure helpers with no
 * I/O: the routes and the room pass in what they already hold, and the
 * store functions in accounts.ts do the reads. Nothing here imports
 * worker-only modules, so the unit tests run it under plain Node.
 */
import { Schema } from "effect";

const LOGIN_TTL_S = 600;

/** The worker vars Studio reads. Routes cast `context.env` to this once. */
export interface StudioEnv {
  readonly OUTER_URL?: string;
  readonly STUDIO_ORIGIN?: string;
  readonly STUDIO_SECRET?: string;
}

/**
 * What a sign-in attempt carries across the trip to Outer and back. The
 * state rides in the cookie's name (one cookie per trip, so tabs restored
 * at once never overwrite each other); the value holds only where to land
 * and the PKCE verifier, keeping abandoned trips small.
 */
const LoginStateSchema = Schema.Struct({
  next: Schema.String,
  verifier: Schema.String,
});

export type LoginState = typeof LoginStateSchema.Type;

const decodeLogin = Schema.decodeUnknownSync(LoginStateSchema);
const decodeToken = Schema.decodeUnknownSync(Schema.String.check(Schema.isMinLength(1)));

/**
 * 256 bits of randomness, cookie- and URL-safe: the login state's id and
 * the PKCE verifier. The session itself is Outer's token, minted there.
 */
export const randomId = (): string => {
  const bytes = crypto.getRandomValues(new Uint8Array(32));

  let binary = "";

  for (const byte of bytes) {
    binary += String.fromCodePoint(byte);
  }

  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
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

/** The login cookie's base name; the trip's state names the full cookie. */
const loginCookieBase = (state: string): string => `studio_login_${state}`;

/**
 * Read the login attempt a callback must complete: only the cookie the
 * callback's `state` names. Anything else — absent, tampered, another
 * trip's — completes nothing.
 */
export const readLogin = (origin: string, req: Request, state: string): LoginState | null => {
  const raw = cookieValue(req.headers, origin, loginCookieBase(state));

  if (raw === null) {
    return null;
  }

  try {
    return decodeLogin(JSON.parse(raw));
  } catch {
    return null;
  }
};

/**
 * Read the Outer token the browser presents, if any. The cookie holds the
 * token itself (a JSON string, like the login cookie), so Studio keeps no
 * session of its own; every use proves it again at Outer.
 */
export const readToken = (origin: string, req: Request): string | null => {
  const raw = cookieValue(req.headers, origin, "studio_session");

  if (raw === null) {
    return null;
  }

  try {
    return decodeToken(JSON.parse(raw));
  } catch {
    return null;
  }
};

/**
 * A `Set-Cookie` value for the login attempt; null clears it. Each trip
 * sets and clears only its own cookie, named by its state; abandoned
 * trips die with the short Max-Age, so leftovers stay bounded.
 */
export const loginCookie = (origin: string, state: string, login: LoginState | null): string =>
  bakeCookie(
    origin,
    loginCookieBase(state),
    login === null ? null : JSON.stringify(login),
    LOGIN_TTL_S,
  );

/**
 * A `Set-Cookie` value for the Outer token; null clears it. The lifetime
 * rides along because only the callback knows the token's expiry: it is
 * Outer's `expires_in` in seconds, capped at 30 days.
 */
export const tokenCookie = (origin: string, token: string | null, maxAgeSecs: number): string =>
  bakeCookie(origin, "studio_session", token === null ? null : JSON.stringify(token), maxAgeSecs);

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
 * crafted `next` can never carry the session elsewhere. The sign-in and
 * callback pages are never a destination: sending the callback back into
 * the sign-in trip would bounce between Studio and Outer forever.
 */
export const safeNext = (raw: string | null): string => {
  if (raw === null || !raw.startsWith("/") || raw.startsWith("//") || raw.includes("\\")) {
    return "/";
  }

  try {
    const parsed = new URL(raw, "https://studio.invalid");

    if (parsed.pathname === "/auth/sign-in" || parsed.pathname === "/auth/callback") {
      return "/";
    }

    return parsed.pathname + parsed.search + parsed.hash;
  } catch {
    return "/";
  }
};

/**
 * This request comes from our own origin. Browsers usually send it as
 * `Origin`, but on our own pages (served with `Referrer-Policy:
 * no-referrer`) Chromium sends `Origin: null` on form navigations and no
 * `Origin` at all on fetch — while `Sec-Fetch-Site: same-origin` still
 * honestly reports our own origin, and page script cannot forge it.
 */
export const isSameOrigin = (origin: string, req: Request): boolean =>
  req.headers.get("origin") === origin || req.headers.get("sec-fetch-site") === "same-origin";
