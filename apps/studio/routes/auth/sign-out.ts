import { defineHandler } from "void";

import { store } from "../../server/db.ts";
import { signOut } from "../../server/signin.ts";

export const POST = defineHandler((context) => signOut(context.req.raw, store));

export const GET = defineHandler(() =>
  Response.json({ error: "Sign out with POST here." }, { status: 405 }),
);
