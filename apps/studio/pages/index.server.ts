import { defineHandler, defineHead } from "void";
import type { InferProps } from "void";

import brand from "../brand.json";
import type { StudioEnv } from "../server/auth.ts";
import { store } from "../server/db.ts";
import { studioOrigin, unconfigured } from "../server/origin.ts";
import { homeProps } from "../server/projects.ts";

export const head = defineHead(() => ({ title: brand.name }));

export type Props = InferProps<typeof loader>;

export const loader = defineHandler((context) => {
  // SAFETY: Void types the env as its own bindings object; the two vars
  // below are plain strings, documented in the README and checked with
  // `in` before use.
  const env = context.env as StudioEnv;
  const origin = studioOrigin(env, context.req.raw);

  if (origin === null) {
    return unconfigured(context.req.raw);
  }

  // A 302 or 503 passes straight through: without a valid token the home
  // page is the sign-in trip, never a landing page.
  return homeProps(context.req.raw, env, store, origin);
});
