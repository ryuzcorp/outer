import { defineHandler } from "void";
import { getRoom } from "void/ws/server";

import type { StudioEnv } from "../../../../../server/auth.ts";
import { store } from "../../../../../server/db.ts";
import { getMedia, mediaBucketFrom, putMedia } from "../../../../../server/media.ts";

/**
 * The room's files for the quota cleanup's reference check. Null when
 * the room has nothing to show, so the cleanup keeps what it cannot
 * verify.
 */
const filesOf = async (project: string): Promise<Record<string, string> | null> => {
  try {
    const room = getRoom("/studio/live/[project]", { params: { project } });
    const state = await room.actions.state(project);

    return state.files;
  } catch {
    return null;
  }
};

export const PUT = defineHandler((context) => {
  const id = context.req.param("id") ?? "";
  const hash = context.req.param("hash") ?? "";

  if (id === "" || hash === "") {
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  }

  const bucket = mediaBucketFrom(context.env);

  return putMedia(
    context.req.raw,
    // SAFETY: Void types the env as its own bindings object; the vars
    // below are plain strings, documented in the README and checked with
    // `in` before use.
    context.env as StudioEnv,
    store,
    bucket,
    { filesOf },
    id,
    hash,
  );
});

export const GET = defineHandler((context) => {
  const id = context.req.param("id") ?? "";
  const hash = context.req.param("hash") ?? "";

  if (id === "" || hash === "") {
    return Promise.resolve(Response.json({ error: "not found" }, { status: 404 }));
  }

  // SAFETY: as above: the declared MEDIA binding reads through here.
  const bucket = mediaBucketFrom(context.env);

  return getMedia(
    context.req.raw,
    // SAFETY: as above: the vars below are plain strings, checked with `in`.
    context.env as StudioEnv,
    store,
    bucket,
    id,
    hash,
  );
});
