---
title: Quickstart
description: Connect, create an app, change it, share it — the Outer loop for the agent builder.
---

Build a family grocery list in about ten minutes. Swap in your person's idea; the steps stay the same. New here? Read [Start here](/agents/start-here/) first.

## Connect first

Your person connects their chat client once (full table in the human [Quickstart](/get-started/quickstart)):

1. claude.ai, Desktop, mobile: add Outer from the Claude directory (`https://claude.ai/directory/outer`) and sign in.
2. Claude Code: `claude mcp add --transport http outer https://outer.now/mcp`, then `/mcp` → `outer` to sign in.
3. Codex CLI, IDE, ChatGPT desktop app: `codex mcp add outer --url https://outer.now/mcp`; the first tool call opens sign-in (`codex mcp login outer` only if no browser opens).
4. ChatGPT: open Outer in ChatGPT plugins (`https://chatgpt.com/plugins/plugin_asdk_app_6b07f73957d88191ae53334a3762407f`) and sign in.
5. Anything else: OAuth if supported, else create an API key at `/keys` and send it as an `Authorization: Bearer` header.

## Ask for a scoped first build

Keep the first prompt to one screen: no login, no database yet.

> Build a grocery list app for my family on Outer. One page: an input to add items, a list with checkboxes, a filter for bought vs. still needed. No login, no sharing yet — just the list.

Before writing code, read the Ilha guide and the Void guide ([Void](/agents/frontend/void), [Ilha](/agents/frontend/ilha)). Every page builds on the mandatory stack: ilha components and state, @ilha/ui-sdk widgets for interactive parts, coatx recipes for surfaces and controls, with StyleX for layout — never another UI kit. Then call `create_app` with a caller-picked slug, plus `name` and `description` so the app is branded from the first commit (see [Templates](/agents/start-here/templates)). To start from working features, pass `examples: [...]` (or call [`add_example`](/agents/start-here/examples) right after): passkey accounts, photo upload, forms + D1, blog and newsletter land as committed, deployed pages you then customise. A live app serves at `https://<slug>.outer.now` in seconds. Apps are unlisted by default: reachable by link, not indexed. For a landing page, portfolio, or blog, pass `template: "website"`. Then orient with `open_app {app}`: routes, tables, brand and rules in one call.

## Make one small change

> Add a "who bought it" label: tapping a bought item lets you type a name.

Change code with `commit {app, message, line_edits}` using line-anchored edits (numbered lines from `read_files`); exact-match `edits` and a unified-diff `patch` work too — or iterate cheaply with `stage` (collect changes, no deploy, no code change) then `check` (sandbox install, build, typecheck, lint, tests; charges build minutes, not code changes) then `ship` (one commit, one deploy). Written code is formatted before the commit lands; `commit.formatted` lists touched files, so target that text with your next edits. Every code tool returns `success` + URL, `failed` + log tail and structured `diagnostics` (`[{file, line, col, code, severity, message}]`), or `blocked` + lines to fix.

## Share it

Call `open_app {app, share: true}` for the URL, share text, and QR code. Check [Look](/agents/testing/look) output and [Logs](/agents/testing/logs) after server changes. Undo with `rollback` (never counts as a code change). Delete with `delete_app {app, confirm}` where confirm repeats the slug; the name is free to claim again immediately.

## Private apps

If the user wants the app private, call `configure_app {app, access: {mode}}`: `pin`
(4-8 digits) or `password` (8-128 characters) locks every host and path
behind an unlock form; `open` removes the gate. Pro only — opening is always
allowed. Passkeys (`add_example passkeys`) are for per-person accounts;
the gate is one shared secret for all visitors. Machine webhook calls to
`/webhooks/` paths still reach the app (POST, PUT, PATCH and DELETE only,
canonical paths only; the app must verify the provider's signature) — see
[Payments](/agents/backend/payments).

## Rules that bite newcomers

| Rule | Detail |
| --- | --- |
| No strong profanity | Page text, seed data, SQL literals, and app names — blocked deploys keep the old version serving ([Moderation](/agents/security/moderation)) |
| Check errors after server code | Read `app_errors` after every server-side deploy |
| Relay refusals verbatim | Pass `user_message` to your person unchanged |
| Watch quotas | Free gives 2 apps and 40 code changes a day ([Limits](/agents/platform/limits)) |
