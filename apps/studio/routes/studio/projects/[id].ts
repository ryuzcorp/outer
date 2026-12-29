import { defineHandler } from "void";
import { getRoom } from "void/ws/server";

import type { StudioEnv } from "../../../server/auth.ts";
import { store } from "../../../server/db.ts";
import { mediaBucketFrom } from "../../../server/media.ts";
import { deleteProject, renameProject } from "../../../server/projects.ts";

const destroy = async (id: string): Promise<boolean> => {
  const room = getRoom("/studio/live/[project]", { params: { project: id } });
  const { destroyed } = await room.actions.destroy();

  return destroyed;
};

export const PATCH = defineHandler((context) => {
  const id = context.req.param("id") ?? "";

  if (id === "") {
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  }

  return renameProject(
    context.req.raw,
    // SAFETY: Void types the env as its own bindings object; the two vars
    // below are plain strings, documented in the README and checked with
    // `in` before use.
    context.env as StudioEnv,
    store,
    id,
  );
});

export const DELETE = defineHandler((context) => {
  const id = context.req.param("id") ?? "";

  if (id === "") {
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  }

  // SAFETY: Void types the env as its own bindings object; the vars below
  // are plain strings, documented in the README and checked with `in`
  // before use.
  const env = context.env as StudioEnv;

  return deleteProject(context.req.raw, env, store, { destroy }, mediaBucketFrom(context.env), id);
});

export const GET = defineHandler(() =>
  Response.json({ error: "PATCH or DELETE one project here" }, { status: 405 }),
);
