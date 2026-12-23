import { defineHandler } from "void";

import { clientDocument } from "../../server/oauth-client.ts";

/**
 * This app's OAuth client id, as a metadata document: Outer fetches it
 * for the id `<studio origin>/oauth/client.json` and only redirects to
 * the URIs it lists. Both the browser sign-in and the publish connection
 * present this same id.
 */
export const GET = defineHandler((context) =>
  Response.json(clientDocument(context.req.raw), {
    headers: { "Cache-Control": "public, max-age=3600" },
  }),
);
