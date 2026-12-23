// Shared StyleX layout/type atoms for the console islands.
//
// The console ships no Tailwind: every layout utility the islands used to
// get from it lives here (or in a per-file `stylex.create` block for
// one-off responsive/arbitrary values). Combine with coatx recipes through
// the `x()` helper, which resolves to a plain class string:
//
//   class={`${button({ variant: "ghost", size: "sm" })} ${x(ui.shrink0)}`}
//
// Rules: static values only — a dynamic value compiles to an inline
// `style` object, and the console CSP forbids `style=` attributes.
// Dynamic sizing rides on SVG attributes (charts) or pre-built variants.
// `x()` drops the `style` key entirely so a stray dynamic can never leak
// into markup; prefer `class={x(...)}` over spreading `stylex.props()`.
import * as stylex from "@stylexjs/stylex";
import { colors } from "coatx/tokens.stylex";

import { statusTokens } from "./theme.stylex.ts";

/**
 * Resolve StyleX atoms to a class string. Never emits `style`. Takes
 * exactly what `stylex.props` takes (`CompiledStyles`, whose index
 * signature covers standalone responsive atoms too) — not `StyleXStyles`,
 * which only models user-authored blocks and rejects them.
 */
export function x(...styles: Array<stylex.CompiledStyles | boolean | null | undefined>): string {
  return stylex.props(...styles).className ?? "";
}

const SANS = `"Geist Variable", ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif`;
const MONO = `"Geist Mono Variable", ui-monospace, "SF Mono", "Cascadia Code", Menlo, Consolas, monospace`;

export const ui = stylex.create({
  // --- display / flex / grid -------------------------------------------
  flex: { display: "flex" },
  inlineFlex: { display: "inline-flex" },
  grid: { display: "grid" },
  block: { display: "block" },
  contents: { display: "contents" },
  hidden: { display: "none" },
  flexCol: { display: "flex", flexDirection: "column" },
  flexRow: { display: "flex", flexDirection: "row" },
  flexWrap: { flexWrap: "wrap" },
  flexNowrap: { flexWrap: "nowrap" },
  flex1: { flex: "1 1 auto" },
  flexNone: { flex: "none" },
  shrink0: { flexShrink: 0 },
  gridCols1: { display: "grid", gridTemplateColumns: "repeat(1, minmax(0, 1fr))" },
  gridCols2: { display: "grid", gridTemplateColumns: "repeat(2, minmax(0, 1fr))" },
  itemsStart: { alignItems: "flex-start" },
  itemsCenter: { alignItems: "center" },
  itemsEnd: { alignItems: "flex-end" },
  itemsBaseline: { alignItems: "baseline" },
  justifyStart: { justifyContent: "flex-start" },
  justifyCenter: { justifyContent: "center" },
  justifyEnd: { justifyContent: "flex-end" },
  justifyBetween: { justifyContent: "space-between" },
  // --- gap ---------------------------------------------------------------
  gap05: { gap: "0.125rem" },
  gap1: { gap: "0.25rem" },
  gap15: { gap: "0.375rem" },
  gap2: { gap: "0.5rem" },
  gap25: { gap: "0.625rem" },
  gap3: { gap: "0.75rem" },
  gap4: { gap: "1rem" },
  gapX3: { columnGap: "0.75rem" },
  // --- sizing ------------------------------------------------------------
  wFull: { width: "100%" },
  wMax: { width: "max-content" },
  hFull: { height: "100%" },
  minW0: { minWidth: 0 },
  minH0: { minHeight: 0 },
  maxWFull: { maxWidth: "100%" },
  // --- overflow ----------------------------------------------------------
  overflowAuto: { overflow: "auto" },
  overflowHidden: { overflow: "hidden" },
  overflowXAuto: { overflowX: "auto" },
  overflowYAuto: { overflowY: "auto" },
  // --- text ----------------------------------------------------------------
  // Nav rows are never underlined: the coatx `menuItem`/`tabsTab` recipes
  // draw the row but leave the UA link underline alone.
  plainLink: { textDecoration: "none" },
  // Lists that carry a coatx group recipe still get the UA list chrome
  // (40px indent, block margins): the recipes draw rows, not list resets.
  flushList: { listStyle: "none", margin: 0, padding: 0 },
  // Palette option rows: the coatx `commandItem` recipe draws the row but
  // leaves the UA button chrome (border, background, shrink-to-fit width)
  // alone. Rows are full-width and borderless; the recipe's `highlighted`
  // variant marks the active one.
  rowButton: { borderWidth: 0, backgroundColor: "transparent", width: "100%" },
  truncate: {
    overflow: "hidden",
    textOverflow: "ellipsis",
    whiteSpace: "nowrap",
    minWidth: 0,
  },
  whitespaceNowrap: { whiteSpace: "nowrap" },
  whitespacePreWrap: { whiteSpace: "pre-wrap" },
  breakWords: { overflowWrap: "break-word" },
  breakAll: { wordBreak: "break-all" },
  textLeft: { textAlign: "left" },
  textCenter: { textAlign: "center" },
  textRight: { textAlign: "right" },
  tabularNums: { fontVariantNumeric: "tabular-nums" },
  textXs: { fontSize: "0.75rem", lineHeight: "1rem" },
  textSm: { fontSize: "0.875rem", lineHeight: "1.25rem" },
  textSm2: { fontSize: "13px", lineHeight: "1.25rem" },
  textBase: { fontSize: "1rem", lineHeight: "1.5rem" },
  textLg: { fontSize: "1.125rem", lineHeight: "1.75rem" },
  textXl: { fontSize: "1.25rem", lineHeight: "1.75rem" },
  fontNormal: { fontWeight: 400 },
  fontMedium: { fontWeight: 500 },
  fontSemibold: { fontWeight: 600 },
  fontMono: { fontFamily: MONO },
  fontSans: { fontFamily: SANS },
  leadingSnug: { lineHeight: 1.375 },
  italic: { fontStyle: "italic" },
  // --- spacing -----------------------------------------------------------
  m0: { margin: 0 },
  mt1: { marginTop: "0.25rem" },
  mt2: { marginTop: "0.5rem" },
  mt3: { marginTop: "0.75rem" },
  mb1: { marginBottom: "0.25rem" },
  mb2: { marginBottom: "0.5rem" },
  mb3: { marginBottom: "0.75rem" },
  mlAuto: { marginLeft: "auto" },
  mtAuto: { marginTop: "auto" },
  p0: { padding: 0 },
  p1: { padding: "0.25rem" },
  p2: { padding: "0.5rem" },
  p3: { padding: "0.75rem" },
  p4: { padding: "1rem" },
  px2: { paddingInline: "0.5rem" },
  px3: { paddingInline: "0.75rem" },
  px4: { paddingInline: "1rem" },
  py1: { paddingBlock: "0.25rem" },
  py15: { paddingBlock: "0.375rem" },
  py2: { paddingBlock: "0.5rem" },
  py3: { paddingBlock: "0.75rem" },
  py4: { paddingBlock: "1rem" },
  py8: { paddingBlock: "2rem" },
  // --- visibility / position ---------------------------------------------
  relative: { position: "relative" },
  srOnly: {
    position: "absolute",
    width: "1px",
    height: "1px",
    padding: 0,
    margin: "-1px",
    overflow: "hidden",
    clip: "rect(0, 0, 0, 0)",
    whiteSpace: "nowrap",
    borderWidth: 0,
  },
  pointerEventsNone: { pointerEvents: "none" },
  cursorPointer: { cursor: "pointer" },
  opacity0: { opacity: 0 },
  opacity40: { opacity: 0.4 },
  opacity50: { opacity: 0.5 },
  opacity60: { opacity: 0.6 },
  opacity70: { opacity: 0.7 },
  opacity80: { opacity: 0.8 },
  roundedFull: { borderRadius: "9999px" },
  roundedLg: { borderRadius: "0.5rem" },
  borderT: { borderTopWidth: "1px", borderTopStyle: "solid" },
  borderB: { borderBottomWidth: "1px", borderBottomStyle: "solid" },
  // --- console palette (token-backed; both modes) --------------------------
  surface: { backgroundColor: colors.card, color: colors.cardForeground },
  sunken: { backgroundColor: colors.background, color: colors.foreground },
  hairline: { borderColor: colors.border },
  mutedText: { color: colors.mutedForeground },
  dangerText: { color: colors.destructive },
  successText: { color: statusTokens.success },
  warningText: { color: statusTokens.warning },
  infoText: { color: statusTokens.info },
  chartink: { color: colors.primary },
  // Bar rounding as a CSS property, not the `rx` attribute: ilha's
  // `SVGAttributes` type omits `rx`/`ry`, while csstype models them as
  // lengths. Renders the same single-pixel rounding.
  chartBar: { rx: 1 },
});
