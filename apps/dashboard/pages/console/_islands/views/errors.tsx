// Console Errors view: Open / Resolved / Ignored tabs with counts,
// per-issue and bulk resolve/ignore/reopen, and an expandable detail
// (message, top frame, first/last seen, count, an hourly sparkline, and
// the most recent matching log lines).
import * as stylex from "@stylexjs/stylex";
import { atom } from "ilha";

import { SegmentedControl, SegmentedControlItem } from "@ilha/ui-sdk/segmented-control";
import { Checkbox, CheckboxIndicator } from "@ilha/ui-sdk/checkbox";
import { badge } from "coatx/badge";
import { button } from "coatx/button";
import { card, cardContent } from "coatx/card";
import { checkbox, checkboxIndicator } from "coatx/checkbox";
import { segmentedControl, segmentedControlItem } from "coatx/segmented-control";
import { spinner } from "coatx/spinner";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { ariaState } from "../popover.ts";
import { x, ui } from "../ui.stylex.ts";
import {
  action,
  type BulkTriageInput,
  type BulkTriageResult,
  type ErrorDetailInput,
  type IssueDetail,
  type ListErrorsInput,
  type TriageInput,
  type TriageResult,
} from "../actions/observe.ts";
import { timeAgo, type Panel } from "../common.tsx";
import {
  when,
  type ErrorCounts,
  type ErrorIssue,
  type ErrorsSummary,
  type SparkBucket,
} from "../api.ts";
import { ErrorsIcon } from "../icons.tsx";
import { EmptyState, Err, Loading } from "../views.tsx";

type Tab = "open" | "resolved" | "ignored";
const TABS: Tab[] = ["open", "resolved", "ignored"];

type Source = "all" | "server" | "browser";
const SOURCES: Source[] = ["all", "server", "browser"];

const s = stylex.create({
  colCheck: { width: "2.5rem" },
  colSeen: { width: "6rem" },
  colCount: { width: "5rem" },
  colStatus: { width: "6rem" },
  colActions: { width: "7rem" },
  toolbar: { borderRadius: "0.5rem", padding: "0.5rem" },
  detailCell: { minWidth: 0 },
});

function issueBadgeVariant(status: string): "destructive" | "secondary" | "outline" {
  if (status === "open") {
    return "destructive";
  }
  if (status === "resolved") {
    return "secondary";
  }
  return "outline";
}

function tabLabel(tab: Tab, counts: ErrorCounts): string {
  const n = tab === "open" ? counts.open : tab === "resolved" ? counts.resolved : counts.ignored;
  return `${tab} (${n.toLocaleString()})`;
}

function Sparkline({ buckets }: { buckets: SparkBucket[] }) {
  const max = Math.max(1, ...buckets.map((b) => b.count));
  return (
    <svg
      viewBox="0 0 120 28"
      width={120}
      height={28}
      class={x(ui.opacity70)}
      role="img"
      aria-label="Occurrences per hour, trailing day"
    >
      {buckets.map((b, i) => {
        const height = Math.round((b.count / max) * 26);
        return (
          <rect
            key={b.start}
            x={i * 5 + 1}
            y={27 - height}
            width={3}
            height={Math.max(height, b.count > 0 ? 2 : 0)}
            fill="currentColor"
          >
            <title>{`${b.count} at ${new Date(b.start).toLocaleString()}`}</title>
          </rect>
        );
      })}
    </svg>
  );
}

function IssueCheck({
  checked,
  label,
  onChange,
}: {
  checked: boolean;
  label: string;
  onChange: () => void;
}) {
  return (
    <Checkbox
      aria-label={label}
      checked={checked}
      onCheckedChange={() => {
        onChange();
      }}
      class={(state) => checkbox({ checked: state.checked })}
    >
      <CheckboxIndicator
        keepMounted
        class={(state) => checkboxIndicator({ checked: state.checked })}
      >
        ✓
      </CheckboxIndicator>
    </Checkbox>
  );
}

export function ErrorsView({
  slug,
  panel,
  onRetry,
  jump,
  onJumpConsumed,
}: {
  slug: string;
  panel: Panel<ErrorsSummary>;
  onRetry: () => void;
  /** A Logs "View issue" fingerprint to fetch and expand, then consume. */
  jump: string | null;
  onJumpConsumed: () => void;
}) {
  const ready = panel.kind === "ready" ? panel.value : null;
  const tab = atom<Tab>("open");
  const source = atom<Source>("all");
  const issues = atom<ErrorIssue[]>(ready ? ready.issues.filter((i) => i.status === "open") : []);
  const counts = atom<ErrorCounts>(ready ? ready.counts : { open: 0, resolved: 0, ignored: 0 });
  const s5xx = atom(ready ? ready.s5xx_last_hour : 0);
  const adopted = atom(ready !== null);
  const busy = atom(panel.kind === "loading");
  const error = atom<string | null>(panel.kind === "error" ? panel.message : null);
  const selected = atom<string[]>([]);
  const expanded = atom<string | null>(null);
  const detail = atom<IssueDetail | null>(null);
  const detailBusy = atom(false);
  const mutating = atom<string | null>(null);
  const jumpBusy = atom(false);

  async function loadTab(next: Tab, nextSource: Source = source()): Promise<void> {
    tab.set(next);
    source.set(nextSource);
    busy.set(true);
    error.set(null);
    selected.set([]);
    try {
      const summary = await action<ListErrorsInput, ErrorsSummary>("list_errors").run(
        nextSource === "all" ? { slug, status: next } : { slug, status: next, source: nextSource },
      );
      issues.set(summary.issues);
      counts.set(summary.counts);
      s5xx.set(summary.s5xx_last_hour);
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  // Adopt the shell's first load once; tab switches and mutations fetch.
  // A failed poll adopts its message — the API 503s when the backend is
  // down, and ignoring the error would hang the view on its skeleton.
  if (!adopted() && panel.kind === "ready") {
    adopted.set(true);
    busy.set(false);
    counts.set(panel.value.counts);
    s5xx.set(panel.value.s5xx_last_hour);
    if (tab() === "open") {
      issues.set(panel.value.issues.filter((i) => i.status === "open"));
    }
  }
  if (!adopted() && panel.kind === "error" && error() === null) {
    adopted.set(true);
    busy.set(false);
    error.set(panel.message);
  }

  // A "View issue" jump from Logs: fetch the issue wherever it lives,
  // switch to its tab, and expand it.
  if (jump !== null && !jumpBusy()) {
    jumpBusy.set(true);
    onJumpConsumed();
    void (async () => {
      try {
        const found = await action<ErrorDetailInput, IssueDetail>("error_detail").run({
          slug,
          fingerprint: jump,
        });
        await loadTab(found.issue.status as Tab);
        detail.set(found);
        expanded.set(found.issue.fingerprint);
      } catch (err: unknown) {
        error.set(err instanceof Error ? err.message : String(err));
      } finally {
        jumpBusy.set(false);
      }
    })();
  }

  async function toggleExpand(issue: ErrorIssue): Promise<void> {
    if (expanded() === issue.fingerprint) {
      expanded.set(null);
      detail.set(null);
      return;
    }
    expanded.set(issue.fingerprint);
    detail.set(null);
    detailBusy.set(true);
    try {
      detail.set(
        await action<ErrorDetailInput, IssueDetail>("error_detail").run({
          slug,
          fingerprint: issue.fingerprint,
        }),
      );
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
      expanded.set(null);
    } finally {
      detailBusy.set(false);
    }
  }

  async function triageOne(
    issue: ErrorIssue,
    name: "resolve_error" | "ignore_error" | "reopen_error",
  ): Promise<void> {
    mutating.set(issue.fingerprint);
    error.set(null);
    try {
      await action<TriageInput, TriageResult>(name).run({ slug, fingerprint: issue.fingerprint });
      await loadTab(tab());
      if (expanded() === issue.fingerprint) {
        expanded.set(null);
        detail.set(null);
      }
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      mutating.set(null);
    }
  }

  async function triageBulk(name: "resolve" | "ignore" | "reopen"): Promise<void> {
    const fps = selected();
    if (fps.length === 0) {
      return;
    }
    mutating.set("bulk");
    error.set(null);
    try {
      await action<BulkTriageInput, BulkTriageResult>("bulk_triage").run({
        slug,
        action: name,
        fingerprints: fps,
      });
      await loadTab(tab());
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      mutating.set(null);
    }
  }

  function toggleSelect(fp: string): void {
    const current = selected();
    selected.set(current.includes(fp) ? current.filter((x) => x !== fp) : [...current, fp]);
  }

  if (busy() && issues().length === 0 && !error()) {
    return <Loading label="Loading errors" />;
  }
  if (error() && issues().length === 0) {
    return <Err message={error() as string} onRetry={onRetry} />;
  }
  const shown = issues();
  const checked = selected();
  const allChecked = shown.length > 0 && shown.every((i) => checked.includes(i.fingerprint));
  return (
    <div class={x(ui.flexCol, ui.gap3, ui.minW0)}>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Errors">
        <div class={`${cardContent()} ${x(ui.minW0)}`}>
          <div class={x(ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.minW0, ui.mb3)}>
            <SegmentedControl
              value={tab()}
              onValueChange={(value) => {
                if (value === "open" || value === "resolved" || value === "ignored") {
                  void loadTab(value);
                }
              }}
              disabled={busy()}
              aria-label="Issue status"
              class={`${segmentedControl()} ${x(ui.shrink0, ui.minW0)}`}
            >
              {TABS.map((t) => (
                <SegmentedControlItem
                  key={t}
                  value={t}
                  class={(state) => segmentedControlItem({ checked: state.checked })}
                >
                  {tabLabel(t, counts())}
                </SegmentedControlItem>
              ))}
            </SegmentedControl>
            <SegmentedControl
              value={source()}
              onValueChange={(value) => {
                if (value === "all" || value === "server" || value === "browser") {
                  void loadTab(tab(), value);
                }
              }}
              disabled={busy()}
              aria-label="Issue source"
              class={`${segmentedControl()} ${x(ui.shrink0, ui.minW0)}`}
            >
              {SOURCES.map((s_) => (
                <SegmentedControlItem
                  key={s_}
                  value={s_}
                  title={
                    s_ === "all"
                      ? "Every capture source"
                      : s_ === "server"
                        ? "Fleet log stream"
                        : "Page beacon"
                  }
                  class={(state) => segmentedControlItem({ checked: state.checked })}
                >
                  {s_}
                </SegmentedControlItem>
              ))}
            </SegmentedControl>
            <span
              class={x(ui.minW0, ui.flex1, ui.truncate, ui.textRight, ui.textXs, ui.opacity60)}
              title={`${s5xx().toLocaleString()} proxy 5xx in the last hour`}
            >
              {s5xx().toLocaleString()} proxy 5xx in the last hour
            </span>
          </div>
          {error() && (
            <p class={x(ui.mb3, ui.minW0, ui.breakWords, ui.textSm, ui.dangerText)} role="alert">
              {error()}
            </p>
          )}
          {checked.length > 0 && (
            <div
              class={`${x(s.toolbar, ui.sunken, ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap2, ui.minW0, ui.mb3)}`}
              role="toolbar"
              aria-label="Bulk triage"
            >
              <span
                class={x(ui.minW0, ui.truncate, ui.textSm)}
                title={`${checked.length} selected`}
              >
                {checked.length} selected
              </span>
              {(["resolve", "ignore", "reopen"] as const).map((name) => (
                <button
                  key={name}
                  type="button"
                  class={`${button({ size: "sm" })} ${x(ui.shrink0)}`}
                  disabled={mutating() !== null}
                  onclick={() => void triageBulk(name)}
                >
                  {mutating() === "bulk"
                    ? "Working…"
                    : name === "resolve"
                      ? "Resolve"
                      : name === "ignore"
                        ? "Ignore"
                        : "Reopen"}
                </button>
              ))}
              <button
                type="button"
                class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.shrink0)}`}
                onclick={() => selected.set([])}
              >
                Clear
              </button>
            </div>
          )}
          {shown.length === 0 ? (
            <EmptyState icon={<ErrorsIcon />} title={`No ${tab()} errors`}>
              {tab() === "open"
                ? `Grouped runtime errors will show up here.${s5xx() > 0 ? ` ${s5xx()} proxy 5xx in the last hour, with no grouped issue.` : ""}`
                : `Nothing is ${tab()} right now.`}
            </EmptyState>
          ) : (
            <div class={`${tableContainer()} ${x(ui.minW0)}`}>
              <table class={`${table()} ${x(ui.wFull)}`}>
                <colgroup>
                  <col class={x(s.colCheck)} />
                  <col class={x(s.colSeen)} />
                  <col />
                  <col class={x(s.colCount)} />
                  <col class={x(s.colStatus)} />
                  <col class={x(s.colActions)} />
                </colgroup>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()} scope="col">
                      <IssueCheck
                        label="Select all issues"
                        checked={allChecked}
                        onChange={() => {
                          selected.set(allChecked ? [] : shown.map((i) => i.fingerprint));
                        }}
                      />
                    </th>
                    <th class={tableHead()} scope="col">
                      Last seen
                    </th>
                    <th class={tableHead()} scope="col">
                      Error
                    </th>
                    <th class={tableHead()} scope="col">
                      Seen
                    </th>
                    <th class={tableHead()} scope="col">
                      Status
                    </th>
                    <th class={tableHead()} scope="col">
                      <span class={x(ui.srOnly)}>Actions</span>
                    </th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {shown.map((issue) => {
                    const isOpen = expanded() === issue.fingerprint;
                    return (
                      <>
                        <tr key={issue.fingerprint} class={tableRow()}>
                          <td class={tableCell()}>
                            <IssueCheck
                              label={`Select ${issue.message}`}
                              checked={checked.includes(issue.fingerprint)}
                              onChange={() => toggleSelect(issue.fingerprint)}
                            />
                          </td>
                          <td
                            class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}
                            title={when(issue.last_seen)}
                          >
                            {timeAgo(issue.last_seen)}
                          </td>
                          <td class={`${tableCell()} ${x(ui.minW0)}`}>
                            <button
                              type="button"
                              class={`${button({ variant: "ghost" })} ${x(ui.wFull, ui.minW0, ui.textLeft, ui.fontMono)}`}
                              title={
                                issue.frame ? `${issue.message}\n${issue.frame}` : issue.message
                              }
                              aria-expanded={ariaState(isOpen)}
                              onclick={() => void toggleExpand(issue)}
                            >
                              <span class={x(ui.truncate)}> {issue.message} </span>
                              {(issue.mapped_frame ?? issue.frame) && (
                                <span
                                  class={x(ui.truncate, ui.opacity60)}
                                  title={issue.frame ?? ""}
                                >
                                  {issue.mapped_frame ?? issue.frame}
                                </span>
                              )}
                            </button>
                          </td>
                          <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                            {issue.count.toLocaleString()}×
                          </td>
                          <td class={`${tableCell()} ${x(ui.minW0)}`}>
                            <span
                              class={x(ui.flex, ui.flexWrap, ui.itemsCenter, ui.gap1, ui.minW0)}
                            >
                              <span
                                class={`${badge({ variant: issueBadgeVariant(issue.status) })} ${x(ui.shrink0)}`}
                                title={issue.status}
                              >
                                {issue.status}
                              </span>
                              {issue.source === "browser" && (
                                <span
                                  class={`${badge({ variant: "outline" })} ${x(ui.shrink0)}`}
                                  title="Captured by the page beacon, not the fleet log stream"
                                >
                                  browser
                                </span>
                              )}
                              {issue.regressed && (
                                <span
                                  class={`${badge({ variant: "outline" })} ${x(ui.shrink0)}`}
                                  title="Resolved before, then recurred"
                                >
                                  Regressed
                                </span>
                              )}
                            </span>
                          </td>
                          <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                            {mutating() === issue.fingerprint ? (
                              <span class={x(ui.textXs, ui.opacity60)}>Working…</span>
                            ) : (
                              <span class={x(ui.flex, ui.itemsCenter, ui.justifyEnd, ui.gap1)}>
                                {issue.status === "open" ? (
                                  <>
                                    <button
                                      type="button"
                                      class={button({ variant: "ghost", size: "xs" })}
                                      title="Resolve"
                                      onclick={() => void triageOne(issue, "resolve_error")}
                                    >
                                      Resolve
                                    </button>
                                    <button
                                      type="button"
                                      class={button({ variant: "ghost", size: "xs" })}
                                      title="Ignore"
                                      onclick={() => void triageOne(issue, "ignore_error")}
                                    >
                                      Ignore
                                    </button>
                                  </>
                                ) : (
                                  <>
                                    <button
                                      type="button"
                                      class={button({ variant: "ghost", size: "xs" })}
                                      title="Reopen"
                                      onclick={() => void triageOne(issue, "reopen_error")}
                                    >
                                      Reopen
                                    </button>
                                    {issue.status === "resolved" ? (
                                      <button
                                        type="button"
                                        class={button({ variant: "ghost", size: "xs" })}
                                        title="Ignore"
                                        onclick={() => void triageOne(issue, "ignore_error")}
                                      >
                                        Ignore
                                      </button>
                                    ) : (
                                      <button
                                        type="button"
                                        class={button({ variant: "ghost", size: "xs" })}
                                        title="Resolve"
                                        onclick={() => void triageOne(issue, "resolve_error")}
                                      >
                                        Resolve
                                      </button>
                                    )}
                                  </>
                                )}
                              </span>
                            )}
                          </td>
                        </tr>
                        {isOpen && (
                          <tr key={`${issue.fingerprint}-detail`} class={tableRow()}>
                            <td colspan="6" class={`${tableCell()} ${x(s.detailCell, ui.sunken)}`}>
                              {detailBusy() ||
                              !detail() ||
                              detail()?.issue.fingerprint !== issue.fingerprint ? (
                                <span
                                  class={spinner({ size: "sm" })}
                                  aria-label="Loading issue detail"
                                />
                              ) : (
                                <div class={x(ui.flexCol, ui.gap2, ui.minW0, ui.py1)}>
                                  <p
                                    class={x(ui.minW0, ui.breakWords, ui.textSm)}
                                    title={detail()?.issue.message}
                                  >
                                    {detail()?.issue.message}
                                  </p>
                                  {(detail()?.issue.mapped_frame ?? detail()?.issue.frame) && (
                                    <p
                                      class={x(
                                        ui.minW0,
                                        ui.truncate,
                                        ui.fontMono,
                                        ui.textXs,
                                        ui.opacity60,
                                      )}
                                      title={detail()?.issue.frame ?? ""}
                                    >
                                      {detail()?.issue.mapped_frame ?? detail()?.issue.frame}
                                    </p>
                                  )}
                                  <p class={x(ui.minW0, ui.textXs, ui.opacity60)}>
                                    First seen{" "}
                                    <span title={when(detail()?.issue.first_seen ?? 0)}>
                                      {timeAgo(detail()?.issue.first_seen ?? 0)}
                                    </span>
                                    {" · "}last seen{" "}
                                    <span title={when(detail()?.issue.last_seen ?? 0)}>
                                      {timeAgo(detail()?.issue.last_seen ?? 0)}
                                    </span>
                                    {" · "}
                                    {detail()?.issue.count.toLocaleString()}×{" · "}
                                    {detail()?.issue.source === "browser"
                                      ? "page beacon"
                                      : "server log"}
                                  </p>
                                  <div class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
                                    <Sparkline buckets={detail()?.sparkline ?? []} />
                                    <span class={x(ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}>
                                      occurrences per hour, trailing day
                                    </span>
                                  </div>
                                  {(detail()?.recent.length ?? 0) > 0 && (
                                    <ol>
                                      {(detail()?.recent ?? []).map((line) => (
                                        <li
                                          key={line.seq}
                                          class={x(ui.logLine)}
                                          title={line.mapped ? line.line : undefined}
                                        >
                                          <span class={x(ui.shrink0)} aria-hidden="true">
                                            {line.stream === "stderr" ? "!" : ">"}
                                          </span>
                                          <code class={x(ui.whitespacePreWrap)}>
                                            {line.mapped ?? line.line}
                                          </code>
                                        </li>
                                      ))}
                                    </ol>
                                  )}
                                </div>
                              )}
                            </td>
                          </tr>
                        )}
                      </>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </section>
    </div>
  );
}
