import { Data, Effect, Schema } from "effect";

import type { StudioEnv } from "./auth.ts";
import { readToken } from "./auth.ts";
import { outerUrl as outerOrigin } from "./oauth-client.ts";
import { verifyStudioToken } from "./studio-token.ts";
import { studioOrigin } from "./origin.ts";

/** A failure the user can read, and the status its route answers with. */
export class OuterError extends Data.TaggedError("OuterError")<{
  /** Set when the editor can offer a way past the refusal. */
  readonly code?: "changed";
  readonly message: string;
  readonly status: number;
}> {}

const unavailable = (): OuterError =>
  new OuterError({ message: "Outer is not reachable right now.", status: 502 });

export const signedOut = (): OuterError =>
  new OuterError({ message: "Connect Outer first.", status: 401 });

/** Call Outer and decode its JSON answer. Its errors are JSON too, bar 401. */
export const fetchJson = <T>(
  url: string,
  init: RequestInit,
  schema: Schema.ConstraintDecoder<T>,
): Effect.Effect<T, OuterError> =>
  Effect.tryPromise({
    catch: unavailable,
    try: () => fetch(url, init),
  }).pipe(
    Effect.filterOrFail(({ status }) => status !== 401, signedOut),
    Effect.flatMap((response) =>
      Effect.tryPromise(() => response.json()).pipe(
        Effect.flatMap(Schema.decodeUnknownEffect(schema)),
        Effect.mapError(unavailable),
      ),
    ),
  );

/** What a route needs from Void's context; tests pass their own. */
export interface RouteContext {
  readonly env: object;
  readonly req: { readonly raw: Request };
}

export const outerUrl = ({ env }: RouteContext): string =>
  "OUTER_URL" in env ? String(env.OUTER_URL) : "https://outer.now";

/** Answer every failure as `{ error }` with its status. */
export const answerFailure = (
  route: Effect.Effect<Response, OuterError>,
): Effect.Effect<Response> =>
  route.pipe(
    Effect.catchTag("OuterError", ({ code, message, status }) =>
      Effect.succeed(Response.json({ code, error: message }, { status })),
    ),
  );

export const respond = (route: Effect.Effect<Response, OuterError>): Promise<Response> =>
  Effect.runPromise(answerFailure(route));

/** The configured origin, or a 500 failure when none can be determined. */
export const routeOrigin = (context: RouteContext): Effect.Effect<string, OuterError> => {
  // SAFETY: Void types the env as its own bindings object; the vars below
  // are plain strings, documented in the README and checked with `in`.
  const origin = studioOrigin(context.env as StudioEnv, context.req.raw);

  return origin === null
    ? Effect.fail(new OuterError({ message: "Studio is not configured.", status: 500 }))
    : Effect.succeed(origin);
};

/**
 * Only the editor's own page may change anything. Browsers usually send our
 * origin as `Origin`, but on our own pages (served with `Referrer-Policy:
 * no-referrer`) Chromium sends `Origin: null` on form navigations and no
 * `Origin` at all on fetch — while `Sec-Fetch-Site: same-origin` still
 * honestly reports our own origin, and page script cannot forge it. Another
 * website's requests arrive `cross-site` either way and still fail this.
 */
export const requireSameOrigin = (context: RouteContext): Effect.Effect<void, OuterError> =>
  routeOrigin(context).pipe(
    Effect.flatMap((origin) =>
      context.req.raw.headers.get("origin") === origin ||
      context.req.raw.headers.get("sec-fetch-site") === "same-origin"
        ? Effect.void
        : Effect.fail(new OuterError({ message: "Not allowed from here.", status: 403 })),
    ),
  );

/**
 * The Studio token behind the request, proved again at Outer: every
 * publish route runs this first, so Outer tokens alone open nothing.
 */
export const requireStudioAccount = (context: RouteContext): Effect.Effect<string, OuterError> =>
  Effect.gen(function* steps() {
    const origin = yield* routeOrigin(context);
    // SAFETY: Void types the env as its own bindings object; the vars below
    // are plain strings, documented in the README and checked with `in`.
    const env = context.env as StudioEnv;
    const token = readToken(origin, context.req.raw);

    if (token === null) {
      return yield* Effect.fail(
        new OuterError({ message: "Sign in with Outer first.", status: 401 }),
      );
    }

    const caller = yield* Effect.tryPromise({
      // The verifier only throws for Outer trouble; anything it throws
      // keeps the browser signed in and answers 502, never a sign-out.
      catch: () => new OuterError({ message: "Outer is not reachable right now.", status: 502 }),
      try: () => verifyStudioToken(outerOrigin(env), token),
    });

    if (caller === null) {
      return yield* Effect.fail(
        new OuterError({ message: "Sign in with Outer first.", status: 401 }),
      );
    }

    return caller.accountId;
  });
