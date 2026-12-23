import { Effect } from "effect";
import { defineHandler } from "void";

import { requireSameOrigin, requireStudioAccount, respond } from "../../server/http.ts";
import { signOut } from "../../server/oauth.ts";

export const POST = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      yield* requireSameOrigin(context);
      yield* requireStudioAccount(context);

      return yield* signOut(context);
    }),
  ),
);
