import { LiveError, clientMessage, parseClient, serverMessage } from "areia/live";
import type { CanvasOp, ClientMessage } from "areia/live";
import { defineRoom } from "void/ws";

import { updateCost, ProjectGates } from "../../../server/live/budgets.ts";
import { keyStoreOf, rotateStudioToken, tokenGeneration } from "../../../server/live/durable.ts";
import {
  AUTH_TIMEOUT_MS,
  MAX_PENDING_AUTH,
  MAX_PENDING_AUTH_PER_IP,
  MAX_PROJECT_CONNECTIONS,
  MAX_WIRE_BYTES,
  SHOT_TOKENS,
} from "../../../server/live/limits.ts";
import type { LivePool } from "../../../server/live/pool.ts";
import type { Presence } from "../../../server/live/project.ts";
import {
  ConnectionRates,
  announce,
  authedPeers,
  checkConnect,
  confirmAuth,
  countPending,
  hears,
  invalidMessage,
  isPendingMark,
  joined,
  left,
  onMessage,
  sweepPending,
} from "../../../server/live/room.ts";
import type { AudiencePeer, ConnectionMark, RoomSender } from "../../../server/live/room.ts";
import { peekAuthFor, peekFor, poolFor, tokenFor } from "../../../server/live/studio.ts";

/** A send that failed after the room moved on: log it, nothing to retry. */
const logSendError = (error: Error): void => {
  console.error(error.message);
};

/**
 * The native live room: one Durable Object per project holds the document,
 * broadcasts every acknowledged change, and tracks who is connected.
 * The proof drives the same protocol against `vp preview`.
 */

const rates = new ConnectionRates();

/**
 * Per-project update budgets: many sockets aimed at one room share one
 * thread, so the room's own share is capped no matter how many
 * connections a hostile collaborator opens.
 */
const gates = new ProjectGates();

/**
 * The room's pool with the project budget attached: MCP agent calls and
 * reads draw from the same budget the WebSocket updates share, by cost.
 */
const budgeted = (storage: Parameters<typeof poolFor>[0]): LivePool =>
  poolFor(storage, (name, tokens) => gates.take(name, tokens));

/**
 * The address a socket arrived from: the proxy header when one set it,
 * else the first forwarded entry, else empty. Only the unauthenticated
 * caps read it; authenticated sockets are never capped by address.
 */
const addressOf = (headers: Headers): string => {
  const direct = headers.get("cf-connecting-ip") ?? headers.get("x-real-ip");

  if (direct !== null && direct !== "") {
    return direct;
  }

  const forwarded = headers.get("x-forwarded-for");

  if (forwarded !== null && forwarded !== "") {
    return (forwarded.split(",")[0] ?? "").trim();
  }

  return "";
};

const projectOf = (params: Record<string, string>): string => params["project"] ?? "studio";

export default defineRoom({
  actions: {
    /** An exact agent replacement against the current text. */
    async agentText(
      ctx,
      name: string,
      call: { key: string; file: string; old: string; next: string },
    ): Promise<{ text: string; version: number }> {
      sweepPending(ctx.room.getConnections());
      const adopted = await budgeted(ctx.storage).agentText(name, call);

      if (adopted.update !== null) {
        await announce(
          ctx.room.getConnections(),
          {
            origin: "agent",
            type: "sync.update",
            update: adopted.update,
            version: adopted.version,
          },
          await tokenGeneration(keyStoreOf(ctx.storage)),
        );
      }

      return { text: adopted.text, version: adopted.version };
    },
    /** An agent file creation with its full text. */
    async agentCreate(
      ctx,
      name: string,
      call: { key: string; file: string; text: string },
    ): Promise<{ text: string; version: number }> {
      sweepPending(ctx.room.getConnections());
      const adopted = await budgeted(ctx.storage).agentCreate(name, call);

      if (adopted.update !== null) {
        await announce(
          ctx.room.getConnections(),
          {
            origin: "agent",
            type: "sync.update",
            update: adopted.update,
            version: adopted.version,
          },
          await tokenGeneration(keyStoreOf(ctx.storage)),
        );
      }

      return { text: adopted.text, version: adopted.version };
    },
    /** Agent canvas ops as one transaction. */
    async agentCanvas(
      ctx,
      name: string,
      call: { key: string; ops: readonly CanvasOp[] },
    ): Promise<{ text: string; version: number }> {
      sweepPending(ctx.room.getConnections());
      const adopted = await budgeted(ctx.storage).agentCanvas(name, call);

      if (adopted.update !== null) {
        await announce(
          ctx.room.getConnections(),
          {
            origin: "agent",
            type: "sync.update",
            update: adopted.update,
            version: adopted.version,
          },
          await tokenGeneration(keyStoreOf(ctx.storage)),
        );
      }

      return { text: adopted.text, version: adopted.version };
    },
    /** Send one event to one connection. */
    async sendTo(
      ctx,
      connection: string,
      message: { id: string; type: "shot.request" },
    ): Promise<void> {
      const peer = ctx.room.getConnection(connection);

      if (peer === undefined) {
        return;
      }

      // Screenshots are project data: only the current audience hears them.
      if (!hears(peer.state, await tokenGeneration(keyStoreOf(ctx.storage)))) {
        return;
      }

      await peer.send({ id: message.id, type: "shot.request" });
    },
    /**
     * One MCP screenshot round trip through an open editor tab. Draws from
     * the project budget like an edit, and concurrent calls share one
     * provider round trip inside the project: a token holder cannot burn
     * provider tabs with a PNG encode per call.
     */
    async requestShot(
      ctx,
      name: string,
      timeoutMs: number,
    ): Promise<{ png: string | null; provider: string }> {
      if (!gates.take(name, SHOT_TOKENS)) {
        throw new LiveError(
          "LIVE_CHANGE",
          "slow down: the project is over its update budget, retry shortly",
        );
      }

      const generation = await tokenGeneration(keyStoreOf(ctx.storage));
      const project = await budgeted(ctx.storage).project(name);

      const { png, provider } = await project.requestShot((connection, message) => {
        const peer = ctx.room.getConnection(connection);

        if (peer === undefined) {
          return;
        }

        if (!hears(peer.state, generation)) {
          return;
        }

        peer.send(message).catch(logSendError);
      }, timeoutMs);

      return { png, provider };
    },
    /**
     * Close every connection of the project: token rotation calls this
     * right after minting the new token, so sockets on the old one cannot
     * linger, idle or not. Holders of the new token reconnect at once.
     * Only sockets that ever authenticated hear why: strangers get nothing
     * at all, not even a fixed error. The generation bump in `rotate` is
     * the real cut — these closes are courtesy, because on Cello 0.8.0 a
     * close from an action does not end the socket.
     */
    async revoke(ctx, _name: string): Promise<{ closed: number }> {
      // Only sockets that ever authenticated hear why and close: a pending
      // stranger learns nothing from the reason, not even that a rotation
      // happened. The generation bump in `rotate` is the real cut — these
      // closes are courtesy, because on Cello 0.8.0 a close from an action
      // does not end the socket.
      const peers = authedPeers(ctx.room.getConnections());

      // The error send lands before the close it explains; a dead socket's
      // send only logs.
      const warnings: Promise<void>[] = [];

      for (const peer of peers) {
        warnings.push(peer.send({ reason: "token rotated", type: "error" }).catch(logSendError));
      }

      await Promise.all(warnings);

      for (const peer of peers) {
        peer.close(1008, "token rotated");
      }

      return { closed: peers.length };
    },
    /**
     * Mint a fresh bearer token for the project. The rotation route calls
     * revoke next, so sockets on the old token close at once.
     */
    rotate(ctx, _name: string): Promise<string> {
      return rotateStudioToken(keyStoreOf(ctx.storage));
    },
    /**
     * Seed an empty project with the starting content, exactly once, and
     * broadcast the seed when one landed: a tab that opened the bare room
     * a breath before the seed heals on the next beat, and usually at once.
     * The provisioning route calls this before minting the token, so every
     * live project opens with the sample.
     */
    async provision(
      ctx,
      name: string,
      seed: string,
    ): Promise<{ seeded: boolean; version: number }> {
      const adopted = await budgeted(ctx.storage).provision(name, seed);

      if (adopted.update !== null) {
        sweepPending(ctx.room.getConnections());
        await announce(
          ctx.room.getConnections(),
          {
            type: "sync.update",
            update: adopted.update,
            version: adopted.version,
          },
          await tokenGeneration(keyStoreOf(ctx.storage)),
        );
      }

      return { seeded: adopted.seeded, version: adopted.version };
    },
    /** The document, canvas and presence, for the MCP route to read. */
    async state(
      ctx,
      name: string,
    ): Promise<{
      canvas: string;
      files: Record<string, string>;
      version: number;
      presence: { connection: string; presence: Presence }[];
    }> {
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
    },
    /**
     * The project's bearer token without minting, for the MCP route to
     * compare: null when the project was never provisioned, so a stranger
     * naming an unknown project creates no token and no room state.
     * Minting is the `mint` action below, which only the setup-gated
     * provisioning route calls.
     */
    token(ctx): Promise<string | null> {
      return peekFor(ctx.storage);
    },
    /**
     * Mint the project's bearer token, creating it when missing. Only the
     * setup-gated provisioning route calls this: every other path peeks,
     * so strangers never mint storage by naming names.
     */
    mint(ctx): Promise<string> {
      return tokenFor(ctx.storage);
    },
  },
  messages: { client: clientMessage, server: serverMessage },
  onBeforeConnect(ctx) {
    // Origin only: the token arrives as the first message, and nothing is
    // decided about it here.
    const checked = checkConnect({
      origin: ctx.request.headers.get("origin"),
      url: ctx.request.url,
    });

    if (!checked.ok) {
      return new Response(checked.reason, { status: 401 });
    }
  },
  onConnect(ctx) {
    // The pending mark is the connection's own persisted state, not a
    // module map: it survives eviction, so the caps and the deadline below
    // derive from the live sockets instead of memory an eviction wipes.
    const at = Date.now();
    const ip = addressOf(ctx.request.headers);
    ctx.connection.setState({ at, ip });
    sweepPending(ctx.room.getConnections(), at);

    const pending = countPending(ctx.room.getConnections());

    if (pending.total > MAX_PENDING_AUTH || (pending.byIp.get(ip) ?? 0) > MAX_PENDING_AUTH_PER_IP) {
      ctx.connection.close(1013, "too many sockets authenticating");

      return;
    }

    // No first message within 5 s closes the socket: unauthenticated
    // sockets hold no document, no presence and no rate bucket. The timer
    // covers the live object; the sweep above covers one that was evicted
    // in between, whenever anything wakes it next.
    const { connection } = ctx;

    setTimeout(() => {
      if (isPendingMark(connection.state) && Date.now() - connection.state.at > AUTH_TIMEOUT_MS) {
        connection.close(1008, "authenticate first");
      }
    }, AUTH_TIMEOUT_MS);
  },
  async onClose(ctx) {
    const project = projectOf(ctx.params);

    await left(budgeted(ctx.storage), rates, project, ctx.connection.id, senderOf(ctx));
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

    const keys = keyStoreOf(ctx.storage);
    const generation = await tokenGeneration(keys);

    // Whatever wakes the object drops whoever overstayed: timers die with
    // an eviction while hibernated sockets stay open.
    sweepPending(ctx.room.getConnections());

    let message;

    try {
      message = parseClient(event);
    } catch {
      if (hears(ctx.connection.state, generation)) {
        await ctx.connection.send(invalidMessage());
      } else {
        // Nothing is ever sent before the first valid auth: garbage closes.
        ctx.connection.close(1008, "authenticate first");
      }

      return;
    }

    if (message.type === "auth") {
      await authenticate(ctx, project, message);

      return;
    }

    if (!hears(ctx.connection.state, generation)) {
      // A stranger's chatter, or an old generation's after a rotation: the
      // generation cut already revoked it, and closing a stale socket is
      // not reliable on every runtime, so it is ignored instead.
      return;
    }

    if (event.type === "sync.update" && !gates.take(project, updateCost(event.update.length))) {
      ctx.connection.close(1013, "slow down: the project is over its update budget");

      return;
    }

    await onMessage(budgeted(ctx.storage), rates, project, connection, message, senderOf(ctx));
  },
});

/** What the room hooks and actions need from a room context. */
interface AuthContext {
  readonly connection: AudiencePeer & {
    readonly setState: (data: ConnectionMark) => void;
  };
  readonly room: {
    readonly getConnections: () => Iterable<AudiencePeer>;
  };
  readonly storage: Parameters<typeof poolFor>[0];
}

/**
 * The socket's auth message: it must carry the project's bearer token
 * before anything is sent or applied. A wrong token closes the socket
 * without an answer; a right one marks the connection with the freshest
 * token generation, so a rotation that lands mid-handshake only strands
 * this socket into re-authenticating.
 */
const authenticate = async (
  ctx: AuthContext,
  project: string,
  first: ClientMessage,
): Promise<void> => {
  // A never-provisioned name closes like a wrong token and creates nothing:
  // the peek never mints, and the pool below is never reached for it. The
  // token and its generation come from one read, so a rotation landing
  // between them cannot mark this socket with a mixed pair.
  const auth = await peekAuthFor(ctx.storage);

  if (first.type !== "auth" || auth === null || !confirmAuth(first.token, auth.token)) {
    ctx.connection.close(1008, "wrong live token");

    return;
  }

  // Counted from the live sockets, not module memory: an evicted object
  // forgets nothing it can still see.
  if ([...ctx.room.getConnections()].length > MAX_PROJECT_CONNECTIONS) {
    ctx.connection.close(1013, "too many connections on this project");

    return;
  }

  ctx.connection.setState({ authGen: auth.gen });
  await joined(budgeted(ctx.storage), project, ctx.connection.id, senderOf(ctx));
};

const senderOf = (ctx: AuthContext): RoomSender => {
  const keys = keyStoreOf(ctx.storage);

  // The generation is read at send time, not at entry: a rotation between
  // checking a message and answering it still cuts the old audience.
  return {
    broadcast: (message, exclude) => {
      void tokenGeneration(keys)
        .then((generation) => announce(ctx.room.getConnections(), message, generation, exclude))
        .catch(logSendError);
    },
    close: (code, reason) => ctx.connection.close(code, reason),
    send: (message) => {
      const deliver = (async (): Promise<void> => {
        const generation = await tokenGeneration(keys);

        if (hears(ctx.connection.state, generation)) {
          await ctx.connection.send(message);
        }
      })();

      void deliver.catch(logSendError);
    },
  };
};
