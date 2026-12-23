// Shell-panel adoption for the Logs view: the shell owns fetching until
// the user takes over (filter, pagination or follow), so the view adopts
// what the shell's poll lands. A failed poll must surface its message —
// the real API answers 503 when the log backend is down, and a failure
// the view never adopts reads as an endless skeleton. A quiet failure
// over already-shown lines keeps the lines (the shell means "stale",
// not "gone"). User-owned loads (dirty) are never adopted.
import type { LogLine } from "../api.ts";
import type { Panel } from "../common.tsx";

export interface LogsPanelState {
  lines: LogLine[] | null;
  synced: LogLine[] | null;
  error: string | null;
  busy: boolean;
}

export function adoptLogsPanel(
  prev: LogsPanelState,
  panel: Panel<LogLine[]>,
  dirty: boolean,
): LogsPanelState {
  if (dirty) {
    return prev;
  }
  if (panel.kind === "ready" && prev.synced !== panel.value) {
    return { lines: panel.value, synced: panel.value, error: prev.error, busy: false };
  }
  if (panel.kind === "error" && prev.lines === null && prev.error === null) {
    return { ...prev, error: panel.message, busy: false };
  }
  if (panel.kind === "loading" && prev.lines === null) {
    return { ...prev, busy: true };
  }
  return prev;
}
