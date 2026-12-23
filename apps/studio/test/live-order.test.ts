import { LiveError, decodeUpdate, docFingerprint } from "areia/live";
import { expect, test } from "vite-plus/test";
import * as Y from "yjs";

import { StudioClient } from "../server/live/client.ts";
import { MemoryStore } from "../server/live/memory-store.ts";
import { LivePool } from "../server/live/pool.ts";
import { Sim, installFakes, runChaosSeed } from "./live-chaos-harness.ts";

/**
 * The order proof: random typing, deleting and pasting by 2-3 clients,
 * random agent edits, and at every possible point lost messages, duplicated
 * messages, delayed (reordered) messages, disconnects, server restarts and
 * mid-run compaction. Invariants at the end: all copies hold the same
 * document, each client's own insertions keep their typed order, and
 * nothing outside a deleted range disappears.
 *
 * Yjs updates are idempotent and commutative, so the network cannot
 * scramble: the seeds prove the room's plumbing keeps that promise.
 */

const runSeed = async (seed: number): Promise<void> => {
  try {
    await runChaosSeed(StudioClient, seed);
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error);
    throw new Error(`chaos seed ${seed}: ${detail}`, { cause: error });
  }
};

const failBatch = async (first: number, count: number, seed: number = first): Promise<void> => {
  if (seed >= first + count) {
    return;
  }

  try {
    await runSeed(seed);
  } catch (error) {
    const detail = error instanceof Error ? error.message : String(error);
    console.log(`CHAOS FAIL seed ${seed}: ${detail}`);
    throw error;
  }

  await failBatch(first, count, seed + 1);
};

test("chaos batch 0 (seeds 1-200)", async () => {
  await failBatch(1, 200);
}, 120_000);

test("chaos batch 1 (seeds 201-400)", async () => {
  await failBatch(201, 200);
}, 120_000);

test("chaos batch 2 (seeds 401-600)", async () => {
  await failBatch(401, 200);
}, 120_000);

test("chaos batch 3 (seeds 601-800)", async () => {
  await failBatch(601, 200);
}, 120_000);

test("chaos batch 4 (seeds 801-1000)", async () => {
  await failBatch(801, 200);
}, 120_000);

test("chaos batch 5 (seeds 1001-1200)", async () => {
  await failBatch(1001, 200);
}, 120_000);

test("chaos batch 6 (seeds 1201-1400)", async () => {
  await failBatch(1201, 200);
}, 120_000);

test("chaos batch 7 (seeds 1401-1600)", async () => {
  await failBatch(1401, 200);
}, 120_000);

test("chaos batch 8 (seeds 1601-1800)", async () => {
  await failBatch(1601, 200);
}, 120_000);

test("chaos batch 9 (seeds 1801-2000)", async () => {
  await failBatch(1801, 200);
}, 120_000);

test("chaos keeps the old failure seeds green", async () => {
  await runSeed(10);
  await runSeed(13);
  await runSeed(45);
  await runSeed(46);
  await runSeed(51);
  await runSeed(91);
}, 60_000);

test("undo reverts the person's typing and nothing else", async () => {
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
    await sim.pool.agentCreate("chaos", {
      file: "doc.txt",
      key: "undo-seed",
      text: "agent line\n",
    });

    const first = new StudioClient(
      "ws://sim",
      "c0",
      "token",
      "a",
      {},
      { heartbeatMs: 0, retryDelay: () => 0 },
    );

    const second = new StudioClient(
      "ws://sim",
      "c1",
      "token",
      "b",
      {},
      { heartbeatMs: 0, retryDelay: () => 0 },
    );

    first.connect();
    second.connect();
    await sim.pump(6);

    // The person types, then undoes: their typing goes, the agent line stays.
    await first.submitEdits([{ end: 0, file: "doc.txt", insert: "person line\n", start: 0 }]);
    await sim.pump(6);
    expect(await sim.serverText("doc.txt")).toContain("person line");
    expect(first.undo()).toBe(true);
    await sim.pump(6);
    const afterUndo = await sim.serverText("doc.txt");
    expect(afterUndo).not.toContain("person line");
    expect(afterUndo).toContain("agent line");

    // The agent appends, the person undoes the agent: only that goes.
    // The pool alone does not reach the browsers: the room's half of an
    // agent call broadcasts the adopted update with the agent origin, so
    // the clients track it for undoAgent.
    const adopted = await sim.pool.agentText("chaos", {
      file: "doc.txt",
      key: "undo-agent",
      next: "agent two\n",
      old: "",
    });

    sim.agentSend(adopted);

    await sim.pump(6);
    expect(await sim.serverText("doc.txt")).toContain("agent two");
    expect(first.undoAgent()).toBe(true);
    await sim.pump(6);
    const afterAgentUndo = await sim.serverText("doc.txt");
    expect(afterAgentUndo).not.toContain("agent two");
    expect(afterAgentUndo).toContain("agent line");

    first.close();
    second.close();
  } finally {
    restore();
  }
}, 30_000);

test("a malformed update throws and the document stands", async () => {
  const backing = new MemoryStore();
  const pool = new LivePool((name) => backing.fork(name));
  await pool.agentCreate("bad", {
    file: "a.txt",
    key: "seed",
    text: "hello",
  });
  const badProject = await pool.project("bad");
  const before = badProject.fingerprint();

  // The pool serializes turns per project, so the three refused updates
  // may fly together: each throws and none touches the document.
  const threw = await Promise.all(
    ["!!!", "aGVsbG8=", ""].map(async (code) => {
      try {
        await pool.apply("bad", code);
      } catch (error) {
        return error instanceof LiveError;
      }

      return false;
    }),
  );

  expect(threw).toEqual([true, true, true]);

  const badAfter = await pool.project("bad");

  expect(badAfter.fingerprint()).toBe(before);
}, 30_000);

test("concurrent inserts at one point keep both, on every copy", () => {
  // The known character-merge limit: two replacements of the same value at
  // the same moment keep both inserts. Whatever the order, every copy
  // lands on the same text.
  const first = new Y.Doc();
  const second = new Y.Doc();
  first.getText("t").insert(0, "10px");
  second.getText("t").insert(0, "12px");
  Y.applyUpdate(first, Y.encodeStateAsUpdate(second));
  Y.applyUpdate(second, Y.encodeStateAsUpdate(first));

  expect(first.getText("t").toString()).toBe(second.getText("t").toString());
  expect(first.getText("t").toString()).toContain("10px");
  expect(first.getText("t").toString()).toContain("12px");
  expect(docFingerprint(first)).toBe(docFingerprint(second));
  expect(decodeUpdate("aGVsbG8=").length).toBe(5);
}, 30_000);
