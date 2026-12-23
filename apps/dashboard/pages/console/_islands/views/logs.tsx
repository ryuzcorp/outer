// Console Logs view: server-side search, stream/level/time filters,
// backwards pagination, wrap toggle, per-line copy, jump-to-issue, and a
// Follow live tail over SSE.
//
// Follow stops when the tab hides (the EventSource closes, so the server
// ends the stream) and reconnects with backoff on drops; the stream is
// same-origin, inside the console CSP's `connect-src 'self'`.
import * as stylex from "@stylexjs/stylex";
import { atom, watch } from "ilha";
import type { View } from "ilha";

import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import { button } from "coatx/button";
import { card, cardContent } from "coatx/card";
import { fieldLabel } from "coatx/field";
import { input } from "coatx/input";
import { label } from "coatx/label";
import { nativeSelect, nativeSelectIcon, nativeSelectWrapper } from "coatx/native-select";
import { switchRoot, switchThumb } from "coatx/switch";
import { x, ui } from "../ui.stylex.ts";
import { action, followLogs, type LogsPage, type QueryLogsInput } from "../actions/observe.ts";
import { adoptLogsPanel } from "./logs-panel.ts";
import { CopyButton, type Panel } from "../common.tsx";
import { when, type LogLine } from "../api.ts";
import { ChevronDownIcon, LogsIcon } from "../icons.tsx";
import { EmptyState, Err, Loading } from "../views.tsx";

const PAGE_SIZE = 100;
const MAX_KEPT = 1000;

const s = stylex.create({
  filterRow: {
    display: "flex",
    minWidth: 0,
    flexDirection: "column",
    gap: "0.5rem",
    "@media (min-width: 1024px)": { flexDirection: "row" },
  },
  filterGroup: {
    display: "flex",
    minWidth: 0,
    flex: "1 1 auto",
    flexDirection: "column",
    gap: "0.5rem",
    "@media (min-width: 640px)": { flexDirection: "row", alignItems: "flex-end" },
  },
  logCode: { minWidth: 0, flex: "1 1 auto" },
});

function FilterSelect({
  id,
  labelText,
  title,
  value,
  onPick,
  children,
}: {
  id: string;
  labelText: string;
  title?: string;
  value: string;
  onPick: (value: string) => void;
  children: View;
}) {
  return (
    <label class={`${fieldLabel()} ${x(ui.minW0, ui.flex1)}`} for={id} title={title}>
      {labelText}
      <span class={nativeSelectWrapper()}>
        <select
          id={id}
          class={nativeSelect()}
          value={value}
          onchange={(e: Event) => {
            onPick((e.target as HTMLSelectElement).value);
          }}
        >
          {children}
        </select>
        <span class={nativeSelectIcon()} aria-hidden="true">
          <ChevronDownIcon />
        </span>
      </span>
    </label>
  );
}

export function LogsView({
  slug,
  panel,
  onRetry,
  onJumpToIssue,
}: {
  slug: string;
  panel: Panel<LogLine[]>;
  onRetry: () => void;
  onJumpToIssue: (fingerprint: string) => void;
}) {
  const lines = atom<LogLine[] | null>(panel.kind === "ready" ? panel.value : null);
  const synced = atom<LogLine[] | null>(panel.kind === "ready" ? panel.value : null);
  const dirty = atom(false);
  const busy = atom(panel.kind === "loading");
  const error = atom<string | null>(panel.kind === "error" ? panel.message : null);
  const hasMore = atom(panel.kind === "ready" && panel.value.length >= PAGE_SIZE);
  const following = atom(false);
  const followNote = atom<string | null>(null);
  // Follow sessions are keyed: the generation drops lines from a
  // superseded stream (rapid Follow/Stop/Follow, reconnect races), and
  // the slug stops a stream that outlived its app (the shell reuses one
  // LogsView across apps, so an old tail must never feed the new view).
  const followGen = atom(0);
  const followSlug = atom<string | null>(null);
  const wrap = atom(true);
  const q = atom("");
  const stream = atom("");
  const level = atom("");
  const range = atom("all");

  // Adopt the shell's quiet poll until the user takes over (filter,
  // pagination or follow): the view owns fetching after that. A failed
  // poll adopts its message — the API 503s when the backend is down, and
  // ignoring the error would hang the view on its skeleton.
  const adopted = adoptLogsPanel(
    { lines: lines(), synced: synced(), error: error(), busy: busy() },
    panel,
    dirty(),
  );
  if (adopted.lines !== lines()) {
    lines.set(adopted.lines);
  }
  if (adopted.synced !== synced()) {
    synced.set(adopted.synced);
    hasMore.set((adopted.lines ?? []).length >= PAGE_SIZE);
  }
  if (adopted.error !== error()) {
    error.set(adopted.error);
  }
  if (adopted.busy !== busy()) {
    busy.set(adopted.busy);
  }
  // The shell reuses one LogsView across apps: a follow started for
  // another app stops here instead of feeding its tail into this view.
  if (following() && followSlug() !== null && followSlug() !== slug) {
    stopFollow("Switched app; follow stopped.");
  }

  let ctrl: AbortController | null = null;
  function stopFollow(note: string | null = null): void {
    ctrl?.abort();
    ctrl = null;
    if (following()) {
      following.set(false);
    }
    followNote.set(note);
  }
  function startFollow(): void {
    stopFollow();
    const tail = lines() ?? [];
    const since = tail.length > 0 ? tail[tail.length - 1].seq : null;
    const next = new AbortController();
    ctrl = next;
    const my = followGen() + 1;
    followGen.set(my);
    followSlug.set(slug);
    following.set(true);
    followNote.set(null);
    followLogs(
      slug,
      {
        q: q() || undefined,
        stream: stream() || undefined,
        level: level() || undefined,
        ...rangeFrom(range()),
      },
      since,
      (fresh: LogLine[]) => {
        if (followGen() !== my) {
          return;
        }
        const merged = [...(lines() ?? []), ...fresh].slice(-MAX_KEPT);
        lines.set(merged);
        followNote.set(null);
        const list = document.getElementById("log-list");
        if (list) {
          list.scrollTop = list.scrollHeight;
        }
      },
      (message: string) => {
        if (followGen() !== my) {
          return;
        }
        followNote.set(message);
      },
      next.signal,
    );
  }

  // Follow ends with the tab: hidden stops the stream (which ends it
  // server-side), visible restarts it when follow is still on. Unmount
  // stops it for good.
  watch.once(() => {
    const onVisibility = () => {
      if (document.hidden) {
        ctrl?.abort();
        ctrl = null;
      } else if (following() && !ctrl) {
        startFollow();
      }
    };
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      stopFollow();
    };
  });

  function rangeFrom(value: string): { from?: number } {
    if (value === "1h") {
      return { from: Date.now() - 3_600_000 };
    }
    if (value === "24h") {
      return { from: Date.now() - 86_400_000 };
    }
    return {};
  }

  async function load(input: QueryLogsInput, append: "replace" | "older"): Promise<void> {
    busy.set(true);
    error.set(null);
    try {
      const page = await action<QueryLogsInput, LogsPage>("query_logs").run(input);
      if (append === "replace") {
        lines.set(page.lines);
      } else {
        lines.set([...page.lines, ...(lines() ?? [])]);
      }
      hasMore.set(page.lines.length >= (input.limit ?? PAGE_SIZE));
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  function currentFilter(): QueryLogsInput {
    return {
      slug,
      q: q() || undefined,
      stream: stream() || undefined,
      level: level() || undefined,
      ...rangeFrom(range()),
      limit: PAGE_SIZE,
    };
  }

  function applyFilters(): void {
    dirty.set(true);
    stopFollow();
    void load(currentFilter(), "replace");
  }

  function loadOlder(): void {
    const shown = lines() ?? [];
    if (shown.length === 0) {
      return;
    }
    const oldest = shown[0].seq;
    dirty.set(true);
    stopFollow();
    void load({ ...currentFilter(), before: oldest }, "older");
  }

  function refresh(): void {
    dirty.set(true);
    if (following()) {
      startFollow();
      return;
    }
    void load(currentFilter(), "replace");
  }

  if (busy() && lines() === null) {
    return <Loading label="Loading logs" />;
  }
  if (error() && lines() === null) {
    return <Err message={error() as string} onRetry={onRetry} />;
  }
  const shown = lines() ?? [];
  return (
    <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Log filters">
        <div class={`${cardContent()} ${x(ui.minW0, ui.gap3)}`}>
          <div class={x(s.filterRow)}>
            <label
              class={`${fieldLabel()} ${x(ui.minW0, ui.flex1)}`}
              for="log-search"
              title="Substring match, case-insensitive"
            >
              Search
              <input
                type="search"
                id="log-search"
                class={`${input()} ${x(ui.minW0, ui.wFull)}`}
                placeholder="e.g. disk full"
                maxlength="200"
                value={q()}
                oninput={(e: Event) => q.set((e.target as HTMLInputElement).value)}
                onkeydown={(e: KeyboardEvent) => {
                  if (e.key === "Enter") {
                    applyFilters();
                  }
                }}
              />
            </label>
            <div class={x(s.filterGroup)}>
              <FilterSelect
                id="log-stream"
                labelText="Stream"
                value={stream()}
                onPick={(value) => {
                  stream.set(value);
                  applyFilters();
                }}
              >
                <option value="">stdout + stderr</option>
                <option value="stdout">stdout</option>
                <option value="stderr">stderr</option>
              </FilterSelect>
              <FilterSelect
                id="log-level"
                labelText="Level"
                value={level()}
                onPick={(value) => {
                  level.set(value);
                  applyFilters();
                }}
              >
                <option value="">all levels</option>
                <option value="error">error</option>
                <option value="warn">warn</option>
                <option value="info">info</option>
              </FilterSelect>
              <FilterSelect
                id="log-range"
                labelText="Time"
                value={range()}
                onPick={(value) => {
                  range.set(value);
                  applyFilters();
                }}
              >
                <option value="all">all retained</option>
                <option value="1h">last hour</option>
                <option value="24h">last 24 hours</option>
              </FilterSelect>
            </div>
          </div>
          <div class={x(ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.minW0)}>
            <button
              type="button"
              class={button({ variant: "secondary", size: "sm" })}
              disabled={busy()}
              onclick={applyFilters}
            >
              Search
            </button>
            <button
              type="button"
              class={button({ size: "sm" })}
              disabled={busy()}
              onclick={refresh}
            >
              Refresh
            </button>
            <button
              type="button"
              class={button({ variant: following() ? "destructive" : "secondary", size: "sm" })}
              onclick={() => {
                dirty.set(true);
                if (following()) {
                  stopFollow();
                } else {
                  startFollow();
                }
              }}
            >
              {following() ? "Stop follow" : "Follow"}
            </button>
            <span class={`${label()} ${x(ui.shrink0)}`}>
              <Switch
                aria-label="Wrap long lines"
                checked={wrap()}
                onCheckedChange={(value) => wrap.set(value === true)}
                class={(state) => switchRoot({ checked: state.checked })}
              >
                <SwitchThumb class={(state) => switchThumb({ checked: state.checked })} />
              </Switch>
              Wrap
            </span>
            <span
              class={x(ui.minW0, ui.flex1, ui.truncate, ui.textXs, ui.opacity60)}
              title={`${shown.length.toLocaleString()} lines shown`}
            >
              {shown.length.toLocaleString()} lines shown
              {following() ? " · live" : ""}
            </span>
          </div>
          {error() && (
            <p class={x(ui.minW0, ui.breakWords, ui.textSm, ui.dangerText)} role="alert">
              {error()}
            </p>
          )}
          {followNote() && (
            <p class={x(ui.minW0, ui.breakWords, ui.textXs, ui.opacity60)} role="status">
              {followNote()}
            </p>
          )}
        </div>
      </section>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Logs">
        <div class={`${cardContent()} ${x(ui.minW0)}`}>
          {shown.length === 0 ? (
            <EmptyState plain icon={<LogsIcon />} title="No log lines match">
              Lines your app writes will show up here.
            </EmptyState>
          ) : (
            <ol id="log-list" class={wrap() ? undefined : x(ui.whitespaceNowrap)}>
              {shown.map((entry) => (
                <li key={entry.seq} class={x(ui.logLine)} title={when(entry.ts)}>
                  <span class={x(ui.shrink0)} aria-hidden="true">
                    {entry.stream === "stderr" ? "!" : ">"}
                  </span>
                  <code
                    class={x(s.logCode, wrap() ? ui.whitespacePreWrap : ui.whitespacePre)}
                    title={entry.mapped ? entry.line : undefined}
                  >
                    {entry.mapped ?? entry.line}
                  </code>
                  <span class={x(ui.flex, ui.shrink0, ui.itemsStart, ui.gap1)}>
                    {entry.fingerprint && (
                      <button
                        type="button"
                        class={button({ variant: "ghost", size: "xs" })}
                        title={`View issue ${entry.fingerprint}`}
                        onclick={() => onJumpToIssue(entry.fingerprint as string)}
                      >
                        Issue
                      </button>
                    )}
                    <CopyButton value={entry.mapped ?? entry.line} label="Copy line" />
                  </span>
                </li>
              ))}
            </ol>
          )}
          {hasMore() && shown.length > 0 && (
            <div class={x(ui.flex, ui.minW0, ui.justifyCenter, ui.mt3)}>
              <button
                type="button"
                class={button({ size: "sm" })}
                disabled={busy()}
                onclick={loadOlder}
              >
                {busy() ? "Loading…" : "Load older"}
              </button>
            </div>
          )}
        </div>
      </section>
    </div>
  );
}
