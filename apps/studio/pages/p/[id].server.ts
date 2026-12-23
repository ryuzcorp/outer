import { defineHandler } from "void";

import type { StudioEnv } from "../../server/auth.ts";
import { store } from "../../server/db.ts";
import { studioOrigin, unconfigured } from "../../server/origin.ts";
import { projectPageAllowed } from "../../server/projects.ts";

export const loader = defineHandler(async (context) => {
  // SAFETY: Void types the env as its own bindings object; the two vars
  // below are plain strings, documented in the README and checked with
  // `in` before use.
  const env = context.env as StudioEnv;
  const origin = studioOrigin(env, context.req.raw);

  if (origin === null) {
    return unconfigured(context.req.raw);
  }

  const allowed = await projectPageAllowed(
    context.req.raw,
    env,
    store,
    context.req.param("id") ?? "",
    origin,
  );

  if (!allowed) {
    return context.notFound();
  }

  return {};
});
