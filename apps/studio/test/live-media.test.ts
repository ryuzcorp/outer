/**
 * Media names carry their hash: a media path holds exactly the line its
 * name matches, so another picture is always another path. A line under
 * the wrong name and junk text refuse, in the agent pre-check and in the
 * room. Undo of an upload and of a removal converge in a real two-tab
 * run. Agent writes and edits answer that a person adds pictures in the
 * editor, and reads describe the bytes.
 */
import {
  FILES_MAP,
  StudioClient,
  decodeUpdate,
  encodeUpdate,
  formatMedia,
  mediaPath,
} from "areia/live";
import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import type { AgentNet } from "../server/agent.ts";
import { handleAgent } from "../server/agent.ts";
import { LivePool } from "../server/live/pool.ts";
import { MemoryStore } from "../server/live/memory-store.ts";
import { Sim, installFakes } from "./live-chaos-harness.ts";

const poolOn = (store: MemoryStore): LivePool => new LivePool((name) => store.fork(name));

/** One file's text, read off a variable: the lint forbids members off an await. */
const fileText = async (pool: LivePool, name: string, file: string): Promise<string | null> => {
  const project = await pool.project(name);

  return project.file(file);
};

const line = (hash: string): string => formatMedia({ hash, size: 12, type: "image/png" });

const lineA = line("a".repeat(64));
const lineB = line("b".repeat(64));
const pathA = mediaPath("media/a.png", "a".repeat(64));
const pathB = mediaPath("media/b.png", "b".repeat(64));

/** The live document's text for `file`, edited in a scratch copy. */
const edited = async (
  pool: LivePool,
  name: string,
  file: string,
  edit: (text: Y.Text, doc: Y.Doc) => void,
): Promise<string> => {
  const project = await pool.project(name);
  const scratch = new Y.Doc();
  Y.applyUpdate(scratch, decodeUpdate(project.checkpoint()));

  const text = scratch.getMap(FILES_MAP).get(file);

  if (!(text instanceof Y.Text)) {
    throw new TypeError(`no text at ${file}`);
  }

  edit(text, scratch);

  return encodeUpdate(Y.encodeStateAsUpdate(scratch));
};

const refused = async <T>(run: () => Promise<T>): Promise<string> => {
  try {
    await run();
  } catch (error) {
    return error instanceof Error ? error.message : String(error);
  }

  throw new Error("expected a refusal");
};

const netOn = (pool: LivePool): AgentNet => ({
  createFile: (name, call) => pool.agentCreate(name, call).then((out) => ({ ...out })),
  createProject: (name) => Promise.resolve({ id: "agent", name, updatedAt: 0 }),
  editCanvas: (name, call) =>
    pool
      .agentCanvas(name, call)
      .then((out) => ({ artboards: 1, text: out.text, version: out.version })),
  editText: (name, call) => pool.agentText(name, call).then((out) => ({ ...out })),
  listProjects: () => Promise.resolve([{ id: "agent", name: "Agent", updatedAt: 0 }]),
  owns: () => Promise.resolve(true),
  shot: () => Promise.resolve({ missing: [], png: null, provider: "" }),
  state: async (name) => {
    const project = await pool.project(name);
    const { canvas, files, version } = project.snapshot();

    return { canvas, files, presence: [], version };
  },
});

test("a line under the wrong name refuses, in the pre-check and in the room", async () => {
  const pool = poolOn(new MemoryStore());

  // Bare stems and other pictures' names refuse before touching the room.
  const bare = await refused(() =>
    pool.agentCreate("wrong", { file: "media/a.png", key: "bare", text: lineA }),
  );

  expect(bare).toContain("does not name its picture or sound");

  const foreign = await refused(() =>
    pool.agentCreate("wrong", { file: pathB, key: "foreign", text: lineA }),
  );

  expect(foreign).toContain("does not name its picture or sound");

  // The room agrees: retitling the line under a standing name refuses.
  await pool.agentCreate("wrong", { file: pathA, key: "seed", text: lineA });

  const retitled = await edited(pool, "wrong", pathA, (text) => {
    text.delete(0, text.length);
    text.insert(0, lineB);
  });

  const reason = await refused(() => pool.apply("wrong", retitled));

  expect(reason).toContain("does not name its picture or sound");
  expect(await fileText(pool, "wrong", pathA)).toBe(lineA);
});

test("junk text in a media path refuses", async () => {
  const pool = poolOn(new MemoryStore());

  const prechecked = await refused(() =>
    pool.agentCreate("junk", { file: pathA, key: "junk", text: "hello\n" }),
  );

  expect(prechecked).toContain("does not name its picture or sound");

  const scratch = new Y.Doc();

  scratch.getMap(FILES_MAP).set(pathB, new Y.Text("export default 1\n"));

  const reason = await refused(() =>
    pool.apply("junk", encodeUpdate(Y.encodeStateAsUpdate(scratch))),
  );

  expect(reason).toContain("does not name its picture or sound");
});

test("the same picture is the same path, another picture is another path", async () => {
  const pool = poolOn(new MemoryStore());

  await pool.agentCreate("paths", { file: pathA, key: "a", text: lineA });
  await pool.agentCreate("paths", { file: pathB, key: "b", text: lineB });

  expect(await fileText(pool, "paths", pathA)).toBe(lineA);
  expect(await fileText(pool, "paths", pathB)).toBe(lineB);

  // The name is taken, by the same line: creating it again says so.
  const taken = await refused(() =>
    pool.agentCreate("paths", { file: pathA, key: "again", text: lineA }),
  );

  expect(taken).toContain("already exists");
});

test("undo of an upload and of a removal converge in a real two-tab run", async () => {
  const sim = new Sim(() => 1, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    const options = { heartbeatMs: 60_000, retryDelay: () => 0 };
    const a = new StudioClient("ws://sim", "c0", {}, options);
    const b = new StudioClient("ws://sim", "c1", {}, options);

    a.connect();
    b.connect();
    await sim.pump(6);

    const settled = async (want: (view: ReadonlyMap<string, string>) => boolean): Promise<void> => {
      for (let round = 0; round < 20 && !(want(a.view) && want(b.view)); round += 1) {
        // eslint-disable-next-line no-await-in-loop -- each round must deliver before the next is judged.
        await sim.pump(2);
      }
    };

    // Upload: both tabs hold the line.
    expect(a.createFile(pathA, lineA)).toBeNull();
    await settled((view) => view.get(pathA) === lineA);
    expect(a.view.get(pathA)).toBe(lineA);
    expect(b.view.get(pathA)).toBe(lineA);

    // Undo the upload: the removal converges.
    expect(a.undo()).toBe(true);
    await settled((view) => !view.has(pathA));
    expect(a.view.has(pathA)).toBe(false);
    expect(b.view.has(pathA)).toBe(false);

    // Redo the upload: the line is back on both tabs.
    expect(a.redo()).toBe(true);
    await settled((view) => view.get(pathA) === lineA);
    expect(a.view.get(pathA)).toBe(lineA);
    expect(b.view.get(pathA)).toBe(lineA);
  } finally {
    restore();
  }
});

test("text files cannot pretend to be media", async () => {
  const pool = poolOn(new MemoryStore());

  // A media line in a text file is inert text.
  await pool.agentCreate("pretend", {
    file: "note.tsx",
    key: "text",
    text: `export const ref = "${lineA.trim()}";\n`,
  });
  expect(await fileText(pool, "pretend", "note.tsx")).toContain("studio-media");
});

test("agent writes and edits of media are refused, reads describe the bytes", async () => {
  const pool = poolOn(new MemoryStore());
  const net = netOn(pool);

  const write = await handleAgent(net, "write", ["agent", pathA, lineA], "w");

  if (!("error" in write)) {
    throw new Error("expected a refusal");
  }

  expect(write.error).toContain("a person adds pictures and sounds in the editor");

  await pool.agentCreate("agent", { file: pathA, key: "seed", text: lineA });

  const edit = await handleAgent(net, "edit", ["agent", pathA, lineA, lineB], "e");

  if (!("error" in edit)) {
    throw new Error("expected a refusal");
  }

  expect(edit.error).toContain("a person adds pictures and sounds in the editor");

  const read = await handleAgent(net, "read", ["agent", pathA], "r");

  if (!("value" in read)) {
    throw new Error(`expected a value, got error: ${read.error}`);
  }

  expect(read.value).toEqual({
    file: pathA,
    hash: "a".repeat(64),
    import: `import media from "./${pathA}";`,
    size: 12,
    type: "image/png",
    use: "<img src={media} />",
  });

  const files = await handleAgent(net, "files", ["agent"], "f");

  if (!("value" in files)) {
    throw new Error(`expected a value, got error: ${files.error}`);
  }

  expect(files.value).toEqual([pathA]);
});
