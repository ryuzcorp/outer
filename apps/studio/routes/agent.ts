import { defineHandler } from "void";
import { getRoom } from "void/ws/server";
import { Schema } from "effect";
import { decodeJsonValue } from "areia/live";
import type { JsonValue } from "areia/live";

import type { StudioEnv } from "../server/auth.ts";
import { isProjectId } from "../server/accounts.ts";
import { store } from "../server/db.ts";
import { isArtboardClass, isArtboardHost } from "../server/artboard.ts";
import { handleAgent } from "../server/agent.ts";
import type { AgentNet } from "../server/agent.ts";
import { BodyError, readJsonBody } from "../server/live/body.ts";
import { MAX_AGENT_BODY_BYTES, SHOT_TIMEOUT_MS } from "../server/live/limits.ts";
import { studioOrigin, unconfigured } from "../server/origin.ts";
import { createProjectRow } from "../server/projects.ts";
import { buildSampleUpdate } from "../sample.ts";

/**
 * Outer's agent endpoint: `POST /agent` with the agent secret, naming
 * one call. The body is `{account_id, name, args, key}`; the answer is
 * `{"value": ...}` or `{"error": ...}`. No cookie auth: a browser on
 * Studio's own origin cannot use it, and it never answers on artboard
 * hosts. The key makes a write safe to retry; the same key answers with
 * the first result instead of applying twice.
 */

const roomOf = (project: string) => getRoom("/studio/live/[project]", { params: { project } });

const seedRoom = async (id: string): Promise<void> => {
  await roomOf(id).actions.provision(id, buildSampleUpdate(0));
};

/**
 * Compare the SHA-256 digests without early exit, so a wrong secret
 * learns nothing from timing: the digests are always the same length,
 * so neither the length nor any byte position returns first. Awaiting
 * the digests also folds the hashing time over the comparison.
 */
const secretOk = async (presented: string, expected: string): Promise<boolean> => {
  const [a, b] = await Promise.all([
    crypto.subtle.digest("SHA-256", new TextEncoder().encode(presented)),
    crypto.subtle.digest("SHA-256", new TextEncoder().encode(expected)),
  ]);

  const x = new Uint8Array(a);
  const y = new Uint8Array(b);
  let different = 0;

  for (let index = 0; index < x.length; index += 1) {
    different += (x[index] ?? 0) === (y[index] ?? 0) ? 0 : 1;
  }

  return different === 0;
};

const Envelope = Schema.Struct({
  account_id: Schema.String,
  args: Schema.Array(Schema.Unknown),
  key: Schema.String.check(Schema.isMinLength(1), Schema.isMaxLength(128)),
  name: Schema.String,
});

const decodeEnvelope = Schema.decodeUnknownSync(Envelope);

/** The request's host: the Host header first, else the request URL. */
const hostOf = (req: Request): string => {
  const header = req.headers.get("host")?.split(",")[0]?.trim();

  if (header !== undefined && header !== "") {
    return header.split(":")[0]?.toLowerCase() ?? "";
  }

  try {
    return new URL(req.url).hostname.toLowerCase();
  } catch {
    return "";
  }
};

export const POST = defineHandler(async (context) => {
  const req = context.req.raw;
  // SAFETY: Void types the env as its own bindings object; the secret
  // below is a plain string, documented in the README and checked with
  // `in`.
  const env = context.env as StudioEnv;
  const origin = studioOrigin(env, req);

  if (origin === null) {
    return unconfigured(req);
  }

  // Artboard hosts serve only the frame: the agent endpoint 404s there,
  // like every other non-frame route, before touching the secret.
  const host = hostOf(req);

  if (isArtboardHost(host) || isArtboardClass(host)) {
    return Response.json({ error: "not found" }, { status: 404 });
  }

  // Unset secret: the endpoint does not exist, so scans learn nothing.
  const secret = env.STUDIO_SECRET;

  if (secret === undefined || secret === "") {
    return Response.json({ error: "not found" }, { status: 404 });
  }

  const header = req.headers.get("authorization") ?? "";
  const presented = header.startsWith("Bearer ") ? header.slice(7).trim() : "";

  if (presented === "" || !(await secretOk(presented, secret))) {
    return Response.json({ error: "a valid Studio secret is required" }, { status: 401 });
  }

  let body: JsonValue;

  try {
    body = decodeJsonValue(await readJsonBody(req, MAX_AGENT_BODY_BYTES));
  } catch (error) {
    const status = error instanceof BodyError ? error.status : 400;

    return Response.json(
      { error: status === 413 ? "the body is too large" : "the body must be JSON" },
      { status },
    );
  }

  let call: Schema.Schema.Type<typeof Envelope>;

  try {
    call = decodeEnvelope(body);
  } catch {
    return Response.json({ error: "account_id, name, args and key are required" }, { status: 400 });
  }

  try {
    // Per account, 600 calls a minute, counted by the one limits room,
    // so every worker isolate shares the count.
    const limits = getRoom("/studio/live/[project]", { params: { project: "-agent-limits-" } });

    try {
      const { ok } = await limits.actions.agentTake(call.account_id);

      if (!ok) {
        return Response.json(
          { error: "too many calls, retry shortly" },
          { headers: { "Retry-After": "60" }, status: 429 },
        );
      }
    } catch {
      return Response.json({ error: "the live room is not reachable" }, { status: 503 });
    }

    // Only the named account's own projects answer; anything else answers
    // unknown, exactly like another account's project.
    const projects = await store.projectsByAccount(call.account_id);
    const owned = new Set(projects.map((project) => project.id));

    const guard = (project: string): void => {
      // Only generated ids name a room: anything else answers exactly like
      // another account's project, before any room is touched.
      if (!isProjectId(project) || !owned.has(project)) {
        throw new Error(`unknown project ${project}`);
      }
    };

    const { account_id: accountId } = call;

    const net: AgentNet = {
      createFile: (name, edit) => {
        guard(name);

        return roomOf(name).actions.agentCreate(name, edit);
      },
      createProject: (name, key) =>
        createProjectRow(store, { seed: seedRoom }, accountId, name, key),
      editCanvas: (name, change) => {
        guard(name);

        return roomOf(name).actions.agentCanvas(name, change);
      },
      editText: (name, change) => {
        guard(name);

        return roomOf(name).actions.agentText(name, change);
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

    try {
      // SAFETY: the envelope arrived as parsed JSON, so its args array holds
      // only JSON values; the cast names that for the operations below.
      const answer = await handleAgent(net, call.name, call.args as JsonValue, call.key);

      return Response.json(answer, { status: 200 });
    } catch {
      // Only an unknown name throws: the program named a call the
      // endpoint never had, which is Outer's bug, not the program's.
      return Response.json({ error: "the call is malformed" }, { status: 400 });
    }
  } catch (error) {
    // Unexpected: D1 trouble, the room gone. Log it and answer 503, so
    // Outer retries with the same key. Nothing logged names the secret,
    // the account's projects or any file text.
    console.error(
      `agent call ${call.name} failed: ${error instanceof Error ? error.message : String(error)}`,
    );

    return Response.json(
      { error: "the agent call failed, retry it with the same key" },
      { status: 503 },
    );
  }
});

export const GET = defineHandler(() =>
  Response.json({ error: "POST an agent call here" }, { status: 405 }),
);
