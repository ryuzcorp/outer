import { Effect } from "effect";
import { defineHandler } from "void";

import { requireStudioAccount, respond } from "../../server/http.ts";
import { account } from "../../server/outer.ts";

export const GET = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      const studio = yield* requireStudioAccount(context);

      return yield* account(context, studio);
    }),
  ),
);
