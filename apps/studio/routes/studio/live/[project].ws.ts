import { LiveError, clientMessage, parseClient, serverMessage } from "areia/live";
import { defineRoom } from "void/ws";

import type { StudioEnv } from "../../../server/auth.ts";
import { storeForDatabase } from "../../../server/db.ts";
import { updateCost } from "../../../server/live/budgets.ts";
import type { DurableStorage } from "../../../server/live/durable.ts";
import {
  MAX_ACCOUNT_CONNECTIONS,
  MAX_PROJECT_CONNECTIONS,
  MAX_WIRE_BYTES,
  SESSION_DOWN_GRACE_MS,
  SESSION_RECHECK_MS,
} from "../../../server/live/limits.ts";
import { authorizeRoom, proveRoomSession } from "../../../server/room-auth.ts";
import {
  agentCanvas,
  agentCreate,
  agentText,
  budgeted,
  destroy,
  gates,
  mcpBadAdd,
  mcpBadCheck,
  mcpTake,
  provision,
  requestShot,
  state,
} from "../../../server/live/room-actions.ts";
import {
  ConnectionRates,
  announce,
  hears,
  isSessionMark,
  joined,
  leftQuietly,
  onMessage,
  invalidMessage,
} from "../../../server/live/room.ts";
import type { AudiencePeer, RoomSender, SessionMark } from "../../../server/live/room.ts";

/** A send that failed after the room moved on: log it, nothing to retry. */
const logSendError = (error: Error): void => {
  console.error(error.message);
};

/**
 * The native live room: one Durable Object per project holds the document,
 * broadcasts every acknowledged change, and tracks who is connected.
 * The upgrade is authorized before it is accepted — Origin, session and
 * project ownership, all from D1 inside this object — and every used
 * connection reproves its session at most once a minute.
 */

const rates = new ConnectionRates();

const projectOf = (params: Record<string, string>): string => params["project"] ?? "studio";

// SAFETY: Void types the env as its own bindings object; the vars below
// are plain strings, documented in the README and checked with `in`
// before use.
const envOf = (ctx: { env: unknown }): StudioEnv => ctx.env as StudioEnv;

/** The room's D1 binding: sessions and projects live beside the document. */
const dbOf = (ctx: { env: unknown }): D1Database => {
  // SAFETY: Void provides the D1 binding under the declared `DB` name in
  // every worker and room context; nothing else reads this field.
  const env = ctx.env as { DB: D1Database };

  return env.DB;
};

interface RoomHook {
  readonly connection: AudiencePeer & {
    readonly setState: (data: SessionMark) => void;
  };
  readonly env: unknown;
  readonly params: Record<string, string>;
  readonly request: Request;
  readonly room: {
    readonly getConnections: () => Iterable<AudiencePeer>;
  };
  readonly storage: DurableStorage;
}

/** Mark a connection from a fresh grant: alive, checked now. */
const markOf = (grant: {
  accountId: string;
  displayName: string;
  idHash: string;
}): SessionMark => ({
  accountId: grant.accountId,
  alive: true,
  downSince: null,
  idHash: grant.idHash,
  lastCheck: Date.now(),
  name: grant.displayName,
});

/**
 * Cut a connection off: it stops hearing and telling at once, then its
 * socket closes. Hearing never depends on the close landing — on some
 * runtimes a close from here does not end the socket.
 */
const cutOff = (peer: AudiencePeer & { setState: (data: SessionMark) => void }): void => {
  const mark = isSessionMark(peer.state) ? peer.state : null;

  if (mark !== null) {
    peer.setState({ ...mark, alive: false });
  }

  // 4001 tells the client not to reconnect: its session is gone, and
  // knocking again would only fail the upgrade.
  peer.close(4001, "the session is no longer valid for this project");
};

/**
 * Reprove a live connection, at most once a minute while it is used. A
 * dead mark stays dead; D1 trouble keeps the connection with a note of
 * when it began, and past five minutes without a successful recheck the
 * connection stops hearing and telling instead of riding a stale session
 * forever.
 */
const recheck = async (
  ctx: RoomHook,
  peer: AudiencePeer & { setState: (data: SessionMark) => void },
  project: string,
): Promise<SessionMark | null> => {
  const mark = isSessionMark(peer.state) ? peer.state : null;

  if (mark === null || !mark.alive) {
    return null;
  }

  const now = Date.now();

  if (now - mark.lastCheck < SESSION_RECHECK_MS) {
    return mark;
  }

  let grant;

  try {
    grant = await proveRoomSession(storeForDatabase(dbOf(ctx)), envOf(ctx), mark.idHash, project);
  } catch {
    const downSince = mark.downSince ?? now;

    if (now - downSince > SESSION_DOWN_GRACE_MS) {
      cutOff(peer);

      return null;
    }

    peer.setState({ ...mark, downSince });

    return mark;
  }

  if (grant === null) {
    cutOff(peer);

    return null;
  }

  const fresh = { ...markOf(grant), downSince: null };
  peer.setState(fresh);

  return fresh;
};

export default defineRoom({
  actions: {
    agentCanvas,
    agentCreate,
    agentText,
    destroy,
    mcpBadAdd,
    mcpBadCheck,
    mcpTake,
    provision,
    requestShot,
    state,
  },
  messages: { client: clientMessage, server: serverMessage },
  async onBeforeConnect(ctx) {
    // Authorized BEFORE the upgrade is accepted: a socket without an
    // account never exists, so there is no waiting room, no pending cap
    // and no 5 s timer. D1 trouble answers 503, never a sign-out.
    const verdict = await authorizeRoom(
      storeForDatabase(dbOf(ctx)),
      envOf(ctx),
      ctx.request,
      projectOf(ctx.params),
    );

    if ("grant" in verdict) {
      return;
    }

    if (verdict.refusal.status === 500) {
      console.error(
        `[studio] STUDIO_ORIGIN is not set and ${new URL(ctx.request.url).host} is not local; refusing the upgrade.`,
      );
    }

    return new Response("not allowed", { status: verdict.refusal.status });
  },
  async onConnect(ctx) {
    const project = projectOf(ctx.params);

    const verdict = await authorizeRoom(
      storeForDatabase(dbOf(ctx)),
      envOf(ctx),
      ctx.request,
      project,
    );

    if (!("grant" in verdict)) {
      // The session died between the upgrade check and this hook: close
      // without a mark, so nothing here ever hears or tells.
      ctx.connection.close(4001, "the session is no longer valid for this project");

      return;
    }

    const peers = [...ctx.room.getConnections()];

    if (peers.length > MAX_PROJECT_CONNECTIONS) {
      ctx.connection.close(1013, "too many connections on this project");

      return;
    }

    const mine = peers.filter(
      (peer) => isSessionMark(peer.state) && peer.state.accountId === verdict.grant.accountId,
    ).length;

    if (mine >= MAX_ACCOUNT_CONNECTIONS) {
      ctx.connection.close(1013, "too many connections on this project");

      return;
    }

    ctx.connection.setState(markOf(verdict.grant));
    await joined(budgeted(ctx.storage), project, ctx.connection.id, senderOf(ctx));
  },
  async onClose(ctx) {
    const project = projectOf(ctx.params);

    // Burial quiet: a socket closing on a deleted project has nothing left
    // to leave, and must not throw out of the hook.
    await leftQuietly(budgeted(ctx.storage), rates, project, ctx.connection.id, senderOf(ctx));
  },
  async onMessage(ctx, event) {
    const project = projectOf(ctx.params);
    const connection = ctx.connection.id;

    // The edge already parsed and schema-checked this message before it
    // reached the room; bound our own handling cost anyway. Base64
    // inflates a 512 KB update past 700 KB, so a 1 MB cap covers honest
    // sync without processing unbounded input.
    if (JSON.stringify(event).length > MAX_WIRE_BYTES) {
      ctx.connection.close(1009, "message too large");

      return;
    }

    // Whatever wakes the object reproves whoever speaks: at most once a
    // minute per connection while it is used, at once when D1 answers
    // that the session is gone.
    const mark = await recheck(ctx, ctx.connection, project);

    if (mark === null) {
      return;
    }

    let message;

    try {
      message = parseClient(event);
    } catch {
      await ctx.connection.send(invalidMessage());

      return;
    }

    if (event.type === "sync.update" && !gates.take(project, updateCost(event.update.length))) {
      ctx.connection.close(1013, "slow down: the project is over its update budget");

      return;
    }

    try {
      await onMessage(
        budgeted(ctx.storage),
        rates,
        project,
        connection,
        mark.name,
        message,
        senderOf(ctx),
      );
    } catch (error) {
      if (error instanceof LiveError && error.code === "LIVE_GONE") {
        // Deleted while the socket was quiet: stop hearing and telling
        // at once, instead of erroring on a project that is gone.
        cutOff(ctx.connection);

        return;
      }

      throw error;
    }
  },
});

/** What the room hooks and the room actions need from a room context. */
interface AuthContext {
  readonly connection: AudiencePeer & {
    readonly setState: (data: SessionMark) => void;
  };
  readonly env: unknown;
  readonly room: {
    readonly getConnections: () => Iterable<AudiencePeer>;
  };
  readonly storage: DurableStorage;
}

// The mark is read at send time, not at entry: a recheck between
// checking a message and answering it still cuts the old session.
const deliverTo = (target: AudiencePeer, message: Parameters<RoomSender["send"]>[0]): void => {
  void (async (): Promise<void> => {
    if (hears(target.state)) {
      await target.send(message);
    }
  })().catch(logSendError);
};

const senderOf = (ctx: AuthContext): RoomSender => ({
  broadcast: (message, exclude) => {
    void announce(ctx.room.getConnections(), message, exclude).catch(logSendError);
  },
  close: (code, reason) => ctx.connection.close(code, reason),
  send: (message) => deliverTo(ctx.connection, message),
});
