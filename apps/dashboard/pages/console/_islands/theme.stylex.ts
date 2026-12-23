// Outer console theme: the `outer` / `outer-dark` daisyUI palettes
// (ex `console.css`) as StyleX themes over coatx tokens.
//
// Two layers, always applied together on an ancestor of every console
// element (the shells put both on `<html>`):
//   - `theme(mode)` (coatx, pre-compiled): the light/dark token base.
//   - `outerTheme(mode)` (below): a `stylex.createTheme` class re-pointing
//     every coatx color/font/radius token at the Outer paper palette, plus
//     the extra semantic status tokens coatx has no recipe for (success /
//     warning / info badges and dots, chart series).
//
// `outerTheme` sits on a *descendant-or-self* of the `theme(mode)`
// element, so its variables win deterministically by CSS inheritance —
// no reliance on stylesheet order. The CSP forbids inline `style=`, so
// there is no `themeStyle()`/`themeVars()` anywhere here: mode switching
// is class swaps only (see `themeScript` + the shell pre-paint snippet).
import * as stylex from "@stylexjs/stylex";
import { theme } from "coatx/themes.stylex";
import { colors, fonts, radii } from "coatx/tokens.stylex";

export type ConsoleMode = "light" | "dark";

/** Extra semantic tokens coatx has no recipe for (status dots, stat glyphs). */
export const statusTokens = stylex.defineVars({
  success: "#1e7a4c",
  successForeground: "#ffffff",
  warning: "#94620c",
  warningForeground: "#ffffff",
  info: "#2f5bd3",
  infoForeground: "#ffffff",
});

const SANS = `"Geist Variable", ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif`;
const MONO = `"Geist Mono Variable", ui-monospace, "SF Mono", "Cascadia Code", Menlo, Consolas, monospace`;

const lightColors = stylex.createTheme(colors, {
  accent: "#e6e4ff",
  accentForeground: "#3d2ef2",
  background: "#f3f1ec",
  border: "#e2ded5",
  card: "#fffefb",
  cardForeground: "#141310",
  chart1: "#141310",
  chart2: "#b5b0a6",
  chart3: "#3d2ef2",
  chart4: "#5d5a53",
  chart5: "#e2ded5",
  destructive: "#b4321f",
  destructiveForeground: "#ffffff",
  foreground: "#141310",
  input: "#e2ded5",
  inputBackground: "#fffefb",
  muted: "#e9e5da",
  mutedForeground: "#5d5a53",
  popover: "#fffefb",
  popoverForeground: "#141310",
  primary: "#3d2ef2",
  primaryForeground: "#ffffff",
  ring: "#3d2ef2",
  secondary: "#5d5a53",
  secondaryForeground: "#ffffff",
});

const darkColors = stylex.createTheme(colors, {
  accent: "#2a2650",
  accentForeground: "#8b83ff",
  background: "#121110",
  border: "#2f2d29",
  card: "#1b1a18",
  cardForeground: "#f2efe8",
  chart1: "#f2efe8",
  chart2: "#5d5a53",
  chart3: "#8b83ff",
  chart4: "#b5b0a6",
  chart5: "#2f2d29",
  destructive: "#f0998a",
  destructiveForeground: "#121110",
  foreground: "#f2efe8",
  input: "#2f2d29",
  inputBackground: "#1b1a18",
  muted: "#23211e",
  mutedForeground: "#b5b0a6",
  popover: "#1b1a18",
  popoverForeground: "#f2efe8",
  primary: "#8b83ff",
  primaryForeground: "#0f0c33",
  ring: "#8b83ff",
  secondary: "#b5b0a6",
  secondaryForeground: "#121110",
});

const lightStatus = stylex.createTheme(statusTokens, {
  success: "#1e7a4c",
  successForeground: "#ffffff",
  warning: "#94620c",
  warningForeground: "#ffffff",
  info: "#2f5bd3",
  infoForeground: "#ffffff",
});

/** The Outer palette + status + font + radius classes for `<html>`. */
export function outerTheme(mode: ConsoleMode): string {
  // `createTheme` compiles to a lookup object, not a string: resolve it
  // through `stylex.props` like any other compiled style. Pure runtime —
  // safe wherever this module is evaluated (SSR or client).
  if (mode === "dark") {
    return stylex.props(darkColors, darkStatus, outerFonts, outerRadii).className ?? "";
  }
  return stylex.props(lightColors, lightStatus, outerFonts, outerRadii).className ?? "";
}
const darkStatus = stylex.createTheme(statusTokens, {
  success: "#7fd9a8",
  successForeground: "#121110",
  warning: "#e8c072",
  warningForeground: "#121110",
  info: "#8fb0ff",
  infoForeground: "#121110",
});

const outerFonts = stylex.createTheme(fonts, { sans: SANS, mono: MONO });

const outerRadii = stylex.createTheme(radii, {
  xs: "0.25rem",
  sm: "0.5rem",
  md: "0.625rem",
  lg: "0.875rem",
  xl: "1rem",
  full: "9999px",
});

/** The coatx light/dark base class for `<html>`. */
export function coatxMode(mode: ConsoleMode): string {
  return theme(mode);
}

/** Every theme class list the shell needs, for data attributes + no-flash default. */
export function themeClasses(mode: ConsoleMode): { coatx: string; outer: string } {
  return { coatx: coatxMode(mode), outer: outerTheme(mode) };
}

/**
 * Resolve the OS color scheme. Mirrors the old daisyUI `prefersdark` theme:
 * dark follows the operating system, there is no in-app toggle.
 */
export function resolveMode(): ConsoleMode {
  if (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-color-scheme: dark)").matches
  ) {
    return "dark";
  }
  return "light";
}

/**
 * Swap both theme class pairs on the root. The class lists ride on the
 * root's own data attributes (coatx/StyleX hash them at build time), so
 * this swaps without knowing their values — mirroring the pre-paint
 * script in `void.config.ts`. `color-scheme` rides on the `data-mode`
 * stylesheet rule (`pages/app.css`), never a `style=` attribute: the
 * console CSP blocks inline styles, so scrollbars and form controls would
 * otherwise keep the OS mode.
 */
export function applyMode(mode: ConsoleMode): void {
  if (typeof document === "undefined") {
    return;
  }
  const root = document.documentElement;
  const swap = (key: "coatx" | "outer", next: string) => {
    const attr = key === "coatx" ? "themeCoatx" : "themeOuter";
    const prev = `${root.dataset[`${attr}Light`] ?? ""} ${root.dataset[`${attr}Dark`] ?? ""}`
      .split(" ")
      .filter(Boolean);
    for (const name of prev) {
      root.classList.remove(name);
    }
    for (const name of next.split(" ").filter(Boolean)) {
      root.classList.add(name);
    }
  };
  swap("coatx", coatxMode(mode));
  swap("outer", outerTheme(mode));
  root.dataset.mode = mode;
}
