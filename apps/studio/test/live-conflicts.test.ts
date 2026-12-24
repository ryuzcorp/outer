import { compileEntries } from "areia/compiler";
import {
  ARTBOARDS_KEY,
  CANVAS_MAP,
  FILES_MAP,
  StudioClient,
  applyCanvasOps,
  decodeUpdate,
  diffToEdits,
  encodeUpdate,
  faultsIn,
  readManifest,
  textOf,
} from "areia/live";
import { findText, removeElement, setStyles, writeText } from "areia/source";
import type { SourceChange } from "areia/source";
import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import { MemoryStore } from "../server/live/memory-store.ts";
import { LivePool } from "../server/live/pool.ts";
import { Sim, installFakes } from "./live-chaos-harness.ts";

/**
 * What the room leaves out when tabs and an agent change one page at once, and
 * what it keeps. Nothing is dropped, delayed or repeated on the way here: every
 * change is made before the room has told anyone about the others.
 */

const FILE = "pages/a.tsx";

const NOTE = "Someone changed this at the same moment, so your change was left out.";

/** A page of `lines` paragraphs, each with a style and words of its own. */
const page = (lines: number): string => {
  const each = (write: (line: number) => string): string =>
    Array.from({ length: lines }, (_, line) => write(line)).join("");

  return `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
${each((line) => `  s${line}: {\n    fontSize: ${10 + line},\n  },\n`)}});

export default function Page() {
  return (
    <div>
${each((line) => `      <p {...stylex.attrs(styles.s${line})}>Line ${line}</p>\n`)}    </div>
  );
}
`;
};

interface Person {
  readonly client: StudioClient;
  /** Why the room told this tab it left a change out. */
  readonly notes: string[];
}

/** Run `body` with tabs `c0`, `c1`, ... all holding `source`. */
const together = async (
  source: string,
  tabs: number,
  body: (sim: Sim, people: readonly Person[]) => Promise<void>,
): Promise<void> => {
  const sim = new Sim(() => 0, {
    delayIn: 0,
    delayOut: 0,
    dropIn: 0,
    dropOut: 0,
    dupIn: 0,
    dupOut: 0,
  });

  const restore = installFakes(sim);

  try {
    await sim.pool.agentCreate("chaos", { file: FILE, key: "seed", text: source });

    const people = Array.from({ length: tabs }, (_, index) => {
      const notes: string[] = [];

      const client = new StudioClient(
        "ws://sim",
        `c${index}`,
        { onError: (reason) => notes.push(reason) },
        { heartbeatMs: 60_000, retryDelay: () => 0 },
      );

      client.connect();

      return { client, notes };
    });

    await sim.pump(6);
    await body(sim, people);

    for (const { client } of people) {
      client.close();
    }
  } finally {
    restore();
  }
};

/** Where paragraph `line` starts. */
const paragraph = (source: string, line: number): number =>
  source.indexOf(`<p {...stylex.attrs(styles.s${line})}>`);

/** One moment's work in a tab, on the page as it sees it. */
const change = ({ client }: Person, make: (source: string) => string): void => {
  const source = client.view.get(FILE) ?? "";
  client.beginDrag();
  void client.submitEdits(diffToEdits(FILE, source, make(source)));
};

/** One element edit in a tab, applied as the editor applies it. */
const edit = ({ client }: Person, make: (source: string) => SourceChange): void => {
  const { edits } = make(client.view.get(FILE) ?? "");
  client.beginDrag();
  void client.submitEdits(edits.map((splice) => ({ ...splice, file: FILE })));
};

const resize = (person: Person, line: number, fontSize: number): void => {
  edit(person, (source) => setStyles(source, paragraph(source, line), { fontSize }));
};

const reword = (person: Person, line: number, words: string): void => {
  change(person, (source) => {
    const files = new Map([[FILE, source]]);
    const found = findText(files, FILE, paragraph(source, line));

    if (!found) {
      throw new Error(`no words on line ${line}`);
    }

    return writeText(files, found, words).source;
  });
};

/** The agent gives paragraph `line` another size in the room's page. */
const agentResizes = async (sim: Sim, line: number, fontSize: number): Promise<void> => {
  const answer = await sim.pool.agentText("chaos", {
    file: FILE,
    key: sim.nextAgentKey("size"),
    next: `s${line}: {\n    fontSize: ${fontSize},`,
    old: `s${line}: {\n    fontSize: ${10 + line},`,
  });

  sim.agentSend(answer);
};

/** The one sound page the room and every tab hold, once all has arrived. */
const agreed = async (sim: Sim, people: readonly Person[]): Promise<string> => {
  await sim.pump(10);
  const source = await sim.serverText(FILE);

  for (const { client } of people) {
    expect(client.view.get(FILE)).toBe(source);
  }

  expect(faultsIn(source)).toEqual([]);
  expect(() => compileEntries(new Map([[FILE, source]]), [FILE])).not.toThrow();

  return source;
};

test("a tab back from offline loses only the change someone else also made", async () => {
  await together(page(20), 2, async (sim, people) => {
    const [away, here] = people;

    if (!away || !here) {
      throw new Error("two tabs");
    }

    sim.drop("c0");

    for (let line = 0; line < 20; line += 1) {
      if (line % 2 === 0) {
        resize(away, line, 100 + line);
      } else {
        reword(away, line, `New words ${line}`);
      }
    }

    await agentResizes(sim, 6, 99);
    const source = await agreed(sim, people);

    for (let line = 0; line < 20; line += 1) {
      if (line === 6) {
        expect(source).toContain("s6: {\n    fontSize: 99,");
        expect(source).not.toContain("fontSize: 106");
      } else {
        expect(source).toContain(
          line % 2 === 0 ? `fontSize: ${100 + line},` : `>New words ${line}</p>`,
        );
      }
    }

    expect(away.notes).toEqual([NOTE]);
    expect(here.notes).toEqual([]);
  });
});

test("quick changes to a size the agent changes meanwhile are all left out", async () => {
  await together(page(4), 2, async (sim, people) => {
    const [quick] = people;

    if (!quick) {
      throw new Error("two tabs");
    }

    resize(quick, 2, 201);
    resize(quick, 2, 202);
    resize(quick, 2, 203);
    await agentResizes(sim, 2, 99);
    const source = await agreed(sim, people);

    expect(source).toContain("s2: {\n    fontSize: 99,");
    expect(source.match(/fontSize:/gu)).toHaveLength(4);
    expect(quick.notes).toEqual([NOTE, NOTE, NOTE]);
  });
});

test("forty changes at once in different places all stay", async () => {
  await together(page(40), 4, async (sim, people) => {
    for (let line = 0; line < 40; line += 1) {
      // Neighbors belong to different tabs.
      const person = people[line % 4];

      if (!person) {
        throw new Error("four tabs");
      }

      const kind = Math.floor(line / 4) % 4;

      if (kind === 0) {
        resize(person, line, 100 + line);
      } else if (kind === 1) {
        reword(person, line, `New words ${line}`);
      } else if (kind === 2) {
        edit(person, (source) => setStyles(source, paragraph(source, line), { opacity: 0.5 }));
      } else {
        edit(person, (source) => removeElement(source, paragraph(source, line)));
      }
    }

    const source = await agreed(sim, people);

    for (let line = 0; line < 40; line += 1) {
      const kind = Math.floor(line / 4) % 4;

      if (kind === 0) {
        expect(source).toContain(`s${line}: {\n    fontSize: ${100 + line},`);
      } else if (kind === 1) {
        expect(source).toContain(`>New words ${line}</p>`);
      } else if (kind === 2) {
        expect(source).toContain(`s${line}: {\n    fontSize: ${10 + line},\n    opacity: 0.5,`);
      } else {
        expect(source).not.toContain(`styles.s${line})`);
        expect(source).not.toContain(`s${line}: {`);
      }
    }

    expect(people.flatMap(({ notes }) => notes)).toEqual([]);
  });
});

test("a new paragraph in front of one someone removes at the same moment stays", async () => {
  await together(page(4), 2, async (sim, people) => {
    const [remover, writer] = people;

    if (!remover || !writer) {
      throw new Error("two tabs");
    }

    edit(remover, (source) => removeElement(source, paragraph(source, 2)));
    change(writer, (source) => {
      const at = paragraph(source, 2);

      return `${source.slice(0, at)}<p>Fresh</p>\n      ${source.slice(at)}`;
    });
    const source = await agreed(sim, people);

    expect(source).toContain(
      ">Line 1</p>\n      <p>Fresh</p>\n      <p {...stylex.attrs(styles.s3)}",
    );
    expect(source).not.toContain("Line 2");
    expect([...remover.notes, ...writer.notes]).toEqual([]);
  });
});

test("two tabs undoing the same removal at once bring it back once", async () => {
  // A paragraph with no style of its own: two copies would still compile.
  const block = "<p>Plain <b>words</b></p>";
  const source = page(2).replace("    <div>\n", `    <div>\n      ${block}\n`);

  await together(source, 2, async (sim, people) => {
    const [first, second] = people;

    if (!first || !second) {
      throw new Error("two tabs");
    }

    for (const person of people) {
      edit(person, (view) => removeElement(view, view.indexOf("<p>Plain")));
    }

    expect(await agreed(sim, people)).not.toContain("Plain");

    expect(first.client.undo()).toBe(true);
    expect(second.client.undo()).toBe(true);
    const restored = await agreed(sim, people);

    expect(restored).toBe(source);
    expect(first.notes).toEqual([]);
    expect(second.notes).toEqual([NOTE]);
  });
});

/** A sheet written without a trailing comma, and elements styled three ways. */
const LOOSE = `import * as stylex from "@stylexjs/stylex";

const styles = stylex.create({
  own: {
    fontSize: 10
  },
  lead: {
    fontSize: 20
  }
});

const { lead } = styles;

export default function Page() {
  return (
    <div>
      <p {...stylex.attrs(styles.own)}>Own</p>
      <p {...stylex.attrs(lead)}>Shared</p>
      <br />
      <hr />
    </div>
  );
}
`;

/** Each tab styles one element at the same moment, with names of its own. */
const styleAtOnce = async (
  writes: readonly (readonly [string, Readonly<Record<string, string | number>>])[],
  check: (source: string, notes: readonly (readonly string[])[]) => void,
): Promise<void> => {
  await together(LOOSE, writes.length, async (sim, people) => {
    for (const [index, [opening, values]] of writes.entries()) {
      const person = people[index];

      if (!person) {
        throw new Error("a tab for every write");
      }

      edit(person, (source) =>
        setStyles(source, source.indexOf(opening), values, { tag: `c${index}` }),
      );
    }

    check(
      await agreed(sim, people),
      people.map(({ notes }) => notes),
    );
  });
};

test.each([
  ["<br", { height: 11 }, { height: 22 }],
  ["<p {...stylex.attrs(styles.own)}", { color: "#110000" }, { color: "#000022" }],
  ["<p {...stylex.attrs(lead)}", { color: "#110000" }, { color: "#000022" }],
] as const)(
  "two tabs styling %s at once keep one style and say so",
  async (opening, first, second) => {
    await styleAtOnce(
      [
        [opening, first],
        [opening, second],
      ],
      (source, notes) => {
        const written = [first, second].filter((values) =>
          Object.values(values).some((value) => source.includes(String(value))),
        );

        expect(written).toHaveLength(1);
        expect(notes.flat()).toEqual([NOTE]);
        expect(notes[written[0] === first ? 1 : 0]).toEqual([NOTE]);
      },
    );
  },
);

test("new styles on two elements both stay after an entry without a comma", async () => {
  await styleAtOnce(
    [
      ["<br", { height: 11 }],
      ["<hr", { height: 22 }],
    ],
    (source, notes) => {
      expect(source).toContain("height: 11,");
      expect(source).toContain("height: 22,");
      expect(notes.flat()).toEqual([]);
    },
  );
});

test("two new properties of one style both stay after one without a comma", async () => {
  await styleAtOnce(
    [
      ["<p {...stylex.attrs(styles.own)}", { opacity: 0.5 }],
      ["<p {...stylex.attrs(styles.own)}", { color: "#000022" }],
    ],
    (source, notes) => {
      expect(source).toContain("opacity: 0.5");
      expect(source).toContain('color: "#000022"');
      expect(notes.flat()).toEqual([]);
    },
  );
});

const BOARD = { height: 1080, name: "Image", width: 1080, y: 0 };

/** A project with one artboard, `image`, on a file of its own. */
const oneBoard = async () => {
  const pool = new LivePool(() => new MemoryStore().fork("boards"));
  await pool.agentCreate("boards", { file: "images/image.tsx", key: "file", text: "// first\n" });
  await pool.agentCanvas("boards", {
    key: "board",
    ops: [{ ...BOARD, file: "images/image.tsx", id: "image", op: "add", x: 0 }],
  });
  const project = await pool.project("boards");

  return { pool, project };
};

const artboardsOf = (doc: Y.Doc): Y.Array<Y.Map<unknown>> => {
  const list = doc.getMap(CANVAS_MAP).get(ARTBOARDS_KEY);

  if (!(list instanceof Y.Array)) {
    throw new TypeError("the canvas has no artboards");
  }

  return list;
};

/** The update an author makes from `server` by running `work` on a copy of it. */
const authored = (server: string, clientID: number, work: (doc: Y.Doc) => void): string => {
  const doc = new Y.Doc();
  doc.clientID = clientID;
  Y.applyUpdate(doc, decodeUpdate(server));
  const updates: Uint8Array[] = [];
  doc.on("update", (update: Uint8Array) => updates.push(update));
  work(doc);

  return encodeUpdate(Y.mergeUpdates(updates));
};

// Which of two files at one path Yjs keeps depends on the authors' ids.
test.each([100, 300])(
  "a new artboard whose file was typed in pieces keeps its text (author %i)",
  async (clientID) => {
    const pool = new LivePool(() => new MemoryStore().fork("boards"));
    await pool.agentCreate("boards", { file: "pages/a.tsx", key: "file", text: "// a\n" });
    await pool.agentCanvas("boards", {
      key: "board",
      ops: [{ ...BOARD, file: "pages/a.tsx", id: "a", name: "A", op: "add", x: 0 }],
    });
    const project = await pool.project("boards");
    const before = project.checkpoint();

    const add = (words: (text: Y.Text) => void) => (doc: Y.Doc) => {
      applyCanvasOps(
        doc,
        [{ ...BOARD, file: "images/image.tsx", id: "image", op: "add", x: 1200 }],
        null,
      );
      words(textOf(doc, "images/image.tsx"));
    };

    const first = authored(
      before,
      200,
      add((text) => text.insert(0, "// first\n")),
    );

    const second = authored(
      before,
      clientID,
      add((text) => {
        text.insert(0, "// second\n");
        text.insert(3, "the ");
        text.insert(text.length, "// wrong");
        text.delete(text.length - 5, 5);
        text.insert(text.length, "end\n");
      }),
    );

    await pool.apply("boards", first, null);
    await pool.apply("boards", second, null);

    const boards = readManifest(project["doc"]).artboards;
    expect(boards.map(({ id }) => id).toSorted()).toEqual(["a", "image", "image-2"]);
    const renamed = boards.find(({ id }) => id === "image-2");
    expect(project.file("images/image.tsx")).toBe("// first\n");
    expect(project.file(renamed?.file ?? "")).toBe("// the second\n// end\n");
  },
);

test("an update bringing many artboards under a taken id is refused without a copy", async () => {
  const { pool, project } = await oneBoard();

  const flood = authored(project.checkpoint(), 500, (doc) => {
    const list = artboardsOf(doc);

    for (let index = 0; index < 17; index += 1) {
      const fields = { ...BOARD, file: "images/image.tsx", id: "image", x: 1200 * (index + 1) };
      list.push([new Y.Map<unknown>(Object.entries(fields))]);
    }
  });

  let most = 0;
  project["doc"].on("afterTransaction", () => {
    most = Math.max(most, project["doc"].getMap(FILES_MAP).size);
  });

  await expect(pool.apply("boards", flood, null)).rejects.toThrow();
  expect(most).toBe(1);
  expect(readManifest(project["doc"]).artboards).toHaveLength(1);
});

test("an artboard moved in the list keeps its id and file", async () => {
  const { pool, project } = await oneBoard();

  const moved = authored(project.checkpoint(), 500, (doc) => {
    const list = artboardsOf(doc);
    const [entry] = list.toArray();
    const copy = new Y.Map<unknown>(Object.entries(entry?.toJSON() ?? {}));
    doc.transact(() => {
      list.delete(0, 1);
      list.push([copy]);
    });
  });

  await pool.apply("boards", moved, null);

  expect(readManifest(project["doc"]).artboards).toMatchObject([
    { file: "images/image.tsx", id: "image", name: "Image" },
  ]);
});
