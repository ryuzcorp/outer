// Console Admin tool-telemetry view (Wave 4, migration 0015): per-tool
// calls, p50/p95 latency, error rate and average bytes over 24h/7d, plus
// the calls-per-commit efficiency metric. Its own view file, so the
// Console-shell rework never touches it: console.tsx only adds the fetch,
// views.tsx only adds one card to the Admin page.
import { api } from "../api.ts";
import type { Panel } from "../common.tsx";
import { Err, Loading } from "../views.tsx";
import { card, cardContent, cardTitle } from "coatx/card";
import {
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx/table";
import { x, ui } from "../ui.stylex.ts";

export interface ToolTelemetry {
  tool: string;
  calls: number;
  p50_ms: number;
  p95_ms: number;
  error_rate: number;
  avg_bytes: number;
}

export interface TelemetryWindow {
  tools: ToolTelemetry[];
  calls_per_commit: number;
  sessions_with_commits: number;
  commits: number;
  calls: number;
}

export interface TelemetrySummary {
  day: TelemetryWindow;
  week: TelemetryWindow;
  generated_at: number;
}

export function fetchTelemetry(): Promise<TelemetrySummary> {
  return api<TelemetrySummary>("/api/console/admin/telemetry");
}

function WindowTable({ window }: { window: TelemetryWindow }) {
  if (window.tools.length === 0) {
    return <p class={x(ui.m0, ui.opacity60)}>No tool calls in this window yet.</p>;
  }
  return (
    <div class={`${tableContainer()} ${x(ui.minW0)}`}>
      <table class={`${table()} ${x(ui.minW0)}`}>
        <thead class={tableHeader()}>
          <tr class={tableRow()}>
            <th class={tableHead()} scope="col">
              Tool
            </th>
            <th class={`${tableHead()} ${x(ui.textRight)}`} scope="col">
              Calls
            </th>
            <th class={`${tableHead()} ${x(ui.textRight)}`} scope="col">
              p50
            </th>
            <th class={`${tableHead()} ${x(ui.textRight)}`} scope="col">
              p95
            </th>
            <th class={`${tableHead()} ${x(ui.textRight)}`} scope="col">
              Errors
            </th>
            <th class={`${tableHead()} ${x(ui.textRight)}`} scope="col">
              Avg bytes
            </th>
          </tr>
        </thead>
        <tbody class={tableBody()}>
          {window.tools.map((t) => (
            <tr key={t.tool} class={tableRow()}>
              <td class={`${tableCell()} ${x(ui.minW0, ui.fontMono)}`}>{t.tool}</td>
              <td class={`${tableCell()} ${x(ui.textRight)}`}>{t.calls.toLocaleString()}</td>
              <td class={`${tableCell()} ${x(ui.textRight)}`}>{t.p50_ms}ms</td>
              <td class={`${tableCell()} ${x(ui.textRight)}`}>{t.p95_ms}ms</td>
              <td class={`${tableCell()} ${x(ui.textRight)}`}>
                {(t.error_rate * 100).toFixed(1)}%
              </td>
              <td class={`${tableCell()} ${x(ui.textRight)}`}>
                {t.calls > 0 ? t.avg_bytes.toLocaleString() : "—"}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

export function TelemetryCard({
  panel,
  onRetry,
}: {
  panel: Panel<TelemetrySummary>;
  onRetry: () => void;
}) {
  if (panel.kind === "loading") {
    return <Loading label="Loading tool telemetry" />;
  }
  if (panel.kind === "error") {
    return (
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Tool telemetry">
        <div class={`${cardContent()} ${x(ui.minW0)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.textBase)}`}>Tool telemetry</h2>
          <Err message={panel.message} onRetry={onRetry} />
        </div>
      </section>
    );
  }
  const s = panel.value;
  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Tool telemetry">
      <div class={`${cardContent()} ${x(ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.textBase)}`}>Tool telemetry</h2>
        <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity70)}>
          24h:{" "}
          {s.day.sessions_with_commits === 0
            ? "no commits yet"
            : `${s.day.calls_per_commit.toFixed(1)} calls/commit over ${s.day.sessions_with_commits} session(s)`}
          {" · "}
          7d:{" "}
          {s.week.sessions_with_commits === 0
            ? "no commits yet"
            : `${s.week.calls_per_commit.toFixed(1)} calls/commit over ${s.week.sessions_with_commits} session(s)`}
        </p>
        <h3 class={x(ui.m0, ui.minW0, ui.textSm, ui.fontSemibold)}>Last 24 hours</h3>
        <WindowTable window={s.day} />
        <h3 class={x(ui.m0, ui.minW0, ui.textSm, ui.fontSemibold)}>Last 7 days</h3>
        <WindowTable window={s.week} />
      </div>
    </section>
  );
}
