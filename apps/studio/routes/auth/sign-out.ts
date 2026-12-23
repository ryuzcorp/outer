import { defineHandler } from "void";

import type { StudioEnv } from "../../server/auth.ts";
import { signOut } from "../../server/signin.ts";

export const POST = defineHandler((context) =>
  // SAFETY: Void types the env as its own bindings object; the vars below
  // are plain strings, documented in the README and checked with `in`.
  signOut(context.req.raw, context.env as StudioEnv),
);

export const GET = defineHandler(() =>
  Response.json({ error: "Sign out with POST here." }, { status: 405 }),
);
