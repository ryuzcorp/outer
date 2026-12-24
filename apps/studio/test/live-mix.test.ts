import { compileEntries } from "areia/compiler";
import {
  FILES_MAP,
  StudioClient,
  decodeUpdate,
  diffToEdits,
  encodeUpdate,
  faultsIn,
  parseClient,
  parseCode,
  walkCode,
} from "areia/live";
import type { ServerMessage } from "areia/live";
import {
  findText,
  insertElement,
  readLayers,
  removeElement,
  setStyles,
  writeText,
} from "areia/source";
import type { ElementKind, Layer } from "areia/source";
import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import { MemoryStore } from "../server/live/memory-store.ts";
import { LivePool } from "../server/live/pool.ts";
import { ConnectionRates, joined, onMessage } from "../server/live/room.ts";
import type { RoomSender } from "../server/live/room.ts";

/**
 * Two or three tabs and an agent edit one page at once: the same style values,
 * the same texts, new elements, removals, undo and redo. Messages travel in
 * order, as on a socket, with random delays. Whatever the room holds must
 * parse, compile and repeat no key. Every number, color, style value and
 * attribute must be exactly one written value; an element's words may hold two
 * authors' words side by side, but only whole ones. Every tab must end with the
 * room's copy. The room may leave out a change it cannot put together with
 * another, but only one that meets something its author had not seen: it
 * touches or borders a place someone else changed, or would break the file.
 * A failure names its seed, and the same seed replays it.
 */

const FILE = "pages/a.tsx";
const PROJECT = "mix";

const BASE = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  root: {
    margin: 0,
  },
  title: {
    color: "#111111",
    fontSize: 40,
  },
  lead: {
    opacity: 1,
    width: "300px",
  },
  typed: {
    margin: 4,
  },
});

export default function Page() {
  return (
    <div {...stylex.attrs(styles.root)}>
      <h1 {...stylex.attrs(styles.title)}>Spring sale</h1>
      <p {...stylex.attrs(styles.lead)}>Hello world</p>
      <p {...stylex.attrs(styles.typed)}>typed here</p>
    </div>
  );
}
`;

const KINDS: readonly ElementKind[] = [
  "box",
  "button",
  "circle",
  "column",
  "heading",
  "line",
  "link",
  "row",
  "text",
];

/** Park and Miller's generator: a seed always draws the same numbers. */
const generator = (seed: number): (() => number) => {
  let state = seed;

  return () => {
    state = (state * 48_271) % 2_147_483_647;

    return state / 2_147_483_647;
  };
};

/** A socket whose two directions are queues the test delivers from, in order. */
class Wire extends EventTarget {
  readonly toServer: string[] = [];
  readonly toClient: ServerMessage[] = [];
  readyState = 0;

  send(data: string): void {
    this.toServer.push(data);
  }

  close(): void {
    this.readyState = 3;
  }
}

interface Contents {
  readonly values: readonly string[];
  readonly texts: readonly string[];
  readonly problems: readonly string[];
}

interface Found {
  readonly values: string[];
  readonly texts: string[];
  readonly problems: string[];
  readonly imports: Set<string>;
  readonly styles: Set<string>;
  readonly named: string[];
}

type Code = NonNullable<ReturnType<typeof parseCode>>;

const sliceOf = (source: string, { end, start }: Code): string =>
  source.slice(start ?? 0, end ?? 0);

const readObject = (source: string, node: Code, parent: Code | null, found: Found): void => {
  if (node.type !== "ObjectExpression") {
    return;
  }

  const sheet =
    parent?.type === "CallExpression" && sliceOf(source, parent.callee) === "stylex.create";

  const keys = new Set<string>();

  for (const property of node.properties) {
    if (property.type !== "ObjectProperty") {
      continue;
    }

    const name = sliceOf(source, property.key);

    if (keys.has(name)) {
      found.problems.push(`key twice: ${name}`);
    }

    keys.add(name);

    if (property.value.type !== "ObjectExpression") {
      found.values.push(sliceOf(source, property.value));

      if (sheet) {
        found.problems.push(`a property outside every style: ${name}`);
      }
    }

    if (sheet) {
      found.styles.add(name);
    }
  }
};

/** An element's attributes and words, except the paragraph tabs type into letter by letter. */
const readElement = (source: string, node: Code, found: Found): void => {
  if (node.type !== "JSXElement") {
    return;
  }

  const opening = sliceOf(source, node.openingElement);
  let spreads = 0;

  for (const attribute of node.openingElement.attributes) {
    if (attribute.type === "JSXSpreadAttribute") {
      spreads += 1;
    } else if (attribute.value) {
      found.values.push(sliceOf(source, attribute.value));
    }
  }

  if (spreads > 1) {
    found.problems.push(`two spreads: ${opening}`);
  }

  if (opening.includes("styles.typed)")) {
    return;
  }

  for (const child of node.children) {
    const raw = sliceOf(source, child);

    if (child.type === "JSXText" && raw.trim() !== "") {
      found.texts.push(raw.trim());
    } else if (child.type === "JSXExpressionContainer") {
      found.texts.push(raw);
    }
  }
};

/** Whether `text` is written texts, each whole, one after another. */
const madeOf = (text: string, written: ReadonlySet<string>): boolean => {
  const reached = new Set([0]);

  for (const at of reached) {
    for (const part of written) {
      if (text.startsWith(part, at)) {
        reached.add(at + part.length);
      }
    }
  }

  return reached.has(text.length);
};

/** Every value and element text, and what is wrong with the file's shape. */
const contentsOf = (source: string): Contents => {
  const program = parseCode(source);

  if (program === null) {
    throw new Error("the file does not parse");
  }

  const found: Found = {
    imports: new Set(),
    named: [],
    problems: [],
    styles: new Set(),
    texts: [],
    values: [],
  };

  walkCode(program, (node, parent) => {
    const text = sliceOf(source, node);

    if (node.type === "ImportDeclaration") {
      if (found.imports.has(text)) {
        found.problems.push(`import twice: ${text}`);
      }

      found.imports.add(text);
    } else if (node.type === "MemberExpression" && text.startsWith("styles.")) {
      found.named.push(text.slice("styles.".length));
    }

    readObject(source, node, parent, found);
    readElement(source, node, found);
  });

  for (const name of found.named) {
    if (!found.styles.has(name)) {
      found.problems.push(`no style ${name}`);
    }
  }

  return found;
};

const flatten = (layers: readonly Layer[]): Layer[] =>
  layers.flatMap((layer) => [layer, ...flatten(layer.children)]);

/** A file a tab holds may not parse for a moment, until the room settles it. */
const readable = <Result>(read: () => Result): Result | null => {
  try {
    return read();
  } catch {
    return null;
  }
};

const elementsOf = (source: string): Layer[] => readable(() => flatten(readLayers(source))) ?? [];

const textTargets = (source: string): Layer[] =>
  elementsOf(source).filter((layer) => {
    const found = findText(new Map([[FILE, source]]), FILE, layer.start);

    return (
      found !== null &&
      found.locked === undefined &&
      !source.slice(layer.start, layer.end).includes("styles.typed)")
    );
  });

/** An item's characters from the first to the last, counted in what still stands. */
interface Span {
  readonly from: number;
  readonly item: Y.Item;
  readonly to: number;
}

/** Every item of `text` in order, removed ones at the point where they were. */
const spansOf = (text: Y.Text): Span[] => {
  const spans: Span[] = [];
  let at = 0;

  for (let item = text._start; item !== null; item = item.right) {
    const to = item.deleted ? at : at + item.length;
    spans.push({ from: at, item, to });
    at = to;
  }

  return spans;
};

/** The places of `clocks` items from `id` on, as far as `spans` hold them. */
const placesOf = (spans: readonly Span[], id: Y.ID, clocks: number): [number, number][] =>
  spans.flatMap(({ from, item, to }) => {
    const first = Math.max(id.clock, item.id.clock);
    const last = Math.min(id.clock + clocks, item.id.clock + item.length);

    if (item.id.client !== id.client || first >= last) {
      return [];
    }

    return [
      item.deleted ? [from, to] : [from + first - item.id.clock, from + last - item.id.clock],
    ];
  });

/** The places others changed that the author, holding `seen`, did not know of. */
const unseenPlaces = (spans: readonly Span[], seen: Y.Snapshot): [number, number][] =>
  spans.flatMap(({ from, item, to }) => {
    const { client, clock } = item.id;
    const known = seen.sv.get(client) ?? 0;

    for (let at = clock; item.deleted && at < clock + item.length; at += 1) {
      if (!Y.isDeleted(seen.ds, Y.createID(client, at))) {
        return [[from, to]];
      }
    }

    return clock + item.length > known
      ? [[item.deleted ? from : from + Math.max(0, known - clock), to]]
      : [];
  });

/**
 * Whether `update`, made by an author who held `seen`, meets something they
 * had not: a character it removes or writes next to stands where someone else
 * changed the page, or the page with it in would be broken.
 */
const meetsUnseen = (before: Y.Doc, update: Uint8Array, seen: Y.Snapshot): boolean => {
  const text = before.getMap<Y.Text>(FILES_MAP).get(FILE);

  if (!text) {
    return false;
  }

  const spans = spansOf(text);
  const { ds, structs } = Y.decodeUpdate(update);

  const touched = [
    ...[...ds.clients].flatMap(([client, ranges]) =>
      ranges.flatMap(({ clock, len }) => placesOf(spans, Y.createID(client, clock), len)),
    ),
    ...structs.flatMap((struct) =>
      struct instanceof Y.Item
        ? [struct.origin, struct.rightOrigin].flatMap((id) => (id ? placesOf(spans, id, 1) : []))
        : [],
    ),
  ];

  const unseen = unseenPlaces(spans, seen);

  if (touched.some(([from, to]) => unseen.some(([start, end]) => from <= end && start <= to))) {
    return true;
  }

  Y.applyUpdate(before, update);

  return faultsIn(text.toString()).length > 0;
};

/** The room, its tabs and everything any of them ever wrote. */
const openRoom = async (seed: number, tabs: number) => {
  const draw = generator(seed);
  const pick = <T>(items: readonly T[]): T | undefined => items[Math.floor(draw() * items.length)];
  const pool = new LivePool(() => new MemoryStore().fork(PROJECT));
  const rates = new ConnectionRates();
  rates.take = () => true;
  const wires: Wire[] = [];
  const clients: StudioClient[] = [];
  const counts = new Map<string, number>();
  const values = new Set<string>();
  const texts = new Set<string>();

  /** What a tab's document held when it made each of its updates. */
  const held = new Map<string, Y.Snapshot>();
  /** The tabs the room told that their last change was left out. */
  const told = new Set<number>();

  /** The values and texts each tab has had on screen. */
  const shown = Array.from({ length: tabs }, () => ({
    texts: new Set<string>(),
    values: new Set<string>(),
  }));

  const count = (name: string): void => {
    counts.set(name, (counts.get(name) ?? 0) + 1);
  };

  const allow = (source: string): void => {
    const found = contentsOf(source);

    for (const value of found.values) {
      values.add(value);
    }

    for (const text of found.texts) {
      texts.add(text);
    }
  };

  allow(BASE);

  for (const kind of KINDS) {
    allow(insertElement(BASE, kind, BASE.indexOf("<div"), "inside").source);
  }

  const project = await pool.project(PROJECT);
  // Yjs orders concurrent inserts by client id: fixed ids make a seed replay.
  project["doc"].clientID = 1;
  await pool.agentCreate(PROJECT, { file: FILE, key: "seed", text: BASE });

  const serverFile = (): string => project.file(FILE) ?? "";

  const check = (after: string): void => {
    const source = serverFile();
    const found = readable(() => contentsOf(source));

    const mixed = found
      ? [
          ...found.problems,
          ...found.values.filter((value) => !values.has(value)).map((value) => `value ${value}`),
          ...found.texts.filter((text) => !madeOf(text, texts)).map((text) => `text ${text}`),
        ]
      : ["the file does not parse"];

    if (mixed.length > 0) {
      throw new Error(`seed ${seed}, after ${after}: ${mixed.join("; ")}\n${source}`);
    }
  };

  const senderFor = (index: number): RoomSender => ({
    broadcast: (message, exclude) => {
      for (const [other, wire] of wires.entries()) {
        if (`c${other}` !== exclude) {
          wire.toClient.push(message);
        }
      }
    },
    close: () => {
      throw new Error(`seed ${seed}: the room closed tab ${index}`);
    },
    send: (message) => {
      if (message.type !== "error") {
        wires[index]?.toClient.push(message);
      } else if (message.reason.startsWith("Someone changed")) {
        count("left out");
        told.add(index);
      } else {
        throw new Error(`seed ${seed}: the room refused tab ${index}: ${message.reason}`);
      }
    },
  });

  const toRoom = async (index: number): Promise<void> => {
    const message = parseClient(JSON.parse(wires[index]?.toServer.shift() ?? ""));

    // Until the room settles two writes of one place, a tab shows both. Its
    // undo may put that back, as it was on its screen.
    if (message.type === "sync.update" && message.restores) {
      for (const value of shown[index]?.values ?? []) {
        values.add(value);
      }

      for (const text of shown[index]?.texts ?? []) {
        texts.add(text);
      }
    }

    // The room's page as it was, in case this change is left out of it.
    const before = new Y.Doc({ gc: false });

    if (message.type === "sync.update") {
      Y.applyUpdate(before, Y.encodeStateAsUpdate(project["doc"]));
    }

    await onMessage(pool, rates, PROJECT, `c${index}`, `c${index}`, message, senderFor(index));
    check(`tab ${index} sent`);

    if (told.delete(index) && message.type === "sync.update") {
      const seen = held.get(message.update);
      const overlapping = seen && meetsUnseen(before, decodeUpdate(message.update), seen);

      if (!overlapping) {
        throw new Error(
          `seed ${seed}: the room left out tab ${index}'s change, which met nothing unseen\n${serverFile()}`,
        );
      }
    }
  };

  const toTab = (index: number): void => {
    const data = JSON.stringify(wires[index]?.toClient.shift());
    wires[index]?.dispatchEvent(new MessageEvent("message", { data }));
    const view = clients[index]?.view.get(FILE) ?? "";

    const found = readable(() => contentsOf(view));

    for (const value of found?.values ?? []) {
      shown[index]?.values.add(value);
    }

    for (const text of found?.texts ?? []) {
      shown[index]?.texts.add(text);
    }
  };

  /** Deliver one waiting message, picked at random; false when none waits. */
  const deliver = async (): Promise<boolean> => {
    const ready = wires.flatMap((wire, index) => [
      ...(wire.toServer.length > 0 ? [{ index, up: true }] : []),
      ...(wire.toClient.length > 0 ? [{ index, up: false }] : []),
    ]);

    const next = pick(ready);

    if (next?.up) {
      await toRoom(next.index);
    } else if (next) {
      toTab(next.index);
    }

    return next !== undefined;
  };

  const drain = async (): Promise<void> => {
    // eslint-disable-next-line no-await-in-loop -- messages arrive one at a time.
    while (await deliver()) {
      // Deliver everything still in flight.
    }
  };

  for (let index = 0; index < tabs; index += 1) {
    const wire = new Wire();

    const client = new StudioClient(
      "ws://mix",
      PROJECT,
      {},
      {
        // SAFETY: the client only sends, closes and listens on its socket.
        // eslint-disable-next-line anti-slop/no-chained-type-assertions -- Wire stands in for that part of a socket.
        createWebSocket: () => wire as unknown as WebSocket,
        heartbeatMs: 3_600_000,
        retryDelay: () => 0,
      },
    );

    client.doc.clientID = 10 + index;
    const snapshots = new WeakMap<Y.Transaction, Y.Snapshot>();

    client.doc.on("beforeTransaction", (transaction: Y.Transaction) => {
      snapshots.set(transaction, Y.snapshot(client.doc));
    });
    client.doc.on("update", (update: Uint8Array, _origin, _doc, transaction) => {
      const snapshot = snapshots.get(transaction);

      if (transaction.local && snapshot) {
        held.set(encodeUpdate(update), snapshot);
      }
    });
    wires.push(wire);
    clients.push(client);
    client.connect();
    wire.readyState = 1;
    wire.dispatchEvent(new Event("open"));
    // eslint-disable-next-line no-await-in-loop -- tabs join one after another.
    await joined(pool, PROJECT, `c${index}`, senderFor(index));
  }

  await drain();

  return {
    check,
    clients,
    count,
    counts,
    deliver,
    drain,
    draw,
    pick,
    pool,
    senderFor,
    serverFile,
    texts,
    values,
  };
};

type Room = Awaited<ReturnType<typeof openRoom>>;

/** What one tab does next, on the file as it sees it. */
interface Turn {
  readonly room: Room;
  readonly client: StudioClient;
  readonly source: string;
  readonly tag: string;
  /** A number no other write uses. */
  readonly serial: number;
}

/** One edit of a tab's file, through the document as the editor does. */
const edit = ({ client, room, source }: Turn, name: string, make: () => string): void => {
  const after = readable(make);

  if (after === null) {
    return;
  }

  client.beginDrag();
  void client.submitEdits(diffToEdits(FILE, source, after));
  client.beginDrag();
  room.count(name);
};

const restyle = (turn: Turn): void => {
  const { room, serial, source, tag } = turn;
  const color = `#${(1_048_576 + serial).toString(16)}`;

  const choices: readonly (readonly [string, string | number | null, string])[] = [
    ["fontSize", 1000 + serial, String(1000 + serial)],
    ["color", color, `"${color}"`],
    ["width", `${serial}px`, `"${serial}px"`],
    ["opacity", Number(`0.${serial}5`), `0.${serial}5`],
    ["color", null, "null"],
  ];

  const [key, value, written] = room.pick(choices) ?? ["color", null, "null"];
  const target = room.pick(elementsOf(source));
  room.values.add(written);

  if (target) {
    edit(turn, "style", () => setStyles(source, target.start, { [key]: value }, { tag }).source);
  }
};

const rewrite = (turn: Turn): void => {
  const { room, serial, source, tag } = turn;
  const target = room.pick(textTargets(source));
  // One width, so no text extends another: that would be typing, which merges.
  const stamp = 1000 + serial;
  const lines = room.draw() < 0.2 ? `T${stamp}\nU${stamp}` : `T${stamp}`;
  room.texts.add(`{${JSON.stringify(lines)}}`).add(lines);
  room.values.add('"pre-line"');

  if (target) {
    edit(turn, "text", () => {
      const files = new Map([[FILE, source]]);
      const found = findText(files, FILE, target.start);

      if (!found) {
        throw new Error("the text is gone");
      }

      return writeText(files, found, lines, { tag }).source;
    });
  }
};

const type = (turn: Turn): void => {
  const { room, source } = turn;

  edit(turn, "typing", () => {
    const open = source.indexOf("styles.typed)}>");

    if (open === -1) {
      throw new Error("no typed paragraph");
    }

    const start = open + "styles.typed)}>".length;
    const end = source.indexOf("</p>", start);
    const at = start + Math.floor(room.draw() * (end - start + 1));
    const letter = String.fromCodePoint(97 + Math.floor(room.draw() * 26));

    return source.slice(0, at) + letter + source.slice(at);
  });
};

const insert = (turn: Turn): void => {
  const { room, source, tag } = turn;
  const elements = elementsOf(source);
  const kind = room.pick(KINDS) ?? "box";
  const [root] = elements;

  if (root && elements.length < 14) {
    edit(turn, "insert", () => insertElement(source, kind, root.start, "inside", { tag }).source);
  }
};

const remove = (turn: Turn): void => {
  const { room, source } = turn;

  const target = room.pick(
    elementsOf(source)
      .slice(1)
      .filter((layer) => !source.slice(layer.start, layer.end).includes("styles.typed)")),
  );

  if (target) {
    edit(turn, "remove", () => removeElement(source, target.start).source);
  }
};

const undo = ({ client, room }: Turn): void => {
  if (client.undo()) {
    room.count("undo");
  }
};

const redo = ({ client, room }: Turn): void => {
  if (client.redo()) {
    room.count("redo");
  }
};

/** The agent rewrites one value of the room's file, whatever the tabs hold. */
const askAgent = async (room: Room, serial: number, key: string): Promise<void> => {
  const found = [
    ...room.serverFile().matchAll(/^ +(?:fontSize|color|width|opacity): [^\n{]+,$/gmu),
  ];

  const line = room.pick(found.map(([match]) => match));

  if (!line) {
    return;
  }

  const name = line.trim().split(":")[0] ?? "";

  const value = name === "fontSize" || name === "opacity" ? String(5000 + serial) : `"a${serial}"`;

  room.values.add(value);

  try {
    const answer = await room.pool.agentText(PROJECT, {
      file: FILE,
      key,
      next: line.replace(/: .*,$/u, `: ${value},`),
      old: line,
    });

    if (answer.update !== null) {
      room.senderFor(-1).broadcast({
        origin: "agent",
        type: "sync.update",
        update: answer.update,
        version: answer.version,
      });
      room.count("agent");
    }
  } catch {
    // The line occurs twice: an agent would add context.
  }

  room.check("the agent wrote");
};

/** How often each action comes up, as the upper end of its share of a draw. */
const ACTIONS: readonly (readonly [number, (turn: Turn) => void])[] = [
  [0.28, restyle],
  [0.45, rewrite],
  [0.55, type],
  [0.63, insert],
  [0.68, remove],
  [0.82, undo],
  [0.88, redo],
];

const run = async (seed: number, rounds: number, tabs: number) => {
  const room = await openRoom(seed, tabs);

  for (let round = 0; round < rounds; round += 1) {
    const tab = Math.floor(room.draw() * tabs);
    const roll = room.draw();
    const client = room.clients[tab];
    const action = ACTIONS.find(([share]) => roll < share)?.[1];

    if (client && action) {
      const source = client.view.get(FILE) ?? "";
      action({ client, room, serial: round + 1, source, tag: `t${tab}` });
    } else {
      // eslint-disable-next-line no-await-in-loop -- the agent takes its turn between the tabs'.
      await askAgent(room, round + 1, `agent-${seed}-${round}`);
    }

    for (let steps = Math.floor(room.draw() * 4); steps > 0; steps -= 1) {
      // eslint-disable-next-line no-await-in-loop -- messages arrive one at a time.
      await room.deliver();
    }
  }

  await room.drain();
  const source = room.serverFile();

  for (const [index, client] of room.clients.entries()) {
    expect(client.view.get(FILE), `seed ${seed}, tab ${index}`).toBe(source);
    client.close();
  }

  expect(() => compileEntries(new Map([[FILE, source]]), [FILE]), source).not.toThrow();

  return room.counts;
};

const SEEDS = Array.from({ length: 12 }, (_, index) => index + 1);

test.each(SEEDS)(
  "seed %i: tabs and an agent editing at once end with one whole file",
  async (seed) => {
    const counts = await run(seed, 600, 2 + (seed % 2));

    for (const name of ["style", "text", "typing", "insert", "remove", "undo", "redo", "agent"]) {
      expect(counts.get(name) ?? 0, `${name} in seed ${seed}`).toBeGreaterThan(0);
    }
  },
  120_000,
);
