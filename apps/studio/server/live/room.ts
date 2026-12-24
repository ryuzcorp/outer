import { LiveError, decodeVector } from "areia/live";

import { MAX_MESSAGE_BYTES, RateLimiter } from "./limits.ts";
import type { LivePool } from "./pool.ts";
import type { ClientMessage, ServerMessage } from "areia/live";

/**
 * One socket as the audience sees it: an id, the connection's own
 * persisted state, and a way to send or close. Both the room hooks and
 * the room actions satisfy this through Void's connection handle.
 */
export interface AudiencePeer {
  readonly id: string;
  readonly state: unknown;
  readonly send: (message: ServerMessage) => Promise<void>;
  readonly close: (code: number, reason: string) => void;
}

/**
 * What a connection proved at the upgrade, rechecked while it is used:
 * whose token it rides, the name to stamp on its caret, when it last
 * proved alive, and — while Outer or D1 is unreachable — when the
 * failures began.
 *
 * The mark lives in the connection's own persisted state (the hibernation
 * attachment Void serializes per socket), never in module memory: an
 * evicted object loses its module state while hibernated sockets stay
 * open, so a security decision cannot live there. The token lives only
 * here — never in logs, errors, presence or messages to anyone — and a
 * 401 at Outer cuts the connection within about a minute. What the token
 * itself can do is narrow: read this account's id, name and plan, and end
 * this one Outer session; it opens nothing at Outer's MCP. `alive: false`
 * stops hearing and telling even when closing the socket itself fails.
 */
export interface SessionMark {
  readonly accountId: string;
  readonly alive: boolean;
  /** Failures began here; the connection dies five minutes later. */
  readonly downSince: number | null;
  /** Last successful recheck, milliseconds. */
  readonly lastCheck: number;
  /** The display name the server stamps on this connection's presence. */
  readonly name: string;
  /** Outer's token, to recheck without trusting the cookie. */
  readonly token: string;
}

/** Whether this persisted state carries a session mark, live or dead. */
export const isSessionMark = (state: unknown): state is SessionMark => {
  if (typeof state !== "object" || state === null) {
    return false;
  }

  // SAFETY: narrowed to a non-null object above; reading fields to test
  // the mark never reaches past the boundary.
  const mark = state as Partial<SessionMark>;

  return (
    typeof mark.accountId === "string" &&
    typeof mark.alive === "boolean" &&
    (typeof mark.downSince === "number" || mark.downSince === null) &&
    typeof mark.lastCheck === "number" &&
    typeof mark.name === "string" &&
    typeof mark.token === "string"
  );
};

/** Whether this state still hears the room: marked, and not cut off. */
export const hears = (state: unknown): state is SessionMark => isSessionMark(state) && state.alive;

/**
 * The room's only path for project data to sockets: every sender uses
 * this (browser updates, the agent actions, presence, screenshots, and
 * errors that quote content). A socket hears a message only when its own
 * persisted state still proves its session. Raw `ctx.room.broadcast` is
 * never used directly.
 */
export const announce = async (
  peers: Iterable<AudiencePeer>,
  message: ServerMessage,
  exclude?: string,
): Promise<void> => {
  const audience = [...peers].filter(
    (peer) => (exclude === undefined || peer.id !== exclude) && hears(peer.state),
  );

  // One slow socket must not stall the audience behind it: every send runs
  // at once, and each still answers only its own socket.
  await Promise.all(
    audience.map((peer) =>
      peer.send(message).catch(() => {
        // A dead socket: the close hook forgets it, nothing to retry.
      }),
    ),
  );
};

/** What a room host does with one validated server message. */
export interface RoomSender {
  /** Answer this connection, when it still hears the room. */
  readonly send: (message: ServerMessage) => void;
  /** Reach the session-bound audience of the project, with one exception. */
  readonly broadcast: (message: ServerMessage, exclude?: string) => void;
  /** Refuse or drop this connection. */
  readonly close: (code: number, reason: string) => void;
}

/** Answer a message that fails validation, before any project is loaded. */
export const invalidMessage = (): ServerMessage => ({
  reason: "invalid live message",
  type: "error",
});

/** One bucket per connection; shared by every transport of one server. */
export class ConnectionRates {
  private readonly buckets = new Map<string, RateLimiter>();
  private lastSweep = Date.now();

  take(connection: string): boolean {
    let bucket = this.buckets.get(connection);

    if (bucket === undefined) {
      bucket = new RateLimiter();
      this.buckets.set(connection, bucket);
    }

    this.sweep();

    return bucket.take();
  }

  drop(connection: string): void {
    this.buckets.delete(connection);
  }

  /**
   * Forget buckets idle past ten minutes: an unclean close still runs the
   * route's close hook, but a crashed isolate never does, so the map must
   * not grow without bound. Sweeps at most once a minute.
   */
  private sweep(): void {
    const now = Date.now();

    if (now - this.lastSweep < 60_000) {
      return;
    }

    this.lastSweep = now;

    for (const [connection, bucket] of this.buckets) {
      if (bucket.idleSince(now) > 600_000) {
        this.buckets.delete(connection);
      }
    }
  }
}

/**
 * Send the whole document to a connection that just joined, plus our
 * vector so the joiner answers with what we miss. Either side may be
 * behind; one round trip converges both. The welcome names the joiner's
 * own connection first, so its tab can tell its presence entry apart
 * from everyone else's without trusting names.
 */
export const joined = async (
  pool: LivePool,
  name: string,
  connection: string,
  sender: RoomSender,
): Promise<void> => {
  const project = await pool.project(name);

  sender.send({ connection, type: "welcome" });
  sender.send({ sv: project.stateVector(), type: "sync.sv" });
  sender.send({
    type: "sync.update",
    update: project.checkpoint(),
    version: project.version,
  });
};

/**
 * Answer one validated client message from `connection`. Presence authors
 * are stamped by the room, never claimed: the caller passes the display
 * name the upgrade proved for this session.
 */
export const onMessage = async (
  pool: LivePool,
  rates: ConnectionRates,
  name: string,
  connection: string,
  author: string,
  message: ClientMessage,
  sender: RoomSender,
): Promise<void> => {
  // A screenshot has its own bound, checked where the asked tab answers.
  if (message.type !== "shot.result" && JSON.stringify(message).length > MAX_MESSAGE_BYTES) {
    // The person keeps working: hand back the server's state and the
    // reason, on the still-open socket. Their own text stays in their
    // document; deleting the oversized part converges them again.
    const project = await pool.project(name);
    sender.send({
      type: "sync.update",
      update: project.checkpoint(),
      version: project.version,
    });
    sender.send({ reason: "message too large", type: "error" });

    return;
  }

  const project = await pool.project(name);

  switch (message.type) {
    case "sync.sv": {
      // The peer announced its vector: send what it misses, plus our own
      // vector so a peer that is ahead answers back. One round trip
      // converges both sides after any disconnect.
      let vector: Uint8Array;

      try {
        vector = decodeVector(message.sv);
      } catch {
        sender.close(1008, "bad state vector");

        return;
      }

      const missing = project.diffSince(vector);

      if (missing !== EMPTY_UPDATE) {
        sender.send({
          type: "sync.update",
          update: missing,
          version: project.version,
        });
      }

      sender.send({ sv: project.stateVector(), type: "sync.sv" });

      return;
    }

    case "sync.update": {
      if (!rates.take(connection)) {
        sender.close(1013, "slow down: over the update rate");

        return;
      }

      // Validate on a copy before persisting or broadcasting: a refused
      // update must not damage the document, and must not strand its
      // author. The room answers with its state and the reason, on the
      // still-open socket; everyone else never notices. Only a flood
      // still closes, below.
      let result;

      try {
        const { restores = false, since, update } = message;
        result = await pool.apply(name, update, null, since ? { restores, since } : undefined);
      } catch (error) {
        sender.send({
          type: "sync.update",
          update: project.checkpoint(),
          version: project.version,
        });
        sender.send({
          reason: error instanceof Error ? error.message : "the update was rejected",
          type: "error",
        });

        return;
      }

      // The sender hears its own update back: Yjs merges it as a no-op,
      // the sender's UndoManager ignores the changeless transaction, and
      // the version on it tells the tab its edit is saved. Without the
      // echo the author would never learn its own version.
      const echo = {
        type: "sync.update",
        update: message.update,
        version: result.version,
      } as const;

      if (result.update === null) {
        sender.send(echo);
      } else {
        sender.broadcast(echo);

        if (result.repair !== undefined && result.repair !== null) {
          sender.broadcast({
            type: "sync.update",
            update: result.repair,
            version: result.version,
          });
        }

        if (result.note !== undefined) {
          sender.send({ left: true, reason: result.note, type: "error" });
        }
      }

      return;
    }

    case "presence.set": {
      project.setPresence(connection, author, {
        at: Date.now(),
        selection: message.selection,
        shots: message.shots ?? false,
      });
      sender.broadcast({
        presence: project.listPresence(),
        type: "presence.list",
      });

      return;
    }

    case "shot.result": {
      project.resolveShot(message.id, message.png ?? null, connection, message.missing);

      return;
    }

    default: {
      const exhaustive: never = message;
      throw new Error(`unknown live message: ${JSON.stringify(exhaustive)}`);
    }
  }
};

/** Forget a connection that left, and tell the room who remains. */
export const left = async (
  pool: LivePool,
  rates: ConnectionRates,
  name: string,
  connection: string,
  sender: RoomSender,
): Promise<void> => {
  rates.drop(connection);

  const project = await pool.project(name);

  if (project.dropPresence(connection) !== null) {
    sender.broadcast({
      presence: project.listPresence(),
      type: "presence.list",
    });
  }
};

/**
 * Leave on the way out: a socket closing on a buried project has nothing
 * left to leave, so burial is quiet while every other failure still throws.
 */
export const leftQuietly = async (
  pool: LivePool,
  rates: ConnectionRates,
  name: string,
  connection: string,
  sender: RoomSender,
): Promise<void> => {
  try {
    await left(pool, rates, name, connection, sender);
  } catch (error) {
    if (!(error instanceof LiveError && error.code === "LIVE_GONE")) {
      throw error;
    }
  }
};

/** The coded form of an empty update: nothing missing, nothing to send. */
const EMPTY_UPDATE = "AAA=";
