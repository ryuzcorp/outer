import { Schema } from "effect";
import { defineHandler } from "void";
import { getRoom } from "void/ws/server";

import { bearerToken, tokensEqual } from "../../server/live/auth.ts";
import { BodyError, readJsonBody } from "../../server/live/body.ts";
import { MAX_PROJECT_BODY_BYTES } from "../../server/live/limits.ts";
import { buildSampleUpdate } from "../../sample.ts";

/**
 * Provision a live project: create its document and hand out its bearer
 * token. Real Outer sign-in plugs in here: only an authenticated account may
 * create or open a project, and the token goes to its own tabs and agents.
 *
 * The route only exists when the build bakes in a setup token
 * (`VITE_STUDIO_SETUP_TOKEN`, which the proof sets before `vp build`).
 * Production builds omit it, so the endpoint answers 404 and no stranger
 * can mint projects or harvest their tokens. The proof's setup therefore
 * never ships as an open route.
 */

const ProjectBody = Schema.Struct({
  name: Schema.String.check(Schema.isPattern(/^[a-z0-9][a-z0-9-]{0,63}$/u)),
});

/** Rotation: minted by the current token, no setup token involved. */
const RotateBody = Schema.Struct({
  name: Schema.String.check(Schema.isPattern(/^[a-z0-9][a-z0-9-]{0,63}$/u)),
  rotate: Schema.Literal(true),
});

const decodeBody = Schema.decodeUnknownSync(ProjectBody);
const decodeRotate = Schema.decodeUnknownSync(RotateBody);

/** Mint a fresh bearer token and close every socket still on the old one. */
const rotate = async (project: string, authorization: string | null): Promise<Response> => {
  // One room holds one project, so touching the room opens the addressed one.
  // The token read peeks and never mints: rotation of a never-provisioned
  // name answers like a wrong token and writes nothing.
  const room = getRoom("/studio/live/[project]", { params: { project } });

  let expected: string | null;

  try {
    expected = await room.actions.token();
  } catch {
    return Response.json({ error: "not found" }, { status: 404 });
  }

  // Whoever holds the current token may revoke it: a leaked token is
  // revoked by rotating, and rotation needs no other credential.
  if (expected === null || !tokensEqual(bearerToken(authorization) ?? "", expected)) {
    return Response.json({ error: "not found" }, { status: 404 });
  }

  const token = await room.actions.rotate(project);
  await room.actions.revoke(project);

  return Response.json({ name: project, token });
};

export const POST = defineHandler(async (context) => {
  let raw: unknown;

  try {
    raw = await readJsonBody(context.req.raw, MAX_PROJECT_BODY_BYTES);
  } catch (error) {
    return Response.json(
      {
        error:
          error instanceof BodyError && error.status === 413
            ? "the body is too large"
            : "the body must be JSON with a lowercase project name",
      },
      { status: error instanceof BodyError ? error.status : 400 },
    );
  }

  // Rotation authenticates with the project token itself, before the setup
  // gate below, so a leak can always be revoked without the setup secret.
  let rotation: Schema.Schema.Type<typeof RotateBody> | null = null;

  try {
    rotation = decodeRotate(raw);
  } catch {
    rotation = null;
  }

  if (rotation !== null) {
    return rotate(rotation.name, context.req.header("authorization") ?? null);
  }

  // SAFETY: import.meta.env is untyped in the worker; the value is either a
  // baked-in string or undefined, and both are handled below.
  const setup = import.meta.env.VITE_STUDIO_SETUP_TOKEN as string | undefined;

  if (setup === undefined || setup === "") {
    return Response.json({ error: "not found" }, { status: 404 });
  }

  const have = context.req.header("x-setup-token");

  if (have === undefined || !tokensEqual(have, setup)) {
    return Response.json({ error: "not found" }, { status: 404 });
  }

  let body: Schema.Schema.Type<typeof ProjectBody>;

  try {
    body = decodeBody(raw);
  } catch {
    return Response.json(
      { error: "the body must be JSON with a lowercase project name" },
      { status: 400 },
    );
  }

  // One room holds one project, so touching the room opens the addressed one.
  // Provisioning is the one path that mints: the setup gate above already
  // admitted this caller, so the seed and the token read below may create.
  // The seed lands first, so the token never names an empty project: a
  // second provision of a name changes nothing and keeps every edit.
  const room = getRoom("/studio/live/[project]", {
    params: { project: body.name },
  });

  await room.actions.provision(body.name, buildSampleUpdate(0));

  return Response.json({ name: body.name, token: await room.actions.mint() });
});

export const GET = defineHandler(() =>
  Response.json({ error: "POST a project name to provision it" }, { status: 405 }),
);
