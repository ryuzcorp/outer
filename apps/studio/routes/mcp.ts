import { decodeJsonValue } from "areia/live";
import type { JsonValue } from "areia/live";
import { defineHandler } from "void";
import { getRoom } from "void/ws/server";

import { isProjectId } from "../server/accounts.ts";
import type { StudioEnv } from "../server/auth.ts";
import { accountAllowed } from "../server/auth.ts";
import { store } from "../server/db.ts";
import { BodyError, readJsonBody } from "../server/live/body.ts";
import { MAX_MCP_BODY_BYTES, SHOT_TIMEOUT_MS } from "../server/live/limits.ts";
import { handleMcp } from "../server/live/mcp.ts";
import type { McpNet } from "../server/live/mcp.ts";
import {
  MCP_LIMITS_ROOM,
  clientAddress,
  hashAddress,
  mcpChallenge,
  verifyStudioToken,
} from "../server/mcp-auth.ts";
import { OuterFetchError, outerUrl } from "../server/oauth-client.ts";
import { studioOrigin, unconfigured } from "../server/origin.ts";
import { createProjectRow } from "../server/projects.ts";
import { buildSampleUpdate } from "../sample.ts";

/**
 * The Studio MCP endpoint (streamable HTTP, JSON responses): every tool
 * over all of the caller's projects. The bearer token is one Outer
 * issued for this Studio's `/mcp` resource; Studio proves it against
 * Outer's `/oauth/account` and caches the good answer for a minute.
 */

const roomOf = (project: string) => getRoom("/studio/live/[project]", { params: { project } });

const seedRoom = async (id: string): Promise<void> => {
  await roomOf(id).actions.provision(id, buildSampleUpdate(0));
};

const unauthorized = (origin: string): Response =>
  Response.json(
    { error: "a valid Studio token is required" },
    { headers: { "WWW-Authenticate": mcpChallenge(origin) }, status: 401 },
  );

/** A notification has no answer, not even `null`. */
const answer = (json: JsonValue, status: number): Response =>
  json === null ? new Response(null, { status }) : Response.json(json, { status });

export const POST = defineHandler(async (context) => {
  const req = context.req.raw;
  // SAFETY: Void types the env as its own bindings object; the vars below
  // are plain strings, documented in the README and checked with `in`.
  const env = context.env as StudioEnv;
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  // A browser Origin that is not ours is refused; other clients send none.
  const requestOrigin = req.headers.get("origin");

  if (requestOrigin !== null && requestOrigin !== origin) {
    return Response.json({ error: "Not allowed from here." }, { status: 403 });
  }

  const header = req.headers.get("authorization") ?? "";
  const token = header.startsWith("Bearer ") ? header.slice(7).trim() : "";

  if (token === "") {
    return unauthorized(origin);
  }

  // Per account, 600 calls a minute, counted by the one limits room, so
  // every worker isolate shares the count.
  const limits = getRoom("/studio/live/[project]", { params: { project: MCP_LIMITS_ROOM } });
  const address = await hashAddress(clientAddress(req));

  // A flood of bad tokens is refused before Outer ever sees it: at most
  // 30 refused tokens a minute per client address, then 429.
  try {
    const { refused } = await limits.actions.mcpBadCheck(address);

    if (refused) {
      return Response.json(
        { error: "too many bad tokens, retry shortly" },
        { headers: { "Retry-After": "60" }, status: 429 },
      );
    }
  } catch {
    // The limits room is unreachable: fall through and let Outer decide.
  }

  let caller;

  try {
    caller = await verifyStudioToken(outerUrl(env), token);
  } catch (error) {
    const retry = error instanceof OuterFetchError ? (error.retryAfterSec ?? 30) : 30;

    return Response.json(
      { error: "Outer is not reachable right now." },
      { headers: { "Retry-After": String(retry) }, status: 503 },
    );
  }

  if (caller === null) {
    try {
      await limits.actions.mcpBadAdd(address);
    } catch {
      // Best effort: the refusal stands even if the count is lost.
    }

    return unauthorized(origin);
  }

  if (!accountAllowed(env, caller.accountId)) {
    return unauthorized(origin);
  }

  let body: JsonValue;

  try {
    body = decodeJsonValue(await readJsonBody(req, MAX_MCP_BODY_BYTES));
  } catch (error) {
    const status = error instanceof BodyError ? error.status : 400;

    return Response.json(
      { error: status === 413 ? "the body is too large" : "the body must be JSON" },
      { status },
    );
  }

  try {
    const { ok } = await limits.actions.mcpTake(caller.accountId);

    if (!ok) {
      return Response.json(
        { error: "too many calls, retry shortly" },
        { headers: { "Retry-After": "60" }, status: 429 },
      );
    }
  } catch {
    return Response.json({ error: "the live room is not reachable" }, { status: 503 });
  }

  // Only the caller's own projects answer; anything else answers unknown.
  const projects = await store.projectsByAccount(caller.accountId);
  const owned = new Set(projects.map((project) => project.id));

  const guard = (project: string): void => {
    // Only generated ids name a room: anything else answers exactly like
    // another account's project, before any room is touched.
    if (!isProjectId(project) || !owned.has(project)) {
      throw new Error(`unknown project ${project}`);
    }
  };

  const { accountId } = caller;

  const net: McpNet = {
    createProject: (name) => createProjectRow(store, { seed: seedRoom }, accountId, name),
    editCanvas: (name, call) => {
      guard(name);

      return roomOf(name).actions.agentCanvas(name, call);
    },
    editText: (name, call) => {
      guard(name);

      return roomOf(name).actions.agentText(name, call);
    },
    createFile: (name, call) => {
      guard(name);

      return roomOf(name).actions.agentCreate(name, call);
    },
    listProjects: () => store.projectsByAccount(accountId),
    shot: (name) => {
      guard(name);

      return roomOf(name).actions.requestShot(name, SHOT_TIMEOUT_MS);
    },
    state: async (name) => {
      guard(name);

      const { canvas, files, presence, version } = await roomOf(name).actions.state(name);

      return {
        canvas,
        files,
        presence: presence.map((item) => ({
          connection: item.connection,
          presence: {
            author: item.presence.author,
            selection: item.presence.selection,
            shots: item.presence.shots,
          },
        })),
        version,
      };
    },
  };

  const { json, status } = await handleMcp(net, body);

  return answer(json, status);
});

export const GET = defineHandler(() =>
  Response.json({ error: "MCP takes POST here" }, { status: 405 }),
);
