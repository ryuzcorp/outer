import { compileEntries } from "areia/compiler";
import { StudioClient, diffToEdits, faultsIn } from "areia/live";
import { removeElement } from "areia/source";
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

/** One moment's work in a tab, on the page as it sees it. */
const change = ({ client }: Person, make: (source: string) => string): void => {
  const source = client.view.get(FILE) ?? "";
  client.beginDrag();
  void client.submitEdits(diffToEdits(FILE, source, make(source)));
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
