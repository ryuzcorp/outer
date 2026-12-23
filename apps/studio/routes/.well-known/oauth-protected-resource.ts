import { defineHandler } from "void";

import type { StudioEnv } from "../../server/auth.ts";
import { outerUrl } from "../../server/oauth-client.ts";
import { protectedResourceDocument } from "../../server/mcp-auth.ts";

/**
 * The MCP authorization spec's protected-resource document: this
 * endpoint's resource, Outer as its authorization server, and the scope
 * a token needs. Answered under the artboard split like every other new
 * route — frames never see it.
 */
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
