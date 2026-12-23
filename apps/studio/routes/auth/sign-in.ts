import { defineHandler } from "void";

import type { StudioEnv } from "../../server/auth.ts";
import { startSignIn } from "../../server/signin.ts";

export const GET = defineHandler((context) =>
  // SAFETY: Void types the env as its own bindings object; the two vars
  // below are plain strings, documented in the README and checked with
  // `in` before use.
  startSignIn(context.req.raw, context.env as StudioEnv),
);
