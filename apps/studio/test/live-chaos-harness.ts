/**
 * The chaos harness: 2-3 real StudioClients against a real LivePool and
 * room, with a hostile network between them. Messages drop, duplicate and
 * reorder, acknowledgements vanish, sockets die, the server restarts, and
 * snapshots compact mid-case. A probe connection fires malformed, forged
 * and oversize updates that must close the socket without touching the
 * document.
 *
 * Invariants at the end, after every client reconnects and the vectors
 * converge: every copy (each client, the server) holds the same document;
 * every insertion nobody deleted is present once; per-client markers keep
 * their typed order; nothing outside a deleted range disappears.
 *
 * Yjs updates are idempotent and commutative, so loss, duplication and
 * reordering cannot scramble: the harness proves the room's plumbing
 * (validation, persist-before-broadcast, restart replay, compaction) keeps
 * that promise. Cases are deterministic per seed; failures print the seed.
 */
import { docFingerprint } from "areia/live";

import type { ClientOptions, StudioClient } from "../server/live/client.ts";
import { AUTH_TIMEOUT_MS, MAX_STORE_VALUE_CHARS } from "../server/live/limits.ts";
import { MemoryStore } from "../server/live/memory-store.ts";
import { LivePool } from "../server/live/pool.ts";
import { parseClient } from "../server/live/protocol.ts";
import type { ServerMessage } from "../server/live/protocol.ts";
import { ConnectionRates, joined, onMessage } from "../server/live/room.ts";
import type { RoomSender } from "../server/live/room.ts";

export type ClientClass = new (
  url: string,
  project: string,
  token: string,
  author: string,
  events?: ConstructorParameters<typeof StudioClient>[4],
  options?: ClientOptions,
) => StudioClient;

/** Deterministic draws per seed: mulberry32. */
const prng = (seed: number): (() => number) => {
  let state = seed >>> 0;

  if (state === 0) {
    state = 0x9e_37_79_b9;
  }

  return () => {
    state = (state + 0x6d_2b_79_f5) >>> 0;
    let mixed = state;
    mixed = Math.imul(mixed ^ (mixed >>> 15), mixed | 1);
    mixed ^= mixed + Math.imul(mixed ^ (mixed >>> 7), mixed | 61);

    return ((mixed ^ (mixed >>> 14)) >>> 0) / 4_294_967_296;
  };
};

const tick = (): Promise<void> => {
  const { promise, resolve } = Promise.withResolvers<void>();
  setImmediate(resolve);

  return promise;
};

async function drain(rounds = 6): Promise<void> {
  for (let i = 0; i < rounds; i += 1) {
    await tick();
  }
}

interface Wire {
  readonly conn: string;
  readyState: number;
  listeners: Map<string, ((event: { data?: string }) => void)[]>;
  deliver(message: ServerMessage): void;
  closeFromServer(): void;
}

export interface SimOptions {
  readonly dropOut: number;
  readonly dupOut: number;
  readonly delayOut: number;
  readonly dropIn: number;
  readonly dupIn: number;
  readonly delayIn: number;
}

export class Sim {
  pool: LivePool;
  readonly backing = new Map<string, MemoryStore>();
  readonly rates = new ConnectionRates();
  readonly timers: (() => void)[] = [];
  readonly wires = new Map<string, Wire>();
  /** Virtual milliseconds: one pump round is 100 ms of room time. */
  now = 1_000_000;
  readonly outbox: { conn: string; data: string }[] = [];
  readonly parkedOut: { conn: string; data: string }[] = [];
  readonly inbox: { conn: string; message: ServerMessage }[] = [];
  readonly parkedIn: { conn: string; message: ServerMessage }[] = [];
  readonly closedByServer = new Set<string>();
  /** Sockets whose auth message the room accepted: only they joined. */
  readonly joinedConns = new Set<string>();
  /**
   * Sockets still owing their first auth message, with the virtual moment
   * the room closes them: like the real route, silence does not hold a
   * socket open, it reconnects the client into a fresh auth attempt.
   */
  readonly pendingAuth = new Map<string, number>();
  sent = 0;
  bytes = 0;
  readonly options: SimOptions;
  readonly draw: () => number;
  readonly project = "chaos";
  private agentKeys = 0;

  constructor(draw: () => number, options: SimOptions) {
    this.draw = draw;
    this.options = options;
    this.pool = new LivePool((name) => {
      const ready = this.backing.get(name);

      if (ready !== undefined) {
        return ready.fork(name);
      }

      // The runtime caps one value near 2 MB: the chaos proof runs capped
      // too, so a flow writing past it fails here instead of in prod.
      const fresh = new MemoryStore({ maxValueChars: MAX_STORE_VALUE_CHARS });
      this.backing.set(name, fresh);

      return fresh.fork(name);
    });
  }

  nextAgentKey(tag: string): string {
    this.agentKeys += 1;

    return `${tag}-${this.agentKeys}`;
  }

  claim(conn: string, wire: Wire): void {
    this.wires.set(conn, wire);
    this.reconnects += 1;

    // The connect-time auth deadline, like the real route: the first
    // message must authenticate before it passes.
    if (!this.joinedConns.has(conn) && !this.pendingAuth.has(conn)) {
      this.pendingAuth.set(conn, this.now + AUTH_TIMEOUT_MS);
    }
  }

  reconnects = 0;

  /** Close a socket the way the room does: tracked, and the wire goes dead. */
  shut(conn: string): void {
    this.pendingAuth.delete(conn);
    this.closedByServer.add(conn);
    this.wires.get(conn)?.closeFromServer();
  }

  senderFor(conn: string): RoomSender {
    return {
      broadcast: (message, exclude) => {
        for (const [other, wire] of this.wires) {
          if (other !== exclude && wire.readyState === 1) {
            this.inbox.push({ conn: other, message });
          }
        }
      },
      close: (_code, _reason) => {
        this.closedByServer.add(conn);
        this.wires.get(conn)?.closeFromServer();
      },
      send: (message) => {
        const wire = this.wires.get(conn);

        if (wire?.readyState === 1) {
          this.inbox.push({ conn, message });
        }
      },
    };
  }

  /** One client message through the hostile outbox. */
  async flushOut(): Promise<void> {
    const batch = this.outbox.splice(0);
    const release = this.draw() < 0.5 ? this.parkedOut.splice(0) : [];

    for (const item of [...release, ...batch]) {
      this.sent += 1;
      this.bytes += item.data.length;

      if (this.draw() < this.options.dropOut) {
        continue;
      }

      if (this.draw() < this.options.delayOut) {
        this.parkedOut.push(item);

        continue;
      }

      const copies = this.draw() < this.options.dupOut ? 2 : 1;

      for (let i = 0; i < copies; i += 1) {
        const message = parseClient(JSON.parse(item.data));

        // The first message authenticates and joins; anything else on a
        // socket that never authenticated is dropped, and silence past
        // the timeout closes the socket so the client reconnects and
        // re-authenticates, like the real route.
        if (message.type === "auth") {
          if (message.token !== "token") {
            this.shut(item.conn);
          } else if (!this.joinedConns.has(item.conn)) {
            this.joinedConns.add(item.conn);
            this.pendingAuth.delete(item.conn);
            await joined(this.pool, this.project, this.senderFor(item.conn));
          }

          continue;
        }

        if (!this.joinedConns.has(item.conn)) {
          continue;
        }

        await onMessage(
          this.pool,
          this.rates,
          this.project,
          item.conn,
          message,
          this.senderFor(item.conn),
        );
      }
    }
  }

  /** Server messages through the hostile inbox. */
  flushIn(): void {
    const batch = this.inbox.splice(0);
    const release = this.draw() < 0.5 ? this.parkedIn.splice(0) : [];

    for (const item of [...release, ...batch]) {
      if (this.draw() < this.options.dropIn) {
        continue;
      }

      if (this.draw() < this.options.delayIn) {
        this.parkedIn.push(item);

        continue;
      }

      const copies = this.draw() < this.options.dupIn ? 2 : 1;

      for (let i = 0; i < copies; i += 1) {
        this.wires.get(item.conn)?.deliver(item.message);
      }
    }
  }

  async pump(rounds = 4): Promise<void> {
    for (let i = 0; i < rounds; i += 1) {
      this.now += 100;
      await this.flushOut();
      this.flushIn();

      // Sockets silent past the auth timeout close, like the real route:
      // the client reconnects and its first message authenticates again.
      // Deleting while iterating a Map is safe: entries already yielded
      // stay yielded, and a deleted entry never yields twice.
      for (const [conn, deadline] of this.pendingAuth) {
        if (this.now >= deadline) {
          this.shut(conn);
        }
      }

      // Fake timers: reconnects, retries and beats fire here.
      for (const fn of this.timers.splice(0)) {
        fn();
      }

      await drain();
    }
  }

  quiet(): boolean {
    return (
      this.outbox.length === 0 &&
      this.parkedOut.length === 0 &&
      this.inbox.length === 0 &&
      this.parkedIn.length === 0
    );
  }

  /** Kill every socket and reopen the pool over the same storage. */
  restart(): void {
    for (const wire of this.wires.values()) {
      wire.closeFromServer();
    }

    this.pool = new LivePool((name) => {
      const ready = this.backing.get(name);

      if (ready !== undefined) {
        return ready.fork(name);
      }

      const fresh = new MemoryStore({ maxValueChars: MAX_STORE_VALUE_CHARS });
      this.backing.set(name, fresh);

      return fresh.fork(name);
    });
  }

  drop(conn: string): void {
    this.wires.get(conn)?.closeFromServer();
  }

  async serverFingerprint(): Promise<string> {
    return (await this.pool.project(this.project)).fingerprint();
  }

  async serverText(file: string): Promise<string> {
    return (await this.pool.project(this.project)).file(file) ?? "";
  }

  /**
   * The room's half of an agent call: persist (the pool did) then tell
   * every connection, like the room action does. Delivery still drops,
   * duplicates and reorders through the hostile inbox.
   */
  agentSend(result: { update: string; version: number }): void {
    for (const [conn, wire] of this.wires) {
      if (wire.readyState === 1) {
        this.inbox.push({
          conn,
          message: {
            origin: "agent",
            type: "sync.update",
            update: result.update,
            version: result.version,
          },
        });
      }
    }
  }
}

const SEED_DOC = `// live chaos seed
// SENTINEL-KEEP-1
alpha scratch one
beta scratch two
gamma scratch three
delta scratch four
// SENTINEL-KEEP-2
`;

const PROTECTED_LINE = /(^|\n)\/\/[^\n]*/gu;

const protectedRanges = (text: string): [number, number][] => {
  const ranges: [number, number][] = [];

  for (const match of text.matchAll(PROTECTED_LINE)) {
    const start = (match.index ?? 0) + (match[0].startsWith("\n") ? 1 : 0);
    ranges.push([start, start + match[0].length]);
  }

  return ranges;
};

interface Person {
  readonly client: StudioClient;
  readonly conn: string;
  readonly index: number;
  readonly markers: string[];
  seq: number;
}

/** Install the fake transport and clock; returns a restore function. */
export function installFakes(sim: Sim): () => void {
  const realWebSocket = globalThis.WebSocket;
  const realSetTimeout = globalThis.setTimeout;
  const realClearTimeout = globalThis.clearTimeout;
  const realDateNow = Date.now;
  Date.now = () => sim.now;

  let timerIds = 0;
  const queued = new Map<number, () => void>();

  globalThis.setTimeout = ((fn: (...args: unknown[]) => void) => {
    timerIds += 1;
    const id = timerIds;
    queued.set(id, () => fn());
    sim.timers.push(() => {
      const run = queued.get(id);

      if (run !== undefined) {
        queued.delete(id);
        run();
      }
    });

    return id;
  }) as unknown as typeof setTimeout;

  globalThis.clearTimeout = ((id: number) => {
    queued.delete(id);
  }) as unknown as typeof clearTimeout;

  const FakeWebSocket = function FakeWebSocket(url: string): unknown {
    const conn = url.split("?")[0]?.split("/").pop() ?? `late-${sim.sent}`;
    const listeners = new Map<string, ((event: { data?: string }) => void)[]>();

    const wire: Wire = {
      closeFromServer: () => {
        if (wire.readyState === 3) {
          return;
        }

        wire.readyState = 3;

        for (const listener of listeners.get("close") ?? []) {
          listener({});
        }
      },
      conn,
      deliver: (message) => {
        for (const listener of listeners.get("message") ?? []) {
          listener({ data: JSON.stringify(message) });
        }
      },
      listeners,
      readyState: 0,
    };

    const face = {
      addEventListener: (type: string, listener: (event: { data?: string }) => void): void => {
        listeners.set(type, [...(listeners.get(type) ?? []), listener]);
      },
      close: (): void => {
        wire.closeFromServer();
      },
      readyState: 0,
      send: (data: string): void => {
        sim.outbox.push({ conn, data });
      },
    };

    Object.defineProperty(face, "readyState", {
      get: () => wire.readyState,
    });

    sim.claim(conn, wire);
    queueMicrotask(() => {
      if (wire.readyState !== 0) {
        return;
      }

      wire.readyState = 1;

      for (const listener of listeners.get("open") ?? []) {
        listener({});
      }

      // Nothing arrives before the first message authenticates, like the
      // real route: the auth message below triggers the join.
    });

    return face;
  };

  Reflect.set(globalThis, "WebSocket", FakeWebSocket);

  // The client reads WebSocket.OPEN; the fake constructor carries it.
  const fakeSocket: { OPEN: number } = globalThis.WebSocket as unknown as {
    OPEN: number;
  };

  fakeSocket.OPEN = 1;

  return () => {
    globalThis.setTimeout = realSetTimeout;
    globalThis.clearTimeout = realClearTimeout;
    Date.now = realDateNow;
    Reflect.set(globalThis, "WebSocket", realWebSocket);
  };
}

export interface ChaosResult {
  readonly markers: number;
  readonly sent: number;
  readonly bytes: number;
}

/** Every character of `needle` appears in `hay` in order. */
const isSubsequence = (hay: string, needle: string): boolean =>
  subsequenceEnd(hay, needle, 0) !== -1;

/**
 * Greedily match `needle` in `hay` from `from`: the index just past the
 * last matched character, or -1 when the tail holds no such subsequence.
 */
const subsequenceEnd = (hay: string, needle: string, from: number): number => {
  let at = from;

  for (const ch of needle) {
    const found = hay.indexOf(ch, at);

    if (found === -1) {
      return -1;
    }

    at = found + 1;
  }

  return at;
};

const pick = <T>(draw: () => number, items: readonly T[]): T => {
  const item = items[Math.floor(draw() * items.length) % items.length];

  if (item === undefined) {
    throw new Error("empty pick");
  }

  return item;
};

const wordOf = (draw: () => number): string => {
  const words = ["ember", "quill", "harbor", "signal", "meadow", "cipher"];

  return pick(draw, words);
};

async function openClient(ClientClass: ClientClass, conn: string, index: number): Promise<Person> {
  const client = new ClientClass(
    "ws://sim",
    conn,
    "token",
    `person-${index}`,
    {},
    { heartbeatMs: 0, retryDelay: () => 0 },
  );

  client.connect();

  return { client, conn, index, markers: [], seq: 0 };
}

/**
 * Bring one person current before they act: online editors see the latest
 * before their keystrokes land, so offsets in the harness are exact like
 * bound-editor offsets in production. Offline typing while partitioned is
 * covered by the dedicated offline test, which asserts convergence only:
 * a stale caret can always land inside a line it never saw.
 */
async function syncPerson(sim: Sim, person: Person): Promise<boolean> {
  for (let i = 0; i < 10; i += 1) {
    if (docFingerprint(person.client.doc) === (await sim.serverFingerprint())) {
      return true;
    }

    await sim.pump(2);
  }

  return docFingerprint(person.client.doc) === (await sim.serverFingerprint());
}

async function waitOpen(sim: Sim, persons: readonly Person[]): Promise<void> {
  for (let round = 0; round < 200; round += 1) {
    await sim.pump(1);

    if (persons.every((person) => sim.wires.get(person.conn)?.readyState === 1)) {
      return;
    }
  }

  throw new Error("a client never reconnected");
}

/**
 * Converge: pump until every copy matches and stays matched. Heartbeats
 * keep announcing vectors forever, so the network never goes quiet;
 * stability of the fingerprints across full pump rounds is the signal.
 */
async function quiesce(sim: Sim, persons: readonly Person[]): Promise<void> {
  await waitOpen(sim, persons);
  let stable = 0;

  for (let round = 0; round < 400; round += 1) {
    await sim.pump(2);

    const server = await sim.serverFingerprint();
    const mine = persons.map((person) => docFingerprint(person.client.doc));

    if (mine.every((print) => print === server)) {
      stable += 1;

      if (stable >= 3) {
        return;
      }
    } else {
      stable = 0;

      if (round === 399) {
        const serverText = await sim.serverText("doc.txt");

        const extra = persons.map((person) => {
          const mineText = person.client.view.get("doc.txt") ?? "";
          let s = 0;

          while (s < serverText.length && s < mineText.length && serverText[s] === mineText[s]) {
            s += 1;
          }

          return mineText.slice(s, s + 80);
        });

        const debug = globalThis as unknown as {
          __chaosFail?: (
            sim: Sim,
            persons: readonly { client: StudioClient; conn: string }[],
          ) => void;
        };

        debug.__chaosFail?.(sim, persons);

        throw new Error(
          `copies never converged: server ${server.length} chars, clients ${mine.map((print) => print.length).join(",")} chars, closes ${sim.closedByServer.size}, reconnects ${sim.reconnects}, server head ${JSON.stringify(serverText.slice(0, 120))}, client-only ${JSON.stringify(extra)}`,
        );
      }
    }
  }
}

const SCRATCH_WORD = /[a-z]+ scratch [a-z]+/u;

/**
 * One delete-only edit: a span touching no protected line, so markers and
 * sentinels (comment lines) can never be chosen. True when a span landed.
 * Draws in the same order as the inline branch it replaces, so scheduled
 * seeds keep their exact trajectories.
 */
async function deleteSpan(draw: () => number, person: Person, view: string): Promise<boolean> {
  const ranges = protectedRanges(view);

  for (let attempt = 0; attempt < 4; attempt += 1) {
    const at = Math.floor(draw() * view.length);
    const len = 1 + Math.floor(draw() * 24);
    const end = Math.min(view.length, at + len);

    if (
      ranges.some(([from, to]) => at < to && end > from) ||
      !SCRATCH_WORD.test(view.slice(at, end))
    ) {
      continue;
    }

    await person.client.submitEdits([{ end, file: "doc.txt", insert: "", start: at }]);

    return true;
  }

  return false;
}

async function personStep(draw: () => number, person: Person, index: number): Promise<void> {
  const view = person.client.view.get("doc.txt") ?? "";
  const roll = draw();

  if (roll < 0.35 || view === "") {
    // Append a marker: nobody deletes these, so all copies must hold each
    // client's markers once, in typed order.
    person.seq += 1;
    const marker = `// c${index}-${person.seq}\n`;
    person.markers.push(marker.trim());
    await person.client.submitEdits([
      { end: view.length, file: "doc.txt", insert: marker, start: view.length },
    ]);

    return;
  }

  if (roll < 0.7) {
    // Type inside a scratch line: offsets are always current, no rebase.
    const at = Math.floor(draw() * (view.length + 1));
    const insert = `${wordOf(draw)} `;

    await person.client.submitEdits([{ end: at, file: "doc.txt", insert, start: at }]);

    return;
  }

  // Delete a span that touches no protected line.
  await deleteSpan(draw, person, view);
}

async function agentStep(sim: Sim, draw: () => number, keySeed: string): Promise<void> {
  const current = await sim.serverText("doc.txt");
  const roll = draw();

  if (roll < 0.12) {
    // A mismatch refuses with no change.
    const before = await sim.serverFingerprint();

    let refused = false;

    try {
      sim.agentSend(
        await sim.pool.agentText("chaos", {
          file: "doc.txt",
          key: sim.nextAgentKey(`miss-${keySeed}`),
          next: "nope",
          old: `no-such-text-${keySeed}`,
        }),
      );
    } catch {
      refused = true;
    }

    if (!refused) {
      throw new Error("a mismatched agent edit applied");
    }

    if ((await sim.serverFingerprint()) !== before) {
      throw new Error("a refused agent edit changed the document");
    }

    return;
  }

  if (roll < 0.2) {
    // The retry key answers from memory instead of applying twice.
    const words = current.match(/[a-z]+ scratch [a-z]+/u);

    if (words === null) {
      return;
    }

    const key = sim.nextAgentKey(`retry-${keySeed}`);

    const first = await sim.pool.agentText("chaos", {
      file: "doc.txt",
      key,
      next: `${words[0]} again`,
      old: words[0],
    });

    sim.agentSend(first);

    const beforeRetry = await sim.serverFingerprint();

    const second = await sim.pool.agentText("chaos", {
      file: "doc.txt",
      key,
      next: `${words[0]} again`,
      old: words[0],
    });

    // A replay keeps the version, says so, and changes nothing: the edit
    // applied exactly once.
    if (
      first.version !== second.version ||
      second.text !== `already applied as update ${first.version}` ||
      (await sim.serverFingerprint()) !== beforeRetry
    ) {
      throw new Error("a retry key applied twice");
    }

    return;
  }

  // An exact replacement of a scratch word.
  const words = current.match(/[a-z]+ scratch [a-z]+/u);

  if (words === null) {
    return;
  }

  sim.agentSend(
    await sim.pool.agentText("chaos", {
      file: "doc.txt",
      key: sim.nextAgentKey(`agent-${keySeed}`),
      next: `${words[0]} ${wordOf(draw)}`,
      old: words[0],
    }),
  );
}

async function canvasStep(sim: Sim, draw: () => number): Promise<void> {
  // Two artboards move in one agent transaction while people type: the
  // moves merge field by field and never conflict.
  sim.agentSend(
    await sim.pool.agentCanvas("chaos", {
      key: sim.nextAgentKey("canvas"),
      ops: [
        {
          id: "a",
          op: "move",
          x: Math.floor(draw() * 600),
          y: Math.floor(draw() * 400),
        },
        {
          id: "b",
          op: "move",
          x: Math.floor(draw() * 600),
          y: Math.floor(draw() * 400),
        },
      ],
    }),
  );
}

async function corruptStep(sim: Sim, draw: () => number): Promise<void> {
  // A malformed or oversize update is refused with the server's state and
  // changes nothing; the socket stays open so its person keeps working.
  // The probe is not a real client, so the refusal is unobserved except
  // through the room's close record, which must stay empty.
  const before = await sim.serverFingerprint();
  const probe = `probe-${Math.floor(draw() * 1_000_000_000)}`;
  const roll = draw();

  const code =
    roll < 0.5
      ? "!!!not-base64!!!"
      : roll < 0.75
        ? Buffer.from("hello").toString("base64")
        : `x${"y".repeat(600_000)}`;

  await onMessage(
    sim.pool,
    sim.rates,
    sim.project,
    probe,
    parseClient({ type: "sync.update", update: code }),
    sim.senderFor(probe),
  );

  if (sim.closedByServer.has(probe)) {
    throw new Error("a bad update disconnected its author");
  }

  if ((await sim.serverFingerprint()) !== before) {
    throw new Error("a bad update damaged the document");
  }
}

/**
 * One deterministic chaos case. Prints nothing on success; throws with the
 * seed baked into the message on failure.
 */
export async function runChaosSeed(
  ClientClass: ClientClass,
  seed: number,
  clients = 2 + (seed % 2),
): Promise<ChaosResult> {
  const draw = prng(seed);

  const sim = new Sim(draw, {
    delayIn: 0.15,
    delayOut: 0.15,
    dropIn: 0.12,
    dropOut: 0.12,
    dupIn: 0.08,
    dupOut: 0.08,
  });

  const restore = installFakes(sim);

  try {
    const persons: Person[] = [];

    for (let index = 0; index < clients; index += 1) {
      persons.push(await openClient(ClientClass, `c${index}`, index));
    }

    await waitOpen(sim, persons);

    // The seed document and canvas, through the same agent path a setup
    // would use.
    sim.agentSend(
      await sim.pool.agentCreate("chaos", {
        file: "doc.txt",
        key: `seed-${seed}`,
        text: SEED_DOC,
      }),
    );
    sim.agentSend(
      await sim.pool.agentCanvas("chaos", {
        key: `canvas-${seed}`,
        ops: [
          {
            file: "a.tsx",
            height: 400,
            id: "a",
            name: "A",
            op: "add",
            width: 600,
            x: 0,
            y: 0,
          },
          {
            file: "b.tsx",
            height: 400,
            id: "b",
            name: "B",
            op: "add",
            width: 600,
            x: 100,
            y: 100,
          },
        ],
      }),
    );
    await sim.pump(3);

    const steps = 40 + (seed % 40);

    for (let step = 0; step < steps; step += 1) {
      const roll = draw();

      if (roll < 0.5) {
        const person = pick(draw, persons);

        if (await syncPerson(sim, person)) {
          await personStep(draw, person, person.index);
        }
      } else if (roll < 0.68) {
        await agentStep(sim, draw, `${seed}-${step}`);
      } else if (roll < 0.76) {
        await canvasStep(sim, draw);
      } else if (roll < 0.82) {
        sim.drop(pick(draw, persons).conn);
      } else if (roll < 0.86) {
        sim.restart();
      } else if (roll < 0.9) {
        await sim.pool.checkpoint("chaos");
      } else if (roll < 0.96) {
        await corruptStep(sim, draw);
      } else {
        const person = pick(draw, persons);
        person.client.setSelection({
          artboard: "a",
          element: {
            file: "doc.txt",
            offset: Math.floor(draw() * ((person.client.view.get("doc.txt") ?? "").length + 1)),
          },
        });
      }

      await sim.pump(2);
    }

    // Delete-only endings: half the seeds close with pure deletions and no
    // insert after them, so convergence cannot lean on later typing. The
    // tail draws from its own stream, leaving the scheduled steps above
    // bit-for-bit identical.
    const tailDraw = prng((seed * 0x9e_37_79_b9) >>> 0);

    if (tailDraw() < 0.5) {
      for (const person of persons) {
        if (!(await syncPerson(sim, person))) {
          continue;
        }

        for (let round = 0; round < 3; round += 1) {
          const view = person.client.view.get("doc.txt") ?? "";

          if (!(await deleteSpan(tailDraw, person, view))) {
            break;
          }
        }
      }

      await sim.pump(2);
    }

    // A final restart from storage, then converge.
    sim.restart();
    await quiesce(sim, persons);

    const text = await sim.serverText("doc.txt");

    // Protected lines survive every delete: a concurrent insert may split
    // one (the characters stay, in order), but no delete may remove a
    // character of one. Subsequence, not substring, is the check.
    for (const sentinel of ["// SENTINEL-KEEP-1", "// SENTINEL-KEEP-2"]) {
      if (!isSubsequence(text, sentinel)) {
        throw new Error(`seed ${seed}: ${sentinel} vanished without deletion`);
      }
    }

    const lines = text.split("\n");

    for (const person of persons) {
      for (const marker of person.markers) {
        if (!isSubsequence(text, marker)) {
          throw new Error(`seed ${seed}: marker ${marker} missing`);
        }

        // Whole lines: "// c0-1" is a substring of "// c0-10", so a
        // substring count would cry duplication. A split marker is no
        // full line and cannot false-positive; two intact copies can.
        if (lines.filter((line) => line === marker).length > 1) {
          throw new Error(`seed ${seed}: marker ${marker} duplicated`);
        }
      }

      // Per-client typed order: greedily matching each marker after the
      // previous one's end must succeed with strictly growing ends. One
      // client's own markers are causally ordered, and concurrent inserts
      // can split them but never reorder them.
      let from = 0;

      for (const marker of person.markers) {
        const end = subsequenceEnd(text, marker, from);

        if (end === -1) {
          throw new Error(`seed ${seed}: marker ${marker} out of order`);
        }

        from = end;
      }
    }

    const server = await sim.serverFingerprint();

    for (const person of persons) {
      const mine = docFingerprint(person.client.doc);

      if (mine !== server) {
        throw new Error(`seed ${seed}: a copy diverged after convergence`);
      }

      person.client.close();
    }

    return {
      bytes: sim.bytes,
      markers: persons.reduce((n, p) => n + p.markers.length, 0),
      sent: sim.sent,
    };
  } finally {
    restore();
  }
}
