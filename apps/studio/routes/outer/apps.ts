import { defineHandler } from "void";

import { respond } from "../../server/http.ts";
import { account } from "../../server/outer.ts";

export const GET = defineHandler((context) => respond(account(context)));
