import { Effect } from "effect";
import { defineHandler } from "void";

import { requireStudioAccount, respond } from "../../server/http.ts";
import { finishSignIn } from "../../server/oauth.ts";

export const GET = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      const studio = yield* requireStudioAccount(context);

      return yield* finishSignIn(context, studio);
    }),
  ),
);
