import { Effect } from "effect";
import { defineHandler } from "void";

import { requireSameOrigin, respond } from "../../server/http.ts";
import { signOut } from "../../server/oauth.ts";

export const POST = defineHandler((context) =>
  respond(requireSameOrigin(context).pipe(Effect.andThen(signOut(context)))),
);
