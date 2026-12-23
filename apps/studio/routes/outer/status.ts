import { defineHandler } from "void";

import { respond } from "../../server/http.ts";
import { deployStatus } from "../../server/outer.ts";

export const GET = defineHandler((context) =>
  respond(deployStatus(context, context.req.query("app") ?? "")),
);
