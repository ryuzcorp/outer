import { Effect, Option } from "effect";
import { defineHandler } from "void";

import { requireStudioAccount, respond } from "../../server/http.ts";
import { readCookie } from "../../server/session.ts";

/** 204 when an account is connected, 205 when not: neither is an error. */
export const GET = defineHandler((context) =>
  respond(
    Effect.gen(function* steps() {
      yield* requireStudioAccount(context);

      const session = yield* readCookie(context, "session");

      return new Response(null, { status: Option.isSome(session) ? 204 : 205 });
    }),
  ),
);
