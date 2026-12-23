import { defineHandler } from "void";

import type { StudioEnv } from "../../server/auth.ts";
import { store } from "../../server/db.ts";
import { finishSignIn } from "../../server/signin.ts";

export const GET = defineHandler((context) =>
  // SAFETY: Void types the env as its own bindings object; the two vars
  // below are plain strings, documented in the README and checked with
  // `in` before use.
  finishSignIn(context.req.raw, context.env as StudioEnv, store),
);
