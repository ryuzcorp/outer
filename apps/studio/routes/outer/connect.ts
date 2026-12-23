import { Effect } from "effect";
import { defineHandler } from "void";

import { requireStudioAccount, respond } from "../../server/http.ts";
import { startSignIn } from "../../server/oauth.ts";

export const GET = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      yield* requireStudioAccount(context);

      return yield* startSignIn(context);
    }),
  ),
);
