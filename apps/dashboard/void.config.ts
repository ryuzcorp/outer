// The console (Void, static output): no Worker, no D1, no PWA. Outer
// itself serves the built pages next to its `/api/console/*` handlers,
// so the console works when Cello or Noite is down. URLs, query
// parameters, API calls and cookies are unchanged from the Astro build:
// `/console` and `/console/app` render the same island, everything else
// resolves through the static fallback in `crates/outer/src/http/site.rs`.
import { defineConfig } from "void/config";

// The theme before anything paints: the OS mode wins unless the page
// forced `outer-dark` (verification tooling sets `data-theme` before this
// runs). The mode lands on `data-mode` + the hashed theme classes carried
// on `<html>` itself (see `pages/console/_head.ts`, which bakes them at
// build time), and `applyMode` in `_islands/theme.stylex.ts` re-runs the
// same swap on mount and follows later OS changes — keep the three in
// sync. `color-scheme` rides on a stylesheet rule (`pages/app.css`), never
// a `style=` attribute: the console CSP blocks inline styles.
const themeScript = `(function(){try{var root=document.documentElement;var forced=root.getAttribute("data-theme")||"";var dark=/dark/i.test(forced)||(window.matchMedia&&window.matchMedia("(prefers-color-scheme: dark)").matches);root.setAttribute("data-theme",dark?"outer-dark":"outer");var pairs=[[root.dataset.themeCoatxLight,root.dataset.themeCoatxDark],[root.dataset.themeOuterLight,root.dataset.themeOuterDark]];for(var i=0;i<pairs.length;i++){var off=(pairs[i][dark?0:1]||"").split(" ").filter(Boolean);var on=(pairs[i][dark?1:0]||"").split(" ").filter(Boolean);for(var j=0;j<off.length;j++)root.classList.remove(off[j]);for(var k=0;k<on.length;k++)root.classList.add(on[k]);}root.dataset.mode=dark?"dark":"light";}catch(_) {}})();`;

export default defineConfig({
  // No Worker: prerendered HTML into `dist/client/`, served by Outer.
  // `target: "node"` prerenders in a plain Node child process instead of
  // booting Miniflare/workerd: the dashboard needs no edge runtime at
  // build time or at runtime. The served output is `dist/client/` either
  // way; no Node server is deployed.
  output: "static",
  target: "node",
  head: {
    title: "Console · Outer",
    htmlAttrs: { lang: "en" },
    script: [{ innerHTML: themeScript }],
    meta: [
      { charset: "utf-8" },
      { name: "viewport", content: "width=device-width, initial-scale=1" },
      { name: "robots", content: "noindex, nofollow" },
      { property: "og:image", content: "https://outer.now/og-image.png" },
    ],
    link: [
      { rel: "icon", href: "/favicon.svg", type: "image/svg+xml" },
      { rel: "apple-touch-icon", href: "/apple-touch-icon.png" },
    ],
  },
});
