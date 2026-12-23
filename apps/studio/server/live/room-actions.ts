import { LiveError } from "areia/live";
import type { CanvasOp } from "areia/live";

import { ProjectGates } from "./budgets.ts";
import { buryProject, keyStoreOf } from "./durable.ts";
import type { DurableStorage } from "./durable.ts";
import { MAX_AGENT_CALLS_PER_MINUTE, SHOT_TOKENS } from "./limits.ts";
import type { LivePool } from "./pool.ts";
import type { Presence, ShotAnswer } from "./project.ts";
import { announce, hears } from "./room.ts";
import type { AudiencePeer } from "./room.ts";
import { poolFor } from "./studio.ts";

/**
 * The room's own actions, without the route: the hooks prove who calls
 * and pass the storage, the room and the connection through. Unit tests
 * import these directly, so this module must never import the database
 * or the worker bindings — `void/db` drags `@cloudflare/workers-types`
 * globals into the client typecheck and breaks DOM types there.
 */
export interface RoomActionContext {
  readonly params: Record<string, string>;
  readonly room: {
    readonly getConnection: (id: string) => AudiencePeer | undefined;
    readonly getConnections: () => Iterable<AudiencePeer>;
  };
  readonly storage: DurableStorage;
}

const projectOf = (params: Record<string, string>): string => params["project"] ?? "studio";

/** A send that failed after the room moved on: log it, nothing to retry. */
const logSendError = (error: Error): void => {
  console.error(error.message);
};

/**
 * Per-project update budgets: many sockets aimed at one room share one
 * thread, so the room's own share is capped no matter how many
 * connections a hostile collaborator opens.
 */
export const gates = new ProjectGates();

/**
 * The room's pool with the project budget attached: MCP agent calls and
 * reads draw from the same budget the WebSocket updates share, by cost.
 */
export const budgeted = (storage: DurableStorage): LivePool =>
  poolFor(storage, (name, tokens) => gates.take(name, tokens));

/**
 * A refused agent write: the room checked and said no. `exists` and
 * `missing-text` want the closest current text alongside; `invalid`
 * stands on the message alone.
 */
export interface AgentRefusal {
  readonly refused: string;
  readonly kind: "exists" | "missing-text" | "invalid";
}

/**
 * A domain refusal from the room, or null for anything unexpected.
 * The project layer marks the two closest-text cases on the error's
 * `cause`; every other change refusal is invalid. Only change refusals
 * convert — a gone project or a broken store still throws.
 */
export const refusalOf = (error: LiveError): AgentRefusal | null => {
  if (error.code !== "LIVE_CHANGE") {
    return null;
  }

  const kind = error.cause === "exists" || error.cause === "missing-text" ? error.cause : "invalid";

  return { kind, refused: error.message };
};

/** An exact agent replacement against the current text. */
export const agentText = async (
  ctx: RoomActionContext,
  name: string,
  call: { key: string; file: string; old: string; next: string },
): Promise<{ text: string; version: number } | AgentRefusal> => {
  let adopted;

  try {
    adopted = await budgeted(ctx.storage).agentText(name, call);
  } catch (error) {
    if (error instanceof LiveError) {
      const refused = refusalOf(error);

      if (refused !== null) {
        return refused;
      }
    }

    throw error;
  }

  if (adopted.update !== null) {
    await announce(ctx.room.getConnections(), {
      origin: "agent",
      type: "sync.update",
      update: adopted.update,
      version: adopted.version,
    });
  }

  return { text: adopted.text, version: adopted.version };
};

/** An agent file creation with its full text. */
export const agentCreate = async (
  ctx: RoomActionContext,
  name: string,
  call: { key: string; file: string; text: string },
): Promise<{ text: string; version: number } | AgentRefusal> => {
  let adopted;

  try {
    adopted = await budgeted(ctx.storage).agentCreate(name, call);
  } catch (error) {
    if (error instanceof LiveError) {
      const refused = refusalOf(error);

      if (refused !== null) {
        return refused;
      }
    }

    throw error;
  }

  if (adopted.update !== null) {
    await announce(ctx.room.getConnections(), {
      origin: "agent",
      type: "sync.update",
      update: adopted.update,
      version: adopted.version,
    });
  }

  return { text: adopted.text, version: adopted.version };
};

/**
 * Agent canvas ops as one transaction. The count comes out of the same
 * call: the action holds the project, so no second read can fail under
 * a landed change. Replays count the current canvas, which a replayed
 * key left exactly as its first call did.
 */
export const agentCanvas = async (
  ctx: RoomActionContext,
  name: string,
  call: { key: string; ops: readonly CanvasOp[] },
): Promise<{ artboards: number; text: string; version: number } | AgentRefusal> => {
  let adopted;

  try {
    adopted = await budgeted(ctx.storage).agentCanvas(name, call);
  } catch (error) {
    if (error instanceof LiveError) {
      const refused = refusalOf(error);

      if (refused !== null) {
        return refused;
      }
    }

    throw error;
  }

  if (adopted.update !== null) {
    await announce(ctx.room.getConnections(), {
      origin: "agent",
      type: "sync.update",
      update: adopted.update,
      version: adopted.version,
    });
  }

  return {
    artboards: adopted.project.manifest().artboards.length,
    text: adopted.text,
    version: adopted.version,
  };
};

/**
 * One MCP screenshot round trip through an open editor tab. Draws from
 * the project budget like an edit, and concurrent calls share one
 * provider round trip inside the project. Every tab in this room
 * belongs to the project's account, so any provider tab answers for
 * the caller and nothing else is ever asked.
 */
export const requestShot = async (
  ctx: RoomActionContext,
  name: string,
  timeoutMs: number,
): Promise<ShotAnswer> => {
  if (!gates.take(name, SHOT_TOKENS)) {
    throw new LiveError(
      "LIVE_CHANGE",
      "slow down: the project is over its update budget, retry shortly",
    );
  }

  const project = await budgeted(ctx.storage).project(name);

  const answer = await project.requestShot((connection, message) => {
    const peer = ctx.room.getConnection(connection);

    if (peer === undefined || !hears(peer.state)) {
      return;
    }

    peer.send(message).catch(logSendError);
  }, timeoutMs);

  // A plain copy: this crosses to the worker.
  return { ...answer };
};

/**
 * Delete the project finally: wipe its storage, write the tombstone that
 * stays, drop it from memory and close its sockets. True when any room
 * state existed, so a repeated delete after an interrupted one still
 * finishes the cleanup. From then on the room neither hears nor tells
 * this project, whatever wakes it.
 */
export const destroy = async (ctx: RoomActionContext): Promise<{ destroyed: boolean }> => {
  const name = projectOf(ctx.params);
  const destroyed = await buryProject(keyStoreOf(ctx.storage), name);
  budgeted(ctx.storage).forget(name);

  for (const peer of ctx.room.getConnections()) {
    peer.close(1008, "project deleted");
  }

  return { destroyed };
};

/**
 * Agent calls of the current minute, in the memory of the one limits
 * room: written to storage, every agent call would wait for the bucket.
 * An idle room forgets them, which an idle minute does anyway.
 */
const minute = { counts: new Map<string, number>(), window: 0 };

const countOf = (key: string): number => {
  const window = Math.floor(Date.now() / 60_000);

  if (minute.window !== window) {
    minute.window = window;
    minute.counts.clear();
  }

  return minute.counts.get(key) ?? 0;
};

/** Count one agent call of an account, unless its minute is spent. */
export const agentTake = (_ctx: RoomActionContext, account: string): Promise<{ ok: boolean }> => {
  const key = `call:${account}`;
  const count = countOf(key);

  if (count >= MAX_AGENT_CALLS_PER_MINUTE) {
    return Promise.resolve({ ok: false });
  }

  minute.counts.set(key, count + 1);

  return Promise.resolve({ ok: true });
};

/**
 * Seed an empty project with the starting content, exactly once, and
 * broadcast the seed when one landed: a tab that opened the room just
 * before the seed heals on the next beat, and usually at once.
 */
export const provision = async (
  ctx: RoomActionContext,
  name: string,
  seed: string,
): Promise<{ seeded: boolean; version: number }> => {
  const adopted = await budgeted(ctx.storage).provision(name, seed);

  if (adopted.update !== null) {
    await announce(ctx.room.getConnections(), {
      type: "sync.update",
      update: adopted.update,
      version: adopted.version,
    });
  }

  return { seeded: adopted.seeded, version: adopted.version };
};

/** The document, canvas and presence, for the MCP route to read. */
export const state = async (
  ctx: RoomActionContext,
  name: string,
): Promise<{
  canvas: string;
  files: Record<string, string>;
  version: number;
  presence: { connection: string; presence: Presence }[];
}> => {
  const project = await budgeted(ctx.storage).read(name);
  const { canvas, files, version } = project.snapshot();

  return {
    canvas,
    files,
    presence: project.listPresence().map(({ connection, presence }) => ({
      connection,
      presence: {
        at: presence.at,
        author: presence.author,
        selection: presence.selection,
        shots: presence.shots,
      },
    })),
    version,
  };
};
