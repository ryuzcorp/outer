import { Effect, Schema } from "effect";
import { defineHandler } from "void";

import { OuterError, requireSameOrigin, requireStudioAccount, respond } from "../../server/http.ts";
import { BodyError, readJsonBody } from "../../server/live/body.ts";
import { publish, PublishRequest } from "../../server/outer.ts";

/** What Outer itself accepts in one request. */
const MAX_BODY = 32 * 1024 * 1024;

export const POST = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      yield* requireSameOrigin(context);
      const studio = yield* requireStudioAccount(context);

      // The length check and the chunked read both cap before parsing, so a
      // lying header cannot smuggle an unbounded body into `JSON.parse`.
      const text = yield* Effect.tryPromise({
        try: () => readJsonBody(context.req.raw, MAX_BODY),
        catch: (error) => {
          if (error instanceof BodyError) {
            if (error.status === 413) {
              return new OuterError({
                message: "The website is too large.",
                status: 413,
              });
            }

            if (error.status === 415) {
              return new OuterError({ message: "the body must be JSON", status: 415 });
            }
          }

          return new OuterError({ message: "Not a website.", status: 400 });
        },
      });

      const body = yield* Schema.decodeUnknownEffect(PublishRequest)(text).pipe(
        Effect.mapError(() => new OuterError({ message: "Not a website.", status: 400 })),
      );

      return yield* publish(context, studio, body);
    }),
  ),
);
