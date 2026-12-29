import { defineHandler } from "void";
import { getRoom } from "void/ws/server";

import type { StudioEnv } from "../../server/auth.ts";
import { store } from "../../server/db.ts";
import { createProject } from "../../server/projects.ts";
import type { ProjectSeed, ProjectStart } from "../../server/projects.ts";
import { buildBlankUpdate } from "../../blank.ts";
import { buildSampleUpdate } from "../../sample.ts";

/**
 * `POST /studio/projects`: create a project in D1 and seed its room once.
 * Only a signed-in, allowed account creates; everyone else gets 401. The
 * body's `start` is `blank` (the default, one empty page) or `example`.
 */
const seedFrom = (start: ProjectStart): ProjectSeed => ({
  seed: async (id) => {
    const room = getRoom("/studio/live/[project]", { params: { project: id } });

    await room.actions.provision(
      id,
      start === "example" ? buildSampleUpdate(0) : buildBlankUpdate(),
    );
  },
});

export const POST = defineHandler((context) =>
  createProject(
    context.req.raw,
    // SAFETY: Void types the env as its own bindings object; the two vars
    // below are plain strings, documented in the README and checked with
    // `in` before use.
    context.env as StudioEnv,
    store,
    seedFrom,
  ),
);

export const GET = defineHandler(() =>
  Response.json({ error: "POST a project to create it" }, { status: 405 }),
);
