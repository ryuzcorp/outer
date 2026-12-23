import { Data, Effect, Schema } from "effect";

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

/**
 * Only the editor's own page may change anything. Browsers send `Origin` with
 * every POST, so another website cannot pass this.
 */
export const requireSameOrigin = ({ req }: RouteContext): Effect.Effect<void, OuterError> =>
  req.raw.headers.get("origin") === new URL(req.raw.url).origin
    ? Effect.void
    : Effect.fail(new OuterError({ message: "Not allowed from here.", status: 403 }));
