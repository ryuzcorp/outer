import { defineHandler, defineHead } from "void";
import type { InferProps } from "void";

import brand from "../brand.json";
import type { StudioEnv } from "../server/auth.ts";
import { store } from "../server/db.ts";
import { homeProps } from "../server/projects.ts";

export const head = defineHead(() => ({ title: brand.name }));

export type Props = InferProps<typeof loader>;

export const loader = defineHandler((context) =>
  homeProps(
    context.req.raw,
    // SAFETY: Void types the env as its own bindings object; the two vars
    // below are plain strings, documented in the README and checked with
    // `in` before use.
    context.env as StudioEnv,
    store,
  ),
);
