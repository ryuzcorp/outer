import { readFile } from "node:fs/promises";
/**
 * Which pattern re-renders one child only. A blank page imports the real
 * ilha build over HTTP; pattern A reads one map atom in the parent and
 * passes plain values (plus an inline callback, like the canvas does),
 * pattern B reads only the id list in the parent while each child reads
 * its own atom. One entry changes; the test counts child renders.
 *
 * The page program runs from a string, so the bundler cannot rewrite its
 * dynamic import into a server-only loader. The settles wait on ilha's own
 * scheduled renders, which no fake clock can drive.
 */
import type { IncomingMessage, ServerResponse } from "node:http";
import http from "node:http";
import path from "node:path";

import { chromium } from "playwright";
import type { Browser } from "playwright";
import { afterAll, beforeAll, expect, test } from "vite-plus/test";

const ilhaDist = path.join(import.meta.dirname, "..", "..", "..", "node_modules", "ilha", "dist");

const effectDist = path.join(import.meta.dirname, "..", "node_modules", "effect", "dist");

const serveRoot = (raw: string): string | null => {
  if (raw.startsWith("/ilha/")) {
    return ilhaDist;
  }

  if (raw.startsWith("/effect/")) {
    return effectDist;
  }

  return null;
};

const handle = async (request: IncomingMessage, response: ServerResponse): Promise<void> => {
  const raw = request.url?.split("?")[0] ?? "";
  const root = serveRoot(raw);

  if (root === null) {
    response.writeHead(403);
    response.end();

    return;
  }

  const file = path.normalize(path.join(root, raw.slice(raw.indexOf("/", 1) + 1)));

  if (!file.startsWith(root)) {
    response.writeHead(403);
    response.end();

    return;
  }

  // Bare specifiers arrive without an extension; the dist files are .js.
  const withExtension = file.endsWith(".js") ? file : `${file}.js`;

  try {
    const body = await readFile(withExtension);
    response.writeHead(200, {
      "access-control-allow-origin": "*",
      "content-type": "text/javascript",
    });
    response.end(body);
  } catch {
    response.writeHead(404);
    response.end();
  }
};

let server: http.Server;
let base = "";
let browser: Browser;

beforeAll(async () => {
  server = http.createServer((request, response) => {
    handle(request, response).catch(() => {
      response.writeHead(500);
      response.end();
    });
  });
  const gate = Promise.withResolvers<undefined>();
  server.listen(0, () => gate.resolve(undefined));
  await gate.promise;
  const address = server.address();

  // SAFETY: a TCP server bound with .listen reports an object address; the
  // string form only happens for pipe servers, which this test never opens.
  const port = (address as { port: number } | null)?.port;

  if (!port) {
    throw new Error("the probe server has no port");
  }

  base = `http://localhost:${String(port)}`;
  browser = await chromium.launch();
}, 60_000);

afterAll(async () => {
  await browser?.close();
  server?.close();
});

/** Thirty lines proving which pattern re-renders one child only. */
const PROGRAM = [
  `const ilha = await import("__BASE__/ilha/index.js");`,
  `const { atom, h, mount, untrack } = ilha;`,
  `const rest = async () => { await new Promise((d) => setTimeout(d, 50)); };`,
  `const show = async (host, view) => {`,
  `  document.body.append(host);`,
  `  const stop = mount(host, view);`,
  `  await rest();`,
  `  return () => { stop(); host.remove(); };`,
  `};`,
  `const mapRenders = [0, 0, 0];`,
  `const stashA = { set: (_next) => {} };`,
  `const ChildA = (p) => { mapRenders[p.i] += 1; return h("span", null, p.v); };`,
  `const ParentA = () => {`,
  `  const map = atom({ 0: "a", 1: "b", 2: "c" });`,
  `  stashA.set = (next) => map.set(next);`,
  `  const seen = map();`,
  `  return h("div", null, ...[0, 1, 2].map((i) => h(ChildA, { i, key: i, onPick: () => {}, v: seen[i] })));`,
  `};`,
  `const hideA = await show(document.createElement("div"), ParentA);`,
  `stashA.set({ 0: "a", 1: "B", 2: "c" });`,
  `await rest();`,
  `hideA();`,
  `const ownRenders = [0, 0, 0];`,
  `const writers = new Map();`,
  `const ChildB = (p) => {`,
  `  const cell = atom(p.seed);`,
  `  writers.set(p.i, (v) => cell.set(v));`,
  `  ownRenders[p.i] += 1;`,
  `  return h("span", null, cell());`,
  `};`,
  `const ParentB = () => {`,
  `  const ids = atom([0, 1, 2]);`,
  `  return h("div", null, ...untrack(() => ids()).map((i) => h(ChildB, { i, key: i, seed: ["a", "b", "c"][i] })));`,
  `};`,
  `const hideB = await show(document.createElement("div"), ParentB);`,
  `writers.get(1)("B");`,
  `await rest();`,
  `hideB();`,
  `return { mapRenders, ownRenders };`,
];

test("per-child atoms re-render one child; a parent map re-renders all", async () => {
  const page = await browser.newPage();
  await page.setContent(
    `<script type="importmap">{"imports":{"effect/":"${base}/effect/","effect":"${base}/effect/Effect.js"}}</script>`,
  );

  const counts = await page.evaluate<{
    mapRenders: number[];
    ownRenders: number[];
  }>(`(async () => { ${PROGRAM.join("\n").replaceAll("__BASE__", base)} })()`);

  await page.close();

  // The map lives in the parent, so one entry's change re-renders the
  // parent and every child (the inline callback alone breaks prop equality).
  expect(counts.mapRenders).toEqual([2, 2, 2]);
  // Each child reads its own atom; the parent never subscribes to cells.
  expect(counts.ownRenders).toEqual([1, 2, 1]);
}, 60_000);
