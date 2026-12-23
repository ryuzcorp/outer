import { Effect } from "effect";
import { defineHandler } from "void";

import { requireStudioAccount, respond } from "../../server/http.ts";
import { deployStatus } from "../../server/outer.ts";

export const GET = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      yield* requireStudioAccount(context);

      return yield* deployStatus(context, context.req.query("app") ?? "");
    }),
  ),
);
