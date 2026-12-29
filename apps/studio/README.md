# Outer Studio

Design with real components. One [Ilha](https://ilha.build) component, styled with [StyleX](https://stylexjs.com), becomes a website, an image or a video. Imported from `areia` `aeb7762` (`apps/editor` → `apps/studio`, package `editor` → `outer-studio`); the `areia` package lives at `packages/areia`. Live at `https://studio.outer.now` since 2026-12-23 as a Void app on Cello next to Outer, which owns the accounts; release with `deploy/release-studio.sh`.

## Layout

- `editor/` — the browser editor (canvas, cards, frames, inspector, `timeline/`, `export/`, the `outer/` Outer-channel client). `editor/studio/` holds the artboard pool and live store.
- `server/` — the worker: `auth.ts` (token cookie), `accounts.ts` (Outer token sign-in), `studio-token.ts` (token verification, shared by pages, sockets and agents), `db.ts` (D1 store), `projects.ts` (project CRUD), `room-auth.ts` (upgrade authorization), `oauth-client.ts`, `signin.ts`, `session.ts` (the cookie jar), `artboard.ts`, `oauth.ts` + `outer.ts` + `site-record.ts` (the publish connection), and `server/live/` (one Y.Doc per project: `room.ts`, `room-actions.ts`, `conflicts.ts`, `pool.ts`, `durable.ts`, `memory-store.ts`, `agent.ts`, `budgets.ts`, `limits.ts`, plus `proof/`).
- `routes/` — `auth/*` (Outer sign-in/sign-out, client document), `outer/*` (the publish connection), `studio/live/[project].ws.ts` (the live socket), `studio/projects.ts` + `studio/projects/[id].ts` (provisioning, rename, delete), `studio/projects/[id]/media/[hash].ts` (picture and sound bytes by content hash), `agent.ts` (the agent endpoint, called through Outer), `frame.html.ts` (the sandboxed frame page). New projects start blank (one empty `Page` at `/`, see `blank.ts`); `POST /studio/projects` takes `{name, start}` with `start` blank (the default) or `example` (the Northwind sample), and agent projects start blank too. `/sample` keeps the sample for the local canvas and benchmarks.
- `pages/` — `/` (straight to sign-in, or the project list), `/p/[id]` (the editor), `/sample` (local-only canvas without an account).
- `packages/areia` — the component model: `src/source` (parse `.tsx` to values), `src/stage` (the frame runtime, scheduler, artboard-host pool), `src/live` (Yjs doc, manifest, validation), `src/compiler`, `src/website`, `src/runtime`.
- `test/`, `bench/canvas.ts` — suites and the canvas benchmark. `public/areia-frame.min.js` is generated: rebuild with `bun ./build-frame.ts` in `packages/areia` after touching `src/stage`, and check it with `bun ./check-frame-bundle.ts` (CI runs the check).

## Commands

```bash
vp -C apps/studio run typecheck   # tsc + server tsc (TypeScript 7, see below)
vp -C packages/areia run typecheck
vp -C packages/areia run test     # 119 unit tests
vp -C apps/studio test run test/<file>.test.ts  # one suite at a time
node bench/canvas.ts http://localhost:5259 [copies] [flat]  # benchmark
bun server/live/proof/agent-job.ts [--seed N]               # agent proof
bun server/live/proof/adversarial.ts [--seed N]             # hostile proof
bun server/live/proof/run.ts --target URL --session-cookie C --outer-token T --kill-cmd S --start-cmd S  # load proof, real server only
bun server/live/proof/keystroke.ts --target URL --session-cookie C --outer-token T --kill-cmd S  # typing proof, real server only
```

Preview suites use fixed ports in the 5250s: 5252 canvas, 5253 pictures, 5254 hostile, 5255 website, 5256 live-prod, 5257 exfil, 5250 timeline, 5258 export, 5259 bench/artboard origins (`vp preview --port 53xx`, kill what you start). The sign-in suites (`studio-live`, the proofs) run the worker in a Void test app with `OUTER_URL` and `STUDIO_SECRET` pointed at the fake Outer in `test/fake-outer.ts`, then drive real HTTP, sockets and `/agent` against it (the real `OUTER_URL` and a real account in `vp preview` for the browser suites).

TypeScript stays on 7.1.2 (the site catalog holds 6.0.3) because this tree was built and typechecked under 7; unify only after verifying the studio tree under 6.

## Architecture

Canvas: each artboard frame photographs itself as a transferred `ImageBitmap` (no `toBlob`; Chrome runs blob encoding as a 1 s-deferred idle task and it cliffs at ~1 s). Three hidden frames take one picture at a time each; a picture that misses its 3 s deadline costs the frame, and an artboard that silences two fresh frames gets an error card. The editor keeps each picture as a finished `<canvas>`, so a card that scrolls back into view shows it again without a new picture. A hidden frame must really be painted (not covered, not transparent, not off-screen), or Chrome paints it once a second. Live: person and agent share one Y.Doc per project in one Durable Object cell, synced over the existing WebSocket with state vectors; updates are idempotent, so the network may lose, duplicate or reorder them. Persistence lands before broadcast, so a restart can only lose what nobody was told about.

## Export

`editor/export/` draws in a sandboxed frame of its own, never in the editor: the editor asks for one frame at an exact time (`render`), gets an `ImageBitmap`, and encodes it (PNG, or H.264 through `areia/stage/export`). Sounds come back as project file paths or `data:` URLs; the editor reads nothing else. The website (`areia/website`) is the VICE `app` template with one page per artboard that has an address, over only the files those pages import; it passes the template's `check`. Publishing sends that site through `/outer/publish`; the browser remembers the app per project. Each publish records the files it wrote and their git blob ids in `pages/_site/studio-files.json` (`server/site-record.ts`). Publishing again deletes only recorded files the site no longer has. When a recorded file was changed since, or a hand-made page sits at an address the site wants, `/outer/publish` answers 409 with `code: "changed"` and the files, and writes only when asked again with `replace: true`. The publish connection belongs to the Studio account that made it, and signing out of Studio revokes it.

## Security model

- Artboard frames run on `sNN--artboard.<apex>` pool hostnames on an opaque origin; the editor never answers there, and only the frame page plus its static script are served on pool hosts. Outer refuses tenant names in the `--artboard` class (see `crates/outer-guards`).
- Sign-in is OAuth 2.1 + PKCE at Outer (`GET /auth/sign-in`, `GET /auth/callback`): the `__Host-` cookie holds Outer's own access token and the worker keeps no sessions of its own. Who may use it lives only at Outer. Revoking the token, banning the account or ending the session reaches an open socket within about a minute through the per-socket recheck. Deleting a project is final: a tombstone stays after its storage is wiped, and from then on nothing of it is heard or told.
- The live socket is authorized at the upgrade (same origin, live token, owned project) and reproved at most once a minute while it is used; a dead token or a deleted project makes the room stop hearing and telling it. Presence carries the server's display name, never a client claim. Closing the socket is best-effort on some runtimes — the mark, not the close frame, is the real cut.
- `POST /agent` carries the agent's calls from Outer: `Authorization: Bearer <STUDIO_SECRET>`, `{"account_id", "name", "args", "key"}` in, `{"value"}` or `{"error"}` out. No cookie auth, so no browser on Studio's own origin can use it; unset secret answers 404. Writes honor `key`; per account 600 calls/min in the limits room. Someone else's project answers like an unknown one.
- The room never trusts a client update: it applies to the live document, checks an allowlist (root keys, canvas keys, manifest-shaped entries, plain `Y.Text` files), and undoes + refuses anything else. A path with a media extension holds exactly the line its name matches (`media/logo-<first 8 of sha256>.png`), for people and agents alike; another picture is always another path, so two concurrent uploads can never collide, and agents cannot write media paths at all.
- Media bytes are hostile input served from the editor's own origin (`GET /studio/projects/<id>/media/<sha256>`, owner only): the stored type with `nosniff`, `attachment`, a scriptless sandbox policy and a same-origin resource policy, so the bytes never act as a page or script there. Uploads (`PUT`, same-origin, 10 MB per file, ten types sniffed from the bytes) count against 500 MB per account in one atomic statement; past it the oldest unreferenced media sweeps first.
- Budgets: per connection 30 updates/s sustained (burst 100), per project 64 tokens/s shared; over budget closes only the offender. Agent calls draw from the same budget and are capped per account at 600/min.

## Accepted limits

2,000 files / 16 MB total / 256 KB per file; one message or update 512 KB (wire frames 1 MB); 200 canvas ops per agent call; 30 updates/s sustained per connection (burst 100); 500 unsent events per slow connection; 300 connections per project and 30 per account; 100 projects per account (one atomic insert, so concurrent creates cannot pass it together); 600 agent calls/min per account; 500 MB of media per account in ten sniffed types at 10 MB per file (one atomic statement, so parallel uploads cannot pass it together; unreferenced media past 7 days sweeps first). Past 16 MB the room refuses instead of growing. Changes made at once in different places all stay, and two people typing into one text keep both their words. A change whose author had not seen what others did to the same files is left out whole, and its author told, when it removes something already removed, writes into a place someone removed, puts back what someone else already put back, or would leave a file unsound; typed words left out are offered to copy. So of two changes to one value, or two styles added to one element, the one that arrives second is left out.

## REQUIRED before real users

- Done: only the owning account creates/opens a project (its own tabs and agents share the room), and the whole proof matrix runs against the signed-in build.
- Done: the upgrade is the whole gate — no socket without an account exists, so there is no waiting room, no pending cap and no AUTH_TIMEOUT left.
- Screenshots come from an open tab of the same project, which always belongs to the same account now; nothing else may be asked.
- Per-account limits on the agent endpoint.
- The edge sends the pool hosts (`s01` to `s32--artboard`) to Studio only, with the Host header intact.

## Proofs and how to run them

`server/live/proof/`: `adversarial.ts` (27 hostile checks, signed in through the fake Outer), `agent-job.ts` (the agent endpoint's calls, 2 applied), `keystroke.ts` (2,000 chars + kills, expects exact bytes), `run.ts` (60 s converged load). Each header names its invocation: `adversarial` and `agent-job` build their own signed-in backend; `keystroke` and `run` take `--target` plus `--session-cookie`/`--outer-token` and `--kill-cmd`/`--start-cmd` against a real server. Browser suites need Playwright's Chromium (1.65.1 bundles Chrome 159, past the 157 the HTML-in-canvas suites need); CI has no GPU, so `studio-pictures` doubles its time limits there.

## Benchmark

`bench/canvas.ts` drives real artboards through `canvas[data-picture]` at 0/70/270/970 copies; see its header. Measured on one machine with a GPU at 1920x1080 (p95 per frame while moving, 16.7 ms is 60 fps):

| Artboards | Moving | All pictures | Edit to pixels (p95) | Memory |
|---|---|---|---|---|
| 30 | 16.8 ms | 0.7 s | 33 ms | 745 MB |
| 100 | 16.8 ms | 1.1 s | 44 ms | 720 MB |
| 300 | 16.8 ms | 6.5 s | 34 ms | 698 MB |
| 1,000 | 83 ms | 33 s | 46 ms | 821 MB |

Do not re-add the dropped workarounds (two-phase pictures, stale-scale drops, boot/warm-up graces, backoff ladders, adaptive deadlines, shot trace fields, `?frames=` tuning) without a failing test.

## Cello deploy

`vite.config.ts` builds the wrangler config `cello deploy` reads (`celloConfig` plugin): worker plus the `live` Durable Object binding, the database binding with its migrations directory, and the `MEDIA` R2 binding (Cello places it in the deployment's own bucket under `studio-media`; on Cloudflare it is a bucket of its own). `db/schema.ts` is the source of truth; `migrations/` holds one numbered `.sql` file per change, applied in order. Cello runs them with `cello d1 migrations apply <database_name>`, which keeps a ledger table and refuses a dirty database (see Cello `website/docs/guides/storage.md` and `services/d1.md`). The unused `sessions` table needs no migration in this release; a later release drops it.

Runtime config is wrangler `vars` (`OUTER_URL`, default `https://outer.now`; `STUDIO_ORIGIN`, production `https://studio.outer.now`) plus secrets passed at deploy time, never committed — `STUDIO_SECRET`, at least 32 characters, shared with Outer's `OUTER_STUDIO_SECRET`; unset, `/agent` answers 404. Who may use Studio lives only at Outer. `STUDIO_ORIGIN` is the one origin everything answers as — redirect URIs, the client document, the resource, the protected-resource metadata, same-origin checks and the `__Host-`/Secure cookies; request URLs, Host and forwarding headers decide nothing, and Cello runs without trusted forwarding. Unset, only localhost answers as itself; anything else fails closed with a 500. A set value must be an absolute URL that is its own origin, https unless loopback; anything else fails the same way. `client_id` is the metadata document this app serves at `/oauth/client.json`: no registration call per sign-in, and the publish connection (`routes/outer/*`, itself gated on a Studio session) shares the same document. See Cello `guides/deploy.md` and `reference/configuration.md` for the deploy and variable rules.
