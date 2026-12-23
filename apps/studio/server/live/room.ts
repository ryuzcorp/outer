import { decodeVector } from "areia/live";

import { originAllowed, tokensEqual } from "./auth.ts";
import { AUTH_TIMEOUT_MS, MAX_MESSAGE_BYTES, RateLimiter } from "./limits.ts";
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
 * The mark a connection carries once it authenticates: the token
 * generation it authenticated with. Rotation bumps the generation in
 * storage, so every mark from before the rotation stops hearing at once,
 * even when closing the socket itself fails.
 *
 * The mark lives in the connection's own persisted state (the hibernation
 * attachment Void serializes per socket), never in module memory: an
 * evicted object loses its module state while hibernated sockets stay
 * open, so a security decision cannot live there.
 */
export interface AuthMark {
  readonly authGen: number;
}

/**
 * A socket that connected but has not authenticated yet: when it arrived
 * and which address it came from, for the unauthenticated caps and the
 * 5 s drop. This also lives in the connection's own persisted state, so
 * the caps and the deadline are derived from the live sockets, never
 * from module maps an eviction would wipe.
 */
export interface PendingMark {
  readonly at: number;
  readonly ip: string;
}

/**
 * Everything a connection's persisted state may hold: the pending mark it
 * connected with, replaced by the auth mark once it authenticates.
 */
export type ConnectionMark = AuthMark | PendingMark;

/**
 * Whether this persisted state carries an auth mark: unknown by nature
 * (the runtime hands the state through unparsed), so the check itself is
 * the parsing boundary, as a type guard.
 */
export const isAuthMark = (state: unknown): state is AuthMark => {
  if (typeof state !== "object" || state === null) {
    return false;
  }

  // SAFETY: narrowed to a non-null object above; reading one field to test
  // the mark never reaches past the boundary.
  return typeof (state as Partial<AuthMark>).authGen === "number";
};

/** Whether this persisted state proves authentication under `generation`. */
export const hears = (state: unknown, generation: number): state is AuthMark =>
  isAuthMark(state) && state.authGen === generation;

/** Whether this state ever authenticated, under any generation. */
export const everAuthed = (state: unknown): state is AuthMark => isAuthMark(state);

/**
 * The sockets that ever authenticated: revocation explains itself and
 * closes only these, so a pending stranger learns nothing — not even that
 * a rotation happened — from the reason it is (or is not) closed with.
 */
export const authedPeers = <Peer extends AudiencePeer>(peers: Iterable<Peer>): Peer[] =>
  [...peers].filter((peer) => everAuthed(peer.state));

/** Whether this state still waits on its first auth message. */
export const isPendingMark = (state: unknown): state is PendingMark => {
  if (typeof state !== "object" || state === null) {
    return false;
  }

  // SAFETY: narrowed to a non-null object above; the fields are read only
  // to test the pending shape, never trusted past this guard.
  const mark = state as Partial<PendingMark & AuthMark>;

  if (typeof mark.at !== "number" || typeof mark.ip !== "string") {
    return false;
  }

  return typeof mark.authGen !== "number";
};

/**
 * The room's only path for project data to sockets: every sender uses
 * this (browser updates, the agent actions, presence, screenshots, and
 * errors that quote content). A socket hears a message only when its own
 * persisted state proves it authenticated with the current token
 * generation. Raw `ctx.room.broadcast` is never used directly.
 */
export const announce = async (
  peers: Iterable<AudiencePeer>,
  message: ServerMessage,
  generation: number,
  exclude?: string,
): Promise<void> => {
  const audience = [...peers].filter(
    (peer) => (exclude === undefined || peer.id !== exclude) && hears(peer.state, generation),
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

/**
 * Close sockets that never authenticated past the 5 s deadline. Timers
 * die with an evicted object while hibernated sockets stay open, so every
 * entry point calls this: whatever wakes the object next drops whoever
 * overstayed, even when the object was evicted in between.
 */
export const sweepPending = (peers: Iterable<AudiencePeer>, now = Date.now()): void => {
  for (const peer of peers) {
    if (isPendingMark(peer.state) && now - peer.state.at > AUTH_TIMEOUT_MS) {
      peer.close(1008, "authenticate first");
    }
  }
};

/** Unauthenticated sockets per project and per address, from live state. */
export interface PendingCounts {
  readonly byIp: Map<string, number>;
  readonly total: number;
}

export const countPending = (peers: Iterable<AudiencePeer>): PendingCounts => {
  const byIp = new Map<string, number>();
  let total = 0;

  for (const peer of peers) {
    if (!isPendingMark(peer.state)) {
      continue;
    }

    total += 1;
    byIp.set(peer.state.ip, (byIp.get(peer.state.ip) ?? 0) + 1);
  }

  return { byIp, total };
};

/** What a room host does with one validated server message. */
export interface RoomSender {
  /** Answer this connection, when it still hears the current generation. */
  readonly send: (message: ServerMessage) => void;
  /** Reach the authenticated audience of the project, with one exception. */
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

export interface ConnectQuery {
  readonly url: string;
  readonly origin: string | null;
}

interface Denial {
  readonly ok: false;
  readonly reason: string;
}

const denied = (reason: string): Denial => ({
  ok: false,
  reason,
});

/**
 * Admit one WebSocket's Origin: a browser tab must come from the page that
 * serves it. The token rides the first message, never the address, so the
 * socket opens here and authenticates below.
 */
export type ConnectVerdict = { readonly ok: true } | Denial;

export const checkConnect = (query: ConnectQuery): ConnectVerdict => {
  if (!originAllowed(query.url, query.origin)) {
    return denied("not allowed from here");
  }

  return { ok: true };
};

/**
 * Accept the first message's token in constant time: null, missing and
 * wrong all refuse without saying which. The socket closes on refusal, so
 * nothing is ever sent or applied before this accepts.
 */
export const confirmAuth = (have: string | null | undefined, want: string): boolean => {
  if (have === null || have === undefined || have === "") {
    return false;
  }

  return tokensEqual(have, want);
};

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
 * are stamped by the room, never claimed: pass no author, the connection
 * wears the neutral name the project hands out.
 */
export const onMessage = async (
  pool: LivePool,
  rates: ConnectionRates,
  name: string,
  connection: string,
  message: ClientMessage,
  sender: RoomSender,
): Promise<void> => {
  if (JSON.stringify(message).length > MAX_MESSAGE_BYTES) {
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
        result = await pool.apply(name, message.update);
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
      }

      return;
    }

    case "presence.set": {
      project.setPresence(connection, {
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
      project.resolveShot(message.id, message.png ?? null, connection);

      return;
    }

    case "auth": {
      // The token rides the first message, not the socket address (item 6
      // wires the wait and the limit); until then the room only answers
      // here, refusing a bad token by closing the socket.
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

/** The coded form of an empty update: nothing missing, nothing to send. */
const EMPTY_UPDATE = "AAA=";
