import { defineHandler, defineHead } from "void";
import type { InferProps } from "void";

import brand from "../../brand.json";

import type { StudioEnv } from "../../server/auth.ts";
import { store } from "../../server/db.ts";
import { studioOrigin, unconfigured } from "../../server/origin.ts";
import { projectPageResponse } from "../../server/projects.ts";

export const head = defineHead<Props>((_, { name }) => ({ title: `${name} · ${brand.shortName}` }));

export type Props = InferProps<typeof loader>;

export const loader = defineHandler(async (context) => {
  // SAFETY: Void types the env as its own bindings object; the two vars
  // below are plain strings, documented in the README and checked with
  // `in` before use.
  const env = context.env as StudioEnv;
  const origin = studioOrigin(env, context.req.raw);

  if (origin === null) {
    return unconfigured(context.req.raw);
  }

  // The record opens the editor; a 302 sends a signed-out browser into the
  // sign-in trip, and anything else (unknown id, another's project,
  // Outer trouble) answers without opening.
  const project = await projectPageResponse(
    context.req.raw,
    env,
    store,
    context.req.param("id") ?? "",
    origin,
  );

  return project instanceof Response ? project : { name: project.name };
});
