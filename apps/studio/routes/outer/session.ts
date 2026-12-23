import { Effect, Option } from "effect";
import { defineHandler } from "void";

import { respond } from "../../server/http.ts";
import { readCookie } from "../../server/session.ts";

/** 204 when an account is connected, 205 when not: neither is an error. */
export const GET = defineHandler((context) =>
  respond(
    readCookie(context, "session").pipe(
      Effect.map((session) => new Response(null, { status: Option.isSome(session) ? 204 : 205 })),
    ),
  ),
);
