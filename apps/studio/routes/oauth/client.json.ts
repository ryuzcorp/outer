import { defineHandler } from "void";

import type { StudioEnv } from "../../server/auth.ts";
import { clientDocument } from "../../server/oauth-client.ts";
import { studioOrigin, unconfigured } from "../../server/origin.ts";

/**
 * This app's OAuth client id, as a metadata document: Outer fetches it
 * for the id `<studio origin>/oauth/client.json` and only redirects to
 * the URIs it lists. Both the browser sign-in and the publish connection
 * present this same id.
 */
export const GET = defineHandler((context) => {
  // SAFETY: Void types the env as its own bindings object; the var below
  // is a plain string, documented in the README and checked with `in`.
  const env = context.env as StudioEnv;
  const origin = studioOrigin(env, context.req.raw);

  if (origin === null) {
    return unconfigured(context.req.raw);
  }

  return Response.json(clientDocument(origin), {
    headers: { "Cache-Control": "public, max-age=3600" },
  });
});
