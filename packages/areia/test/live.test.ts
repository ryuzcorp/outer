import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import {
  MAX_ARTBOARDS,
  StudioClient,
  applyTextEdits,
  checkName,
  checkProjectPath,
  decodeCaret,
  decodeUpdate,
  decodeVector,
  diffToEdit,
  diffToEdits,
  docFingerprint,
  encodeCaret,
  encodeDiff,
  encodeState,
  encodeUpdate,
  exportStudioJson,
  importManifest,
  parseManifest,
  readFiles,
  readManifest,
  readText,
  textOf,
} from "../src/live/index.ts";
import { checkArtboard, checkManifestFile } from "../src/live/validate.ts";

/**
 * Unit tests for the shared Yjs document: the smallest text change, the
 * canvas maps, the caret round trip, and convergence under concurrency.
 * The server's limits and idempotency live in the editor tests.
 */

/** Move one artboard inside a canvas transaction. */
const move = (doc: Y.Doc, id: string, x: number): void => {
  doc.transact(() => {
    const canvas = doc.getMap<Y.Array<Y.Map<unknown>>>("canvas");
    const artboards = canvas.get("artboards");

    if (artboards === undefined) {
      throw new Error("no canvas");
    }

    artboards
      .toArray()
      .find((entry: Y.Map<unknown>) => entry.get("id") === id)
      ?.set("x", x);
  });
};

test("diffToEdit is the smallest change between two texts", () => {
  expect(diffToEdit("f", "abc", "abc")).toBe(null);
  expect(diffToEdit("f", "", "hi")).toEqual({
    end: 0,
    file: "f",
    insert: "hi",
    start: 0,
  });
  expect(diffToEdit("f", "hello", "hello!")).toEqual({
    end: 5,
    file: "f",
    insert: "!",
    start: 5,
  });
  expect(diffToEdit("f", "abXXcd", "abYYcd")).toEqual({
    end: 4,
    file: "f",
    insert: "YY",
    start: 2,
  });
});

/** The `<` of the element reading `text`, followed through an edit. */
const follow = (before: string, after: string, text: string): string | null => {
  const doc = new Y.Doc();
  textOf(doc, "a.tsx").insert(0, before);
  const start = before.lastIndexOf("<", before.indexOf(`>${text}<`));

  const head = Y.createRelativePositionFromTypeIndex(textOf(doc, "a.tsx"), start, 0);
  const tail = Y.createRelativePositionFromTypeIndex(textOf(doc, "a.tsx"), start + 1, -1);

  applyTextEdits(doc, diffToEdits("a.tsx", before, after));
  expect(readText(doc, "a.tsx")).toBe(after);

  const from = Y.createAbsolutePositionFromRelativePosition(head, doc);
  const to = Y.createAbsolutePositionFromRelativePosition(tail, doc);

  return from && to && to.index === from.index + 1
    ? after.slice(from.index, after.indexOf("</", from.index))
    : null;
};

const page = (...rows: readonly string[]): string =>
  `const a = () => (\n  <div>\n${rows.map((row) => `    ${row}\n`).join("")}  </div>\n);\n`;

test("diffToEdits keeps an element's own characters through edits around it", () => {
  const two = page("<p>one</p>", "<p>two</p>");

  // A sibling arrives above, far from a change at the bottom of the file.
  expect(
    follow(
      `${two}const s = {};\n`,
      `${page("<p>one</p>", "<p>new</p>", "<p>two</p>")}const s = { x: 1 };\n`,
      "two",
    ),
  ).toBe("<p>two");

  // An attribute and a style appear; the element is still itself.
  expect(follow(two, two.replace("<p>two", "<p {...a(s.t)}>two"), "one")).toBe("<p>one");

  // The first of two look-alikes goes; the second must not take its place.
  expect(follow(two, page("<p>two</p>"), "one")).toBe(null);
  expect(follow(two, page("<p>two</p>"), "two")).toBe("<p>two");
  expect(follow(two, page("<p>one</p>"), "two")).toBe(null);
});

test("applyTextEdits lands exact offsets in one transaction", () => {
  const doc = new Y.Doc();
  textOf(doc, "a.txt").insert(0, "hello world");
  applyTextEdits(
    doc,
    [
      { end: 5, file: "a.txt", insert: "goodbye", start: 0 },
      { end: 11, file: "a.txt", insert: "there", start: 6 },
    ],
    null,
  );

  expect(readText(doc, "a.txt")).toBe("goodbye there");
});

test("the canvas round-trips through studio.json", () => {
  const doc = new Y.Doc();

  const manifest = parseManifest(
    JSON.stringify({
      artboards: [
        {
          file: "a.tsx",
          height: 400,
          id: "a",
          name: "A",
          width: 600,
          x: 1,
          y: 2,
        },
      ],
      connections: [{ from: "a", id: "c", to: "a", transition: "fade" }],
    }),
  );

  importManifest(doc, manifest);

  expect(readManifest(doc)).toEqual(manifest);
  expect(JSON.parse(exportStudioJson(doc))).toEqual({
    artboards: [
      {
        file: "a.tsx",
        height: 400,
        id: "a",
        name: "A",
        width: 600,
        x: 1,
        y: 2,
      },
    ],
    connections: [{ from: "a", id: "c", to: "a", transition: "fade" }],
  });
});

test("two concurrent canvas moves merge field by field", () => {
  const first = new Y.Doc();
  const second = new Y.Doc();

  const manifest = parseManifest(
    JSON.stringify({
      artboards: [
        { file: "a.tsx", height: 1, id: "a", name: "A", width: 1, x: 0, y: 0 },
        { file: "b.tsx", height: 1, id: "b", name: "B", width: 1, x: 0, y: 0 },
      ],
      connections: [],
    }),
  );

  importManifest(first, manifest);
  Y.applyUpdate(second, Y.encodeStateAsUpdate(first));

  // Each side moves a different artboard without seeing the other.
  move(first, "a", 10);
  move(second, "b", 20);
  Y.applyUpdate(first, Y.encodeStateAsUpdate(second));
  Y.applyUpdate(second, Y.encodeStateAsUpdate(first));

  expect(readManifest(first).artboards).toEqual(readManifest(second).artboards);
  expect(readManifest(first).artboards.find((entry) => entry.id === "a")?.x).toBe(10);
  expect(readManifest(first).artboards.find((entry) => entry.id === "b")?.x).toBe(20);
});

test("the caret survives remote edits through relative positions", () => {
  const doc = new Y.Doc();
  textOf(doc, "a.txt").insert(0, "hello world");
  const code = encodeCaret(doc, "a.txt", 5);

  expect(code).not.toBe(null);

  if (code === null) {
    throw new Error("no caret");
  }

  // Someone inserts six characters before the caret: it moves from 5 to 11,
  // still pointing between the same words.
  textOf(doc, "a.txt").insert(0, "well, ");
  expect(decodeCaret(doc, "a.txt", code, 0)).toBe(11);
});

test("a missing file or position falls back to the offset", () => {
  const doc = new Y.Doc();
  textOf(doc, "a.txt").insert(0, "hi");

  expect(encodeCaret(doc, "gone.txt", 0)).toBe(null);
  expect(encodeCaret(doc, "a.txt", 99)).toBe(null);
  expect(decodeCaret(doc, "a.txt", "e30=", 7)).toBe(7);
  expect(decodeCaret(doc, "gone.txt", "e30=", 7)).toBe(7);
});

test("state vectors diff to the missing updates", () => {
  const first = new Y.Doc();
  const second = new Y.Doc();
  textOf(first, "a.txt").insert(0, "one");
  Y.applyUpdate(second, Y.encodeStateAsUpdate(first));
  textOf(second, "a.txt").insert(3, " two");

  const vector = decodeVector(encodeUpdate(Y.encodeStateVector(first)));
  const missing = decodeUpdate(encodeDiff(second, vector));
  Y.applyUpdate(first, missing);

  expect(readText(first, "a.txt")).toBe("one two");
  expect(docFingerprint(first)).toBe(docFingerprint(second));
  expect(encodeState(first)).toBe(encodeState(second));
});

test("readFiles sees every file the document holds", () => {
  const doc = new Y.Doc();
  textOf(doc, "a.txt").insert(0, "a");
  textOf(doc, "b.txt").insert(0, "b");

  expect(readFiles(doc)).toEqual({ "a.txt": "a", "b.txt": "b" });
  expect(readText(doc, "missing")).toBe(null);
});

test("only boring relative paths reach the document", () => {
  expect(checkProjectPath("a.tsx")).toBe(null);
  expect(checkProjectPath("parts/card.tsx")).toBe(null);
  // An extension makes it an ordinary key, not the prototype itself.
  expect(checkProjectPath("prototype.ts")).toBe(null);
  expect(checkProjectPath("caf\u00E9.tsx")).toBe(null);

  // Zip-slip and friends.
  for (const hostile of [
    "../evil.ts",
    "pages/_site/../evil.ts",
    "/absolute.ts",
    "a//b.ts",
    "a/./b.ts",
    "./a.ts",
    "trailing/",
    "",
    "back\\slash.ts",
    "colon:name.ts",
    'quote".ts',
    "star*.ts",
    "angle<.ts",
    "pipe|.ts",
    "nul.ts",
    "CON",
    "aux.tsx",
    "com1/readme.md",
    "lpt9.txt",
    "trailing./x.ts",
    "trailing /x.ts",
    "__proto__/polluted.ts",
    "a/constructor/b.ts",
    "prototype",
    `a${String.fromCodePoint(0)}b.ts`,
    `a${String.fromCodePoint(0x1f)}b.ts`,
    `a${String.fromCodePoint(0x7f)}b.ts`,
    `a${String.fromCodePoint(0x20_0e)}b.ts`,
    `a${String.fromCodePoint(0x20_2e)}b.ts`,
    `a${String.fromCodePoint(0xfe_ff)}b.ts`,
    `a${String.fromCodePoint(0x20_0b)}b.ts`,
    "x".repeat(300),
  ]) {
    expect(checkProjectPath(hostile)).not.toBe(null);
  }

  // ZWJ and ZWNJ stay allowed: some scripts need them.
  expect(checkProjectPath(`a${String.fromCodePoint(0x20_0d)}b.tsx`)).toBe(null);

  // Case collisions are refused when the siblings are passed along.
  expect(checkProjectPath("Readme.md", ["readme.md"])).not.toBe(null);
  expect(checkProjectPath("readme.md", ["readme.md"])).toBe(null);
  expect(checkProjectPath("other.md", ["readme.md"])).toBe(null);
});

/** One minimal artboard for the cap probes below: id and file vary. */
const artboard = (id: string, file = "a.tsx") => ({
  file,
  height: 100,
  id,
  name: "A",
  width: 100,
  x: 0,
  y: 0,
});

test("the manifest caps count, names and geometry", () => {
  // 1,000 artboards parse; the 1,001st does not.
  const full = Array.from({ length: MAX_ARTBOARDS }, (_, index) => artboard(`a-${index}`));

  expect(() => parseManifest(JSON.stringify({ artboards: full, connections: [] }))).not.toThrow();
  expect(() =>
    parseManifest(JSON.stringify({ artboards: [...full, artboard("one-more")] })),
  ).toThrow();

  // Names, ids, files, addresses and geometry are bounded.
  for (const manifest of [
    { artboards: [artboard("x".repeat(200))] },
    {
      artboards: [{ ...artboard("a"), name: "n".repeat(300) }],
    },
    { artboards: [{ ...artboard("a"), file: "../evil.ts" }] },
    { artboards: [{ ...artboard("a"), file: "back\\slash.ts" }] },
    { artboards: [{ ...artboard("a"), path: "/../evil" }] },
    { artboards: [{ ...artboard("a"), path: "/a//b" }] },
    { artboards: [{ ...artboard("a"), x: 2_000_000 }] },
    { artboards: [{ ...artboard("a"), width: -5 }] },
    {
      artboards: [artboard("a"), artboard("b")],
      connections: [{ from: "a", id: "c", to: "b", transition: "t".repeat(300) }],
    },
  ]) {
    expect(() => parseManifest(JSON.stringify(manifest))).toThrow();
  }
});

test("display names hold any printable characters", () => {
  // The person types the name: colons, slashes, quotes and emoji pass.
  // Only paths, file names and ids keep the strict rule. The client and
  // the room share this validator, so both sides agree.
  for (const name of [
    "Poster: launch",
    "Story night/day one",
    'Say "hi" & go <there>',
    "Ærø å—❄",
  ]) {
    expect(checkName(name)).toBe(null);
  }

  // Empty, overlong and control characters refuse.
  expect(checkName("")).not.toBe(null);
  expect(checkName("n".repeat(257))).not.toBe(null);
  expect(checkName("line\nbreak")).not.toBe(null);
  expect(checkName(`del${String.fromCodePoint(127)}here`)).not.toBe(null);

  // The manifest and the client's canvas ops take them too.
  const named = {
    artboards: [{ ...artboard("a"), name: "Poster: launch" }],
    connections: [],
  };

  expect(() => parseManifest(JSON.stringify(named))).not.toThrow();

  const client = new StudioClient("", "test");

  const problem = client.submitAgentCanvasOps([
    { file: "a.tsx", height: 100, id: "a", name: "Poster: launch", op: "add", width: 100 },
  ]);

  expect(problem).toBe(null);
  expect(client.undoAgent()).toBe(true);
  expect(client.undo()).toBe(false);
});

/**
 * A socket the test drives by hand: open, message and close arrive when
 * the test dispatches them, and every send is recorded.
 */
class FakeSocket extends EventTarget {
  readonly sent: string[] = [];
  readyState = 1;
  send(data: string): void {
    this.sent.push(data);
  }
  close(): void {
    this.readyState = 3;
  }
}

const liveClient = (
  events: {
    onAuthLost?: () => void;
    onStatus?: (status: string) => void;
  } = {},
) => {
  const sockets: FakeSocket[] = [];

  const client = new StudioClient("", "test", events, {
    createWebSocket: () => {
      const socket = new FakeSocket();
      sockets.push(socket);

      // SAFETY: the test drives the socket by hand; only the listener
      // and send shapes matter, never a real connection.
      // eslint-disable-next-line anti-slop/no-chained-type-assertions -- FakeSocket is a structural stand-in for the transport surface the client uses.
      return socket as unknown as WebSocket;
    },
    heartbeatMs: 0,
    retryDelay: () => 0,
  });

  const socket = (): FakeSocket => {
    const current = sockets.at(-1);

    if (current === undefined) {
      throw new Error("no socket yet");
    }

    return current;
  };

  return { client, socket, socketCount: () => sockets.length };
};

const openSocket = (socket: FakeSocket): void => {
  socket.dispatchEvent(new Event("open"));
};

const closeSocket = (socket: FakeSocket, code: number): void => {
  socket.dispatchEvent(new CloseEvent("close", { code }));
};

test("a 4001 after a working connection fires onAuthLost once, then stays shut", () => {
  const statuses: string[] = [];
  let lost = 0;

  const { client, socket, socketCount } = liveClient({
    onAuthLost: () => {
      lost += 1;
    },
    onStatus: (status) => {
      statuses.push(status);
    },
  });

  client.connect();
  openSocket(socket());
  closeSocket(socket(), 4001);

  expect(lost).toBe(1);
  expect(statuses).toContain("closed");
  // No reconnect: the session is gone, knocking again would only fail.
  expect(socketCount()).toBe(1);
  client.close();
});

test("a 4001 before the first open never fires onAuthLost", () => {
  let lost = 0;
  const statuses: string[] = [];

  const { client, socket } = liveClient({
    onAuthLost: () => {
      lost += 1;
    },
    onStatus: (status) => {
      statuses.push(status);
    },
  });

  client.connect();
  closeSocket(socket(), 4001);

  expect(lost).toBe(0);
  expect(statuses).toContain("closed");
  client.close();
});

test("unsent edits round-trip through a stash", () => {
  const { client } = liveClient();

  expect(client.unsentUpdate()).toBe(null);

  client.seed((doc) => {
    textOf(doc, "a.txt").insert(0, "hello");
  });

  const unsent = client.unsentUpdate();

  if (unsent === null) {
    throw new Error("expected an unsent update");
  }

  const next = liveClient().client;

  expect(next.applyUnsent(unsent)).toBe(true);
  expect(next.applyUnsent("not an update")).toBe(false);
  expect(readText(next.doc, "a.txt")?.toString()).toBe("hello");
  client.close();
  next.close();
});

test("the checker still refuses text that stops parsing", () => {
  expect(() => checkArtboard("a.tsx", "export default ((")).toThrow();
  expect(() => checkArtboard("a.tsx", "export default 1")).not.toThrow();
  expect(() => checkManifestFile("{broken")).toThrow();
  expect(() => checkManifestFile(JSON.stringify({ artboards: [] }))).not.toThrow();
  expect(() => checkManifestFile(JSON.stringify({}))).not.toThrow();
  expect(() => checkManifestFile(JSON.stringify({ artboards: {} }))).toThrow();
});

/** A project with one artboard, in a client of its own. */
const studioClient = (state?: string): StudioClient => {
  const client = new StudioClient("ws://localhost/studio/live", "p1", {}, { heartbeatMs: 0 });

  if (state === undefined) {
    client.seed((doc) => {
      textOf(doc, "ui.tsx").insert(0, "export const x = 1;\n");
      textOf(doc, "pages/a.tsx").insert(
        0,
        'import { x } from "../ui.tsx";\nexport default () => x;\n',
      );
      importManifest(
        doc,
        parseManifest(
          JSON.stringify({
            artboards: [
              {
                file: "pages/a.tsx",
                height: 100,
                id: "a",
                name: "A",
                path: "/",
                width: 100,
                x: 0,
                y: 0,
              },
              { file: "pages/a.tsx", height: 100, id: "a2", name: "A2", width: 100, x: 200, y: 0 },
            ],
            connections: [{ from: "a", id: "c", to: "a2", transition: "fade" }],
          }),
        ),
      );
    });
  } else {
    Y.applyUpdate(client.doc, decodeUpdate(state));
  }

  return client;
};

const board = (id: string, file: string) => ({
  artboard: { file, height: 100, id, name: id, width: 100, x: 0, y: 0 },
  source: "export default () => null;\n",
});

const artboardOf = (client: StudioClient, id: string) =>
  readManifest(client.doc).artboards.find((entry) => entry.id === id);

test("set makes an artboard a page or a video, never both", () => {
  const client = studioClient();

  expect(client.submitCanvasOps([{ duration: 2000, id: "a", op: "set" }])).toBe(null);
  expect(artboardOf(client, "a")).toMatchObject({ duration: 2000 });
  expect(artboardOf(client, "a")?.path).toBeUndefined();

  expect(client.submitCanvasOps([{ id: "a", op: "set", path: "/a" }])).toBe(null);
  expect(artboardOf(client, "a")).toMatchObject({ path: "/a" });
  expect(artboardOf(client, "a")?.duration).toBeUndefined();

  expect(client.submitCanvasOps([{ id: "a", op: "set", path: null }])).toBe(null);
  expect(artboardOf(client, "a")?.path).toBeUndefined();

  for (const bad of [
    { duration: 1, path: "/b" },
    { path: "../x" },
    { duration: -1 },
    { duration: Number.NaN },
    {},
  ]) {
    expect(client.submitCanvasOps([{ id: "a", op: "set", ...bad }])).toContain("canvas set");
  }
});

test("adding an artboard with its file undoes in one step", () => {
  const client = studioClient();
  client.submitCanvasOps([{ id: "a", op: "move", x: 5, y: 5 }]);

  expect(client.addArtboard(board("new", "pages/new.tsx"))).toBe(null);
  expect(client.view.has("pages/new.tsx")).toBe(true);

  client.undo();

  expect(client.view.has("pages/new.tsx")).toBe(false);
  expect(artboardOf(client, "new")).toBeUndefined();
  expect(artboardOf(client, "a")).toMatchObject({ x: 5 });

  client.redo();
  expect(artboardOf(client, "new")).toBeDefined();
  expect(client.view.get("pages/new.tsx")).toContain("export default");
});

test("a refused artboard or file leaves nothing behind", () => {
  const client = studioClient();
  const before = docFingerprint(client.doc);

  expect(client.addArtboard(board("a", "pages/new.tsx"))).toContain("already on the canvas");
  expect(client.addArtboard(board("new", "pages/a.tsx"))).toContain("already exists");
  expect(client.addArtboard(board("new", "../new.tsx"))).toContain("not a path");
  expect(client.createFile("UI.tsx", "x")).toContain("only in case");
  expect(client.removeFile("ui.tsx")).toContain("still used by pages/a.tsx");
  expect(client.removeFile("pages/a.tsx")).toContain("still used by the artboard");
  expect(client.removeFile("gone.tsx")).toContain("no file");
  expect(docFingerprint(client.doc)).toBe(before);
});

test("removing an artboard takes its file only when nothing else uses it", () => {
  const client = studioClient();

  expect(client.removeArtboard("a")).toBe(null);
  expect(client.view.has("pages/a.tsx")).toBe(true);
  expect(readManifest(client.doc).connections).toEqual([]);

  expect(client.removeArtboard("a2")).toBe(null);
  expect(client.view.has("pages/a.tsx")).toBe(false);
  expect(client.view.has("ui.tsx")).toBe(true);

  client.undo();
  expect(client.view.has("pages/a.tsx")).toBe(true);
  expect(artboardOf(client, "a2")).toBeDefined();
});

test("two people adding artboards at once both keep theirs", () => {
  const first = studioClient();
  const second = studioClient(encodeState(first.doc));

  expect(first.addArtboard(board("one", "pages/one.tsx"))).toBe(null);
  expect(second.addArtboard(board("two", "pages/two.tsx"))).toBe(null);

  Y.applyUpdate(first.doc, Y.encodeStateAsUpdate(second.doc));
  Y.applyUpdate(second.doc, Y.encodeStateAsUpdate(first.doc));

  expect(docFingerprint(first.doc)).toBe(docFingerprint(second.doc));
  expect(
    readManifest(first.doc)
      .artboards.map((entry) => entry.id)
      .toSorted(),
  ).toEqual(["a", "a2", "one", "two"]);
  expect(first.view.has("pages/two.tsx")).toBe(true);

  first.undo();
  expect(artboardOf(first, "one")).toBeUndefined();
  expect(artboardOf(first, "two")).toBeDefined();
});
