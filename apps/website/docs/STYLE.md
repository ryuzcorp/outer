---
title: Style guide
description: Voice, terminology, and house rules for every Outer docs page. Not published.
draft: true
---

This file is for docs contributors. It is never published.

## Voice

- Second person ("you") and active voice. Name the actor.
- Sentences under 25 words, one idea each. Paragraphs of 2–4 sentences.
- Steps go in numbered lists. Choices go in tables.
- Headings serve the reader's intent ("How to add a custom domain"). Sentence case. Never skip a level.
- No manual H1. The title comes from frontmatter.
- Warm and plain in Get started. Dense and precise in the Agents tab.

## Banned filler

Never write: simply, just (as filler), please note, in order to, it's worth
noting, powerful, seamless, leverage (as a verb), basically, essentially,
rest assured.

## Terminology

One term per concept. Left column wins everywhere.

| Use | Never use | Notes |
| --- | --- | --- |
| app | site, project | One live app at `<slug>.outer.now`. `website` only for the `website` template. |
| Console | console, dashboard | Capitalized. The web UI at `/console`. |
| deploy | publish, release, ship (as noun) | Every change goes through build → gate → deploy. |
| code change | commit (as a billed unit) | `commit` is the tool; a code change is what billing counts. |
| collaborator | member, teammate | Invited per app, up to 10, Pro. |
| unlisted | private | Default visibility: anyone with the link, not indexed. Opposite of public. |
| public | published | Pro visibility: listed and indexable. |
| hold, suspend | ban, takedown | Review states an admin sets. `suspend` stops the fleet. Never promise a hold page or error code. |
| block (deploy) | reject, fail (for the gate) | A blocked deploy keeps the old version serving. A failed deploy is a build or system error. |
| rollback | revert, undo (as noun) | The `rollback` tool or the Console button. Never counts as a code change. |
| plan (Free / Pro) | tier, subscription (as plan name) | Capitalized plan names. |
| quota | limit (for counted resources) | Code changes, apps, collaborators. `limits` only for the Deploy page title and hard technical caps. |
| preview deploy | staging, branch deploy | One per app, Pro, at `<slug>--preview.outer.now`. |
| fleet | server, container, instance | The Cello worker pool an app runs on. |
| binding | integration, env (for config) | `d1_databases`, `kv_namespaces`, declared in `void.config.ts`. |
| secret | env var, token (for stored keys) | Set outside code, read as `env.MY_KEY`. |
| agent | bot, assistant (for the builder) | The AI building the app over MCP. |
| person, you | user (for the human reader) | Guide pages address the person. Agent pages address the agent ("you" = the agent). |

## Facts

- Every claim must match the code and the spec. Never promise unbuilt features.
- Inactive-app deletion is NOT built. Do not document it.
- Billing figures: Pro $8/month, 50% launch discount ($4) while the promo runs.

 ## Translations (pl, es)

 - Translated docs pages live under `apps/website/docs/pl/` and `apps/website/docs/es/`, mirroring
   the English tree. Translated today: `docs.mdx`, all of `get-started/`,
   `account/plans.mdx`, `help/faq.mdx`, `guides/claude.mdx`,
   `guides/chatgpt.mdx`, `guides/codex.mdx`, `guides/wedding-rsvp.mdx`,
   `guides/bakery-preorders.mdx`, plus the `meta.ts` titles of those four
   folders. Everything else (agent/reference docs, changelog, legal) stays
   English and falls back automatically. The landing is a custom page:
   per-locale copy lives in `apps/website/pages/_landing/copy/{en,pl,es}.ts` behind one
   shared `LandingCopy` type, rendered by `apps/website/pages/_landing/Landing.astro`
   from `apps/website/pages/index.astro`, `apps/website/pages/pl/index.astro`,
   `apps/website/pages/es/index.astro`.
 - `blume translate` has no per-file mode, so these files are hand-written
   translations. They need no ledger: Blume adopts existing files as-is and
   never overwrites them. There is no `blume.translations.json` in the repo;
   do not add `translate --check` to CI (it reports every untranslated page).
 - When an English source page changes, update its pl/es copies in the same
   PR. Keep the `[#english-anchor]` heading markers (cross-locale anchors),
   translate pasted chat prompts (a Polish visitor pastes a Polish prompt),
   and keep code, URLs, commands, tool names and product names in English.
 - Locale style: pl is informal "ty", plain and concrete; es is neutral
   international Spanish, "tú", no voseo, no regional slang. Glossary:
   app→aplikacja/aplicación, deploy→wdrożenie/despliegue (rollback stays
   "rollback"), sign in→zaloguj się/iniciar sesión, Console stays "Console".
