import { script } from "blume/analytics";
import ilha from "@ilha/astro";
import { defineConfig } from "blume";
import { outerStylex } from "outer-stylex";

const HERE = import.meta.dirname;

export default defineConfig({
  // Brand wordmark in the header (the Logo slot falls back to this), the
  // `<title>` suffix, and OG cards.
  title: "Outer",
  // Default meta description for SEO and OG cards: what Outer is, in one line.
  description:
    "Outer hosts the apps your AI agent builds, with a database, sign-in and email, at a link you can share.",
  // Logo mark beside the wordmark (Blume inlines apps/website/public/logo.svg; the
  // same file ships as /favicon.svg for the favicon).
  logo: { image: "/logo.svg", text: "Outer" },
  // First-touch signup attribution (`apps/website/public/signup-source.js`): appends
  // the campaign tags, referrer host and page language in the URL to
  // /console and internal links. Stores nothing on the visitor's device;
  // the server records the values on the new account row at sign-up only.
  // `script()` injects it into the `<head>` of every Blume page (guides,
  // docs, locale pages); the custom landing (`pages/index.astro`) includes
  // the same file with a one-line `<script>` tag instead.
  analytics: [script({ src: "/signup-source.js", strategy: "defer" })],
  // Typography: Geist everywhere, self-hosted (Blume downloads the files
  // at build time and serves them locally — no Google Fonts requests at
  // runtime). Same two families as the console (see apps/dashboard/src/pages/console/console.css).
  theme: {
    fonts: {
      display: "geist",
      body: "geist",
      mono: "geist-mono",
    },
  },
  // Ilha islands in the marketing landing (`pages/_landing/`): Astro renders
  // them server-side and hydrates them in the browser (`client:load`). The
  // console islands live in apps/dashboard now. The islands use the automatic
  // JSX runtime (`jsxImportSource: ilha`, see tsconfig.json).
  integrations: [
    ilha({ include: ["**/_landing/**"] }),
    outerStylex({ name: "outer-website-stylex", roots: [`${HERE}/pages/_landing`], rootDir: HERE }),
  ],
  // The landing islands are Ilha, not React: the project-wide React
  // Compiler pass (oxc-transform-react) would otherwise compile their JSX
  // against React's runtime and break hydration. Blume's own React islands
  // (search, playground) render unmemoized without it.
  react: { compiler: false },
  // Two translated locales: Polish and Spanish. English stays unprefixed.
  // Fallbacks stay on (Blume default): untranslated pages render the
  // English copy at the localized URL without competing for ranking.
  // No routeByBrowserLanguage: no redirect, the switcher remembers.
  i18n: {
    defaultLocale: "en",
    locales: [
      { code: "en", label: "English" },
      {
        code: "pl",
        label: "Polski",
        style:
          'Polish, informal "ty" form, plain and concrete, no marketing hype; keep product and technical names in English (Outer, Claude, ChatGPT, Cursor, Codex, MCP, OAuth, Pro, console); keep code, URLs and commands untranslated.',
      },
      {
        code: "es",
        label: "Español",
        style:
          'Neutral international Spanish that reads naturally in Spain and Latin America, "tú" form, no voseo and no regional slang, plain and concrete, no hype; keep product and technical names in English (Outer, Claude, ChatGPT, Cursor, Codex, MCP, OAuth, Pro, console); keep code, URLs and commands untranslated.',
      },
    ],
  },
  navigation: {
    tabs: [
      // `/` is the marketing landing; the Guide tab stays the root tab for
      // active-state matching and links to the docs welcome page.
      {
        label: { en: "Guide", pl: "Przewodnik", es: "Guía" },
        path: "/",
        href: "/docs",
        icon: "book-open",
      },
      {
        label: { en: "For agents", pl: "Agenci", es: "Agentes" },
        path: "/agents",
        icon: "bot",
      },
      {
        label: { en: "Reference", pl: "Referencja", es: "Referencia" },
        path: "/reference",
        icon: "braces",
      },
      {
        label: { en: "Changelog", pl: "Dziennik zmian", es: "Registro de cambios" },
        path: "/changelog",
        icon: "scroll-text",
      },
    ],
    // "Console" is the product name (see apps/website/docs/STYLE.md), kept in
    // English in every locale.
    actions: [{ href: "/console", label: "Console" }],
  },
  // Generated changelog index at /changelog (entries live in docs/changelog/).
  changelog: {
    title: "Changelog",
    description: "What changed in Outer, newest first.",
  },
  // Short links from before the docs restructure. Locale twins (`/pl…`,
  // `/es…`) point at the translated page or its English fallback, so
  // `/pl/connect` and `/es/faq` work like the unprefixed originals.
  redirects: [
    { from: "/connect", to: "/get-started/connect", status: 301 },
    { from: "/what-you-can-build", to: "/get-started/what-you-can-build", status: 301 },
    { from: "/prompting", to: "/get-started/prompting", status: 301 },
    { from: "/sign-in", to: "/get-started/sign-in", status: 301 },
    { from: "/plans", to: "/account/plans", status: 301 },
    { from: "/faq", to: "/help/faq", status: 301 },
    { from: "/moderation", to: "/security/moderation", status: 301 },
    { from: "/agents", to: "/agents/start-here", status: 301 },
    { from: "/guides/quickstart", to: "/agents/start-here/quickstart", status: 301 },
    { from: "/guides/templates", to: "/agents/start-here/templates", status: 301 },
    { from: "/guides/d1", to: "/agents/backend/database", status: 301 },
    { from: "/guides/kv", to: "/agents/backend/kv", status: 301 },
    { from: "/guides/auth", to: "/agents/backend/auth", status: 301 },
    { from: "/guides/cron", to: "/agents/backend/cron", status: 301 },
    { from: "/guides/queues", to: "/agents/backend/queues", status: 301 },
    { from: "/guides/websockets", to: "/agents/backend/websockets", status: 301 },
    { from: "/guides/sse", to: "/agents/backend/sse", status: 301 },
    { from: "/guides/email", to: "/agents/backend/email", status: 301 },
    { from: "/guides/sandboxes", to: "/agents/backend/sandboxes", status: 301 },
    { from: "/guides/look", to: "/agents/testing/look", status: 301 },
    { from: "/guides/custom-domains", to: "/agents/deploy/custom-domains", status: 301 },
    { from: "/guides/previews", to: "/agents/testing/previews", status: 301 },
    { from: "/guides/ilha", to: "/agents/frontend/ilha", status: 301 },
    { from: "/guides/void", to: "/agents/frontend/void", status: 301 },
    { from: "/guides/website", to: "/agents/frontend/website", status: 301 },
    { from: "/guides/limits", to: "/agents/platform/limits", status: 301 },
    { from: "/guides/storage", to: "/agents/backend/files", status: 301 },
    { from: "/guides/export", to: "/agents/deploy/export", status: 301 },
    { from: "/pl/connect", to: "/pl/get-started/connect", status: 301 },
    { from: "/pl/what-you-can-build", to: "/pl/get-started/what-you-can-build", status: 301 },
    { from: "/pl/prompting", to: "/pl/get-started/prompting", status: 301 },
    { from: "/pl/sign-in", to: "/pl/get-started/sign-in", status: 301 },
    { from: "/pl/plans", to: "/pl/account/plans", status: 301 },
    { from: "/pl/faq", to: "/pl/help/faq", status: 301 },
    { from: "/pl/moderation", to: "/pl/security/moderation", status: 301 },
    // The Console nav action points at `/console`. Blume keeps that link
    // unprefixed only while a page matches it; the console lives in
    // apps/dashboard now, so pin the locale twin explicitly.
    { from: "/pl/console", to: "/console", status: 301 },
    { from: "/pl/agents", to: "/pl/agents/start-here", status: 301 },
    { from: "/pl/guides/quickstart", to: "/pl/agents/start-here/quickstart", status: 301 },
    { from: "/pl/guides/templates", to: "/pl/agents/start-here/templates", status: 301 },
    { from: "/pl/guides/d1", to: "/pl/agents/backend/database", status: 301 },
    { from: "/pl/guides/kv", to: "/pl/agents/backend/kv", status: 301 },
    { from: "/pl/guides/auth", to: "/pl/agents/backend/auth", status: 301 },
    { from: "/pl/guides/cron", to: "/pl/agents/backend/cron", status: 301 },
    { from: "/pl/guides/queues", to: "/pl/agents/backend/queues", status: 301 },
    { from: "/pl/guides/websockets", to: "/pl/agents/backend/websockets", status: 301 },
    { from: "/pl/guides/sse", to: "/pl/agents/backend/sse", status: 301 },
    { from: "/pl/guides/email", to: "/pl/agents/backend/email", status: 301 },
    { from: "/pl/guides/sandboxes", to: "/pl/agents/backend/sandboxes", status: 301 },
    { from: "/pl/guides/look", to: "/pl/agents/testing/look", status: 301 },
    { from: "/pl/guides/custom-domains", to: "/pl/agents/deploy/custom-domains", status: 301 },
    { from: "/pl/guides/previews", to: "/pl/agents/testing/previews", status: 301 },
    { from: "/pl/guides/ilha", to: "/pl/agents/frontend/ilha", status: 301 },
    { from: "/pl/guides/void", to: "/pl/agents/frontend/void", status: 301 },
    { from: "/pl/guides/website", to: "/pl/agents/frontend/website", status: 301 },
    { from: "/pl/guides/limits", to: "/pl/agents/platform/limits", status: 301 },
    { from: "/pl/guides/storage", to: "/pl/agents/backend/files", status: 301 },
    { from: "/pl/guides/export", to: "/pl/agents/deploy/export", status: 301 },
    { from: "/es/connect", to: "/es/get-started/connect", status: 301 },
    { from: "/es/what-you-can-build", to: "/es/get-started/what-you-can-build", status: 301 },
    { from: "/es/prompting", to: "/es/get-started/prompting", status: 301 },
    { from: "/es/sign-in", to: "/es/get-started/sign-in", status: 301 },
    { from: "/es/plans", to: "/es/account/plans", status: 301 },
    { from: "/es/faq", to: "/es/help/faq", status: 301 },
    { from: "/es/moderation", to: "/es/security/moderation", status: 301 },
    // Same locale-twin pin as `/pl/console` above.
    { from: "/es/console", to: "/console", status: 301 },
    { from: "/es/agents", to: "/es/agents/start-here", status: 301 },
    { from: "/es/guides/quickstart", to: "/es/agents/start-here/quickstart", status: 301 },
    { from: "/es/guides/templates", to: "/es/agents/start-here/templates", status: 301 },
    { from: "/es/guides/d1", to: "/es/agents/backend/database", status: 301 },
    { from: "/es/guides/kv", to: "/es/agents/backend/kv", status: 301 },
    { from: "/es/guides/auth", to: "/es/agents/backend/auth", status: 301 },
    { from: "/es/guides/cron", to: "/es/agents/backend/cron", status: 301 },
    { from: "/es/guides/queues", to: "/es/agents/backend/queues", status: 301 },
    { from: "/es/guides/websockets", to: "/es/agents/backend/websockets", status: 301 },
    { from: "/es/guides/sse", to: "/es/agents/backend/sse", status: 301 },
    { from: "/es/guides/email", to: "/es/agents/backend/email", status: 301 },
    { from: "/es/guides/sandboxes", to: "/es/agents/backend/sandboxes", status: 301 },
    { from: "/es/guides/look", to: "/es/agents/testing/look", status: 301 },
    { from: "/es/guides/custom-domains", to: "/es/agents/deploy/custom-domains", status: 301 },
    { from: "/es/guides/previews", to: "/es/agents/testing/previews", status: 301 },
    { from: "/es/guides/ilha", to: "/es/agents/frontend/ilha", status: 301 },
    { from: "/es/guides/void", to: "/es/agents/frontend/void", status: 301 },
    { from: "/es/guides/website", to: "/es/agents/frontend/website", status: 301 },
    { from: "/es/guides/limits", to: "/es/agents/platform/limits", status: 301 },
    { from: "/es/guides/storage", to: "/es/agents/backend/files", status: 301 },
    { from: "/es/guides/export", to: "/es/agents/deploy/export", status: 301 },
  ],
  deployment: {
    site: "https://outer.now",
  },
  footer: {
    links: [
      {
        label: { en: "Changelog", pl: "Dziennik zmian", es: "Registro de cambios" },
        href: "/changelog",
      },
      // Legal pages stay English, so their labels do too.
      { label: "Terms", href: "/terms" },
      { label: "Privacy", href: "/privacy" },
    ],
  },
  agents: {
    // Outer already serves its own MCP endpoint at /mcp; Blume's docs MCP
    // server stays off so the two never collide.
    mcp: { enabled: false },
    llmsTxt: {
      details:
        "Reach for Outer when a human wants an Ilha app built and served: connect the agent over MCP at https://outer.now/mcp (Streamable HTTP, OAuth 2.1). Outer is in open beta: anyone with an email address can sign up. Claude, Codex, ChatGPT, Gemini and Perplexity sign in through OAuth automatically: the client opens Outer's sign-in page and the human enters their email, the emailed code, accepts the terms and approves. Without OAuth in the client: open https://outer.now/keys, sign in with your email + code, copy the API key, and send it as `Authorization: Bearer <key>`. Read docs {topic: quickstart} and docs {topic: ilha} before writing code: create_app starts a live app, commit changes it, and every code tool waits for the deploy. Relay any user_message from a tool result to the human verbatim.",
    },
  },
});
