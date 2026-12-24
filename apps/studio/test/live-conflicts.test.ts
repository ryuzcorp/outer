import { compileEntries } from "areia/compiler";
import { StudioClient, diffToEdits, faultsIn } from "areia/live";
import { findText, removeElement, setStyles, writeText } from "areia/source";
import { expect, test } from "vite-plus/test";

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

const resize = (person: Person, line: number, fontSize: number): void => {
  change(person, (source) => setStyles(source, paragraph(source, line), { fontSize }).source);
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
        change(
          person,
          (source) => setStyles(source, paragraph(source, line), { opacity: 0.5 }).source,
        );
      } else {
        change(person, (source) => removeElement(source, paragraph(source, line)).source);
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

    change(remover, (source) => removeElement(source, paragraph(source, 2)).source);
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
      change(person, (view) => removeElement(view, view.indexOf("<p>Plain")).source);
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
