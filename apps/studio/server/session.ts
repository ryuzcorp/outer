import type { Option } from "effect";
import { Effect, Schema } from "effect";

import { routeOrigin } from "./http.ts";
import type { OuterError, RouteContext } from "./http.ts";

/**
 * The publish connection's tokens. Page scripts never see them. The client
 * id is the static document at `/oauth/client.json`, so it is not stored.
 */
const SessionSchema = Schema.Struct({
  /** The Studio account that connected; nobody else may use these. */
  studio: Schema.String,
  accessToken: Schema.String,
  expiresAt: Schema.Number,
  refreshToken: Schema.String,
});

export type Session = typeof SessionSchema.Type;

/** What has to survive the trip to Outer's sign-in page and back. */
const LoginSchema = Schema.Struct({
  state: Schema.String,
  verifier: Schema.String,
});

/** Each cookie's name, shape and lifetime in seconds. */
const COOKIES = {
  login: { maxAge: 600, name: "areia_outer_login", schema: LoginSchema },
  session: { maxAge: 90 * 86_400, name: "areia_outer", schema: SessionSchema },
} as const;

type Cookies = typeof COOKIES;

/**
 * With this prefix a browser only accepts the cookie from this exact host, so
 * a sibling subdomain cannot plant its own session. It needs HTTPS. The
 * origin is always STUDIO_ORIGIN, never the request URL.
 */
const cookieName = (origin: string, key: keyof Cookies): string =>
  (origin.startsWith("https:") ? "__Host-" : "") + COOKIES[key].name;

export const readCookie = <K extends keyof Cookies>(
  context: RouteContext,
  key: K,
): Effect.Effect<Option.Option<Cookies[K]["schema"]["Type"]>, OuterError> =>
  routeOrigin(context).pipe(
    Effect.flatMap((origin) => {
      const { schema } = COOKIES[key];
      const name = cookieName(origin, key);

      const pair = context.req.raw.headers
        .get("cookie")
        ?.split("; ")
        .find((entry) => entry.startsWith(`${name}=`));

      return Effect.try(() =>
        JSON.parse(decodeURIComponent(pair?.slice(name.length + 1) ?? "null")),
      ).pipe(Effect.flatMap(Schema.decodeUnknownEffect(schema)), Effect.option);
    }),
  );

/** A `Set-Cookie` value; null deletes the cookie. */
export const writeCookie = <K extends keyof Cookies>(
  _context: RouteContext,
  key: K,
  value: Cookies[K]["schema"]["Type"] | null,
  origin: string,
): string => {
  const { maxAge } = COOKIES[key];
  const isSecure = origin.startsWith("https:");

  return [
    `${cookieName(origin, key)}=${value === null ? "" : encodeURIComponent(JSON.stringify(value))}`,
    `Max-Age=${value === null ? 0 : maxAge}`,
    "Path=/",
    "HttpOnly",
    "SameSite=Lax",
    ...(isSecure ? ["Secure"] : []),
  ].join("; ");
};
