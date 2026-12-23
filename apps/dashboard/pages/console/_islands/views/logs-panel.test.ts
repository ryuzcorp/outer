// Adoption rules for the shell's logs poll: a failed first load must
// surface its message (not hang on the skeleton), a failure over shown
// lines keeps the lines, and user-owned loads are never overridden.
import { describe, expect, test } from "vite-plus/test";

import { adoptLogsPanel, type LogsPanelState } from "./logs-panel.ts";

const idle: LogsPanelState = { lines: null, synced: null, error: null, busy: false };

describe("adoptLogsPanel", () => {
  test("a failed first load surfaces its message and stops the spinner", () => {
    const next = adoptLogsPanel(idle, { kind: "error", message: "could not load" }, false);
    expect(next.error).toBe("could not load");
    expect(next.busy).toBe(false);
    expect(next.lines).toBeNull();
  });

  test("a failure over shown lines keeps the lines and sets no error", () => {
    const lines = [{ seq: 1, ts: 0, stream: "stdout", line: "ok" }];
    const prev: LogsPanelState = { lines, synced: lines, error: null, busy: false };
    const next = adoptLogsPanel(prev, { kind: "error", message: "could not load" }, false);
    expect(next).toBe(prev);
  });

  test("a recovered poll adopts the fresh lines", () => {
    const lines = [{ seq: 2, ts: 0, stream: "stdout", line: "back" }];
    const next = adoptLogsPanel(idle, { kind: "ready", value: lines }, false);
    expect(next.lines).toBe(lines);
    expect(next.busy).toBe(false);
  });

  test("the same ready value twice does not churn", () => {
    const lines = [{ seq: 1, ts: 0, stream: "stdout", line: "ok" }];
    const prev: LogsPanelState = { lines, synced: lines, error: null, busy: false };
    expect(adoptLogsPanel(prev, { kind: "ready", value: lines }, false)).toBe(prev);
  });

  test("user-owned loads are never overridden by the shell poll", () => {
    const failed = adoptLogsPanel(idle, { kind: "error", message: "nope" }, true);
    expect(failed).toBe(idle);
    const lines = [{ seq: 1, ts: 0, stream: "stdout", line: "ok" }];
    const recovered = adoptLogsPanel(idle, { kind: "ready", value: lines }, true);
    expect(recovered).toBe(idle);
  });

  test("loading with nothing shown spins", () => {
    expect(adoptLogsPanel(idle, { kind: "loading" }, false).busy).toBe(true);
  });
});
