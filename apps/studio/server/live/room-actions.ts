import { LiveError } from "areia/live";
import type { CanvasOp } from "areia/live";

import { ProjectGates } from "./budgets.ts";
import { buryProject, keyStoreOf } from "./durable.ts";
import type { DurableStorage } from "./durable.ts";
import { MAX_MCP_BAD_PER_MINUTE, SHOT_TOKENS } from "./limits.ts";
import type { LivePool } from "./pool.ts";
import type { Presence } from "./project.ts";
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

/** An exact agent replacement against the current text. */
export const agentText = async (
  ctx: RoomActionContext,
  name: string,
  call: { key: string; file: string; old: string; next: string },
): Promise<{ text: string; version: number }> => {
  const adopted = await budgeted(ctx.storage).agentText(name, call);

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
): Promise<{ text: string; version: number }> => {
  const adopted = await budgeted(ctx.storage).agentCreate(name, call);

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

/** Agent canvas ops as one transaction. */
export const agentCanvas = async (
  ctx: RoomActionContext,
  name: string,
  call: { key: string; ops: readonly CanvasOp[] },
): Promise<{ text: string; version: number }> => {
  const adopted = await budgeted(ctx.storage).agentCanvas(name, call);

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
): Promise<{ png: string | null; provider: string }> => {
  if (!gates.take(name, SHOT_TOKENS)) {
    throw new LiveError(
      "LIVE_CHANGE",
      "slow down: the project is over its update budget, retry shortly",
    );
  }

  const project = await budgeted(ctx.storage).project(name);

  const { png, provider } = await project.requestShot((connection, message) => {
    const peer = ctx.room.getConnection(connection);

    if (peer === undefined || !hears(peer.state)) {
      return;
    }

    peer.send(message).catch(logSendError);
  }, timeoutMs);

  return { png, provider };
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
 * Take one MCP call from an account's minute: at most 600, in this
 * room's own storage, never in worker memory that an eviction wipes.
 * A fast agent makes several calls a second; the per-project update
 * budget still protects the room.
 */
export const mcpTake = async (
  ctx: RoomActionContext,
  accountHash: string,
): Promise<{ ok: boolean }> => {
  const keys = keyStoreOf(ctx.storage);
  const window = Math.floor(Date.now() / 60_000);
  const current = `live:mcp:${accountHash}:${window}`;
  const raw = await keys.get(current);
  const text = String(raw ?? "");
  const count = /^\d+$/u.test(text) ? Number(text) : 0;

  // The previous window's key stays until this lists it: one quiet
  // minute leaves at most one stale key behind, bounded by design.
  const windows = await keys.list("live:mcp:");
  const stale = windows.filter((key) => key !== current);
  await Promise.all(stale.map((key) => keys.delete(key)));

  if (count >= 600) {
    return { ok: false };
  }

  await keys.put(current, JSON.stringify(count + 1));

  return { ok: true };
};

/**
 * Whether an address already spent its bad-token minute: at most 30
 * bearer tokens a minute that Outer refuses, then the address is
 * refused without asking Outer. Read-only, so the check itself never
 * spends the budget.
 */
export const mcpBadCheck = async (
  ctx: RoomActionContext,
  addressHash: string,
): Promise<{ refused: boolean }> => {
  const keys = keyStoreOf(ctx.storage);
  const window = Math.floor(Date.now() / 60_000);
  const raw = await keys.get(`live:mcp:bad:${addressHash}:${window}`);
  const text = String(raw ?? "");
  const count = /^\d+$/u.test(text) ? Number(text) : 0;

  return { refused: count >= MAX_MCP_BAD_PER_MINUTE };
};

/**
 * Count one token Outer refused against its address minute. Stale
 * windows sweep like the call budget: one quiet minute leaves at most
 * one stale key behind, bounded by design.
 */
export const mcpBadAdd = async (ctx: RoomActionContext, addressHash: string): Promise<void> => {
  const keys = keyStoreOf(ctx.storage);
  const window = Math.floor(Date.now() / 60_000);
  const current = `live:mcp:bad:${addressHash}:${window}`;
  const raw = await keys.get(current);
  const text = String(raw ?? "");
  const count = /^\d+$/u.test(text) ? Number(text) : 0;

  const windows = await keys.list("live:mcp:bad:");
  const stale = windows.filter((key) => key !== current);
  await Promise.all(stale.map((key) => keys.delete(key)));
  await keys.put(current, JSON.stringify(Math.min(count + 1, MAX_MCP_BAD_PER_MINUTE)));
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
