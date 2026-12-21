// The Export card's "live version" is the newest *successful* deploy —
// the default the download button fetches and the picker labels "live".
// A failed head deploy must not move the default (or the label) onto a
// broken tree.
import { describe, expect, test } from "vite-plus/test";

import { liveDeploySha, mergeActionsPoll, type ConsoleDeploy } from "./api.ts";
import type { ActionEntry, ActionsPage } from "./api.ts";

function row(id: string): ActionEntry {
  return {
    id,
    at: 0,
    tool: "commit",
    summary: id,
    outcome: "ok",
    error_code: null,
    duration_ms: 10,
    by: "Console",
  };
}

function page(ids: string[], next: string | null): ActionsPage {
  return { actions: ids.map(row), next };
}

function deploy(sha: string, status: string): ConsoleDeploy {
  return {
    deploy_id: `deploy-${sha}`,
    sha,
    status,
    findings_count: 0,
    created_at: 0,
  };
}

describe("liveDeploySha", () => {
  test("skips a failed head deploy for the newest success", () => {
    expect(
      liveDeploySha([deploy("bad", "failed"), deploy("good", "success"), deploy("old", "success")]),
    ).toBe("good");
  });

  test("null when nothing succeeded yet", () => {
    expect(liveDeploySha([deploy("a", "failed"), deploy("b", "blocked")])).toBeNull();
  });

  test("null when there are no deploys", () => {
    expect(liveDeploySha([])).toBeNull();
  });
});

describe("mergeActionsPoll", () => {
  test("first poll with no history lands as-is", () => {
    expect(mergeActionsPoll({ actions: [], next: null }, page(["a"], "c1"))).toEqual({
      actions: [row("a")],
      next: "c1",
    });
  });

  test("a quiet poll with no news changes nothing", () => {
    const existing = { actions: [row("a"), row("b")], next: "c1" };
    expect(mergeActionsPoll(existing, page(["a", "b"], "c1"))).toEqual({
      actions: [row("a"), row("b")],
      next: "c1",
    });
  });

  test("new rows prepend, appended older rows survive the poll", () => {
    const existing = { actions: [row("a"), row("b"), row("c")], next: "c-old" };
    expect(mergeActionsPoll(existing, page(["n", "a"], "c-new"))).toEqual({
      actions: [row("n"), row("a"), row("b"), row("c")],
      next: "c-old",
    });
  });

  test("fresh cursor wins when nothing older is kept", () => {
    const existing = { actions: [row("a")], next: "c-old" };
    expect(mergeActionsPoll(existing, page(["b", "a"], "c-new"))).toEqual({
      actions: [row("b"), row("a")],
      next: "c-new",
    });
  });
});
