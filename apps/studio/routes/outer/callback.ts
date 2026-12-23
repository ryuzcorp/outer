import { defineHandler } from "void";

import { respond } from "../../server/http.ts";
import { finishSignIn } from "../../server/oauth.ts";

export const GET = defineHandler((context) => respond(finishSignIn(context)));
