import { Data, Effect, Schema } from "effect";

import { authorizeSession } from "./accounts.ts";
import type { StudioStore } from "./accounts.ts";
import type { StudioEnv } from "./auth.ts";
import { readSessionId } from "./auth.ts";
import { store as ambientStore } from "./db.ts";
import { studioOrigin } from "./origin.ts";

/** A failure the user can read, and the status its route answers with. */
export class OuterError extends Data.TaggedError("OuterError")<{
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
    Effect.catchTag("OuterError", ({ message, status }) =>
      Effect.succeed(Response.json({ error: message }, { status })),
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
 * Only the editor's own page may change anything. Browsers send `Origin` with
 * every POST, so another website cannot pass this.
 */
export const requireSameOrigin = (context: RouteContext): Effect.Effect<void, OuterError> =>
  routeOrigin(context).pipe(
    Effect.flatMap((origin) =>
      context.req.raw.headers.get("origin") === origin
        ? Effect.void
        : Effect.fail(new OuterError({ message: "Not allowed from here.", status: 403 })),
    ),
  );

/**
 * The Studio session behind the request, proved again and allowlisted:
 * every publish route runs this first, so Outer tokens alone open
 * nothing. The ambient store serves the routes; tests pass their own.
 */
export const requireStudioAccount = (
  context: RouteContext,
  store: StudioStore = ambientStore,
): Effect.Effect<string, OuterError> =>
  Effect.gen(function* steps() {
    const origin = yield* routeOrigin(context);
    // SAFETY: Void types the env as its own bindings object; the vars below
    // are plain strings, documented in the README and checked with `in`.
    const env = context.env as StudioEnv;
    const id = readSessionId(origin, context.req.raw);

    if (id === null) {
      return yield* Effect.fail(
        new OuterError({ message: "Sign in with Outer first.", status: 401 }),
      );
    }

    const authed = yield* Effect.tryPromise({
      catch: () => new OuterError({ message: "Studio is not reachable right now.", status: 502 }),
      try: () => authorizeSession(store, env, id),
    });

    if (authed === null) {
      return yield* Effect.fail(
        new OuterError({ message: "Sign in with Outer first.", status: 401 }),
      );
    }

    return authed.accountId;
  });
