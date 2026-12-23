import { decodeUpdate, encodeUpdate, parseManifest } from "areia/live";
import { createWebsite } from "areia/website";
import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import liveRoom from "../routes/studio/live/[project].ws.ts";
import { updateCost } from "../server/live/budgets.ts";
import {
  DurableStore,
  peekAuth,
  peekStudioToken,
  rotateStudioToken,
  studioToken,
  tokenGeneration,
} from "../server/live/durable.ts";
import type { DurableStorage, KeyStore, StoredValue } from "../server/live/durable.ts";
import { handleMcp } from "../server/live/mcp.ts";
import type { McpNet } from "../server/live/mcp.ts";
import { MemoryStore } from "../server/live/memory-store.ts";
import { LivePool } from "../server/live/pool.ts";
import { EMPTY_UPDATE } from "../server/live/project.ts";
import { authedPeers } from "../server/live/room.ts";
import type { AudiencePeer, ConnectionMark } from "../server/live/room.ts";
import type { ProjectStore } from "../server/live/store.ts";

/**
 * The live document as an allowlist: every fix plants a hostile update
 * with raw Yjs and proves the room refuses it while honest edits keep
 * working. Each behavioral test fails on the pre-allowlist room.
 */

const poolOn = (store: MemoryStore = new MemoryStore()): LivePool =>
  new LivePool((name) => store.fork(name));

/** One hostile update, built with raw Yjs: no client path can shape it. */
const evil = (build: (doc: Y.Doc) => void): string => {
  const doc = new Y.Doc();
  build(doc);

  return Buffer.from(Y.encodeStateAsUpdate(doc)).toString("base64");
};

/** The room's own state as a scratch doc, for updates that merge with it. */
const hostile = async (
  pool: LivePool,
  name: string,
  mutate: (doc: Y.Doc) => void,
): Promise<string> => {
  const room = await pool.project(name);
  const scratch = new Y.Doc();
  Y.applyUpdate(scratch, decodeUpdate(room.checkpoint()));
  mutate(scratch);
  const diff = Y.encodeStateAsUpdate(scratch, decodeUpdate(room.stateVector()));

  return encodeUpdate(diff);
};

const seedRoom = async (pool: LivePool, name: string): Promise<void> => {
  await pool.agentCreate(name, {
    file: "app.tsx",
    key: `seed-${name}`,
    text: "export default function App() { return <></>; }\n",
  });
  await pool.agentCanvas(name, {
    key: `canvas-${name}`,
    ops: [{ file: "app.tsx", height: 100, id: "a", op: "add", width: 100 }],
  });
};

const mustText = (map: Y.Map<unknown>, path: string): Y.Text => {
  const value = map.get(path);

  if (value instanceof Y.Text) {
    return value;
  }

  throw new Error(`expected text at ${path}`);
};

const artboardListOf = (doc: Y.Doc): Y.Array<Y.Map<unknown>> => {
  const canvas: Y.Map<unknown> = doc.getMap("canvas");
  const found = canvas.get("artboards");

  if (found instanceof Y.Array) {
    return found;
  }

  const list = new Y.Array<Y.Map<unknown>>();
  canvas.set("artboards", list);

  return list;
};

const artboardOn = (doc: Y.Doc, index: number, extra?: (entry: Y.Map<unknown>) => void): void => {
  const entry = new Y.Map<unknown>();
  entry.set("id", `art-${index}`);
  entry.set("name", `Art ${index}`);
  entry.set("file", "app.tsx");
  entry.set("x", index);
  entry.set("y", 0);
  entry.set("width", 100);
  entry.set("height", 100);
  extra?.(entry);
  artboardListOf(doc).push([entry]);
};

test("a canvas over the artboard cap refuses and keeps the old content", async () => {
  const pool = poolOn();
  const room = await pool.project("cap");
  const before = room.fingerprint();

  const over = evil((doc) => {
    for (let index = 0; index < 1500; index += 1) {
      artboardOn(doc, index);
    }
  });

  await expect(pool.apply("cap", over)).rejects.toThrow(/holds more than 1000 artboards/u);
  const kept = await pool.project("cap");
  expect(kept.fingerprint()).toBe(before);

  // The room stays usable: an honest edit adopts right after the refusal.
  await pool.agentCreate("cap", {
    file: "ok.tsx",
    key: "ok",
    text: "export default function Ok() { return <></>; }\n",
  });
  const edited = await pool.project("cap");
  expect(edited.file("ok.tsx")).toContain("function Ok");
  expect(() => parseManifest(edited.snapshot().canvas)).not.toThrow();
});

test("canvas entries with a bad shape refuse", async () => {
  const pool = poolOn();
  await seedRoom(pool, "shape");

  const cases: { mutate: (doc: Y.Doc) => void; name: string }[] = [
    {
      mutate: (doc) => {
        artboardOn(doc, 900, (entry) => entry.delete("file"));
      },
      name: "missing file",
    },
    {
      mutate: (doc) => {
        artboardOn(doc, 901, (entry) => entry.set("meta", new Y.Map()));
      },
      name: "object field",
    },
    {
      mutate: (doc) => {
        artboardOn(doc, 902, (entry) => entry.set("zzz", "junk"));
      },
      name: "extra string field",
    },
    {
      mutate: (doc) => {
        artboardOn(doc, 903, (entry) => entry.set("width", Number.NaN));
      },
      name: "non-finite number",
    },
    {
      mutate: (doc) => {
        artboardOn(doc, 904, (entry) => entry.set("id", "x".repeat(200)));
      },
      name: "huge id",
    },
    {
      mutate: (doc) => {
        artboardOn(doc, 905, (entry) => entry.set("__proto__", "x"));
      },
      name: "prototype field",
    },
  ];

  for (const { mutate, name } of cases) {
    // oxlint-disable-next-line no-await-in-loop -- the room is reread for each case.
    const room = await pool.project("shape");
    const before = room.snapshot();
    // oxlint-disable-next-line no-await-in-loop -- each hostile update builds on the current room.
    const code = await hostile(pool, "shape", mutate);
    // oxlint-disable-next-line no-await-in-loop -- each refusal must land before the next is attempted.
    await expect(pool.apply("shape", code), name).rejects.toThrow();
    // oxlint-disable-next-line no-await-in-loop -- the room is reread after each refusal.
    const after = await pool.project("shape");
    const kept = after.snapshot();
    expect(kept.files, name).toEqual(before.files);
    expect(kept.canvas, name).toBe(before.canvas);
  }

  const room = await pool.project("shape");
  const checkedCanvas = room.snapshot().canvas;
  expect(() => parseManifest(checkedCanvas)).not.toThrow();
});

test("unknown roots and canvas keys refuse", async () => {
  const pool = poolOn();
  await seedRoom(pool, "roots");

  // An unknown root map with junk: adopted nowhere, stored nowhere.
  const room = await pool.project("roots");
  const before = room.snapshot();

  const rootJunk = await hostile(pool, "roots", (doc) => {
    const roots: Y.Map<unknown> = doc.getMap("evilroot");
    roots.set("junk", "x".repeat(200_000));
  });

  await expect(pool.apply("roots", rootJunk)).rejects.toThrow(/unknown document root/u);
  const kept = await pool.project("roots");
  const keptSnapshot = kept.snapshot();
  expect(keptSnapshot.files).toEqual(before.files);
  expect(keptSnapshot.canvas).toBe(before.canvas);

  // An unknown canvas key with junk.
  const canvasJunk = await hostile(pool, "roots", (doc) => {
    const canvas: Y.Map<unknown> = doc.getMap("canvas");
    canvas.set("evil", "y".repeat(10_000));
  });

  await expect(pool.apply("roots", canvasJunk)).rejects.toThrow(/unknown canvas key/u);
  const third = await pool.project("roots");
  const thirdSnapshot = third.snapshot();
  expect(thirdSnapshot.files).toEqual(before.files);
  expect(thirdSnapshot.canvas).toBe(before.canvas);
});

test("file content holds only plain strings", async () => {
  const pool = poolOn();
  await seedRoom(pool, "text");

  const room = await pool.project("text");
  const before = room.file("app.tsx");

  const cases: { mutate: (doc: Y.Doc) => void; name: string }[] = [
    {
      mutate: (doc) => {
        const files: Y.Map<unknown> = doc.getMap("files");
        const text = mustText(files, "app.tsx");
        text.insert(0, "bold", { bold: true });
      },
      name: "formatting attributes",
    },
    {
      mutate: (doc) => {
        const files: Y.Map<unknown> = doc.getMap("files");
        const text = mustText(files, "app.tsx");
        text.format(0, 5, { italic: true });
      },
      name: "format range",
    },
    {
      mutate: (doc) => {
        const files: Y.Map<unknown> = doc.getMap("files");
        const text = mustText(files, "app.tsx");
        text.insertEmbed(0, new Y.Map());
      },
      name: "embed",
    },
    {
      mutate: (doc) => {
        const files: Y.Map<unknown> = doc.getMap("files");
        const text = mustText(files, "app.tsx");
        // setAttribute on the text itself: invisible to toDelta, still
        // encoded, synced and snapshotted.
        text.setAttribute("hidden", "z".repeat(10_000));
      },
      name: "attributes on the text",
    },
    {
      mutate: (doc) => {
        const files: Y.Map<unknown> = doc.getMap("files");
        const text = mustText(files, "app.tsx");
        text.insertEmbed(0, new Y.Doc());
      },
      name: "subdocument",
    },
    {
      mutate: (doc) => {
        const files: Y.Map<unknown> = doc.getMap("files");
        files.set("evil.tsx", new Y.XmlText("hi"));
      },
      name: "xml text value",
    },
    {
      mutate: (doc) => {
        const files: Y.Map<unknown> = doc.getMap("files");
        files.set("plain.tsx", "not a shared type");
      },
      name: "primitive value",
    },
  ];

  for (const { mutate, name } of cases) {
    // oxlint-disable-next-line no-await-in-loop -- each hostile update builds on the current room.
    const code = await hostile(pool, "text", mutate);
    // oxlint-disable-next-line no-await-in-loop -- each refusal must land before the next is attempted.
    await expect(pool.apply("text", code), name).rejects.toThrow(/plain text|is not text/u);
    // oxlint-disable-next-line no-await-in-loop -- the file is reread after each refusal.
    const kept = await pool.project("text");
    expect(kept.file("app.tsx"), name).toBe(before);
  }

  const final = await pool.project("text");
  expect(Object.keys(final.snapshot().files).toSorted()).toEqual(["app.tsx"]);
});

test("a refused canvas batch applies nothing", async () => {
  const pool = poolOn();
  await seedRoom(pool, "atomic");

  await expect(
    pool.agentCanvas("atomic", {
      key: "bad-batch",
      ops: [
        { file: "app.tsx", height: 50, id: "b", op: "add", width: 50 },
        { id: "a", name: "", op: "rename" },
      ],
    }),
  ).rejects.toThrow(/non-empty string/u);

  // The valid add in the same batch did not land either.
  const room = await pool.project("atomic");
  const manifest = room.manifest();
  expect(manifest.artboards.map((entry) => entry.id)).toEqual(["a"]);
  expect(() => parseManifest(room.snapshot().canvas)).not.toThrow();
});

test("dangling connections and bad connection fields refuse", async () => {
  const pool = poolOn();
  await seedRoom(pool, "links");

  const bad = await hostile(pool, "links", (doc) => {
    const canvas: Y.Map<unknown> = doc.getMap("canvas");
    const found = canvas.get("connections");

    const list = found instanceof Y.Array ? found : new Y.Array<Y.Map<unknown>>();

    if (found === undefined) {
      canvas.set("connections", list);
    }

    const link = new Y.Map<unknown>();
    link.set("id", "l1");
    link.set("from", "nope");
    link.set("to", "a");
    link.set("transition", "fade");
    list.push([link]);
  });

  await expect(pool.apply("links", bad)).rejects.toThrow(/unknown artboard/u);
  const room = await pool.project("links");
  expect(parseManifest(room.snapshot().canvas).connections).toEqual([]);
});

test("a full room stays far below the encoded bound", async () => {
  const pool = poolOn();
  const big = "x".repeat(20 * 1024);

  for (let index = 0; index < 500; index += 1) {
    // oxlint-disable-next-line no-await-in-loop -- files build up one at a time.
    await pool.agentCreate(`bulk-${index}`, {
      file: `file-${index}.txt`,
      key: `bulk-${index}`,
      text: big,
    });
  }

  const project = await pool.project("bulk-0");
  const coded = project.checkpoint().length;
  expect(coded).toBeLessThan(32 * 1024 * 1024 - 10 * 1024 * 1024);
  expect(project.needsCompaction).toBe(false);

  // A normal edit still adopts on a full-feeling project.
  await pool.agentText("bulk-0", {
    file: "file-0.txt",
    key: "edit",
    next: "y",
    old: "",
  });
  expect(project.needsCompaction).toBe(false);
});

test("MCP calls draw from the same project budget by cost", async () => {
  const store = new MemoryStore();
  const seen: number[] = [];

  const pool = new LivePool(
    (name) => store.fork(name),
    (_name, tokens) => {
      seen.push(tokens);

      return true;
    },
  );

  const created = "export default function A() { return <></>; }\n";
  await pool.agentCreate("budget", {
    file: "a.tsx",
    key: "k",
    text: created,
  });
  // One token per update plus one per 4 KB, like the WebSocket path.
  expect(seen).toEqual([updateCost("a.tsx".length + created.length)]);

  const blocked = new LivePool(
    (name) => store.fork(name),
    () => false,
  );

  await expect(blocked.read("budget")).rejects.toThrow(/retry shortly/u);
  await expect(
    blocked.agentText("budget", { file: "a.tsx", key: "k", next: "b", old: "" }),
  ).rejects.toThrow(/retry shortly/u);
  await expect(
    blocked.agentCanvas("budget", {
      key: "k",
      ops: [{ id: "a", op: "remove" }],
    }),
  ).rejects.toThrow(/retry shortly/u);
});

test("unprovisioned names answer like a wrong token and create nothing", async () => {
  let states = 0;
  const sent: string[] = [];

  const net: McpNet = {
    createFile: () => {
      throw new Error("unreachable");
    },
    editCanvas: () => {
      throw new Error("unreachable");
    },
    editText: () => {
      throw new Error("unreachable");
    },
    sendTo: (_name, connection) => {
      sent.push(connection);
    },
    shot: () => Promise.resolve({ png: null, provider: "" }),
    state: () => {
      states += 1;

      return Promise.resolve({
        canvas: '{"artboards":[],"connections":[]}',
        files: {},
        presence: [],
        version: 0,
      });
    },
    token: () => Promise.resolve(null),
  };

  const body = { id: 1, jsonrpc: "2.0", method: "tools/list" } as const;
  const unknown = await handleMcp(net, "ghost", null, body);

  const wrong = await handleMcp(
    { ...net, token: () => Promise.resolve("real-token") },
    "ghost",
    "Bearer wrong-token",
    body,
  );

  expect(unknown).toEqual(wrong);
  expect(unknown.status).toBe(401);
  expect(states).toBe(0);
  expect(sent).toEqual([]);
});

/** The room definition's own actions: the type leaves them optional. */
const roomActions = (): NonNullable<typeof liveRoom.actions> => {
  const { actions } = liveRoom;

  if (actions === undefined) {
    throw new Error("the live room exposes no actions");
  }

  return actions;
};

const memKeys = (): KeyStore & { puts: string[] } => {
  const data = new Map<string, StoredValue>();
  const puts: string[] = [];

  return {
    delete: (key: string) => {
      data.delete(key);

      return Promise.resolve();
    },
    get: (key: string) => Promise.resolve(data.get(key) ?? null),
    list: (prefix: string) =>
      Promise.resolve([...data.keys()].filter((key) => key.startsWith(prefix))),
    put: (key: string, value: StoredValue) => {
      puts.push(key);
      data.set(key, value);

      return Promise.resolve();
    },
    puts,
  };
};

test("peeking the token never mints, and auth reads as one value", async () => {
  const keys = memKeys();

  expect(await peekStudioToken(keys)).toBe(null);
  expect(keys.puts).toEqual([]);

  const first = await studioToken(keys);
  expect(await peekStudioToken(keys)).toBe(first);
  expect(keys.puts).toEqual(["live:studio-auth"]);

  const rotated = await rotateStudioToken(keys);
  expect(rotated).not.toBe(first);
  expect(await peekStudioToken(keys)).toBe(rotated);
  const generation = await tokenGeneration(keys);
  expect(generation).toBe(1);
  expect(keys.puts).toEqual(["live:studio-auth", "live:studio-auth"]);
});

test("a broken token value never restarts the generation", async () => {
  const keys = memKeys();
  await studioToken(keys);
  await rotateStudioToken(keys);
  await keys.put("live:studio-auth", "not json");
  keys.puts.length = 0;

  await expect(tokenGeneration(keys)).rejects.toThrow();
  await expect(rotateStudioToken(keys)).rejects.toThrow();
  await expect(studioToken(keys)).rejects.toThrow();
  expect(keys.puts).toEqual([]);
});

const peerOf = (id: string, state: ConnectionMark): AudiencePeer => ({
  close: () => Promise.resolve(),
  id,
  send: () => Promise.resolve(),
  state,
});

test("revocation scope covers only ever-authed sockets", () => {
  const peers = [peerOf("pending", { at: 1, ip: "1.1.1.1" }), peerOf("authed", { authGen: 2 })];

  expect(authedPeers(peers).map((entry) => entry.id)).toEqual(["authed"]);
});

test("the durable store round-trips the compact answers", async () => {
  const keys = memKeys();
  const store = new DurableStore(keys, "answers");

  const empty = await store.load();
  expect(empty.answers).toEqual([]);

  await store.append("AAA=", { args: "a", key: "k", op: "text", version: 1 });
  const kept = await store.load();
  expect(kept.log).toEqual(["AAA="]);
  expect(kept.answers).toEqual([{ args: "a", key: "k", op: "text", version: 1 }]);

  // Snapshots keep the answers in the same meta value as chunks and clock.
  await store.snapshot("AAA=", 1, [{ args: "a", key: "k", op: "text", version: 1 }]);
  const afterSnapshot = await store.load();
  expect(afterSnapshot.answers).toHaveLength(1);
  const meta = await keys.get("live:answers:ysnapshot");

  expect(JSON.stringify(meta)).toContain('"version":1');
});

test("answers survive an eviction, so a retry answers without applying", async () => {
  const store = new MemoryStore();
  const before = new LivePool((name) => store.fork(name));
  await before.agentCreate("evict", {
    file: "note.txt",
    key: "create",
    text: "",
  });

  const first = await before.agentText("evict", {
    file: "note.txt",
    key: "retry-me",
    next: "A",
    old: "",
  });

  // The pool is gone (evicted); the store kept the answer beside its update.
  const after = new LivePool((name) => store.fork(name));

  const retry = await after.agentText("evict", {
    file: "note.txt",
    key: "retry-me",
    next: "A",
    old: "",
  });

  expect(retry.text).toBe(`already applied as update ${first.version}`);
  expect(retry.version).toBe(first.version);
  expect(retry.update).toBe(EMPTY_UPDATE);
  const room = await after.project("evict");
  expect(room.file("note.txt")).toBe("A");
});

test("a crash before the put remembers nothing, so the retry applies once", async () => {
  const backing = new MemoryStore();
  let failNextAppend = false;

  const stores = (name: string): ProjectStore => {
    const slice = backing.fork(name);

    return {
      append: (update, answer) => {
        if (failNextAppend) {
          failNextAppend = false;

          return Promise.reject(new Error("crash before put"));
        }

        return slice.append(update, answer);
      },
      load: () => slice.load(),
      shouldSnapshot: () => slice.shouldSnapshot(),
      snapshot: (state, clock, answers) => slice.snapshot(state, clock, answers),
    };
  };

  const before = new LivePool(stores);
  await before.agentCreate("crash", { file: "n.txt", key: "c", text: "" });
  failNextAppend = true;
  await expect(
    before.agentText("crash", { file: "n.txt", key: "r", next: "A", old: "" }),
  ).rejects.toThrow("crash before put");

  // Nothing was remembered: the retry applies exactly once.
  const after = new LivePool(stores);

  const retry = await after.agentText("crash", {
    file: "n.txt",
    key: "r",
    next: "A",
    old: "",
  });

  expect(retry.text).toContain("applied as update");
  expect(retry.update).not.toBe(EMPTY_UPDATE);
  const room = await after.project("crash");
  expect(room.file("n.txt")).toBe("A");
});

test("answers survive a snapshot, so a retry after a restart replays", async () => {
  const store = new MemoryStore();
  const before = new LivePool((name) => store.fork(name));
  await before.agentCreate("snap", { file: "f.txt", key: "c", text: "hi" });

  const first = await before.agentText("snap", {
    file: "f.txt",
    key: "r",
    next: "!",
    old: "",
  });

  await before.checkpoint("snap");

  const after = new LivePool((name) => store.fork(name));

  const retry = await after.agentText("snap", {
    file: "f.txt",
    key: "r",
    next: "!",
    old: "",
  });

  expect(retry.text).toBe(`already applied as update ${first.version}`);
  expect(retry.version).toBe(first.version);
  expect(retry.update).toBe(EMPTY_UPDATE);
  const room = await after.project("snap");
  expect(room.file("f.txt")).toBe("hi!");
});

test("200 answers of large edits stay tiny in the snapshot meta", async () => {
  const keys = memKeys();
  const store = new DurableStore(keys, "meta");
  const pool = new LivePool(() => store);
  const big = "z".repeat(250_000);

  await pool.agentCreate("m", { file: "big.txt", key: "big", text: big });

  for (let index = 0; index < 196; index += 1) {
    // oxlint-disable-next-line no-await-in-loop -- answers build up one at a time.
    await pool.agentText("m", {
      file: "big.txt",
      key: `e${index}`,
      next: `${index}`,
      old: "",
    });
  }

  for (let index = 0; index < 3; index += 1) {
    // oxlint-disable-next-line no-await-in-loop -- answers build up one at a time.
    await pool.agentCreate("m", {
      file: `f${index}.txt`,
      key: `c${index}`,
      text: big,
    });
  }

  await pool.checkpoint("m");
  const meta = await keys.get("live:meta:ysnapshot");
  expect(JSON.stringify(meta).length).toBeLessThan(100_000);

  // Every answer replays from the meta after a restart, versions intact.
  const after = new LivePool(() => new DurableStore(keys, "meta"));

  const replayed = await after.agentText("m", {
    file: "big.txt",
    key: "e7",
    next: "7",
    old: "",
  });

  expect(replayed.text).toContain("already applied as update");
  expect(replayed.update).toBe(EMPTY_UPDATE);

  const recreated = await after.agentCreate("m", {
    file: "f1.txt",
    key: "c1",
    text: big,
  });

  expect(recreated.text).toContain("already applied as update");
});

test("the largest legal edits stay below the per-value limit", async () => {
  const seen: string[] = [];
  const backing = new MemoryStore();

  const pool = new LivePool((name) => {
    const slice = backing.fork(name);

    return {
      append: (update, answer) => {
        seen.push(JSON.stringify({ answer, update }));

        return slice.append(update, answer);
      },
      load: () => slice.load(),
      shouldSnapshot: () => slice.shouldSnapshot(),
      snapshot: (state, clock, answers) => slice.snapshot(state, clock, answers),
    };
  });

  // Largest legal agent edit: one file at the file bound.
  await pool.agentCreate("cap", {
    file: "big.tsx",
    key: "big",
    text: "x".repeat(256 * 1024),
  });

  // Largest legal browser update: two full files in one update.
  const doc = new Y.Doc();
  const files: Y.Map<unknown> = doc.getMap("files");
  files.set("a.txt", new Y.Text("a".repeat(200 * 1024)));
  files.set("b.txt", new Y.Text("b".repeat(200 * 1024)));
  const code = Buffer.from(Y.encodeStateAsUpdate(doc)).toString("base64");
  await pool.apply("cap2", code);

  for (const value of seen) {
    expect(value.length).toBeLessThan(2_000_000);
  }

  expect(seen.length).toBeGreaterThan(0);

  // Past the limit the store fails loudly instead of corrupting.
  const keys = memKeys();
  const loud = new DurableStore(keys, "v");
  await expect(loud.append("x".repeat(2_000_001), null)).rejects.toThrow(/per-value limit/u);
});

/**
 * 500 hostile seeds: random hostile updates built with raw Yjs (every
 * shared type, wrong roots, attributes, embeds, deep nesting, prototype
 * keys, huge ids, non-finite numbers) mixed with honest edits. After each
 * step the document equals a model that ignores the hostile ones, and
 * `parseManifest` plus the website export succeed.
 */
const random31 = (seed: number): (() => number) => {
  let state = (seed % 2_147_483_646) + 1;

  return () => {
    state = (state * 48_271) % 2_147_483_647;

    return (state - 1) / 2_147_483_646;
  };
};

interface ModelArtboard {
  duration?: number;
  file: string;
  height: number;
  id: string;
  name: string;
  path?: string;
  width: number;
  x: number;
  y: number;
}

interface ModelLink {
  from: string;
  id: string;
  to: string;
  transition: string;
}

const SNIPPETS = ["x", "yz", "\n", "  ", "<div/>", "Å", "[img]", ";", "$$"];

interface SeedModel {
  artboards: ModelArtboard[];
  connections: ModelLink[];
  files: Map<string, string>;
}

const checkSeed = async (
  pool: LivePool,
  name: string,
  model: SeedModel,
  seed: number,
): Promise<void> => {
  const room = await pool.project(name);
  const snapshot = room.snapshot();
  expect(snapshot.files, `seed ${seed}`).toEqual(Object.fromEntries(model.files));

  const canvas: { artboards: unknown[]; connections: unknown[] } = JSON.parse(snapshot.canvas);

  expect(canvas.artboards, `seed ${seed}`).toEqual(model.artboards);
  expect(canvas.connections, `seed ${seed}`).toEqual(model.connections);
  expect(() => parseManifest(snapshot.canvas), `seed ${seed}`).not.toThrow();
};

const shadowEdit = async (
  pool: LivePool,
  name: string,
  model: SeedModel,
  file: string,
  at: number,
  del: number,
  ins: string,
): Promise<void> => {
  const room = await pool.project(name);
  const shadow = new Y.Doc();
  Y.applyUpdate(shadow, decodeUpdate(room.checkpoint()));
  const texts = shadow.getMap("files");
  const text = mustText(texts, file);

  if (del > 0) {
    text.delete(at, del);
  }

  if (ins !== "") {
    text.insert(at, ins);
  }

  const code = encodeUpdate(Y.encodeStateAsUpdate(shadow, decodeUpdate(room.stateVector())));

  await pool.apply(name, code);
  const current = model.files.get(file) ?? "";
  model.files.set(file, current.slice(0, at) + ins + current.slice(at + del));
};

const hostileStep = async (
  pool: LivePool,
  name: string,
  model: SeedModel,
  seed: number,
  step: number,
  random: () => number,
): Promise<void> => {
  const mode = Math.floor(random() * 8);

  const code = await hostile(pool, name, (doc) => {
    const canvas: Y.Map<unknown> = doc.getMap("canvas");

    if (mode === 0) {
      const roots: Y.Map<unknown> = doc.getMap(`evil-${step}`);
      roots.set("junk", "x".repeat(1 + Math.floor(random() * 500)));
    } else if (mode === 1) {
      canvas.set(`evil-${step}`, "y".repeat(100));
    } else if (mode === 2) {
      const found = canvas.get("artboards");

      const list = found instanceof Y.Array ? found : new Y.Array<Y.Map<unknown>>();

      if (found === undefined) {
        canvas.set("artboards", list);
      }

      const entry = new Y.Map<unknown>();
      entry.set("id", `bad-${step}`);
      entry.set("name", `Bad ${step}`);

      if (random() < 0.5) {
        entry.set("file", new Y.Map());
      }

      entry.set("x", random() < 0.3 ? Number.NaN : step);
      entry.set("y", 0);
      entry.set("width", 100);
      entry.set("height", random() < 0.3 ? Number.POSITIVE_INFINITY : 100);
      list.push([entry]);
    } else if (mode === 3) {
      const files: Y.Map<unknown> = doc.getMap("files");
      const text = mustText(files, "index.tsx");

      if (random() < 0.5) {
        text.format(0, Math.min(3, text.length), { bold: true });
      } else {
        text.insertEmbed(0, new Y.Array<unknown>());
      }
    } else if (mode === 4) {
      const files: Y.Map<unknown> = doc.getMap("files");
      const text = mustText(files, "index.tsx");
      text.setAttribute(`hidden-${step}`, "z".repeat(300));
    } else if (mode === 5) {
      const found = canvas.get("connections");

      const list = found instanceof Y.Array ? found : new Y.Array<Y.Map<unknown>>();

      if (found === undefined) {
        canvas.set("connections", list);
      }

      const link = new Y.Map<unknown>();
      link.set("id", `l-${step}`);
      link.set("from", "ghost");
      link.set("to", "ghost");
      link.set("transition", "fade");
      list.push([link]);
    } else if (mode === 6) {
      const files: Y.Map<unknown> = doc.getMap("files");
      const values: unknown[] = ["a string", new Y.XmlText("xml"), new Y.Map()];
      files.set(`evil-${step}.tsx`, values[Math.floor(random() * values.length)]);
    } else {
      const found = canvas.get("artboards");

      if (found instanceof Y.Array) {
        const first: Y.Map<unknown> | undefined = found.get(0);

        if (first !== undefined) {
          first.set("name", new Y.Array<unknown>());
        }
      }
    }
  });

  let refused = false;

  try {
    await pool.apply(name, code);
  } catch {
    refused = true;
  }

  if (!refused) {
    // A hostile update that adopts must still change nothing visible:
    // conflicting roots and types lose to the room's own.
    const room = await pool.project(name);
    expect(room.snapshot().files, `seed ${seed} step ${step}`).toEqual(
      Object.fromEntries(model.files),
    );
  }
};

const runSeed = async (seed: number): Promise<void> => {
  const random = random31(seed);

  const pick = <T>(items: readonly T[]): T => items[Math.floor(random() * items.length)];

  const store = new MemoryStore();
  const pool = poolOn(store);
  const name = `prop-${seed}`;

  const model: SeedModel = {
    artboards: [],
    connections: [],
    files: new Map([
      ["index.tsx", "export default function Page() { return <></>; }\n"],
      ["site.composition.tsx", "export default function Site() { return <></>; }\n"],
    ]),
  };

  await pool.agentCreate(name, {
    file: "index.tsx",
    key: `seed-${seed}`,
    text: model.files.get("index.tsx") ?? "",
  });
  await pool.agentCreate(name, {
    file: "site.composition.tsx",
    key: `site-${seed}`,
    text: model.files.get("site.composition.tsx") ?? "",
  });

  const steps = 4 + Math.floor(random() * 8);

  for (let step = 0; step < steps; step += 1) {
    const roll = random();

    if (roll < 0.3) {
      // Honest keystroke through the browser path.
      const names = [...model.files.keys()];
      const file = pick(names);
      const current = model.files.get(file) ?? "";
      const at = Math.floor(random() * (current.length + 1));
      const del = Math.min(current.length - at, Math.floor(random() * 4));
      const ins = pick(SNIPPETS).repeat(Math.floor(random() * 3));
      // oxlint-disable-next-line no-await-in-loop -- keystrokes land in order.
      await shadowEdit(pool, name, model, file, at, del, ins);
    } else if (roll < 0.45) {
      // Honest canvas add through the agent path.
      const id = `s${seed}-${step}`;
      const file = pick([...model.files.keys()]);
      // oxlint-disable-next-line no-await-in-loop -- the add must land before the check.
      await pool.agentCanvas(name, {
        key: `add-${seed}-${step}`,
        ops: [{ file, height: 100, id, op: "add", width: 100 }],
      });
      model.artboards.push({
        file,
        height: 100,
        id,
        name: id,
        width: 100,
        x: 0,
        y: 0,
      });
    } else if (roll < 0.55 && model.artboards.length > 0) {
      // Honest rename; an empty name is hostile instead.
      const entry = pick(model.artboards);
      const hostileRename = random() < 0.3;
      const next = hostileRename ? "" : `Renamed ${step}`;

      try {
        // oxlint-disable-next-line no-await-in-loop -- the rename must land before the check.
        await pool.agentCanvas(name, {
          key: `ren-${seed}-${step}`,
          ops: [{ id: entry.id, name: next, op: "rename" }],
        });

        if (hostileRename) {
          throw new Error(`seed ${seed}: empty rename adopted`);
        }

        entry.name = next;
      } catch (error) {
        if (!hostileRename) {
          throw error;
        }

        if (error instanceof Error) {
          expect(error.message).toMatch(/non-empty string/u);
        } else {
          throw error;
        }
      }
    } else {
      // oxlint-disable-next-line no-await-in-loop -- the hostile update must land before the check.
      await hostileStep(pool, name, model, seed, step, random);
    }

    // oxlint-disable-next-line no-await-in-loop -- the document is checked after every step.
    await checkSeed(pool, name, model, seed);
  }

  const room = await pool.project(name);
  const final = room.snapshot();
  expect(() => createWebsite(new Map(Object.entries(final.files)))).not.toThrow();
};

test("hostile updates never move the model", async () => {
  for (let seed = 1; seed <= 500; seed += 1) {
    // oxlint-disable-next-line no-await-in-loop -- seeds run in order for a reproducible shuffle.
    await runSeed(seed);
  }
}, 120_000);

test("stranger token reads and rotations write nothing (production wiring)", async () => {
  // The room's own actions, not a mock net: the token action is what the
  // MCP route and the rotation pre-check call, and mint is what only the
  // setup-gated provisioning route calls. Storage counts its own writes.
  const data = new Map<string, StoredValue>();
  const writes: string[] = [];

  const storage: DurableStorage = {
    delete: (key) => {
      data.delete(key);

      return Promise.resolve(true);
    },
    get: (key) => Promise.resolve(data.get(key)),
    list: ({ prefix }) =>
      Promise.resolve(new Map([...data].filter(([key]) => key.startsWith(prefix)))),
    put: (key, value) => {
      writes.push(key);
      data.set(key, value);

      return Promise.resolve();
    },
  };

  const actions = roomActions();

  // SAFETY: the token and mint actions only read `ctx.storage`; the fake
  // storage above implements that slice exactly.
  const ctx = { storage } as NonNullable<Parameters<(typeof actions)["token"]>[0]>;

  // A never-provisioned name answers null (the MCP route turns that into
  // the same 401 as a wrong token; rotation turns it into a 404) and the
  // storage lists nothing afterwards: no token, no room state.
  expect(await actions.token(ctx)).toBe(null);
  expect(writes).toEqual([]);
  const listed = await storage.list({ prefix: "live:" });
  expect(listed.size).toBe(0);

  // Minting is the separate provisioning action: exactly one key, and the
  // peek reads it back without further writes.
  const minted = await actions.mint(ctx);
  expect(minted.length).toBeGreaterThan(0);
  expect(writes).toEqual(["live:studio-auth"]);
  expect(await actions.token(ctx)).toBe(minted);
  expect(writes).toEqual(["live:studio-auth"]);
});

test("screenshot bursts draw from the project budget (production wiring)", async () => {
  // The room's own requestShot action, not a mock: 16 tokens a call, so a
  // full 512-token burst is spent after 32 unanswered shots and the next
  // one refuses instead of queuing another provider round trip.
  const data = new Map<string, StoredValue>();

  const storage: DurableStorage = {
    delete: (key) => {
      data.delete(key);

      return Promise.resolve(true);
    },
    get: (key) => Promise.resolve(data.get(key)),
    list: ({ prefix }) =>
      Promise.resolve(new Map([...data].filter(([key]) => key.startsWith(prefix)))),
    put: (key, value) => {
      data.set(key, value);

      return Promise.resolve();
    },
  };

  const actions = roomActions();

  // SAFETY: the shot action without a provider only reads `ctx.storage`;
  // the fake storage above implements that slice exactly.
  const ctx = { storage } as NonNullable<Parameters<(typeof actions)["requestShot"]>[0]>;

  for (let index = 0; index < 32; index += 1) {
    // oxlint-disable-next-line no-await-in-loop -- the budget drains in order.
    await actions.requestShot(ctx, "shot-budget", 10);
  }

  await expect(actions.requestShot(ctx, "shot-budget", 10)).rejects.toThrow(/slow down/u);
});

test("refused roots leave no stubs: 200 hostile roots change nothing", async () => {
  const pool = poolOn();
  await seedRoom(pool, "stubs");

  const room = await pool.project("stubs");
  const base = room.checkpoint().length;

  for (let index = 0; index < 200; index += 1) {
    const junk = evil((doc) => {
      doc.getMap(`evil-${index}`).set("junk", "x");
    });

    // oxlint-disable-next-line no-await-in-loop -- refusals run in order like an attack would.
    await expect(pool.apply("stubs", junk)).rejects.toThrow(/unknown document root/u);
  }

  const after = await pool.project("stubs");

  // Nothing was ever applied, so no undone stub accumulates in the share:
  // the roots are exactly files and canvas, and the checkpoint barely
  // moves (a stub per root would add ~40 bytes each, ~8 KB here).
  const probe = new Y.Doc();
  Y.applyUpdate(probe, decodeUpdate(after.checkpoint()));
  expect([...probe.share.keys()].toSorted()).toEqual(["canvas", "files"]);
  expect(after.checkpoint().length - base).toBeLessThan(1000);

  // Connected clients are unaffected: a pending honest update built from
  // the pre-attack state still merges, and later edits adopt as usual.
  const pending = await hostile(pool, "stubs", (doc) => {
    doc.getMap("files").set("note.txt", new Y.Text("still here"));
  });

  await pool.apply("stubs", pending);
  const settled = await pool.project("stubs");
  expect(settled.file("note.txt")).toBe("still here");
});

test("socket auth reads token and generation in one read", async () => {
  // The pair the socket marks itself with comes from a single storage
  // read, so a rotation landing mid-auth cannot strand it on a mixed
  // token and generation.
  const data = new Map<string, StoredValue>();
  let gets = 0;

  const keys: KeyStore = {
    delete: (key) => {
      data.delete(key);

      return Promise.resolve();
    },
    get: (key) => {
      gets += 1;

      return Promise.resolve(data.get(key) ?? null);
    },
    list: (prefix) => Promise.resolve([...data.keys()].filter((key) => key.startsWith(prefix))),
    put: (key, value) => {
      data.set(key, value);

      return Promise.resolve();
    },
  };

  expect(await peekAuth(keys)).toBe(null);
  await studioToken(keys);
  const rotated = await rotateStudioToken(keys);

  gets = 0;
  const auth = await peekAuth(keys);
  expect(auth).toEqual({ gen: 1, token: rotated });
  expect(gets).toBe(1);
});
