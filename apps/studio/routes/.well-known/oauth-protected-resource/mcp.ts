import { defineHandler } from "void";

import type { StudioEnv } from "../../../server/auth.ts";
import { outerUrl } from "../../../server/oauth-client.ts";
import { protectedResourceDocument } from "../../../server/mcp-auth.ts";

/** The same document under the path an MCP client derives from the resource URL. */
export const GET = defineHandler((context) =>
  Response.json(
    protectedResourceDocument(
      new URL(context.req.raw.url).origin,
      outerUrl(
        // SAFETY: Void types the env as its own bindings object; the var
        // below is a plain string, documented in the README.
        context.env as StudioEnv,
      ),
    ),
    { headers: { "Cache-Control": "public, max-age=3600" } },
  ),
);
