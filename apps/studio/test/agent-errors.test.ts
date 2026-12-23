/**
 * The agent operations without a worker: program mistakes answer 200
 * with the signature and the reason, an unknown project answers
 * unknown, and anything unexpected (D1 down, the room gone) rejects so
 * the route can answer 503 with the same key safe to retry.
 */
import { expect, test } from "vite-plus/test";

import type { AgentNet } from "../server/agent.ts";
import { handleAgent } from "../server/agent.ts";

const failing = (failure: Error): AgentNet => ({
  createFile: () => Promise.reject(failure),
  createProject: () => Promise.reject(failure),
  editCanvas: () => Promise.reject(failure),
  editText: () => Promise.reject(failure),
  listProjects: () => Promise.reject(failure),
  shot: () => Promise.reject(failure),
  state: () => Promise.reject(failure),
});

test("an unexpected failure rejects instead of answering", async () => {
  const net = failing(new Error("D1_ERROR: the database is gone"));

  await expect(handleAgent(net, "read", ["p000000000000001", "a.tsx"], "k")).rejects.toThrow(
    "D1_ERROR",
  );
  await expect(handleAgent(net, "projects", [], "k")).rejects.toThrow("D1_ERROR");
  await expect(
    handleAgent(net, "update", ["p000000000000001", [{ id: "a", op: "move", x: 1, y: 1 }]], "k"),
  ).rejects.toThrow("D1_ERROR");
});

test("an unknown project answers unknown, wherever it surfaces", async () => {
  const net = failing(new Error("unknown project p000000000000001"));

  expect(await handleAgent(net, "read", ["p000000000000001", "a.tsx"], "k")).toEqual({
    error: "unknown project p000000000000001",
  });
  expect(await handleAgent(net, "canvas", ["p000000000000001"], "k")).toEqual({
    error: "unknown project p000000000000001",
  });
});

test("program mistakes name the signature", async () => {
  const net = failing(new Error("must not be reached"));

  expect(await handleAgent(net, "read", ["only-project"], "k")).toEqual({
    error: "studio.read takes (project, file): Missing key at [1]",
  });
  expect(await handleAgent(net, "edit", ["p", "f", "old"], "k")).toEqual({
    error: "studio.edit takes (project, file, old, new): Missing key at [3]",
  });
});
