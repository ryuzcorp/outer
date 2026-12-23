// Console views: one panel per sidebar item.
// Data shapes ported from Noite's $lib/app-detail/{metrics,deploys,errors,
// events,logs}.tsx; interaction details follow Noite (loading skeletons,
// empty states, relative times with absolute titles on hover, copy buttons
// for shas/URLs). Charts are monochrome inline SVG: near-black series,
// light-gray comparison series, dashed vertical gridlines, minimal axes,
// muted tick labels. No `style=` attributes — the console CSP only hashes
// inline scripts/styles, so all sizing rides on classes and SVG attrs.
// Component styling is coatx recipes; layout is StyleX (`ui` atoms from
// `./ui.stylex.ts` plus the file-local `v` block below for one-off sizes,
// responsive grids and soft status tones).
//
// Overflow armor: every flex/grid child that holds text carries `min-w-0`,
// every label, cell, slug, URL, sha, path, summary and message truncates
// with an ellipsis (`truncate`) and exposes the full text via `title`.
// Tables are `table-fixed` with column widths. `break-words` is reserved
// for text that should wrap: log lines and the expanded deploy message.
import * as stylex from "@stylexjs/stylex";
import {
  alert,
  badge,
  button,
  buttonGroup,
  card,
  cardContent,
  cardTitle,
  collapsible,
  dialogBackdrop,
  dialogContent,
  dialogFooter,
  field,
  input,
  item,
  itemGroup,
  label,
  nativeSelect,
  radio,
  radioIndicator,
  skeleton,
  spinner,
  switchRoot,
  switchThumb,
  table,
  tableBody,
  tableCell,
  tableContainer,
  tableHead,
  tableHeader,
  tableRow,
} from "coatx";
import { colors } from "coatx/tokens.stylex";
import { statusTokens } from "./theme.stylex.ts";
import { ui, x } from "./ui.stylex.ts";
import { atom } from "ilha";
import type { View } from "ilha";
import { Radio, RadioGroup, RadioIndicator } from "@ilha/ui-sdk/radio";
import { Switch, SwitchThumb } from "@ilha/ui-sdk/switch";
import { ariaState } from "./popover.ts";

import {
  liveDeploySha,
  shortSha,
  when,
  type AppDetail,
  type CollaboratorsSummary,
  type ConsoleDeploy,
  type DomainsSummary,
  type ErrorsSummary,
  type MetricsBucket,
  type MetricsSummary,
  type TrafficEntry,
  type SecretsSummary,
} from "./api.ts";
import { deploysActions } from "./actions/deploys.ts";
import {
  adminModerationActions,
  type AdminStats,
  type ModerationQueue,
  type ModerationQueueItem,
} from "./actions/admin-moderation.ts";
import { exportActions } from "./actions/export.ts";
import { notifyActions } from "./actions/notify.ts";
import { secretsActions } from "./actions/secrets.ts";
import { settingsActions } from "./actions/settings.ts";
import { TelemetryCard, type TelemetrySummary } from "./views/telemetry.tsx";
import {
  CopyButton,
  linkTo,
  timeAgo,
  type ActionsPanel,
  type Panel,
  type ViewId,
} from "./common.tsx";
import {
  ActionsIcon,
  ChevronDownIcon,
  DeploysIcon,
  ErrorsIcon,
  EyeIcon,
  EyeOffIcon,
  LogsIcon,
  MetricsIcon,
  OverviewIcon,
  SecretsIcon,
  UsersIcon,
} from "./icons.tsx";
import { actions as collaboratorActions } from "./actions/collaborators.ts";

// that the shared `ui` atoms don't cover. Static values only (the console
// CSP forbids inline `style=`), so breakpoints and tones are static variants.
const v = stylex.create({
  // --- modal overlay ------------------------------------------------------
  overlay: {
    alignItems: "center",
    // eslint-disable-next-line coatx/no-hardcoded-color -- photographic dim veil, identical in both themes; no coatx token names this constant
    backgroundColor: "rgba(0, 0, 0, 0.5)",
    display: "flex",
    inset: 0,
    justifyContent: "center",
    padding: "1rem",
    position: "fixed",
    zIndex: 50,
  },
  // --- collapse panel -----------------------------------------------------
  coll: {
    backgroundColor: colors.card,
    borderColor: colors.border,
    borderRadius: "0.75rem",
    borderStyle: "solid",
    borderWidth: 1,
    color: colors.cardForeground,
  },
  collTitle: {
    minHeight: "3rem",
    paddingBlock: "0.75rem",
    paddingInline: "1rem",
    width: "100%",
  },
  collContent: {
    minWidth: 0,
    paddingBlock: "0 1rem",
    paddingInline: "1rem",
  },
  chev: {
    flexShrink: 0,
    transform: "rotate(0deg)",
    transitionDuration: "160ms",
    transitionProperty: "transform",
  },
  chevOpen: {
    flexShrink: 0,
    transform: "rotate(180deg)",
    transitionDuration: "160ms",
    transitionProperty: "transform",
  },
  // --- card body (coatx cardContent only pads inline) ----------------------
  cardBody: { paddingBlock: "1.5rem" },
  // --- soft status tones (coatx has no soft variants) ---------------------
  toneSuccess: {
    backgroundColor: `color-mix(in oklab, ${statusTokens.success} 12%, transparent)`,
    borderColor: `color-mix(in oklab, ${statusTokens.success} 35%, transparent)`,
    color: statusTokens.success,
  },
  toneInfo: {
    backgroundColor: `color-mix(in oklab, ${statusTokens.info} 12%, transparent)`,
    borderColor: `color-mix(in oklab, ${statusTokens.info} 35%, transparent)`,
    color: statusTokens.info,
  },
  toneWarning: {
    backgroundColor: `color-mix(in oklab, ${statusTokens.warning} 12%, transparent)`,
    borderColor: `color-mix(in oklab, ${statusTokens.warning} 35%, transparent)`,
    color: statusTokens.warning,
  },
  toneError: {
    backgroundColor: `color-mix(in oklab, ${colors.destructive} 10%, transparent)`,
    borderColor: `color-mix(in oklab, ${colors.destructive} 30%, transparent)`,
    color: colors.destructive,
  },
  // --- charts ---------------------------------------------------------------
  chart: {
    alignItems: "stretch",
    display: "flex",
    flexDirection: "column",
    margin: 0,
    minWidth: 0,
  },
  chartSvg: { display: "block", height: "auto", width: "100%" },
  // --- misc atoms -----------------------------------------------------------
  link: {
    color: colors.primary,
    cursor: "pointer",
    textDecoration: "underline",
  },
  dot: {
    backgroundColor: "currentColor",
    borderRadius: "9999px",
    display: "inline-block",
    flexShrink: 0,
    height: "0.5rem",
    width: "0.5rem",
  },
  dotPrimary: { backgroundColor: colors.primary },
  stat: {
    display: "flex",
    flexDirection: "column",
    gap: "0.25rem",
    minWidth: 0,
    paddingBlock: "1rem",
    paddingInline: "1.5rem",
  },
  bordered: { borderStyle: "solid", borderWidth: 1 },
  borderError: {
    borderColor: `color-mix(in oklab, ${colors.destructive} 30%, transparent)`,
    borderStyle: "solid",
    borderWidth: 1,
  },
  badgeSm: { fontSize: "0.6875rem", paddingBlock: 0, paddingInline: "0.375rem" },
  roundedBox: { borderRadius: "1rem" },
  gap25: { gap: "0.625rem" },
  tableFixed: { tableLayout: "fixed", width: "100%" },
  tableXs: { fontSize: "0.75rem" },
  minW46: { minWidth: "46rem" },
  w11: { height: "2.75rem", width: "2.75rem" },
  w16: { width: "4rem" },
  w20: { width: "5rem" },
  w24: { width: "6rem" },
  w28: { width: "7rem" },
  w36: { width: "9rem" },
  w52: { width: "52px" },
  w90: { width: "90px" },
  wFit: { width: "fit-content" },
  h8: { height: "2rem" },
  h11: { height: "2.75rem" },
  h28: { height: "7rem" },
  ml2: { marginLeft: "0.5rem" },
  mt05: { marginTop: "0.125rem" },
  pt1: { paddingTop: "0.25rem" },
  pt3: { paddingTop: "0.75rem" },
  py6: { paddingBlock: "1.5rem" },
  minH11: { minHeight: "2.75rem" },
  alignMiddle: { verticalAlign: "middle" },
  // --- responsive grids -------------------------------------------------------
  gridStats: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(1, minmax(0, 1fr))",
    "@media (min-width: 768px)": { gridTemplateColumns: "repeat(2, minmax(0, 1fr))" },
    "@media (min-width: 1280px)": { gridTemplateColumns: "repeat(4, minmax(0, 1fr))" },
  },
  grid2col: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(1, minmax(0, 1fr))",
    "@media (min-width: 1280px)": { gridTemplateColumns: "repeat(2, minmax(0, 1fr))" },
  },
  gridMd2: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(1, minmax(0, 1fr))",
    "@media (min-width: 768px)": { gridTemplateColumns: "repeat(2, minmax(0, 1fr))" },
  },
  gridAdmin: {
    display: "grid",
    gap: "0.75rem",
    gridTemplateColumns: "repeat(2, minmax(0, 1fr))",
    "@media (min-width: 640px)": { gridTemplateColumns: "repeat(3, minmax(0, 1fr))" },
    "@media (min-width: 1024px)": { gridTemplateColumns: "repeat(4, minmax(0, 1fr))" },
  },
  rowSm: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    "@media (min-width: 640px)": { flexDirection: "row" },
  },
  rowSmEnd: {
    display: "flex",
    flexDirection: "column",
    gap: "0.5rem",
    "@media (min-width: 640px)": { alignItems: "flex-end", flexDirection: "row" },
  },
  cellSm: {
    display: "none",
    "@media (min-width: 640px)": { display: "table-cell" },
  },
  colSm: {
    display: "none",
    width: "6rem",
    "@media (min-width: 640px)": { display: "table-column" },
  },
  skChart: {
    height: "16rem",
    width: "100%",
    "@media (min-width: 768px)": { gridColumn: "span 2" },
    "@media (min-width: 1280px)": { gridColumn: "span 4" },
  },
});

// --- Small pieces ------------------------------------------------------------

export function Loading({ label }: { label: string }) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)} role="status" aria-label={label}>
      <div class={x(ui.minW0, v.gridStats)} aria-hidden="true">
        <div class={`${skeleton()} ${x(v.roundedBox, v.h28, ui.wFull)}`} />
        <div class={`${skeleton()} ${x(v.roundedBox, v.h28, ui.wFull)}`} />
        <div class={`${skeleton()} ${x(v.roundedBox, v.h28, ui.wFull)}`} />
        <div class={`${skeleton()} ${x(v.roundedBox, v.h28, ui.wFull)}`} />
        <div class={`${skeleton()} ${x(v.skChart)}`} />
      </div>
      <span class={x(ui.srOnly)}>Loading…</span>
    </div>
  );
}

export function Err({ message, onRetry }: { message: string; onRetry?: () => void }) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
        <span class={x(ui.minW0, ui.breakWords)}>Couldn't load this view: {message}</span>
      </div>
      {onRetry && (
        <div class={x(ui.minW0)}>
          <button type="button" class={button({ size: "sm" })} onclick={onRetry}>
            Retry
          </button>
        </div>
      )}
    </div>
  );
}

// One shared empty state: an icon in a soft circle, a title, a muted line,
// and an optional action. `plain` skips the card chrome for empties that
// already sit inside a card (Overview rows, log lines).
export function EmptyState({
  icon,
  title,
  children,
  action,
  plain,
}: {
  icon?: View;
  title: string;
  children?: View;
  action?: View;
  plain?: boolean;
}) {
  const inner = (
    <div class={x(ui.contents)}>
      {icon && (
        <span
          class={x(
            ui.sunken,
            ui.flex,
            v.h11,
            v.w11,
            ui.itemsCenter,
            ui.justifyCenter,
            ui.roundedFull,
            ui.opacity70,
          )}
          aria-hidden="true"
        >
          {icon}
        </span>
      )}
      <h3 class={x(ui.m0, ui.minW0, ui.textBase, ui.fontSemibold)}>{title}</h3>
      {children && <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>{children}</p>}
      {action}
    </div>
  );
  if (plain) {
    return (
      <div
        class={x(ui.minW0, ui.flexCol, ui.itemsCenter, ui.gap2, v.py6, ui.textCenter)}
        role="status"
        aria-label={title}
      >
        {inner}
      </div>
    );
  }
  return (
    <section class={`${card()} ${x(ui.minW0)}`} role="status" aria-label={title}>
      <div
        class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.itemsCenter, ui.py8, ui.textCenter)}`}
      >
        {inner}
      </div>
    </section>
  );
}

function compact(n: number): string {
  if (n >= 1000) {
    const v = (n / 1000).toFixed(1).replace(/\.0$/, "");
    return `${v}k`;
  }
  return `${n}`;
}

// Status pill for app/deploy status and action outcomes: a coatx outline
// badge tinted by the file-local soft tones (coatx has no soft variants).
function statusBadge(status: string): string {
  const base = badge({ variant: "outline" });
  if (status === "success" || status === "running" || status === "ok") {
    return `${base} ${x(v.toneSuccess)}`;
  }
  if (
    status === "building" ||
    status === "deploying" ||
    status === "reviewing" ||
    status === "queued"
  ) {
    return `${base} ${x(v.toneInfo)}`;
  }
  if (status === "failed" || status === "error" || status === "blocked") {
    return `${base} ${x(v.toneError)}`;
  }
  if (status === "expired" || status === "stopped") {
    return `${base} ${x(v.toneWarning)}`;
  }
  return `${base} ${x(ui.mutedText)}`;
}

function outcomeBadge(outcome: string): string {
  const base = badge({ variant: "outline" });
  if (outcome === "success" || outcome === "ok") {
    return `${base} ${x(v.toneSuccess)}`;
  }
  if (outcome === "failed" || outcome === "error") {
    return `${base} ${x(v.toneError)}`;
  }
  if (outcome === "blocked") {
    return `${base} ${x(v.toneWarning)}`;
  }
  return `${base} ${x(ui.mutedText)}`;
}

function axisLabel(ms: number, hours: number): string {
  const d = new Date(ms);
  if (hours <= 24) {
    return d.toLocaleString(undefined, { hour: "numeric" });
  }
  return d.toLocaleString(undefined, { month: "short", day: "numeric" });
}

function bucketTitle(bucket: MetricsBucket, hours: number): string {
  const label = new Date(bucket.hour).toLocaleString(
    undefined,
    hours <= 24 ? { hour: "numeric" } : { month: "short", day: "numeric", hour: "numeric" },
  );
  return `${label}: ${bucket.requests} requests, ${bucket.s4xx} 4xx, ${bucket.s5xx} 5xx`;
}

// --- Stat cards --------------------------------------------------------------

function StatCard({
  icon,
  label,
  value,
  pill,
  pillTitle,
  sub,
}: {
  icon?: View;
  label: string;
  value: string;
  pill?: string | null;
  /** What the pill compares, shown on hover (e.g. the half-range delta). */
  pillTitle?: string;
  sub?: string;
}) {
  return (
    <div class={x(v.stat, ui.minW0)}>
      <div class={x(ui.textSm, ui.mutedText, ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
        {icon}
        <span class={x(ui.minW0, ui.flex1, ui.truncate)} title={label}>
          {label}
        </span>
      </div>
      <div
        class={x(ui.minW0, ui.truncate, ui.textLg, ui.fontSemibold)}
        title={pill ? `${value} ${pill}` : value}
      >
        {value}
        {pill != null && pill !== "" && (
          <span
            class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.ml2, ui.shrink0, v.alignMiddle)}`}
            title={pillTitle}
          >
            {pill}
          </span>
        )}
      </div>
      {sub && (
        <div class={x(ui.textXs, ui.opacity60, ui.minW0, ui.truncate)} title={sub}>
          {sub}
        </div>
      )}
    </div>
  );
}

// --- Charts ------------------------------------------------------------------
// RequestsLine: dark requests line over a light-gray errors line, dashed
// vertical gridlines, muted end ticks. Bars: Noite's metrics.tsx BarChart
// (fixed viewBox, per-bar <title>, axis end labels).

function RequestsLine({ buckets, hours }: { buckets: MetricsBucket[]; hours: number }) {
  const width = 720;
  const height = 240;
  const padL = 44;
  const padB = 26;
  const padT = 14;
  const plotW = width - padL - 8;
  const plotH = height - padT - padB;
  const max = Math.max(1, ...buckets.map((b) => b.requests));
  const yTicks = niceTicks(max);
  const top = Math.max(1, yTicks[yTicks.length - 1]);
  const n = buckets.length;
  const xpos = (i: number) => (n === 1 ? padL + plotW / 2 : padL + (i * plotW) / (n - 1));
  const y = (v: number) => padT + plotH * (1 - v / top);
  const line = (pick: (b: MetricsBucket) => number) =>
    buckets.map((b, i) => `${xpos(i).toFixed(1)},${y(pick(b)).toFixed(1)}`).join(" ");
  const area =
    `${padL},${(padT + plotH).toFixed(1)} ` +
    line((b) => b.requests) +
    ` ${xpos(n - 1).toFixed(1)},${(padT + plotH).toFixed(1)}`;
  const guides = [0, 1, 2, 3, 4, 5];
  const first = buckets[0];
  const last = buckets[n - 1];
  return (
    <figure class={x(v.chart)}>
      <svg
        class={x(v.chartSvg)}
        viewBox={`0 0 ${width} ${height}`}
        width="100%"
        role="img"
        aria-label="Requests over time with errors for comparison"
      >
        {yTicks.map((t) => (
          <g key={t}>
            <line
              x1={padL}
              y1={y(t)}
              x2={padL + plotW}
              y2={y(t)}
              stroke="currentColor"
              stroke-width="1"
              stroke-dasharray="3 4"
              opacity="0.25"
            />
            <text
              x={padL - 6}
              y={y(t) + 4}
              font-size="11"
              fill="currentColor"
              opacity="0.55"
              text-anchor="end"
            >
              {compact(t)}
            </text>
          </g>
        ))}
        {guides.map((t) => {
          const gx = padL + (t * plotW) / 5;
          return (
            <line
              key={t}
              x1={gx}
              y1={padT}
              x2={gx}
              y2={padT + plotH}
              stroke="currentColor"
              stroke-width="1"
              stroke-dasharray="3 4"
              opacity="0.25"
            />
          );
        })}
        <polygon class={x(ui.chartink)} points={area} fill="currentColor" opacity="0.08" />
        <polyline
          points={line((b) => b.s4xx + b.s5xx)}
          fill="none"
          stroke="currentColor"
          stroke-width="1.5"
          opacity="0.3"
        />
        <polyline
          class={x(ui.chartink)}
          points={line((b) => b.requests)}
          fill="none"
          stroke="currentColor"
          stroke-width="2"
          stroke-linejoin="round"
          stroke-linecap="round"
        />
        {first && last && (
          <g font-size="11" fill="currentColor" opacity="0.55">
            <text x={padL} y={height - 8}>
              {axisLabel(first.hour, hours)}
            </text>
            <text x={padL + plotW} y={height - 8} text-anchor="end">
              {axisLabel(last.hour, hours)}
            </text>
          </g>
        )}
      </svg>
    </figure>
  );
}

function Bars({ buckets, hours }: { buckets: MetricsBucket[]; hours: number }) {
  // 30 d of hourly buckets would render sub-pixel: roll up to days so
  // bars stay readable. Fewer than ~200 buckets keep hourly bars.
  let bars = buckets;
  let grouped = false;
  if (buckets.length > 200) {
    const days: MetricsBucket[] = [];
    for (let i = 0; i < buckets.length; i += 24) {
      const slice = buckets.slice(i, i + 24);
      days.push({
        hour: slice[0].hour,
        requests: slice.reduce((a, b) => a + b.requests, 0),
        s4xx: slice.reduce((a, b) => a + b.s4xx, 0),
        s5xx: slice.reduce((a, b) => a + b.s5xx, 0),
      });
    }
    bars = days;
    grouped = true;
  }
  const width = 720;
  const height = 200;
  const padL = 44;
  const padB = 26;
  const padT = 14;
  const plotW = width - padL - 8;
  const plotH = height - padT - padB;
  const max = Math.max(1, ...bars.map((b) => b.requests));
  const yTicks = niceTicks(max);
  const top = Math.max(1, yTicks[yTicks.length - 1]);
  const y = (v: number) => padT + plotH * (1 - v / top);
  const step = plotW / Math.max(1, bars.length);
  // Thin near-black bars like the reference (2–3 px at card width).
  const bar = Math.min(3, Math.max(2, step * 0.55));
  const barX = (i: number) => padL + i * step + (step - bar) / 2;
  const titleFor = (b: MetricsBucket): string =>
    grouped
      ? `${axisLabel(b.hour, 168)}: ${b.requests} requests, ${b.s4xx} 4xx, ${b.s5xx} 5xx`
      : bucketTitle(b, hours);
  const first = bars[0];
  const last = bars[bars.length - 1];
  return (
    <figure class={x(v.chart)}>
      <svg
        class={x(v.chartSvg)}
        viewBox={`0 0 ${width} ${height}`}
        width="100%"
        role="img"
        aria-label={grouped ? "Daily requests as bars" : "Hourly requests as bars"}
      >
        {yTicks.map((t) => (
          <g key={t}>
            <line
              x1={padL}
              y1={y(t)}
              x2={padL + plotW}
              y2={y(t)}
              stroke="currentColor"
              stroke-width="1"
              stroke-dasharray="3 4"
              opacity="0.25"
            />
            <text
              x={padL - 6}
              y={y(t) + 4}
              font-size="11"
              fill="currentColor"
              opacity="0.55"
              text-anchor="end"
            >
              {compact(t)}
            </text>
          </g>
        ))}
        {bars.map((b, i) => {
          const h = Math.max(1.5, (b.requests / top) * (plotH - 2));
          return (
            <g key={b.hour}>
              <rect
                class={x(ui.chartink, ui.chartBar)}
                x={barX(i)}
                y={padT + plotH - h}
                width={bar}
                height={h}
                fill="currentColor"
              />
              <rect x={padL + i * step} y={padT} width={step} height={plotH} fill="transparent">
                <title>{titleFor(b)}</title>
              </rect>
            </g>
          );
        })}
      </svg>
      <figcaption
        class={x(ui.mt1, ui.flex, ui.minW0, ui.justifyBetween, ui.gap3, ui.textXs, ui.opacity60)}
        aria-hidden="true"
      >
        <span class={x(ui.minW0, ui.truncate)}>
          {first ? axisLabel(first.hour, grouped ? 168 : hours) : ""}
        </span>
        <span class={x(ui.minW0, ui.truncate)}>
          {last ? axisLabel(last.hour, grouped ? 168 : hours) : ""}
        </span>
      </figcaption>
    </figure>
  );
}

// Second-half vs first-half percentage change (the stat-card delta pills).
function halfChange(buckets: MetricsBucket[]): string | null {
  if (buckets.length < 2) {
    return null;
  }
  const mid = Math.floor(buckets.length / 2);
  const first = buckets.slice(0, mid).reduce((a, b) => a + b.requests, 0);
  const second = buckets.slice(mid).reduce((a, b) => a + b.requests, 0);
  if (first === 0) {
    return second > 0 ? "new" : null;
  }
  const pct = Math.round(((second - first) / first) * 100);
  return `${pct >= 0 ? "+" : ""}${pct}%`;
}

// Error rate: exact 0% only when there are no 5xx; sub-1% rates keep two
// decimals so e.g. 6 / 28,845 reads 0.02% instead of 0.0%.
function fmtRate(s5xx: number, requests: number): string {
  if (requests <= 0) {
    return "—";
  }
  if (s5xx <= 0) {
    return "0%";
  }
  const pct = (100 * s5xx) / requests;
  if (pct >= 1) {
    return `${pct.toFixed(1)}%`;
  }
  if (pct >= 0.005) {
    return `${pct.toFixed(2)}%`;
  }
  return "<0.01%";
}

// Y-axis ticks with a round ceiling (0, 10, 20, … like the reference).
function niceTicks(max: number, count = 5): number[] {
  if (max <= 0) {
    return [0];
  }
  const raw = max / (count - 1);
  const mag = 10 ** Math.floor(Math.log10(raw));
  const norm = raw / mag;
  const step = (norm >= 5 ? 10 : norm >= 2 ? 5 : norm >= 1 ? 2 : 1) * mag;
  const top = Math.ceil(max / step) * step;
  const ticks: number[] = [];
  for (let v = 0; v <= top + step / 2; v += step) {
    ticks.push(Math.round(v / step) * step);
  }
  return ticks;
}

// --- Overview ------------------------------------------------------------------

export function OverviewView({
  app,
  metrics,
  actions,
  errors,
  onView,
  viewHref,
  onRetry,
}: {
  app: AppDetail;
  metrics: Panel<{ hours: number; summary: MetricsSummary }>;
  actions: ActionsPanel;
  errors: Panel<ErrorsSummary>;
  onView: (view: ViewId) => void;
  /** Canonical URL for a view (real links: new-tab keeps working). */
  viewHref: (view: ViewId) => string;
  onRetry: () => void;
}) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      {metrics.kind === "loading" && <Loading label="Loading overview" />}
      {metrics.kind === "error" && <Err message={metrics.message} onRetry={onRetry} />}
      {metrics.kind === "ready" && (
        <OverviewReady summary={metrics.value.summary} hours={metrics.value.hours} />
      )}
      <div class={x(ui.minW0, v.grid2col)}>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Latest deploy">
          <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
            <div class={x(ui.mb3, ui.flex, ui.minW0, ui.itemsCenter, ui.justifyBetween, ui.gap3)}>
              <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Latest deploy">
                Latest deploy
              </h2>
              <a
                class={x(v.link, ui.shrink0, ui.textSm)}
                href={viewHref("deploys")}
                onclick={(e: Event) => linkTo(e, () => onView("deploys"))}
              >
                View all
              </a>
            </div>
            {app.deploys.length === 0 ? (
              <EmptyState plain icon={<DeploysIcon />} title="No deploys yet">
                Deploys your agent ships will show up here.
              </EmptyState>
            ) : (
              <ul class={`${itemGroup()} ${x(ui.minW0)}`}>
                <DeployRow deploy={app.deploys[0]} />
              </ul>
            )}
          </div>
        </section>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Latest agent actions">
          <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
            <div class={x(ui.mb3, ui.flex, ui.minW0, ui.itemsCenter, ui.justifyBetween, ui.gap3)}>
              <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Latest agent actions">
                Latest agent actions
              </h2>
              <a
                class={x(v.link, ui.shrink0, ui.textSm)}
                href={viewHref("actions")}
                onclick={(e: Event) => linkTo(e, () => onView("actions"))}
              >
                View all
              </a>
            </div>
            {actions.kind === "loading" && (
              <div
                class={x(ui.minW0, ui.flexCol, ui.gap2)}
                role="status"
                aria-label="Loading actions"
              >
                <div class={`${skeleton()} ${x(v.h8, ui.wFull)}`} />
                <div class={`${skeleton()} ${x(v.h8, ui.wFull)}`} />
                <div class={`${skeleton()} ${x(v.h8, ui.wFull)}`} />
              </div>
            )}
            {actions.kind === "error" && (
              <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.opacity60)} role="alert">
                Couldn't load actions: {actions.message}
              </p>
            )}
            {actions.kind === "ready" &&
              (actions.state.actions.length === 0 ? (
                <EmptyState plain icon={<ActionsIcon />} title="No agent actions yet">
                  Your agent's tool calls will show up here.
                </EmptyState>
              ) : (
                <ul class={`${itemGroup()} ${x(ui.minW0)}`}>
                  {actions.state.actions.slice(0, 5).map((a) => (
                    <li key={a.id} class={`${item()} ${x(ui.minW0, ui.textSm2)}`}>
                      <span class={`${outcomeBadge(a.outcome)} ${x(ui.shrink0)}`} title={a.outcome}>
                        {a.outcome}
                      </span>
                      <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.textXs)} title={a.summary}>
                        {a.summary || a.tool}
                      </span>
                      <span
                        class={x(ui.shrink0, ui.whitespaceNowrap, ui.textXs, ui.opacity60)}
                        title={when(a.at)}
                      >
                        {timeAgo(a.at)}
                      </span>
                    </li>
                  ))}
                </ul>
              ))}
          </div>
        </section>
      </div>
      {errors.kind === "ready" && errors.value.issues.length > 0 && (
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Open errors">
          <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
            <div class={x(ui.mb3, ui.flex, ui.minW0, ui.itemsCenter, ui.justifyBetween, ui.gap3)}>
              <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Open errors">
                Open errors
              </h2>
              <a
                class={x(v.link, ui.shrink0, ui.textSm)}
                href={viewHref("errors")}
                onclick={(e: Event) => linkTo(e, () => onView("errors"))}
              >
                View all
              </a>
            </div>
            <ul class={`${itemGroup()} ${x(ui.minW0)}`}>
              {errors.value.issues
                .filter((i) => i.status === "open")
                .slice(0, 3)
                .map((i) => (
                  <li key={i.fingerprint} class={`${item()} ${x(ui.minW0, ui.textSm2)}`}>
                    <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.textXs)} title={i.message}>
                      {i.message}
                    </span>
                    <span class={x(ui.shrink0, ui.whitespaceNowrap, ui.textXs, ui.opacity60)}>
                      {i.count.toLocaleString()}× ·{" "}
                      <span title={when(i.last_seen)}>{timeAgo(i.last_seen)}</span>
                    </span>
                  </li>
                ))}
            </ul>
          </div>
        </section>
      )}
    </div>
  );
}

function OverviewReady({ summary, hours }: { summary: MetricsSummary; hours: number }) {
  const errorRate = fmtRate(summary.s5xx, summary.requests);
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <div class={x(ui.minW0, v.gridStats)}>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Requests">
          <StatCard
            icon={<MetricsIcon size={16} />}
            label="Requests"
            value={summary.requests.toLocaleString()}
            pill={halfChange(summary.buckets)}
            pillTitle="Requests in the second half of the range vs the first half"
            sub="in range"
          />
        </section>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Visitors">
          <StatCard
            icon={<OverviewIcon size={16} />}
            label="Visitors"
            value={summary.visitors.toLocaleString()}
            sub="daily uniques, summed"
          />
        </section>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Error rate">
          <StatCard
            icon={<ErrorsIcon size={16} />}
            label="Error rate"
            value={errorRate}
            pill={summary.s5xx > 0 ? `${summary.s5xx.toLocaleString()} 5xx` : null}
            sub="server errors share"
          />
        </section>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="p95 latency">
          <StatCard
            icon={<ActionsIcon size={16} />}
            label="p95 latency"
            value={`${summary.p95_ms} ms`}
            pill={`p50 ${summary.p50_ms} ms`}
            sub="response headers"
          />
        </section>
      </div>
      <section class={x(ui.minW0)} aria-label="Requests chart">
        <div class={x(ui.mb3, ui.flex, ui.minW0, ui.itemsCenter, ui.justifyBetween, ui.gap3)}>
          <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Requests">
            Requests
          </h2>
          <div class={x(ui.flex, ui.shrink0, ui.itemsCenter, ui.gap4, ui.textXs, ui.opacity60)}>
            <span class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap15)}>
              <span class={x(v.dot, v.dotPrimary)} aria-hidden="true" />
              This period
            </span>
            <span class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap15)}>
              <span class={x(v.dot)} aria-hidden="true" />
              Errors (4xx + 5xx)
            </span>
          </div>
        </div>
        {summary.buckets.length === 0 ? (
          <EmptyState plain title="No traffic in this range">
            Requests your app serves will show up here.
          </EmptyState>
        ) : (
          <RequestsLine buckets={summary.buckets} hours={hours} />
        )}
      </section>
    </div>
  );
}

function TrafficList({ title, entries }: { title: string; entries: TrafficEntry[] }) {
  return (
    <div class={x(ui.minW0)}>
      <h3 class={x(ui.mb1, ui.minW0, ui.truncate, ui.textSm, ui.fontSemibold)} title={title}>
        {title}
      </h3>
      {entries.length === 0 ? (
        <p class={x(ui.m0, ui.textXs, ui.opacity60)}>Nothing yet.</p>
      ) : (
        <div class={`${tableContainer()} ${x(ui.minW0)}`}>
          <table class={`${table()} ${x(v.tableFixed, ui.wFull)}`}>
            <colgroup>
              <col />
              <col class={x(v.w20)} />
              <col class={x(v.w20)} />
            </colgroup>
            <thead class={tableHeader()}>
              <tr class={tableRow()}>
                <th class={tableHead()} scope="col">
                  {title}
                </th>
                <th class={tableHead()} scope="col">
                  Views
                </th>
                <th class={tableHead()} scope="col">
                  Visitors
                </th>
              </tr>
            </thead>
            <tbody class={tableBody()}>
              {entries.map((e) => (
                <tr class={tableRow()} key={e.key}>
                  <td class={`${tableCell()} ${x(ui.truncate, ui.fontMono)}`} title={e.key}>
                    {e.key}
                  </td>
                  <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                    {e.pageviews.toLocaleString()}
                  </td>
                  <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                    {e.visitors.toLocaleString()}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

// --- Metrics -------------------------------------------------------------------
export function MetricsView({
  metrics,
  onRetry,
}: {
  metrics: Panel<{ hours: number; summary: MetricsSummary }>;
  onRetry: () => void;
}) {
  if (metrics.kind === "loading") {
    return <Loading label="Loading metrics" />;
  }
  if (metrics.kind === "error") {
    return <Err message={metrics.message} onRetry={onRetry} />;
  }
  const { summary, hours } = metrics.value;
  const errorRate = fmtRate(summary.s5xx, summary.requests);
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <div class={x(ui.minW0, v.gridStats)}>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Requests">
          <StatCard
            icon={<MetricsIcon size={16} />}
            label="Requests"
            value={summary.requests.toLocaleString()}
            pill={halfChange(summary.buckets)}
            pillTitle="Requests in the second half of the range vs the first half"
            sub="in range"
          />
        </section>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Visitors">
          <StatCard
            icon={<OverviewIcon size={16} />}
            label="Visitors"
            value={summary.visitors.toLocaleString()}
            sub="daily uniques, summed"
          />
        </section>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Error rate">
          <StatCard
            icon={<ErrorsIcon size={16} />}
            label="Error rate"
            value={errorRate}
            pill={summary.s5xx > 0 ? `${summary.s5xx.toLocaleString()} 5xx` : null}
            sub={`${summary.s4xx.toLocaleString()} client errors (4xx)`}
          />
        </section>
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="p95 latency">
          <StatCard
            icon={<ActionsIcon size={16} />}
            label="p95 latency"
            value={`${summary.p95_ms} ms`}
            pill={`p50 ${summary.p50_ms} ms`}
            sub="response headers"
          />
        </section>
      </div>
      <section
        class={`${card()} ${x(ui.minW0)}`}
        aria-label={summary.buckets.length > 200 ? "Daily requests" : "Hourly requests"}
      >
        <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
          <div class={x(ui.mb3, ui.flex, ui.minW0, ui.itemsCenter, ui.justifyBetween, ui.gap3)}>
            <h2
              class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`}
              title={summary.buckets.length > 200 ? "Daily requests" : "Hourly requests"}
            >
              {summary.buckets.length > 200 ? "Daily requests" : "Hourly requests"}
            </h2>
          </div>
          {summary.buckets.length === 0 ? (
            <EmptyState plain title="No traffic in this range">
              Requests your app serves will show up here.
            </EmptyState>
          ) : (
            <Bars buckets={summary.buckets} hours={hours} />
          )}
        </div>
      </section>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Top paths">
        <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
          <div class={x(ui.mb3, ui.flex, ui.minW0, ui.itemsCenter, ui.justifyBetween, ui.gap3)}>
            <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Top paths">
              Top paths
            </h2>
          </div>
          {summary.top_paths.length === 0 ? (
            <EmptyState plain title="No paths recorded in this range">
              Paths your app serves will show up here.
            </EmptyState>
          ) : (
            <div class={`${tableContainer()} ${x(ui.minW0)}`}>
              <table class={`${table()} ${x(v.tableFixed, ui.wFull)}`}>
                <colgroup>
                  <col />
                  <col class={x(v.w24)} />
                  <col class={x(v.w20)} />
                </colgroup>
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()} scope="col">
                      Path
                    </th>
                    <th class={tableHead()} scope="col">
                      Requests
                    </th>
                    <th class={tableHead()} scope="col">
                      5xx
                    </th>
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {summary.top_paths.map((p) => (
                    <tr class={tableRow()} key={p.path}>
                      <td class={`${tableCell()} ${x(ui.truncate, ui.fontMono)}`} title={p.path}>
                        {p.path}
                      </td>
                      <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                        {p.requests.toLocaleString()}
                      </td>
                      <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                        {p.s5xx.toLocaleString()}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </section>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Traffic">
        <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
          <div class={x(ui.mb3, ui.flex, ui.minW0, ui.itemsCenter, ui.justifyBetween, ui.gap3)}>
            <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Traffic">
              Traffic
            </h2>
          </div>
          {summary.traffic.pageviews === 0 ? (
            <EmptyState plain title="No pageviews in this range">
              Document loads your app serves will show up here.
            </EmptyState>
          ) : (
            <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
              <p class={x(ui.m0, ui.textSm, ui.opacity60)}>
                {summary.traffic.pageviews.toLocaleString()} pageviews ·{" "}
                {summary.traffic.visitors.toLocaleString()} visitors. Script-free: document loads
                only, no cookies, no script.
              </p>
              <div class={x(ui.minW0, v.gridMd2)}>
                <TrafficList title="Pages" entries={summary.traffic.top.page} />
                <TrafficList title="Referrers" entries={summary.traffic.top.referrer} />
                <TrafficList title="UTM sources" entries={summary.traffic.top.utm_source} />
                <TrafficList title="Countries" entries={summary.traffic.top.country} />
                <TrafficList title="Devices" entries={summary.traffic.top.device} />
                <TrafficList title="Browsers" entries={summary.traffic.top.browser} />
              </div>
            </div>
          )}
        </div>
      </section>
    </div>
  );
}

// --- Actions -------------------------------------------------------------------
// Ported from Noite's events.tsx: newest-first feed, cursor pagination.

export function ActionsView({
  panel,
  onMore,
  onRetry,
}: {
  panel: ActionsPanel;
  onMore: () => void;
  onRetry: () => void;
}) {
  if (panel.kind === "loading") {
    return <Loading label="Loading agent actions" />;
  }
  if (panel.kind === "error") {
    return <Err message={panel.message} onRetry={onRetry} />;
  }
  const { actions, next, loadingMore, moreError } = panel.state;
  if (actions.length === 0) {
    return (
      <EmptyState icon={<ActionsIcon />} title="No agent actions yet">
        Your agent's tool calls will show up here.
      </EmptyState>
    );
  }
  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Agent actions">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <div class={`${tableContainer()} ${x(ui.minW0)}`}>
          <table class={`${table()} ${x(v.tableFixed, ui.wFull, v.minW46)}`}>
            <colgroup>
              <col class={x(v.w20)} />
              <col class={x(v.w36)} />
              <col class={x(v.w36)} />
              <col />
              <col class={x(v.w24)} />
              <col class={x(v.w20)} />
            </colgroup>
            <thead class={tableHeader()}>
              <tr class={tableRow()}>
                <th class={tableHead()} scope="col">
                  Time
                </th>
                <th class={tableHead()} scope="col">
                  Client
                </th>
                <th class={tableHead()} scope="col">
                  Tool
                </th>
                <th class={tableHead()} scope="col">
                  Summary
                </th>
                <th class={tableHead()} scope="col">
                  Outcome
                </th>
                <th class={tableHead()} scope="col">
                  Duration
                </th>
              </tr>
            </thead>
            <tbody class={tableBody()}>
              {actions.map((a) => (
                <tr class={tableRow()} key={a.id}>
                  <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`} title={when(a.at)}>
                    {timeAgo(a.at)}
                  </td>
                  <td class={`${tableCell()} ${x(ui.truncate)}`} title={a.by}>
                    {a.by}
                  </td>
                  <td class={`${tableCell()} ${x(ui.truncate, ui.fontMono)}`} title={a.tool}>
                    {a.tool}
                  </td>
                  <td class={`${tableCell()} ${x(ui.truncate)}`} title={a.summary}>
                    {a.summary}
                  </td>
                  <td class={`${tableCell()} ${x(ui.minW0)}`}>
                    <span class={outcomeBadge(a.outcome)} title={a.outcome}>
                      {a.outcome}
                    </span>
                    {a.error_code && (
                      <span
                        class={x(ui.block, ui.truncate, ui.fontMono, ui.opacity60)}
                        title={a.error_code}
                      >
                        {a.error_code}
                      </span>
                    )}
                  </td>
                  <td
                    class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}
                  >{`${(a.duration_ms / 1000).toFixed(1)}s`}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
        {moreError && (
          <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.opacity60)} role="alert">
            Couldn't load more actions: {moreError}
          </p>
        )}
        {next && (
          <button
            type="button"
            class={`${button()} ${x(ui.mt3)}`}
            disabled={loadingMore}
            onclick={onMore}
          >
            {loadingMore && <span class={spinner({ size: "sm" })} aria-hidden="true" />}
            {loadingMore ? "Loading…" : "Load more"}
          </button>
        )}
      </div>
    </section>
  );
}

// --- Deploys -------------------------------------------------------------------
// Ported from Noite's deploys.tsx: status badge, sha + copy, expandable row.

function DeployRow({ deploy }: { deploy: ConsoleDeploy }) {
  return (
    <li class={`${item()} ${x(ui.minW0, ui.textSm2)}`}>
      <span class={`${statusBadge(deploy.status)} ${x(ui.shrink0)}`} title={deploy.status}>
        {deploy.status}
      </span>
      <span class={x(ui.shrink0, ui.truncate, ui.fontMono)} title={deploy.sha}>
        {shortSha(deploy.sha)}
      </span>
      <CopyButton value={deploy.sha} label="Copy full SHA" />
      {deploy.created_at !== null && (
        <span
          class={x(ui.shrink0, ui.whitespaceNowrap, ui.textXs, ui.opacity60)}
          title={when(deploy.created_at)}
        >
          {timeAgo(deploy.created_at)}
        </span>
      )}
      <span class={x(ui.shrink0, ui.whitespaceNowrap, ui.textXs, ui.opacity60)}>
        {deploy.duration_ms == null ? "" : `${(deploy.duration_ms / 1000).toFixed(1)}s`}
      </span>
    </li>
  );
}

export function DeploysView({
  app,
  expanded,
  onToggle,
  onRolledBack,
  onShowChanges,
  jumpToDeploy,
  onJumpConsumed,
}: {
  app: AppDetail;
  expanded: string[];
  onToggle: (id: string) => void;
  onRolledBack: () => void;
  onShowChanges: (sha: string) => void;
  /** A `?deploy=` deep link for the view to expand, then consume. */
  jumpToDeploy: string | null;
  onJumpConsumed: () => void;
}) {
  // The live version is the newest successful deploy (the list is newest
  // first; /apps/{slug} has no last_deploy field).
  const liveSha = app.deploys.find((d) => d.status === "success")?.sha ?? null;
  const confirmTarget = atom<ConsoleDeploy | null>(null);
  const retryTarget = atom<ConsoleDeploy | null>(null);
  const confirmPreviewAction = atom<"promote" | "discard" | null>(null);
  const busy = atom(false);
  const error = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const jumpBusy = atom(false);

  // A `deploy_failed` alert deep link (`?deploy=`): expand the named row
  // on mount, then drop the param — the Errors view's `jump` works the
  // same way. An unknown id just consumes the param.
  if (jumpToDeploy !== null && !jumpBusy()) {
    jumpBusy.set(true);
    onJumpConsumed();
    if (app.deploys.some((d) => d.deploy_id === jumpToDeploy) && !expanded.includes(jumpToDeploy)) {
      onToggle(jumpToDeploy);
    }
  }

  async function rollback(target: ConsoleDeploy): Promise<void> {
    if (busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      const out = await deploysActions.rollbackApp.run({ slug: app.slug, sha: target.sha });
      notice.set(
        `Rolled back to ${shortSha(target.sha)}: deploy ${out.deploy?.status ?? "building"}.`,
      );
      confirmTarget.set(null);
      onRolledBack();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function retry(target: ConsoleDeploy): Promise<void> {
    if (busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      const out = await deploysActions.retryDeploy.run({ slug: app.slug, sha: target.sha });
      notice.set(`Retried ${shortSha(target.sha)}: deploy ${out.deploy?.status ?? "building"}.`);
      retryTarget.set(null);
      onRolledBack();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function promote(): Promise<void> {
    if (busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      const out = await deploysActions.promotePreview.run({ slug: app.slug });
      notice.set(
        `Promoted ${shortSha(out.sha ?? "")} to live: deploy ${out.deploy?.status ?? "building"}.`,
      );
      confirmPreviewAction.set(null);
      onRolledBack();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function discard(): Promise<void> {
    if (busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await deploysActions.discardPreview.run({ slug: app.slug });
      notice.set("Preview discarded. Live is untouched.");
      confirmPreviewAction.set(null);
      onRolledBack();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  if (app.deploys.length === 0) {
    return (
      <EmptyState icon={<DeploysIcon />} title="No deploys yet">
        Deploys your agent ships will show up here.
      </EmptyState>
    );
  }
  const target = confirmTarget();
  const retrying = retryTarget();
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      {notice() && (
        <div class={`${alert()} ${x(v.toneSuccess, ui.minW0)}`} role="status">
          <span class={x(ui.minW0, ui.breakWords)}>{notice()}</span>
        </div>
      )}
      {app.preview && (
        <section
          class={x(v.bordered, ui.hairline, ui.surface, ui.minW0, v.roundedBox, ui.p3)}
          aria-label="Active preview"
        >
          <div class={x(ui.flex, ui.minW0, ui.flexWrap, ui.itemsCenter, v.gap25, ui.textSm)}>
            <span
              class={`${statusBadge(app.preview.status)} ${x(ui.shrink0)}`}
              title={app.preview.status}
            >
              {app.preview.status}
            </span>
            <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)} title={app.preview.sha}>
              Preview {shortSha(app.preview.sha)}
            </span>
            <span
              class={x(ui.shrink0, ui.whitespaceNowrap, ui.textXs, ui.opacity60)}
              title={when(app.preview.updated_at)}
            >
              {timeAgo(app.preview.updated_at)}
            </span>
          </div>
          <div class={x(ui.mt2, ui.flex, ui.minW0, ui.itemsCenter, ui.gap2, ui.textSm2)}>
            <a
              class={x(v.link, ui.minW0, ui.flex1, ui.truncate)}
              href={app.preview.url}
              title={app.preview.url}
              target="_blank"
              rel="noreferrer"
            >
              {app.preview.url}
            </a>
            <CopyButton value={app.preview.url} label="Copy preview URL" />
          </div>
          <p class={x(ui.m0, ui.mt1, ui.minW0, ui.breakWords, ui.textXs, ui.opacity60)}>
            Trial URL with a fresh, empty data namespace. Live is untouched until you promote.
          </p>
          <div class={x(ui.mt2, ui.flex, ui.minW0, ui.flexWrap, ui.gap2)}>
            <button
              type="button"
              class={button({ size: "sm" })}
              disabled={busy()}
              onclick={() => confirmPreviewAction.set("promote")}
            >
              Promote
            </button>
            <button
              type="button"
              class={button({ variant: "outline", size: "sm" })}
              disabled={busy()}
              onclick={() => confirmPreviewAction.set("discard")}
            >
              Discard
            </button>
          </div>
          {error() && confirmPreviewAction() && (
            <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
              <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
            </div>
          )}
        </section>
      )}
      {app.deploys.map((d) => {
        const open = expanded.includes(d.deploy_id);
        const canRollback = d.status === "success" && d.sha !== liveSha;
        const retryable =
          d.status === "failed" || d.status === "cancelled" || d.status === "stalled";
        return (
          <section
            class={`${collapsible()} ${x(ui.minW0, v.coll)}`}
            key={d.deploy_id}
            aria-label={`Deploy ${shortSha(d.sha)}`}
          >
            <div class={x(v.collTitle, ui.flex, ui.minW0, ui.itemsCenter, v.gap25, ui.textSm)}>
              <button
                type="button"
                class={x(ui.flex, ui.minW0, ui.flex1, ui.itemsCenter, v.gap25, ui.textLeft)}
                aria-expanded={ariaState(open)}
                onclick={() => onToggle(d.deploy_id)}
              >
                <span class={`${statusBadge(d.status)} ${x(ui.shrink0)}`} title={d.status}>
                  {d.status}
                </span>
                <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)} title={d.sha}>
                  {shortSha(d.sha)}
                </span>
                {d.created_at !== null && (
                  <span
                    class={x(ui.shrink0, ui.whitespaceNowrap, ui.textXs, ui.opacity60)}
                    title={when(d.created_at)}
                  >
                    {timeAgo(d.created_at)}
                  </span>
                )}
              </button>
              {canRollback && (
                <button
                  type="button"
                  class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.hairline, v.bordered, ui.shrink0)}`}
                  title={`Roll back to ${shortSha(d.sha)}`}
                  aria-label={`Roll back to ${shortSha(d.sha)}`}
                  onclick={() => confirmTarget.set(d)}
                >
                  Roll back
                </button>
              )}
              {retryable && (
                <button
                  type="button"
                  class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.hairline, v.bordered, ui.shrink0)}`}
                  title={`Retry deploy ${shortSha(d.sha)}`}
                  aria-label={`Retry deploy ${shortSha(d.sha)}`}
                  onclick={() => retryTarget.set(d)}
                >
                  Retry
                </button>
              )}
              <span class={x(ui.shrink0, ui.whitespaceNowrap, ui.textXs, ui.opacity60)}>
                {d.duration_ms == null ? "" : `${(d.duration_ms / 1000).toFixed(1)}s`}
              </span>
              <span class={x(open ? v.chevOpen : v.chev)} aria-hidden="true">
                <ChevronDownIcon size={14} />
              </span>
            </div>
            {open && (
              <div class={x(v.collContent, ui.minW0)}>
                <div class={x(ui.minW0, ui.flexCol, ui.gap2, ui.textSm2)}>
                  <div class={x(ui.flex, ui.minW0, ui.gap3)}>
                    <span class={x(v.w90, ui.shrink0, ui.opacity60)}>Commit</span>
                    <span class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
                      <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)} title={d.sha}>
                        {d.sha}
                      </span>
                      <CopyButton value={d.sha} label="Copy full SHA" />
                    </span>
                  </div>
                  {d.created_at !== null && (
                    <div class={x(ui.flex, ui.minW0, ui.gap3)}>
                      <span class={x(v.w90, ui.shrink0, ui.opacity60)}>Created</span>
                      <span class={x(ui.minW0, ui.flex1, ui.truncate)} title={when(d.created_at)}>
                        {when(d.created_at)}
                      </span>
                    </div>
                  )}
                  <div class={x(ui.flex, ui.minW0, ui.gap3)}>
                    <span class={x(v.w90, ui.shrink0, ui.opacity60)}>URL</span>
                    <span class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
                      <a
                        class={x(v.link, ui.minW0, ui.flex1, ui.breakAll)}
                        href={app.url}
                        title={app.url}
                      >
                        {app.url}
                      </a>
                      <CopyButton value={app.url} label="Copy app URL" />
                    </span>
                  </div>
                  <div class={x(ui.flex, ui.minW0, ui.gap3)}>
                    <span class={x(v.w90, ui.shrink0, ui.opacity60)}>Changes</span>
                    <span class={x(ui.minW0, ui.flex1)}>
                      <button
                        type="button"
                        class={x(v.link)}
                        title={`Show what changed in ${d.sha}`}
                        onclick={() => onShowChanges(d.sha)}
                      >
                        What changed in {shortSha(d.sha)}
                      </button>
                    </span>
                  </div>
                  {d.message && (
                    <p
                      class={`${alert({ variant: "destructive" })} ${x(ui.m0, ui.minW0)}`}
                      role="alert"
                    >
                      <span class={x(ui.minW0, ui.breakAll)} title={d.message}>
                        {d.message}
                      </span>
                    </p>
                  )}
                  {canRollback && (
                    <div class={x(ui.flex, ui.minW0, ui.gap3)}>
                      <span class={x(v.w90, ui.shrink0, ui.opacity60)}>Rollback</span>
                      <span class={x(ui.flex, ui.minW0, ui.flex1)}>
                        <button
                          type="button"
                          class={`${button({ variant: "outline", size: "sm" })} ${x(ui.minW0, ui.shrink0)}`}
                          onclick={() => confirmTarget.set(d)}
                        >
                          <span class={x(ui.truncate)}>Roll back to this version</span>
                        </button>
                      </span>
                    </div>
                  )}
                  {retryable && (
                    <div class={x(ui.flex, ui.minW0, ui.gap3)}>
                      <span class={x(v.w90, ui.shrink0, ui.opacity60)}>Retry</span>
                      <span class={x(ui.flex, ui.minW0, ui.flex1)}>
                        <button
                          type="button"
                          class={`${button({ variant: "outline", size: "sm" })} ${x(ui.minW0, ui.shrink0)}`}
                          onclick={() => retryTarget.set(d)}
                        >
                          <span class={x(ui.truncate)}>Retry this deploy</span>
                        </button>
                      </span>
                    </div>
                  )}
                </div>
              </div>
            )}
          </section>
        );
      })}
      {target && (
        <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label="Confirm rollback">
          <button
            type="button"
            class={dialogBackdrop()}
            aria-label="Close"
            onclick={() => confirmTarget.set(null)}
          />
          <div class={`${dialogContent()} ${x(ui.minW0)}`}>
            <h3
              class={x(ui.mb2, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
              title={target.sha}
            >
              Roll back to {shortSha(target.sha)}?
            </h3>
            {target.message && (
              <p
                class={x(ui.mb2, ui.minW0, ui.truncate, ui.textSm, ui.opacity70)}
                title={target.message}
              >
                {target.message}
              </p>
            )}
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
              Makes a new commit restoring this version's files, then deploys it. Counts against
              today's rollback budget.
            </p>
            {error() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
              </div>
            )}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => confirmTarget.set(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button({ variant: "destructive" })}
                disabled={busy()}
                onclick={() => void rollback(target)}
              >
                {busy() ? "Rolling back…" : "Roll back"}
              </button>
            </div>
          </div>
        </div>
      )}
      {retrying && (
        <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label="Confirm retry">
          <button
            type="button"
            class={dialogBackdrop()}
            aria-label="Close"
            onclick={() => retryTarget.set(null)}
          />
          <div class={`${dialogContent()} ${x(ui.minW0)}`}>
            <h3
              class={x(ui.mb2, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
              title={retrying.sha}
            >
              Retry deploy {shortSha(retrying.sha)}?
            </h3>
            {retrying.message && (
              <p
                class={x(ui.mb2, ui.minW0, ui.truncate, ui.textSm, ui.opacity70)}
                title={retrying.message}
              >
                {retrying.message}
              </p>
            )}
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
              Queues a new production attempt for the same commit. The failed attempt stays in the
              list.
            </p>
            {error() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
              </div>
            )}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => retryTarget.set(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button()}
                disabled={busy()}
                onclick={() => void retry(retrying)}
              >
                {busy() ? "Retrying…" : "Retry"}
              </button>
            </div>
          </div>
        </div>
      )}
      {confirmPreviewAction() === "promote" && app.preview && (
        <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label="Confirm promote">
          <button
            type="button"
            class={dialogBackdrop()}
            aria-label="Close"
            onclick={() => confirmPreviewAction.set(null)}
          />
          <div class={`${dialogContent()} ${x(ui.minW0)}`}>
            <h3
              class={x(ui.mb2, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
              title={app.preview.sha}
            >
              Promote preview {shortSha(app.preview.sha)} to live?
            </h3>
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
              Fast-forwards main to the preview commit and deploys it normally. The preview goes
              away and the live URL serves the promoted version.
            </p>
            {error() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
              </div>
            )}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => confirmPreviewAction.set(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button()}
                disabled={busy()}
                onclick={() => void promote()}
              >
                {busy() ? "Promoting…" : "Promote"}
              </button>
            </div>
          </div>
        </div>
      )}
      {confirmPreviewAction() === "discard" && app.preview && (
        <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label="Confirm discard">
          <button
            type="button"
            class={dialogBackdrop()}
            aria-label="Close"
            onclick={() => confirmPreviewAction.set(null)}
          />
          <div class={`${dialogContent()} ${x(ui.minW0)}`}>
            <h3
              class={x(ui.mb2, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
              title={app.preview.sha}
            >
              Discard preview {shortSha(app.preview.sha)}?
            </h3>
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
              Stops the preview fleet and removes its trial state. Live is untouched.
            </p>
            {error() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
              </div>
            )}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => confirmPreviewAction.set(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button({ variant: "destructive" })}
                disabled={busy()}
                onclick={() => void discard()}
              >
                {busy() ? "Discarding…" : "Discard"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

// Logs and Errors live in `views/logs.tsx` and `views/errors.tsx` (wave 2):
// imported directly by `console.tsx`. The shared pieces above stay here.

// --- Secrets -------------------------------------------------------------------

export function SecretsView({
  canWrite,
  slug,
  panel,
  onRetry,
  onChanged,
}: {
  /** False for collaborators: names stay visible, writes hide. */
  canWrite: boolean;
  slug: string;
  panel: Panel<SecretsSummary>;
  onRetry: () => void;
  onChanged: () => void;
}) {
  const name = atom("");
  const value = atom("");
  const showValue = atom(false);
  const busy = atom(false);
  const error = atom<string | null>(null);
  const notice = atom<string | null>(null);
  const replaceTarget = atom<string | null>(null);
  const replaceValue = atom("");
  const showReplace = atom(false);
  const removeTarget = atom<string | null>(null);

  async function addSecret(): Promise<void> {
    const key = name().trim();
    if (!key || !value() || busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await secretsActions.setSecret.run({ slug, name: key, value: value() });
      notice.set(`Set ${key}. Takes effect on the next deploy.`);
      name.set("");
      value.set("");
      showValue.set(false);
      onChanged();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function replaceSecret(): Promise<void> {
    const key = replaceTarget();
    if (!key || !replaceValue() || busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await secretsActions.setSecret.run({ slug, name: key, value: replaceValue() });
      notice.set(`Replaced ${key}. Takes effect on the next deploy.`);
      replaceTarget.set(null);
      replaceValue.set("");
      showReplace.set(false);
      onChanged();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function removeSecret(): Promise<void> {
    const key = removeTarget();
    if (!key || busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await secretsActions.unsetSecret.run({ slug, name: key });
      notice.set(`Removed ${key}. Takes effect on the next deploy.`);
      removeTarget.set(null);
      onChanged();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  if (panel.kind === "loading") {
    return <Loading label="Loading secrets" />;
  }
  if (panel.kind === "error") {
    return <Err message={panel.message} onRetry={onRetry} />;
  }
  const secrets = panel.value.secrets;
  const replacing = replaceTarget();
  const removing = removeTarget();
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="About secrets">
        <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
          <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.opacity60)}>
            Add them here or have your agent set them over MCP. Values are write-only: they're
            encrypted on the server, never shown again, and reach the app as Worker env vars when it
            redeploys.
          </p>
        </div>
      </section>
      {notice() && (
        <div class={`${alert()} ${x(v.toneSuccess, ui.minW0)}`} role="status">
          <span class={x(ui.minW0, ui.breakWords)}>{notice()}</span>
        </div>
      )}
      {error() && !replacing && !removing && (
        <div class={`${alert({ variant: "destructive" })} ${x(ui.minW0)}`} role="alert">
          <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
        </div>
      )}
      {canWrite ? (
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Add secret">
          <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
            <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Add secret">
              Add secret
            </h2>
            <div class={x(ui.mt1, ui.minW0, v.rowSm)}>
              <label class={`${field()} ${x(ui.minW0, ui.flex1)}`}>
                <span class={x(ui.flex, ui.itemsCenter, ui.justifyBetween)}>
                  <span class={x(ui.textSm)}>Name</span>
                </span>
                <input
                  type="text"
                  class={`${input()} ${x(ui.wFull, ui.minW0, ui.fontMono)}`}
                  placeholder="API_KEY"
                  autocomplete="off"
                  spellcheck={false}
                  value={name()}
                  disabled={busy()}
                  oninput={(e: Event) =>
                    name.set((e.target as HTMLInputElement).value.toUpperCase())
                  }
                />
              </label>
              <label class={`${field()} ${x(ui.minW0, ui.flex1)}`}>
                <span class={x(ui.flex, ui.itemsCenter, ui.justifyBetween)}>
                  <span class={x(ui.textSm)}>Value</span>
                </span>
                <span class={`${buttonGroup()} ${x(ui.wFull, ui.minW0)}`}>
                  <input
                    type={showValue() ? "text" : "password"}
                    class={`${input()} ${x(ui.minW0, ui.flex1, ui.fontMono)}`}
                    placeholder="Write-only, never shown again"
                    autocomplete="new-password"
                    value={value()}
                    disabled={busy()}
                    oninput={(e: Event) => value.set((e.target as HTMLInputElement).value)}
                  />
                  <button
                    type="button"
                    class={`${button({ size: "icon" })} ${x(ui.shrink0)}`}
                    aria-label={showValue() ? "Hide value" : "Show value"}
                    aria-pressed={ariaState(showValue())}
                    disabled={busy()}
                    onclick={() => showValue.set(!showValue())}
                  >
                    {showValue() ? <EyeOffIcon size={16} /> : <EyeIcon size={16} />}
                  </button>
                </span>
              </label>
            </div>
            <p
              class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}
              title="Names match ^[A-Z_][A-Z0-9_]{0,63}$; values are at most 4 KiB."
            >
              Names match ^[A-Z_][A-Z0-9_]&#123;0,63&#125;$, values at most 4 KiB.
            </p>
            <div class={x(ui.mt2, ui.minW0)}>
              <button
                type="button"
                class={`${button({ size: "sm" })} ${x(ui.shrink0)}`}
                disabled={!name().trim() || !value() || busy()}
                onclick={() => void addSecret()}
              >
                {busy() ? "Setting…" : "Add secret"}
              </button>
            </div>
          </div>
        </section>
      ) : (
        <div class={`${alert()} ${x(v.toneInfo, ui.minW0)}`} role="note">
          <span class={x(ui.minW0, ui.breakWords)}>
            Secret values stay hidden and only the app owner can add or remove them. Ask the owner
            to add anything this app needs.
          </span>
        </div>
      )}
      {secrets.length === 0 ? (
        <EmptyState icon={<SecretsIcon />} title="No secrets set">
          {canWrite
            ? "Add an API key or token above, or ask your agent to set one."
            : "Nothing here yet. Ask the app owner to add the secrets this app needs."}
        </EmptyState>
      ) : (
        <section class={`${card()} ${x(ui.minW0)}`} aria-label="Secrets">
          <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
            <div class={`${tableContainer()} ${x(ui.minW0)}`}>
              <table class={`${table()} ${x(v.tableFixed, ui.wFull)}`}>
                {canWrite ? (
                  <colgroup>
                    <col />
                    <col class={x(v.w28)} />
                    <col class={x(v.w36)} />
                  </colgroup>
                ) : (
                  <colgroup>
                    <col />
                    <col class={x(v.w28)} />
                  </colgroup>
                )}
                <thead class={tableHeader()}>
                  <tr class={tableRow()}>
                    <th class={tableHead()} scope="col">
                      Name
                    </th>
                    <th class={tableHead()} scope="col">
                      Updated
                    </th>
                    {canWrite ? (
                      <th class={tableHead()} scope="col">
                        <span class={`${tableHead()} ${x(ui.srOnly)}`}>Actions</span>
                      </th>
                    ) : null}
                  </tr>
                </thead>
                <tbody class={tableBody()}>
                  {secrets.map((s) => (
                    <tr class={tableRow()} key={s.name}>
                      <td class={`${tableCell()} ${x(ui.minW0)}`}>
                        <span class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
                          <span
                            class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)}
                            title={s.name}
                          >
                            {s.name}
                          </span>
                          <CopyButton value={s.name} label={`Copy ${s.name}`} />
                        </span>
                      </td>
                      <td
                        class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}
                        title={when(s.updated_at)}
                      >
                        {timeAgo(s.updated_at)}
                      </td>
                      {canWrite ? (
                        <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                          <span class={x(ui.flex, ui.itemsCenter, ui.justifyEnd, ui.gap1)}>
                            <button
                              type="button"
                              class={`${button({ variant: "ghost", size: "xs" })} ${x(ui.shrink0)}`}
                              disabled={busy()}
                              onclick={() => {
                                error.set(null);
                                replaceValue.set("");
                                showReplace.set(false);
                                replaceTarget.set(s.name);
                              }}
                            >
                              Replace
                            </button>
                            <button
                              type="button"
                              class={`${button({ variant: "ghost", size: "xs" })} ${x(ui.shrink0, ui.dangerText)}`}
                              disabled={busy()}
                              onclick={() => {
                                error.set(null);
                                removeTarget.set(s.name);
                              }}
                            >
                              Remove
                            </button>
                          </span>
                        </td>
                      ) : null}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        </section>
      )}
      {replacing && canWrite && (
        <div
          class={x(v.overlay)}
          role="dialog"
          aria-modal="true"
          aria-label={`Replace ${replacing}`}
        >
          <button
            type="button"
            class={dialogBackdrop()}
            aria-label="Close"
            onclick={() => replaceTarget.set(null)}
          />
          <div class={`${dialogContent()} ${x(ui.minW0)}`}>
            <h3
              class={x(ui.mb2, ui.minW0, ui.truncate, ui.fontMono, ui.textBase, ui.fontSemibold)}
              title={replacing}
            >
              Replace {replacing}
            </h3>
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
              The old value stops working on the next deploy. The new value is write-only and never
              shown again.
            </p>
            <label class={`${field()} ${x(ui.mt3, ui.minW0)}`}>
              <span class={x(ui.flex, ui.itemsCenter, ui.justifyBetween)}>
                <span class={x(ui.textSm)}>New value</span>
              </span>
              <span class={`${buttonGroup()} ${x(ui.wFull, ui.minW0)}`}>
                <input
                  type={showReplace() ? "text" : "password"}
                  class={`${input()} ${x(ui.minW0, ui.flex1, ui.fontMono)}`}
                  placeholder="New value"
                  autocomplete="new-password"
                  value={replaceValue()}
                  disabled={busy()}
                  oninput={(e: Event) => replaceValue.set((e.target as HTMLInputElement).value)}
                />
                <button
                  type="button"
                  class={`${button({ size: "icon" })} ${x(ui.shrink0)}`}
                  aria-label={showReplace() ? "Hide value" : "Show value"}
                  aria-pressed={ariaState(showReplace())}
                  disabled={busy()}
                  onclick={() => showReplace.set(!showReplace())}
                >
                  {showReplace() ? <EyeOffIcon size={16} /> : <EyeIcon size={16} />}
                </button>
              </span>
            </label>
            {error() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
              </div>
            )}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => replaceTarget.set(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button()}
                disabled={!replaceValue() || busy()}
                onclick={() => void replaceSecret()}
              >
                {busy() ? "Replacing…" : "Replace secret"}
              </button>
            </div>
          </div>
        </div>
      )}
      {removing && canWrite && (
        <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label={`Remove ${removing}`}>
          <button
            type="button"
            class={dialogBackdrop()}
            aria-label="Close"
            onclick={() => removeTarget.set(null)}
          />
          <div class={`${dialogContent()} ${x(ui.minW0)}`}>
            <h3
              class={x(ui.mb2, ui.minW0, ui.truncate, ui.fontMono, ui.textBase, ui.fontSemibold)}
              title={removing}
            >
              Remove {removing}?
            </h3>
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
              The app loses this secret on the next deploy. This cannot be undone.
            </p>
            {error() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
              </div>
            )}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => removeTarget.set(null)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button({ variant: "destructive" })}
                disabled={busy()}
                onclick={() => void removeSecret()}
              >
                {busy() ? "Removing…" : "Remove secret"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

// --- Custom domain -------------------------------------------------------------
// Settings → Custom domain card (spec §7.7): Pro-gated add form, the DNS
// records with copy buttons while pending, live status badges, refresh,
// and remove behind a confirm modal. Server data rides the `panel` from
// console.tsx; input text and the modal are local atoms. Owner-only: the
// card renders only for the app owner.

function domainBadge(status: string): string {
  const base = badge({ variant: "outline" });
  if (status === "active") {
    return `${base} ${x(v.toneSuccess)}`;
  }
  if (status === "failed") {
    return `${base} ${x(v.toneError)}`;
  }
  return `${base} ${x(v.toneWarning)}`;
}

// Copy buttons inside scrollable rows: ghost icon buttons. (The old
// `tooltip-left` bubble came from daisyUI CSS, which is gone; the CopyButton
// tooltip now depends on its own migration in `common.tsx`.)
const copyLeftClass = `${button({ variant: "ghost", size: "iconSm" })} ${x(ui.shrink0)}`;

export function DomainsCard({
  slug,
  panel,
  onAdd,
  onRefresh,
  onRemove,
  onRetry,
}: {
  slug: string;
  panel: Panel<DomainsSummary>;
  onAdd: (hostname: string) => Promise<void>;
  onRefresh: () => Promise<void>;
  onRemove: () => Promise<void>;
  onRetry: () => void;
}) {
  const hostname = atom("");
  const busy = atom<null | "add" | "refresh" | "remove">(null);
  const failure = atom<string | null>(null);
  const confirmRemove = atom(false);

  async function run(kind: "add" | "refresh" | "remove", fn: () => Promise<void>) {
    busy.set(kind);
    failure.set(null);
    try {
      await fn();
    } catch (err: unknown) {
      failure.set(String(err).replace(/^Error: /, ""));
    } finally {
      busy.set(null);
    }
  }

  if (panel.kind === "loading") {
    return <Loading label="Loading custom domain" />;
  }
  if (panel.kind === "error") {
    return <Err message={panel.message} onRetry={onRetry} />;
  }
  const summary = panel.value;
  const isPro = summary.plan === "pro";
  const domain = summary.domains[0] ?? null;
  const working = busy() !== null;

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Custom domain">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <div class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
          <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.flex1, ui.truncate, ui.textBase)}`}>
            Custom domain
          </h2>
          {!isPro && (
            <span class={`${badge({ variant: "outline" })} ${x(v.toneInfo, ui.shrink0)}`}>Pro</span>
          )}
        </div>
        {failure() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt3)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{failure()}</span>
          </div>
        )}
        {!domain && (
          <div class={x(ui.mt3, ui.minW0)}>
            {isPro ? (
              <form
                class={x(ui.minW0, ui.flexCol, ui.gap2)}
                onsubmit={(e: Event) => {
                  e.preventDefault();
                  const name = hostname().trim();
                  if (!name || working) {
                    return;
                  }
                  void run("add", () => onAdd(name));
                }}
              >
                <label class={`${field()} ${x(ui.minW0)}`}>
                  <span class={x(ui.textSm, ui.mb1, ui.block, ui.textSm2, ui.opacity60)}>
                    One per app, e.g. shop.example.com. Point a CNAME at the target shown after
                    adding, then wait for validation.
                  </span>
                  <input
                    type="text"
                    class={`${input()} ${x(ui.wFull, ui.minW0)}`}
                    placeholder="shop.example.com"
                    value={hostname()}
                    oninput={(e: Event) => hostname.set((e.target as HTMLInputElement).value)}
                    disabled={working}
                  />
                </label>
                <button
                  type="submit"
                  class={`${button({ size: "sm" })} ${x(v.wFit)}`}
                  disabled={working || !hostname().trim()}
                >
                  {busy() === "add" ? "Adding…" : "Add domain"}
                </button>
              </form>
            ) : (
              <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
                Custom domains need Outer Pro — one per app. Upgrade in billing, then add your
                hostname here (or ask your agent to call `add_domain`).
              </p>
            )}
          </div>
        )}
        {domain && (
          <div class={x(ui.mt3, ui.minW0, ui.flexCol, ui.gap3)}>
            <div class={x(ui.flex, ui.minW0, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
              <span
                class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono, ui.textBase)}
                title={domain.hostname}
              >
                {domain.hostname}
              </span>
              <span
                class={`${domainBadge(domain.status)} ${x(ui.shrink0)}`}
                title={domain.ssl_status ? `certificate: ${domain.ssl_status}` : domain.status}
              >
                {domain.status}
              </span>
            </div>
            {domain.status === "failed" && domain.reason && (
              <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity70)}>
                {domain.reason}
              </p>
            )}
            {domain.status !== "active" && (
              <dl class={x(ui.m0, ui.minW0, ui.flexCol, ui.gap2, ui.roundedLg, ui.sunken, ui.p3)}>
                <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)}>
                  <dt class={x(v.w52, ui.shrink0, ui.fontMono, ui.opacity60)}>CNAME</dt>
                  <dd class={x(ui.m0, ui.flex, ui.minW0, ui.flex1, ui.itemsCenter, ui.gap2)}>
                    {domain.cname_target ? (
                      <>
                        <span
                          class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)}
                          title={`${domain.hostname} → ${domain.cname_target}`}
                        >
                          {domain.hostname} → {domain.cname_target}
                        </span>
                        <CopyButton
                          value={domain.cname_target}
                          label="Copy CNAME target"
                          class={copyLeftClass}
                        />
                      </>
                    ) : (
                      <span class={x(ui.minW0, ui.flex1, ui.breakWords)}>
                        Ask your platform operator for the CNAME target.
                      </span>
                    )}
                  </dd>
                </div>
                {domain.txt_records.map((rec) => (
                  <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)} key={rec.name}>
                    <dt class={x(v.w52, ui.shrink0, ui.fontMono, ui.opacity60)}>TXT</dt>
                    <dd class={x(ui.m0, ui.flex, ui.minW0, ui.flex1, ui.itemsCenter, ui.gap2)}>
                      <span
                        class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)}
                        title={`${rec.name}: ${rec.value}`}
                      >
                        {rec.name}: {rec.value}
                      </span>
                      <CopyButton
                        value={rec.value}
                        label={`Copy TXT value for ${rec.name}`}
                        class={copyLeftClass}
                      />
                    </dd>
                  </div>
                ))}
              </dl>
            )}
            <div class={x(ui.flex, ui.minW0, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
              <button
                type="button"
                class={button({ size: "sm" })}
                disabled={working}
                onclick={() => void run("refresh", onRefresh)}
              >
                {busy() === "refresh" ? "Refreshing…" : "Refresh status"}
              </button>
              <button
                type="button"
                class={`${button({ variant: "outline", size: "sm" })} ${x(v.toneError)}`}
                disabled={working}
                onclick={() => confirmRemove.set(true)}
              >
                Remove
              </button>
            </div>
          </div>
        )}
        {confirmRemove() && domain && (
          <div
            class={x(v.overlay)}
            role="dialog"
            aria-modal="true"
            aria-label="Remove custom domain"
          >
            <div class={`${dialogContent()} ${x(ui.minW0)}`}>
              <h3
                class={x(ui.m0, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
                title={domain.hostname}
              >
                Remove {domain.hostname}?
              </h3>
              <p class={x(ui.minW0, ui.breakWords, ui.textSm2, ui.opacity70)}>
                The hostname stops serving {slug} immediately, its Cloudflare certificate is
                deleted, and cached pages are purged.
              </p>
              <div class={dialogFooter()}>
                <button
                  type="button"
                  class={button({ size: "sm" })}
                  disabled={busy() === "remove"}
                  onclick={() => confirmRemove.set(false)}
                >
                  Keep
                </button>
                <button
                  type="button"
                  class={button({ variant: "destructive", size: "sm" })}
                  disabled={busy() === "remove"}
                  onclick={() => {
                    void run("remove", onRemove).then(() => {
                      if (!failure()) {
                        confirmRemove.set(false);
                        hostname.set("");
                      }
                    });
                  }}
                >
                  {busy() === "remove" ? "Removing…" : "Remove domain"}
                </button>
              </div>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}

// --- Settings --------------------------------------------------------------------

function collaboratorAction(
  name: "list_collaborators" | "add_collaborator" | "remove_collaborator",
) {
  const action = collaboratorActions.find((a) => a.name === name);
  if (!action) {
    throw new Error(`${name} is unavailable`);
  }
  return action;
}

export function CollaboratorsCard({
  app,
  panel,
  onRetry,
  onChanged,
}: {
  app: AppDetail;
  panel: Panel<CollaboratorsSummary>;
  onRetry: () => void;
  onChanged: () => void;
}) {
  const busy = atom(false);
  const error = atom<string | null>(null);
  const confirming = atom<string | null>(null);
  if (panel.kind === "loading") {
    return <Loading label="Loading collaborators" />;
  }
  if (panel.kind === "error") {
    return (
      <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
        <Err message={panel.message} />
        <div class={x(ui.minW0)}>
          <button type="button" class={button({ size: "sm" })} onclick={onRetry}>
            Retry
          </button>
        </div>
      </div>
    );
  }
  const summary = panel.value;
  const isOwner = summary.role === "owner";
  const isPro = summary.owner_plan === "pro";
  const entries = summary.collaborators;

  async function invite(): Promise<void> {
    const input = document.getElementById("collab-email") as HTMLInputElement | null;
    const email = (input?.value ?? "").trim();
    if (!email) {
      error.set("Type an email address to invite.");
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await collaboratorAction("add_collaborator").run({ app: app.slug, email });
      if (input) {
        input.value = "";
      }
      onChanged();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  async function remove(email: string): Promise<void> {
    busy.set(true);
    error.set(null);
    try {
      await collaboratorAction("remove_collaborator").run({ app: app.slug, email });
      confirming.set(null);
      onChanged();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Collaborators">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <div class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
          <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.flex1, ui.textBase)}`}>
            Collaborators
          </h2>
          <span
            class={`${badge({ variant: "outline" })} ${x(v.badgeSm, ui.shrink0)}`}
            title={`${entries.length} of 10 collaborator slots used`}
          >
            {entries.length} / 10
          </span>
          {isOwner && !isPro && (
            <span
              class={`${badge({ variant: "outline" })} ${x(v.badgeSm, ui.shrink0)}`}
              title="Collaborators are a Pro feature"
            >
              Pro
            </span>
          )}
        </div>
        {isOwner && !isPro && (
          <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
            Collaborators are a Pro feature. Upgrade to Pro to invite people to your apps — up to 10
            per app.
          </p>
        )}
        {!isOwner && (
          <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
            Shared with you — you can change this app, but only the owner manages collaborators.
          </p>
        )}
        {isOwner && (
          <div class={x(ui.minW0, v.rowSmEnd)}>
            <label class={`${field()} ${x(ui.minW0, ui.flex1)}`} for="collab-email">
              <span class={x(ui.flex, ui.itemsCenter, ui.justifyBetween, ui.minW0)}>
                <span
                  class={x(ui.textSm, ui.truncate)}
                  title="The collaborator's email: they get an invite email and the app shows in their list once they sign in"
                >
                  Email to invite
                </span>
              </span>
              <input
                type="email"
                id="collab-email"
                class={`${input()} ${x(ui.wFull, ui.minW0)}`}
                maxlength="320"
                placeholder="friend@example.com"
                disabled={busy() || !isPro}
              />
            </label>
            <button
              type="button"
              class={`${button({ variant: "secondary" })} ${x(ui.minW0, ui.shrink0)}`}
              disabled={busy() || !isPro}
              title={isPro ? "Invite this address" : "Collaborators are a Pro feature"}
              onclick={() => void invite()}
            >
              {busy() ? "Inviting…" : "Invite"}
            </button>
          </div>
        )}
        {isOwner && (
          <p class={x(ui.m0, ui.minW0, ui.textSm, ui.opacity60)}>
            Collaborators can change and deploy the code, and every deploy makes the app's secrets
            available to that code as env vars — so they can read every secret.
          </p>
        )}
        {error() && (
          <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.dangerText)} role="alert">
            {error()}
          </p>
        )}
        {entries.length === 0 ? (
          <EmptyState icon={<UsersIcon />} title="No collaborators" plain>
            {isOwner
              ? "Invite someone by email and they show here once added."
              : "Nobody else has been invited to this app."}
          </EmptyState>
        ) : (
          <div class={`${tableContainer()} ${x(ui.minW0)}`}>
            <table class={`${table()} ${x(v.tableFixed, ui.wFull)}`}>
              <colgroup>
                <col />
                <col class={x(v.w24)} />
                <col class={x(v.colSm)} />
                {isOwner && <col class={x(v.w20)} />}
              </colgroup>
              <thead class={tableHeader()}>
                <tr class={tableRow()}>
                  <th class={tableHead()} scope="col">
                    Email
                  </th>
                  <th class={tableHead()} scope="col">
                    Status
                  </th>
                  <th scope="col" class={`${tableHead()} ${x(v.cellSm)}`}>
                    Added
                  </th>
                  {isOwner && (
                    <th class={tableHead()} scope="col">
                      <span class={x(ui.srOnly)}>Remove</span>
                    </th>
                  )}
                </tr>
              </thead>
              <tbody class={tableBody()}>
                {entries.map((entry) => (
                  <tr class={tableRow()} key={entry.email}>
                    <td class={`${tableCell()} ${x(ui.minW0)}`}>
                      <span class={x(ui.block, ui.minW0, ui.truncate)} title={entry.email}>
                        {entry.email}
                      </span>
                    </td>
                    <td class={tableCell()}>
                      <span
                        class={`${badge({ variant: "outline" })} ${x(v.badgeSm, entry.status === "joined" ? v.toneSuccess : v.toneInfo)}`}
                        title={
                          entry.status === "joined"
                            ? "Signed in and linked"
                            : "Invited, hasn't signed in yet"
                        }
                      >
                        {entry.status === "joined" ? "Joined" : "Pending"}
                      </span>
                    </td>
                    <td
                      class={`${tableCell()} ${x(ui.whitespaceNowrap, v.cellSm)}`}
                      title={when(entry.added_at)}
                    >
                      {timeAgo(entry.added_at)}
                    </td>
                    {isOwner && (
                      <td class={`${tableCell()} ${x(ui.textRight)}`}>
                        <button
                          type="button"
                          class={`${button({ variant: "ghost", size: "xs" })} ${x(ui.shrink0)}`}
                          disabled={busy()}
                          title={`Remove ${entry.email}`}
                          aria-label={`Remove ${entry.email}`}
                          onclick={() => confirming.set(entry.email)}
                        >
                          Remove
                        </button>
                      </td>
                    )}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        {confirming() && (
          <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label="Confirm removal">
            <div class={`${dialogContent()} ${x(ui.minW0)}`}>
              <h3
                class={x(ui.m0, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
                title={`Remove ${confirming()}`}
              >
                Remove {confirming()}?
              </h3>
              <p class={x(ui.minW0, ui.breakWords, ui.py3, ui.textSm, ui.opacity70)}>
                They lose access to {app.slug} immediately. They keep their Outer account and can be
                re-invited later.
              </p>
              <div class={dialogFooter()}>
                <button
                  type="button"
                  class={button({ variant: "ghost" })}
                  disabled={busy()}
                  onclick={() => confirming.set(null)}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  class={button({ variant: "destructive" })}
                  disabled={busy()}
                  onclick={() => void remove(confirming() ?? "")}
                >
                  {busy() ? "Removing…" : "Remove"}
                </button>
              </div>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}

export function SettingsView({
  app,
  plan,
  onRefresh,
  onDeleted,
  collaborators,
  onCollaboratorsRetry,
  onCollaboratorsChanged,
  domains,
  onAddDomain,
  onRefreshDomains,
  onRemoveDomain,
  onRetryDomains,
}: {
  app: AppDetail;
  plan: string;
  onRefresh: () => void;
  onDeleted: () => void;
  collaborators: Panel<CollaboratorsSummary>;
  onCollaboratorsRetry: () => void;
  onCollaboratorsChanged: () => void;
  domains: Panel<DomainsSummary>;
  onAddDomain: (hostname: string) => Promise<void>;
  onRefreshDomains: () => Promise<void>;
  onRemoveDomain: () => Promise<void>;
  onRetryDomains: () => void;
}) {
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Settings">
        <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
          <dl class={x(ui.m0, ui.minW0, ui.flexCol, ui.gap2)}>
            <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)}>
              <dt class={x(v.w90, ui.shrink0, ui.opacity60)}>App</dt>
              <dd class={x(ui.m0, ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
                <span class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)} title={app.slug}>
                  {app.slug}
                </span>
                <CopyButton value={app.slug} label="Copy app slug" />
              </dd>
            </div>
            <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)}>
              <dt class={x(v.w90, ui.shrink0, ui.opacity60)}>URL</dt>
              <dd class={x(ui.m0, ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
                <a
                  class={x(v.link, ui.minW0, ui.flex1, ui.truncate)}
                  href={app.url}
                  title={app.url}
                >
                  {app.url}
                </a>
                <CopyButton value={app.url} label="Copy app URL" />
              </dd>
            </div>
            <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)}>
              <dt class={x(v.w90, ui.shrink0, ui.opacity60)}>Status</dt>
              <dd class={x(ui.m0, ui.minW0, ui.flex1)}>
                <span class={statusBadge(app.status)} title={app.status}>
                  {app.status}
                </span>
              </dd>
            </div>
            <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)}>
              <dt class={x(v.w90, ui.shrink0, ui.opacity60)}>Your role</dt>
              <dd class={x(ui.m0, ui.minW0, ui.flex1, ui.truncate)} title={app.role}>
                {app.role}
              </dd>
            </div>
            <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)}>
              <dt class={x(v.w90, ui.shrink0, ui.opacity60)}>Last request</dt>
              <dd
                class={x(ui.m0, ui.minW0, ui.flex1, ui.truncate)}
                title={app.last_request_at ? when(app.last_request_at) : ""}
              >
                {app.last_request_at ? timeAgo(app.last_request_at) : "never"}
              </dd>
            </div>
            {app.deletes_at != null && (
              <div class={x(ui.flex, ui.minW0, ui.gap3, ui.textSm2)}>
                <dt class={x(v.w90, ui.shrink0, ui.opacity60)}>Deletes</dt>
                <dd class={x(ui.m0, ui.minW0, ui.flex1, ui.truncate)} title={when(app.deletes_at)}>
                  {timeAgo(app.deletes_at)}
                </dd>
              </div>
            )}
          </dl>
        </div>
      </section>
      {app.role === "owner" && <VisibilityCard app={app} plan={plan} onRefresh={onRefresh} />}
      {app.role === "owner" && <VisitorAccessCard app={app} plan={plan} onRefresh={onRefresh} />}
      {app.role === "owner" && <AdultsOnlyCard app={app} onRefresh={onRefresh} />}
      {app.role === "owner" && <BrowserTelemetryCard app={app} onRefresh={onRefresh} />}
      {app.role === "owner" && <KeepWarmCard app={app} plan={plan} onRefresh={onRefresh} />}
      {!app.admin && <NotifyCard app={app} onRefresh={onRefresh} />}
      {app.role === "owner" && (
        <DomainsCard
          slug={app.slug}
          panel={domains}
          onAdd={onAddDomain}
          onRefresh={onRefreshDomains}
          onRemove={onRemoveDomain}
          onRetry={onRetryDomains}
        />
      )}
      {app.role === "owner" && <ExportCard app={app} plan={plan} />}
      <CollaboratorsCard
        app={app}
        panel={collaborators}
        onRetry={onCollaboratorsRetry}
        onChanged={onCollaboratorsChanged}
      />
      {app.role === "owner" && <DangerZone app={app} onDeleted={onDeleted} />}
    </div>
  );
}

function VisibilityCard({
  app,
  plan,
  onRefresh,
}: {
  app: AppDetail;
  plan: string;
  onRefresh: () => void;
}) {
  const pending = atom<"unlisted" | "public" | null>(null);
  const error = atom<string | null>(null);
  const isPro = plan === "pro";

  async function change(visibility: "unlisted" | "public"): Promise<void> {
    if (visibility === app.visibility || pending() !== null) {
      return;
    }
    pending.set(visibility);
    error.set(null);
    try {
      await settingsActions.setVisibility.run({ slug: app.slug, visibility });
      onRefresh();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      pending.set(null);
    }
  }

  function option(
    value: "unlisted" | "public",
    title: string,
    explainer: string,
    disabled: boolean,
    badgeText: string | null,
  ) {
    return (
      <label
        class={`${x(ui.flex, ui.minW0, ui.cursorPointer, ui.itemsStart, ui.gap3, v.roundedBox, v.bordered, ui.hairline, ui.p3)}${disabled ? ` ${x(ui.opacity60)}` : ""}`}
      >
        <Radio
          value={value}
          disabled={disabled || pending() !== null}
          aria-label={title}
          class={(s) => `${radio({ checked: s.checked })} ${x(v.mt05, ui.shrink0)}`}
        >
          <RadioIndicator keepMounted class={(s) => radioIndicator({ checked: s.checked })} />
        </Radio>
        <span class={x(ui.minW0, ui.flex1)}>
          <span class={x(ui.flex, ui.minW0, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
            <strong class={x(ui.minW0, ui.truncate)}>{title}</strong>
            {badgeText && (
              <span
                class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.toneInfo, ui.shrink0)}`}
                title={badgeText}
              >
                {badgeText}
              </span>
            )}
          </span>
          <span class={x(v.mt05, ui.block, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
            {explainer}
          </span>
        </span>
      </label>
    );
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Visibility">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Visibility">
          Visibility
          {pending() && (
            <span class={`${spinner({ size: "sm" })} ${x(ui.shrink0)}`} aria-label="Saving" />
          )}
        </h2>
        <RadioGroup
          value={app.visibility}
          onValueChange={(next) => {
            // The group only offers the two visibilities; anything else
            // is not a selection and must not reach the API.
            if (next === "unlisted" || next === "public") {
              void change(next);
            }
          }}
          class={x(ui.minW0, ui.flexCol, ui.gap2)}
          aria-label="Visibility"
        >
          {option(
            "unlisted",
            "Unlisted",
            "Anyone with the link can open it; search engines are kept out. Always free.",
            false,
            null,
          )}
          {option(
            "public",
            "Public",
            "Anyone can open it; search engines may index it. Public apps are a Pro feature.",
            !isPro,
            isPro ? null : "Pro",
          )}
        </RadioGroup>
        {error() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
          </div>
        )}
      </div>
    </section>
  );
}

// Settings → Visitor access card: the app's PIN/password gate (owner-only).
// Open serves everyone; PIN (4-8 digits) and password (8-128 chars) lock
// every host and path behind the unlock form. PIN/password need Pro;
// opening never does. The secret input never renders the stored value.
function VisitorAccessCard({
  app,
  plan,
  onRefresh,
}: {
  app: AppDetail;
  plan: string;
  onRefresh: () => void;
}) {
  const picked = atom<"open" | "pin" | "password">(
    app.access === "pin" || app.access === "password" ? app.access : "open",
  );
  const secret = atom("");
  const pending = atom<boolean | null>(null);
  const error = atom<string | null>(null);
  const isPro = plan === "pro";
  const needsSecret = picked() === "pin" || picked() === "password";

  async function save(): Promise<void> {
    if (pending() !== null) {
      return;
    }
    const mode = picked();
    if (mode === "pin" && !/^\d{4,8}$/.test(secret())) {
      error.set("The PIN must be 4-8 digits.");
      return;
    }
    if (mode === "password" && (secret().length < 8 || secret().length > 128)) {
      error.set("The password must be 8-128 characters.");
      return;
    }
    pending.set(true);
    error.set(null);
    try {
      await settingsActions.setAccess.run({
        slug: app.slug,
        mode,
        secret: mode === "open" ? undefined : secret(),
      });
      secret.set("");
      onRefresh();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      pending.set(null);
    }
  }

  function option(
    value: "open" | "pin" | "password",
    title: string,
    explainer: string,
    disabled: boolean,
    badgeText: string | null,
  ) {
    return (
      <label
        class={`${x(ui.flex, ui.minW0, ui.cursorPointer, ui.itemsStart, ui.gap3, v.roundedBox, v.bordered, ui.hairline, ui.p3)}${disabled ? ` ${x(ui.opacity60)}` : ""}`}
      >
        <Radio
          value={value}
          disabled={disabled || pending() !== null}
          aria-label={title}
          class={(s) => `${radio({ checked: s.checked })} ${x(v.mt05, ui.shrink0)}`}
        >
          <RadioIndicator keepMounted class={(s) => radioIndicator({ checked: s.checked })} />
        </Radio>
        <span class={x(ui.minW0, ui.flex1)}>
          <span class={x(ui.flex, ui.minW0, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
            <strong class={x(ui.minW0, ui.truncate)}>{title}</strong>
            {app.access === value && (
              <span
                class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.toneSuccess, ui.shrink0)}`}
                title="The gate in force"
              >
                Current
              </span>
            )}
            {badgeText && (
              <span
                class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.toneInfo, ui.shrink0)}`}
                title={badgeText}
              >
                {badgeText}
              </span>
            )}
          </span>
          <span class={x(v.mt05, ui.block, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
            {explainer}
          </span>
        </span>
      </label>
    );
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Visitor access">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Visitor access">
          Visitor access
          {!isPro && (
            <span
              class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.toneInfo, ui.shrink0)}`}
              title="A PIN or password gate is a Pro feature"
            >
              Pro
            </span>
          )}
          {pending() && (
            <span class={`${spinner({ size: "sm" })} ${x(ui.shrink0)}`} aria-label="Saving" />
          )}
        </h2>
        <RadioGroup
          value={picked()}
          onValueChange={(next) => {
            // Only a real gate selection lands; anything else leaves the
            // picker and its error alone.
            if (next === "open" || next === "pin" || next === "password") {
              picked.set(next);
              error.set(null);
            }
          }}
          class={x(ui.minW0, ui.flexCol, ui.gap2)}
          aria-label="Visitor access"
        >
          {option(
            "open",
            "Open",
            "Everyone walks in. Always free, even to remove a gate left by a downgrade.",
            false,
            null,
          )}
          {option(
            "pin",
            "PIN",
            "Visitors type a 4-8 digit PIN to enter. Changing it signs everyone out.",
            !isPro,
            isPro ? null : "Pro",
          )}
          {option(
            "password",
            "Password",
            "Visitors type a password (8-128 characters) to enter. Changing it signs everyone out.",
            !isPro,
            isPro ? null : "Pro",
          )}
        </RadioGroup>
        {needsSecret &&
          (isPro ? (
            <div class={x(ui.mt2, ui.minW0, v.rowSmEnd)}>
              <label
                class={`${field()} ${x(ui.minW0, ui.flex1)}`}
                for={`access-secret-${app.slug}`}
              >
                <span class={x(ui.textSm, ui.minW0, ui.breakWords)}>
                  {picked() === "pin" ? "New PIN (4-8 digits)" : "New password (8-128 characters)"}
                </span>
                <input
                  id={`access-secret-${app.slug}`}
                  class={`${input()} ${x(ui.wFull, ui.minW0)}`}
                  type={picked() === "pin" ? "text" : "password"}
                  // ilha's input attributes omit `inputmode`; the PIN
                  // field needs the numeric keyboard.
                  {...(picked() === "pin" ? { inputmode: "numeric" } : {})}
                  autocomplete={picked() === "pin" ? "one-time-code" : "new-password"}
                  value={secret()}
                  disabled={pending() !== null}
                  oninput={(e: Event) => {
                    secret.set((e.target as HTMLInputElement).value);
                  }}
                />
              </label>
              <button
                type="button"
                class={`${button({ variant: "secondary", size: "sm" })} ${x(ui.minW0, ui.shrink0)}`}
                disabled={pending() !== null || secret().length === 0}
                title={picked() === app.access ? "Change the secret" : "Lock the app"}
                onclick={() => void save()}
              >
                {pending() ? "Saving…" : "Save"}
              </button>
            </div>
          ) : (
            <p class={x(ui.m0, ui.mt2, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
              A PIN or password gate needs Outer Pro. Upgrade in billing, then set it here (or ask
              your agent to call `set_access`).
            </p>
          ))}
        {!needsSecret && picked() !== app.access && (
          <div class={x(ui.mt2, ui.minW0)}>
            <button
              type="button"
              class={`${button({ variant: "secondary", size: "sm" })} ${x(ui.minW0, ui.shrink0)}`}
              disabled={pending() !== null}
              title="Remove the gate"
              onclick={() => void save()}
            >
              {pending() ? "Saving…" : "Save"}
            </button>
          </div>
        )}
        {error() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
          </div>
        )}
      </div>
    </section>
  );
}

// Settings → Adults-only card: the app's 18+ flag (owner-only, every
// plan). When on, visitors confirm they are an adult before the app serves
// them — after the visitor gate, when one is set. The confirmation lasts
// 30 days per host.
function AdultsOnlyCard({ app, onRefresh }: { app: AppDetail; onRefresh: () => void }) {
  const pending = atom<boolean | null>(null);
  const error = atom<string | null>(null);

  async function change(adults_only: boolean): Promise<void> {
    if (adults_only === app.adults_only || pending() !== null) {
      return;
    }
    pending.set(true);
    error.set(null);
    try {
      await settingsActions.setAdultsOnly.run({ slug: app.slug, adults_only });
      onRefresh();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      pending.set(null);
    }
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Adults only">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Adults only">
          Adults only
          {app.adults_only && (
            <span
              class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.toneWarning, ui.shrink0)}`}
              title="Visitors confirm they are 18 or older"
            >
              18+
            </span>
          )}
          {pending() && (
            <span class={`${spinner({ size: "sm" })} ${x(ui.shrink0)}`} aria-label="Saving" />
          )}
        </h2>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
          When on, visitors confirm they are 18 or older before the app serves them — after the
          visitor gate, when one is set. The confirmation lasts 30 days per address.
        </p>
        <div class={`${field()} ${x(ui.minW0)}`}>
          <label class={`${label()} ${x(ui.minW0, ui.cursorPointer, ui.justifyStart, ui.gap3)}`}>
            <Switch
              checked={app.adults_only}
              onCheckedChange={(next) => void change(next)}
              disabled={pending() !== null}
              aria-label="Mark this app adults-only (18+)"
              class={(s) => `${switchRoot({ checked: s.checked })} ${x(ui.shrink0)}`}
            >
              <SwitchThumb class={(s) => switchThumb({ checked: s.checked })} />
            </Switch>
            <span class={x(ui.textSm, ui.minW0, ui.breakWords)}>
              {app.adults_only ? "18+ — visitors confirm their age" : "Everyone — no age check"}
            </span>
          </label>
        </div>
        {error() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
          </div>
        )}
      </div>
    </section>
  );
}

// Settings → Browser errors card: the page-beacon capture switch
// (owner-only, every plan). When on, page crashes and failed page loads
// land in Errors as `browser`-source issues; when off, the injection stops
// and the beacon drops its reports.
function BrowserTelemetryCard({ app, onRefresh }: { app: AppDetail; onRefresh: () => void }) {
  const pending = atom<boolean | null>(null);
  const error = atom<string | null>(null);

  async function change(on: boolean): Promise<void> {
    if (on === app.browser_telemetry || pending() !== null) {
      return;
    }
    pending.set(true);
    error.set(null);
    try {
      await settingsActions.setBrowserTelemetry.run({ slug: app.slug, on });
      onRefresh();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      pending.set(null);
    }
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Browser errors">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Browser errors">
          Browser errors
          {app.browser_telemetry && (
            <span
              class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.toneInfo, ui.shrink0)}`}
              title="The page beacon reports crashes"
            >
              On
            </span>
          )}
          {pending() && (
            <span class={`${spinner({ size: "sm" })} ${x(ui.shrink0)}`} aria-label="Saving" />
          )}
        </h2>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
          When on, the app reports page crashes and failed page loads as browser-source issues in
          Errors. Turn it off to stop the capture.
        </p>
        <div class={`${field()} ${x(ui.minW0)}`}>
          <label class={`${label()} ${x(ui.minW0, ui.cursorPointer, ui.justifyStart, ui.gap3)}`}>
            <Switch
              checked={app.browser_telemetry}
              onCheckedChange={(next) => void change(next)}
              disabled={pending() !== null}
              aria-label="Capture browser errors from this app's pages"
              class={(s) => `${switchRoot({ checked: s.checked })} ${x(ui.shrink0)}`}
            >
              <SwitchThumb class={(s) => switchThumb({ checked: s.checked })} />
            </Switch>
            <span class={x(ui.textSm, ui.minW0, ui.breakWords)}>
              {app.browser_telemetry ? "On — pages report crashes" : "Off — no browser capture"}
            </span>
          </label>
        </div>
        {error() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
          </div>
        )}
      </div>
    </section>
  );
}

// Settings → Export code card (spec §7.5): Pro-gated zip download of the
// whole tree. Owner-only: the card renders only for the app owner (like
// VisibilityCard and DomainsCard). The version picker lists the app's
// deploys (same shas as the Code view); the download navigates the browser
// to the one-hour presigned URL.
function ExportCard({ app, plan }: { app: AppDetail; plan: string }) {
  const picked = atom("");
  const busy = atom(false);
  const error = atom<string | null>(null);
  const isPro = plan === "pro";
  const deploys = app.deploys ?? [];
  const live = liveDeploySha(deploys);

  async function download(): Promise<void> {
    if (busy() || !isPro) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      const out = await exportActions.exportCode.run({
        slug: app.slug,
        sha: picked() === "" ? undefined : picked(),
      });
      globalThis.location.assign(out.url);
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Export code">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <div class={x(ui.flex, ui.minW0, ui.itemsCenter, ui.gap2)}>
          <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.flex1, ui.truncate, ui.textBase)}`}>
            Export code
          </h2>
          {!isPro && (
            <span
              class={`${badge({ variant: "outline" })} ${x(v.badgeSm, ui.shrink0)}`}
              title="Code export is a Pro feature"
            >
              Pro
            </span>
          )}
        </div>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
          Download the whole app as a zip at the picked version. The link works for one hour.
        </p>
        <div class={x(ui.minW0, v.rowSmEnd)}>
          <label class={`${field()} ${x(ui.minW0, ui.flex1)}`} for={`export-version-${app.slug}`}>
            <span class={x(ui.flex, ui.itemsCenter, ui.justifyBetween, ui.minW0)}>
              <span
                class={x(ui.textSm, ui.truncate)}
                title="The repo version to export (recent deploys with their status)"
              >
                Version{live && picked() !== "" && picked() === live ? " · live" : ""}
              </span>
            </span>
            <select
              id={`export-version-${app.slug}`}
              class={`${nativeSelect({ size: "sm" })} ${x(ui.wFull, ui.minW0)}`}
              value={picked()}
              disabled={!isPro || busy() || deploys.length === 0}
              onchange={(e: Event) => {
                picked.set((e.target as HTMLSelectElement).value);
              }}
            >
              <option value="" title={live ? `Live version ${live}` : "Live version"}>
                {live ? `Live version (${shortSha(live)})` : "Live version"}
              </option>
              {deploys.map((d) => (
                <option
                  key={d.sha}
                  value={d.sha}
                  title={
                    d.created_at === null
                      ? `${d.sha}\n${d.status}`
                      : `${d.sha}\n${d.status}\n${when(d.created_at)}`
                  }
                >
                  {d.created_at === null
                    ? `${shortSha(d.sha)} · ${d.status}`
                    : `${shortSha(d.sha)} · ${d.status} · ${timeAgo(d.created_at)}`}
                </option>
              ))}
            </select>
          </label>
          <button
            type="button"
            class={`${button({ variant: "secondary" })} ${x(ui.minW0, ui.shrink0)}`}
            disabled={!isPro || busy() || deploys.length === 0}
            title={isPro ? "Download the picked version as a zip" : "Code export is a Pro feature"}
            onclick={() => void download()}
          >
            {busy() ? "Preparing…" : "Download .zip"}
          </button>
        </div>
        {error() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
          </div>
        )}
      </div>
    </section>
  );
}

function KeepWarmCard({
  app,
  plan,
  onRefresh,
}: {
  app: AppDetail;
  plan: string;
  onRefresh: () => void;
}) {
  const pending = atom<boolean | null>(null);
  const error = atom<string | null>(null);
  const isPro = plan === "pro";
  // Effective warmth: the stored flag only counts on Pro (a downgrade
  // keeps the flag but the sweep ignores it). Free always renders cold.
  const warm = app.always_on && isPro;
  async function change(on: boolean): Promise<void> {
    if (on === app.always_on || pending() !== null) {
      return;
    }
    pending.set(true);
    error.set(null);
    try {
      await settingsActions.setAlwaysOn.run({ slug: app.slug, on });
      onRefresh();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      pending.set(null);
    }
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Keep warm">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Keep warm">
          Keep warm
          {!isPro && (
            <span
              class={`${badge({ variant: "outline" })} ${x(v.badgeSm, v.toneInfo, ui.shrink0)}`}
              title="Keeping apps warm is a Pro feature"
            >
              Pro
            </span>
          )}
          {pending() && (
            <span class={`${spinner({ size: "sm" })} ${x(ui.shrink0)}`} aria-label="Saving" />
          )}
        </h2>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
          Warm apps skip the idle sleep, so owners never wait out the cold start. On Free the switch
          stays off.
        </p>
        <div class={`${field()} ${x(ui.minW0)}`}>
          <label class={`${label()} ${x(ui.minW0, ui.cursorPointer, ui.justifyStart, ui.gap3)}`}>
            <Switch
              checked={warm}
              onCheckedChange={(next) => void change(next)}
              disabled={!isPro || pending() !== null}
              aria-label="Keep this app warm"
              class={(s) => `${switchRoot({ checked: s.checked })} ${x(ui.shrink0)}`}
            >
              <SwitchThumb class={(s) => switchThumb({ checked: s.checked })} />
            </Switch>
            <span class={x(ui.textSm, ui.minW0, ui.breakWords)}>
              {warm ? "Warm — stays awake" : "Cold — sleeps on idle"}
            </span>
          </label>
        </div>
        {error() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
          </div>
        )}
      </div>
    </section>
  );
}

function NotifyCard({ app, onRefresh }: { app: AppDetail; onRefresh: () => void }) {
  const pending = atom<boolean | null>(null);
  const error = atom<string | null>(null);
  const rotating = atom<boolean | null>(null);
  const rotateError = atom<string | null>(null);
  async function change(on: boolean): Promise<void> {
    if (on === app.notify || pending() !== null) {
      return;
    }
    pending.set(true);
    error.set(null);
    try {
      await notifyActions.setNotifyPreference.run({ slug: app.slug, on });
      onRefresh();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      pending.set(null);
    }
  }

  async function rotate(): Promise<void> {
    if (rotating() !== null) {
      return;
    }
    rotating.set(true);
    rotateError.set(null);
    try {
      await notifyActions.rotateNotifyToken.run({ slug: app.slug });
      onRefresh();
    } catch (err: unknown) {
      rotateError.set(err instanceof Error ? err.message : String(err));
    } finally {
      rotating.set(null);
    }
  }

  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Notification emails">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate)}`} title="Notification emails">
          Notification emails
          {pending() && (
            <span class={`${spinner({ size: "sm" })} ${x(ui.shrink0)}`} aria-label="Saving" />
          )}
        </h2>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
          {app.role === "owner"
            ? "The app can email you when something happens — contact forms, new signups, alerts."
            : "The app can email you when something happens — contact forms, new signups, alerts. Your toggle only affects your own address."}
        </p>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
          Everyone subscribed shares one daily budget: 20 emails on Free, 500 on Pro.
        </p>
        <div class={`${field()} ${x(ui.minW0)}`}>
          <label class={`${label()} ${x(ui.minW0, ui.cursorPointer, ui.justifyStart, ui.gap3)}`}>
            <Switch
              checked={app.notify}
              onCheckedChange={(next) => void change(next)}
              disabled={pending() !== null || app.notify_account_muted === true}
              aria-label="Receive notification emails for this app"
              class={(s) => `${switchRoot({ checked: s.checked })} ${x(ui.shrink0)}`}
            >
              <SwitchThumb class={(s) => switchThumb({ checked: s.checked })} />
            </Switch>
            <span class={x(ui.textSm, ui.minW0, ui.breakWords)}>
              {app.notify ? "On — you'll get these emails" : "Off — you won't get these emails"}
            </span>
            {app.notify_account_muted === true && (
              <span class={x(ui.textSm, ui.minW0, ui.breakWords, ui.opacity60)}>
                Turned off by the “Messages from your apps” switch in{" "}
                <a href="/console?t=account#email-notifications">Account → Email notifications</a>.
              </span>
            )}
          </label>
        </div>
        {app.role === "owner" && (
          <div class={x(ui.minW0, ui.borderT, ui.hairline, v.pt3)}>
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm2, ui.opacity60)}>
              If a token leaks, rotate it. Every issued token stops working at once; the app must
              redeploy to pick up the new one.
            </p>
            <button
              type="button"
              disabled={rotating() !== null}
              onclick={() => void rotate()}
              class={`${button({ variant: "outline", size: "sm" })} ${x(ui.mt2, v.minH11)}`}
            >
              {rotating() ? "Rotating…" : "Rotate notify token"}
            </button>
            {rotateError() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{rotateError()}</span>
              </div>
            )}
          </div>
        )}
        {error() && (
          <div class={`${alert({ variant: "destructive" })} ${x(ui.mt2, ui.minW0)}`} role="alert">
            <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
          </div>
        )}
      </div>
    </section>
  );
}

function DangerZone({ app, onDeleted }: { app: AppDetail; onDeleted: () => void }) {
  const deleteOpen = atom(false);
  const confirm = atom("");
  const busy = atom(false);
  const error = atom<string | null>(null);

  async function remove(): Promise<void> {
    if (confirm() !== app.slug || busy()) {
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await settingsActions.deleteApp.run({ slug: app.slug, confirm: confirm() });
      deleteOpen.set(false);
      confirm.set("");
      onDeleted();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  return (
    <section class={`${card()} ${x(v.borderError, ui.minW0)}`} aria-label="Danger zone">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.minW0, ui.truncate, ui.dangerText)}`} title="Danger zone">
          Danger zone
        </h2>
        <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
          Slug <code class={x(ui.fontMono)}>{app.slug}</code> — hosted apps keep their slug; it
          can't be changed.
        </p>
        <div class={x(ui.minW0, v.rowSm)}>
          <button
            type="button"
            class={`${button({ variant: "destructive", size: "sm" })} ${x(ui.minW0, ui.shrink0)}`}
            onclick={() => {
              error.set(null);
              confirm.set("");
              deleteOpen.set(true);
            }}
          >
            <span class={x(ui.truncate)}>Delete app…</span>
          </button>
        </div>
      </div>
      {deleteOpen() && (
        <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label="Delete app">
          <button
            type="button"
            class={dialogBackdrop()}
            aria-label="Close"
            onclick={() => deleteOpen.set(false)}
          />
          <div class={`${dialogContent()} ${x(ui.minW0)}`}>
            <h3
              class={x(ui.mb2, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
              title={`Delete ${app.slug}?`}
            >
              Delete {app.slug}?
            </h3>
            <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
              Deletes the app, its code, data and files. The name is free to claim again
              immediately.
            </p>
            <label class={`${field()} ${x(ui.mt3, ui.minW0)}`}>
              <span class={x(ui.flex, ui.itemsCenter, ui.justifyBetween)}>
                <span class={x(ui.textSm)}>
                  Type <code class={x(ui.fontMono)}>{app.slug}</code> to confirm
                </span>
              </span>
              <input
                type="text"
                class={`${input()} ${x(ui.wFull, ui.minW0, ui.fontMono)}`}
                placeholder={app.slug}
                autocomplete="off"
                spellcheck={false}
                value={confirm()}
                disabled={busy()}
                oninput={(e: Event) => confirm.set((e.target as HTMLInputElement).value)}
              />
            </label>
            {error() && (
              <div
                class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                role="alert"
              >
                <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
              </div>
            )}
            <div class={dialogFooter()}>
              <button
                type="button"
                class={button({ variant: "ghost" })}
                disabled={busy()}
                onclick={() => deleteOpen.set(false)}
              >
                Cancel
              </button>
              <button
                type="button"
                class={button({ variant: "destructive" })}
                disabled={confirm() !== app.slug || busy()}
                onclick={() => void remove()}
              >
                {busy() ? "Deleting…" : "Delete app"}
              </button>
            </div>
          </div>
        </div>
      )}
    </section>
  );
}

// --- Admin (account) -----------------------------------------------------------

export function AdminView({
  queue,
  stats,
  telemetry,
  isAdmin,
  onRetry,
  onMutated,
  onOpenCode,
}: {
  queue: Panel<ModerationQueue>;
  stats: Panel<AdminStats>;
  telemetry: Panel<TelemetrySummary>;
  isAdmin: boolean;
  onRetry: () => void;
  onMutated: () => void;
  onOpenCode: (slug: string, sha: string | null) => void;
}) {
  if (!isAdmin) {
    return (
      <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
        <div class={`${alert()} ${x(v.toneWarning, ui.minW0)}`} role="alert">
          <span class={x(ui.minW0)}>
            Admins only — this page shows moderation and platform stats.
          </span>
        </div>
      </div>
    );
  }
  return (
    <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
      <ModerationStatsCard panel={stats} onRetry={onRetry} />
      <TelemetryCard panel={telemetry} onRetry={onRetry} />
      <ModerationQueueCard
        panel={queue}
        onRetry={onRetry}
        onMutated={onMutated}
        onOpenCode={onOpenCode}
      />
    </div>
  );
}

// --- Admin moderation (spec §15.3, §13 admin_stats) ------------------------------

function StatCell({ label, value, title }: { label: string; value: string; title?: string }) {
  return (
    <div class={x(ui.minW0)}>
      <div class={x(ui.truncate, ui.textXs, ui.opacity60)} title={label}>
        {label}
      </div>
      <div class={x(ui.minW0, ui.truncate, ui.textLg, ui.fontSemibold)} title={title ?? value}>
        {value}
      </div>
    </div>
  );
}

function ModerationStatsCard({
  panel,
  onRetry,
}: {
  panel: Panel<AdminStats>;
  onRetry: () => void;
}) {
  if (panel.kind === "loading") {
    return <Loading label="Loading admin stats" />;
  }
  if (panel.kind === "error") {
    return (
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Overview">
        <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.textBase)}`}>Overview</h2>
          <Err message={panel.message} onRetry={onRetry} />
        </div>
      </section>
    );
  }
  const s = panel.value;
  const plans = s.accounts_by_plan.map((p) => `${p.plan}: ${p.accounts}`).join(", ");
  const secs = (ms: number | null): string => (ms === null ? "—" : `${(ms / 1000).toFixed(1)}s`);
  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Overview">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.textBase)}`}>Overview</h2>
        <div class={x(ui.minW0, v.gridAdmin)}>
          <StatCell
            label="Accounts"
            value={String(s.accounts_total)}
            title={plans || "no accounts"}
          />
          <StatCell
            label="Apps awake / asleep"
            value={`${s.apps_awake} / ${s.apps_asleep}`}
            title={`${s.apps_total} total`}
          />
          <StatCell label="Held / suspended" value={`${s.apps_held} / ${s.apps_suspended}`} />
          <StatCell label="Blocked deploys" value={String(s.blocked_deploys)} />
          <StatCell label="Unreviewed checks" value={String(s.unreviewed_checks)} />
          <StatCell label="Build p50 / 7d" value={secs(s.deploy_p50_ms_7d)} />
          <StatCell label="Build p95 / 7d" value={secs(s.deploy_p95_ms_7d)} />
        </div>
        {s.beta && (
          <>
            <h3 class={x(ui.m0, ui.minW0, ui.truncate, v.pt1, ui.textSm, ui.fontSemibold)}>
              Validation (spec §1.3)
            </h3>
            <div class={x(ui.minW0, v.gridAdmin)}>
              {(
                [
                  ["Shared in week 1", s.beta.shared_week1],
                  ["Returned in week 2", s.beta.return_week2],
                  ["Launch price", s.beta.launch_price],
                ] as const
              ).map(([label, r]) => (
                <StatCell
                  key={label}
                  label={label}
                  value={r.of === 0 ? "—" : `${r.pct.toFixed(1)}% (${r.met}/${r.of})`}
                  title={
                    r.of === 0
                      ? "no account or app has completed this window yet"
                      : `${r.met} of ${r.of}`
                  }
                />
              ))}
            </div>
          </>
        )}
        {plans && (
          <p class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)} title={plans}>
            {plans}
          </p>
        )}
      </div>
    </section>
  );
}

interface ModerationConfirm {
  title: string;
  detail: string;
  confirmLabel: string;
  needsReason: boolean;
  run: (reason: string) => Promise<unknown>;
  done: string;
}

function findingRows(
  findings: unknown,
): { path: string; line: string; category: string; score: string }[] {
  if (!Array.isArray(findings)) {
    return [];
  }
  return findings.slice(0, 8).map((raw) => {
    const f = (raw ?? {}) as Record<string, unknown>;
    const path = typeof f["path"] === "string" ? (f["path"] as string) : "—";
    const line = typeof f["line"] === "number" ? `line ${f["line"] as number}` : "";
    const category = typeof f["category"] === "string" ? (f["category"] as string) : "flagged";
    const score = typeof f["score"] === "number" ? (f["score"] as number).toFixed(2) : "";
    return { path, line, category, score };
  });
}

function scoreText(scores: unknown): string | null {
  if (!scores || typeof scores !== "object" || Array.isArray(scores)) {
    return null;
  }
  const entries = Object.entries(scores as Record<string, unknown>)
    .filter(([, v]) => typeof v === "number")
    .map(([k, v]) => `${k}: ${(v as number).toFixed(2)}`);
  return entries.length > 0 ? entries.join(", ") : null;
}

const KIND_LABEL: Record<string, string> = {
  blocked_deploy: "blocked deploy",
  held_app: "held app",
  suspended_app: "suspended app",
  flagged_check: "flagged check",
};

function ModerationQueueCard({
  panel,
  onRetry,
  onMutated,
  onOpenCode,
}: {
  panel: Panel<ModerationQueue>;
  onRetry: () => void;
  onMutated: () => void;
  onOpenCode: (slug: string, sha: string | null) => void;
}) {
  const pending = atom<ModerationConfirm | null>(null);
  const reason = atom("");
  const busy = atom(false);
  const error = atom<string | null>(null);
  const notice = atom<string | null>(null);

  async function confirm(): Promise<void> {
    const target = pending();
    if (!target || busy()) {
      return;
    }
    if (target.needsReason && reason().trim() === "") {
      error.set("A reason is required.");
      return;
    }
    busy.set(true);
    error.set(null);
    try {
      await target.run(reason().trim());
      notice.set(target.done);
      pending.set(null);
      reason.set("");
      onMutated();
    } catch (err: unknown) {
      error.set(err instanceof Error ? err.message : String(err));
    } finally {
      busy.set(false);
    }
  }

  function askReview(item: ModerationQueueItem, verdict: "allow" | "deny"): void {
    const kind = item.kind === "blocked_deploy" ? "deploy" : "app";
    const id = item.kind === "blocked_deploy" ? item.id : item.app_slug;
    pending.set({
      title: `${verdict === "allow" ? "Approve" : "Reject"} ${KIND_LABEL[item.kind] ?? item.kind}?`,
      detail:
        verdict === "allow"
          ? kind === "deploy"
            ? `Clears the content-check hashes for ${item.app_slug} and redeploys the blocked commit.`
            : `Lifts the hold on ${item.app_slug}.`
          : "Records the decision and keeps the block in place.",
      confirmLabel: verdict === "allow" ? "Approve" : "Reject",
      needsReason: false,
      run: () => adminModerationActions.adminReview.run({ kind, id, verdict }),
      done: verdict === "allow" ? "Approved." : "Rejection recorded.",
    });
  }

  function askSuspend(slug: string): void {
    pending.set({
      title: `Suspend ${slug}?`,
      detail: "Stops its fleet and purges its cached pages until restored.",
      confirmLabel: "Suspend",
      needsReason: false,
      run: () => adminModerationActions.adminSuspendApp.run({ slug }),
      done: `Suspended ${slug}.`,
    });
  }

  function askRestore(slug: string): void {
    pending.set({
      title: `Restore ${slug}?`,
      detail: "Puts the app back to normal; the wake sweep picks it up on demand.",
      confirmLabel: "Restore",
      needsReason: false,
      run: () => adminModerationActions.adminRestoreApp.run({ slug }),
      done: `Restored ${slug}.`,
    });
  }

  function askBan(item: ModerationQueueItem): void {
    reason.set("");
    pending.set({
      title: `Ban ${item.owner_email ?? item.app_slug}?`,
      detail: `Refuses sign-in for ${item.owner_email ?? "the owner"} and parks every owned app as stopped.`,
      confirmLabel: "Ban account",
      needsReason: true,
      run: (text) =>
        adminModerationActions.adminBanAccount.run({
          email: item.owner_email ?? "",
          reason: text,
        }),
      done: "Account banned.",
    });
  }

  if (panel.kind === "loading") {
    return <Loading label="Loading moderation queue" />;
  }
  if (panel.kind === "error") {
    return (
      <section class={`${card()} ${x(ui.minW0)}`} aria-label="Moderation queue">
        <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
          <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.textBase)}`}>Moderation queue</h2>
          <Err message={panel.message} onRetry={onRetry} />
        </div>
      </section>
    );
  }
  const items = panel.value.items;
  const target = pending();
  return (
    <section class={`${card()} ${x(ui.minW0)}`} aria-label="Moderation queue">
      <div class={`${cardContent()} ${x(ui.flexCol, ui.gap2, v.cardBody, ui.minW0)}`}>
        <h2 class={`${cardTitle()} ${x(ui.m0, ui.minW0, ui.textBase)}`}>Moderation queue</h2>
        {notice() && (
          <div class={`${alert()} ${x(v.toneSuccess, ui.minW0)}`} role="status">
            <span class={x(ui.minW0, ui.breakWords)}>{notice()}</span>
          </div>
        )}
        {items.length === 0 ? (
          <EmptyState plain title="Queue clear">
            Blocked deploys and held apps land here with the gate's findings.
          </EmptyState>
        ) : (
          <div class={x(ui.minW0, ui.flexCol, ui.gap3)}>
            {items.map((item) => {
              const rows = findingRows(item.findings);
              const scores = scoreText(item.scores);
              return (
                <section
                  class={x(v.bordered, ui.hairline, v.roundedBox, ui.minW0)}
                  key={`${item.kind}:${item.id}`}
                  aria-label={`${KIND_LABEL[item.kind] ?? item.kind} ${item.app_slug}`}
                >
                  <div class={x(ui.minW0, ui.flexCol, ui.gap2, ui.p3)}>
                    <div class={x(ui.flex, ui.minW0, ui.flexWrap, ui.itemsCenter, ui.gap2)}>
                      <span class={x(ui.shrink0)}>{KIND_LABEL[item.kind] ?? item.kind}</span>
                      <span
                        class={x(ui.minW0, ui.flex1, ui.truncate, ui.fontMono)}
                        title={item.app_slug}
                      >
                        {item.app_slug}
                      </span>
                      {item.sha && (
                        <span
                          class={x(ui.shrink0, ui.fontMono, ui.textXs, ui.opacity60)}
                          title={item.sha}
                        >
                          {shortSha(item.sha)}
                        </span>
                      )}
                      <span
                        class={x(ui.shrink0, ui.textXs, ui.opacity60)}
                        title={when(item.created_at)}
                      >
                        {timeAgo(item.created_at)}
                      </span>
                    </div>
                    {item.owner_email && (
                      <p
                        class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}
                        title={item.owner_email}
                      >
                        {item.owner_email}
                      </p>
                    )}
                    {rows.length > 0 && (
                      <div class={`${tableContainer()} ${x(ui.minW0)}`}>
                        <table class={`${table()} ${x(v.tableFixed, v.tableXs, ui.wFull)}`}>
                          <colgroup>
                            <col />
                            <col class={x(v.w24)} />
                            <col class={x(v.w16)} />
                          </colgroup>
                          <thead class={tableHeader()}>
                            <tr class={tableRow()}>
                              <th class={tableHead()} scope="col">
                                Chunk
                              </th>
                              <th class={tableHead()} scope="col">
                                Category
                              </th>
                              <th class={tableHead()} scope="col">
                                Score
                              </th>
                            </tr>
                          </thead>
                          <tbody class={tableBody()}>
                            {rows.map((row, i) => (
                              <tr class={tableRow()} key={i}>
                                <td
                                  class={`${tableCell()} ${x(ui.minW0, ui.truncate, ui.fontMono)}`}
                                  title={`${row.path}${row.line ? `, ${row.line}` : ""}`}
                                >
                                  {row.path}
                                  {row.line ? `, ${row.line}` : ""}
                                </td>
                                <td class={`${tableCell()} ${x(ui.truncate)}`} title={row.category}>
                                  {row.category}
                                </td>
                                <td class={`${tableCell()} ${x(ui.whitespaceNowrap)}`}>
                                  {row.score}
                                </td>
                              </tr>
                            ))}
                          </tbody>
                        </table>
                      </div>
                    )}
                    {scores && (
                      <p
                        class={x(
                          ui.m0,
                          ui.minW0,
                          ui.truncate,
                          ui.fontMono,
                          ui.textXs,
                          ui.opacity60,
                        )}
                        title={scores}
                      >
                        {scores}
                      </p>
                    )}
                    {item.reviewed_by && (
                      <p
                        class={x(ui.m0, ui.minW0, ui.truncate, ui.textXs, ui.opacity60)}
                        title={item.reviewed_by}
                      >
                        Reviewed by {item.reviewed_by}
                      </p>
                    )}
                    <div class={x(ui.flex, ui.minW0, ui.flexWrap, ui.gap2)}>
                      <button
                        type="button"
                        class={button({ variant: "outline", size: "xs" })}
                        onclick={() => onOpenCode(item.app_slug, item.sha)}
                      >
                        Code view
                      </button>
                      {(item.kind === "blocked_deploy" || item.kind === "flagged_check") && (
                        <span class={x(ui.contents)}>
                          <button
                            type="button"
                            class={`${button({ variant: "outline", size: "xs" })} ${x(v.toneSuccess)}`}
                            onclick={() => askReview(item, "allow")}
                          >
                            Approve
                          </button>
                          <button
                            type="button"
                            class={`${button({ variant: "outline", size: "xs" })} ${x(v.toneError)}`}
                            onclick={() => askReview(item, "deny")}
                          >
                            Reject
                          </button>
                        </span>
                      )}
                      {item.kind === "held_app" && (
                        <button
                          type="button"
                          class={`${button({ variant: "outline", size: "xs" })} ${x(v.toneWarning)}`}
                          title="Escalate to suspended"
                          onclick={() => askSuspend(item.app_slug)}
                        >
                          Suspend
                        </button>
                      )}
                      {item.kind !== "blocked_deploy" && item.kind !== "flagged_check" && (
                        <button
                          type="button"
                          class={button({ variant: "outline", size: "xs" })}
                          onclick={() => askRestore(item.app_slug)}
                        >
                          Restore
                        </button>
                      )}
                      {item.owner_email && (
                        <button
                          type="button"
                          class={button({ variant: "destructive", size: "xs" })}
                          onclick={() => askBan(item)}
                        >
                          Ban account
                        </button>
                      )}
                    </div>
                  </div>
                </section>
              );
            })}
          </div>
        )}
        {target && (
          <div class={x(v.overlay)} role="dialog" aria-modal="true" aria-label={target.title}>
            <button
              type="button"
              class={dialogBackdrop()}
              aria-label="Close"
              onclick={() => {
                pending.set(null);
                error.set(null);
              }}
            />
            <div class={`${dialogContent()} ${x(ui.minW0)}`}>
              <h3
                class={x(ui.mb2, ui.minW0, ui.truncate, ui.textBase, ui.fontSemibold)}
                title={target.title}
              >
                {target.title}
              </h3>
              <p class={x(ui.m0, ui.minW0, ui.breakWords, ui.textSm, ui.opacity70)}>
                {target.detail}
              </p>
              {target.needsReason && (
                <label class={`${field()} ${x(ui.mt3, ui.minW0)}`} for="moderation-ban-reason">
                  <span class={x(ui.flex, ui.itemsCenter, ui.justifyBetween, ui.minW0)}>
                    <span class={x(ui.textSm, ui.truncate)} title="Why this account is banned">
                      Reason (required)
                    </span>
                  </span>
                  <input
                    type="text"
                    id="moderation-ban-reason"
                    class={`${input()} ${x(ui.wFull, ui.minW0)}`}
                    maxlength="500"
                    placeholder="e.g. phishing kit"
                    value={reason()}
                    oninput={(event) => reason.set((event.target as HTMLInputElement).value)}
                  />
                </label>
              )}
              {error() && (
                <div
                  class={`${alert({ variant: "destructive" })} ${x(ui.mt3, ui.minW0)}`}
                  role="alert"
                >
                  <span class={x(ui.minW0, ui.breakWords)}>{error()}</span>
                </div>
              )}
              <div class={dialogFooter()}>
                <button
                  type="button"
                  class={button({ variant: "ghost" })}
                  disabled={busy()}
                  onclick={() => {
                    pending.set(null);
                    error.set(null);
                  }}
                >
                  Cancel
                </button>
                <button
                  type="button"
                  class={button({ variant: "destructive" })}
                  disabled={busy()}
                  onclick={() => void confirm()}
                >
                  {busy() ? "Working…" : target.confirmLabel}
                </button>
              </div>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}
