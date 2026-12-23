// The document classes behind the no-flash script: the light coatx +
// outer pair for `<html>`, plus every data attribute the pre-paint script
// in `void.config.ts` swaps through. Computed here (a Vite-transformed
// server module, so `stylex.createTheme` resolves to the real classes —
// `void.config.ts` itself runs untransformed and must stay StyleX-free).
import { themeClasses } from "./_islands/theme.stylex.ts";

const light = themeClasses("light");
const dark = themeClasses("dark");

export function consoleHtmlAttrs(): Record<string, string> {
  return {
    class: `${light.coatx} ${light.outer}`,
    "data-theme": "outer",
    "data-theme-coatx-light": light.coatx,
    "data-theme-coatx-dark": dark.coatx,
    "data-theme-outer-light": light.outer,
    "data-theme-outer-dark": dark.outer,
  };
}
