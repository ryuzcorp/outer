import { defineHandler } from "void";

import type { StudioEnv } from "../../server/auth.ts";
import { store } from "../../server/db.ts";
import { projectPageAllowed } from "../../server/projects.ts";

export const loader = defineHandler(async (context) => {
  const allowed = await projectPageAllowed(
    context.req.raw,
    // SAFETY: Void types the env as its own bindings object; the two vars
    // below are plain strings, documented in the README and checked with
    // `in` before use.
    context.env as StudioEnv,
    store,
    context.req.param("id") ?? "",
  );

  if (!allowed) {
    return context.notFound();
  }

  return {};
});
