import { defineHandler } from "void";

import { respond } from "../../server/http.ts";
import { startSignIn } from "../../server/oauth.ts";

export const GET = defineHandler((context) => respond(startSignIn(context)));
