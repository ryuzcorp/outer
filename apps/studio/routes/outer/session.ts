import { Effect } from "effect";
import { defineHandler } from "void";

import { requireStudioAccount, respond } from "../../server/http.ts";
import { connection } from "../../server/oauth.ts";

/** 204 when this account is connected, 205 when not: neither is an error. */
export const GET = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      const studio = yield* requireStudioAccount(context);

      const status = yield* connection(context, studio).pipe(
        Effect.as(204),
        Effect.catchTag("OuterError", () => Effect.succeed(205)),
      );

      return new Response(null, { status });
    }),
  ),
);
