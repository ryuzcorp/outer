# Outer Studio

Design with real components. One [Ilha](https://ilha.build) component, styled with [StyleX](https://stylexjs.com), becomes a website, an image or a video. Imported from `areia` `aeb7762` (`apps/editor` → `apps/studio`, package `editor` → `outer-studio`); the `areia` package lives at `packages/areia`. Not deployed: there is no production yet, and proofs run against local builds.

## Layout

- `editor/` — the browser editor (canvas, cards, frames, inspector, the `outer/` Outer-channel client). `editor/studio/` holds the artboard pool and live store.
- `server/` — the worker: `http.ts`, `artboard.ts`, `oauth.ts`, `outer.ts`, `session.ts`, and `server/live/` (one Y.Doc per project: `room.ts`, `pool.ts`, `durable.ts`, `memory-store.ts`, `mcp.ts`, `budgets.ts`, `limits.ts`, plus `proof/`).
- `routes/` — `frame.html.ts` (the sandboxed frame page), `outer/*` (Outer channel), `studio/live/[project].ws.ts` and `studio/mcp/[project].ts` (the live socket and agent tools), `studio/projects.ts` (provisioning).
- `packages/areia` — the component model: `src/source` (parse `.tsx` to values), `src/stage` (the frame runtime, scheduler, artboard-host pool), `src/live` (Yjs doc, manifest, validation), `src/compiler`, `src/website`, `src/runtime`.
- `test/`, `bench/canvas.ts` — suites and the canvas benchmark. `public/areia-frame.min.js` is generated: rebuild with `bun ./build-frame.ts` in `packages/areia` after touching `src/stage`, and check it with `bun ./check-frame-bundle.ts` (CI runs the check).

## Commands

```bash
vp -C apps/studio run typecheck   # tsc + server tsc (TypeScript 7, see below)
vp -C packages/areia run typecheck
vp -C packages/areia run test     # 119 unit tests
vp -C apps/studio test run test/<file>.test.ts  # one suite at a time
node bench/canvas.ts http://localhost:5259 [copies] [flat]  # benchmark
```

Ports are the 5250s: 5251 proof, 5252 canvas, 5253 pictures, 5254 hostile, 5255 website, 5256 live-prod, 5257 exfil, 5259 bench/artboard origins.

TypeScript stays on 7.1.2 (the site catalog holds 6.0.3) because this tree was built and typechecked under 7; unify only after verifying the studio tree under 6.

## Architecture

Canvas: each artboard frame photographs itself as a transferred `ImageBitmap` (no `toBlob`; Chrome runs blob encoding as a 1 s-deferred idle task and it cliffs at ~1 s). Three hidden frames take one picture at a time each; a picture that misses its 3 s deadline costs the frame, and an artboard that silences two fresh frames gets an error card. The editor keeps each picture as a finished `<canvas>`, so a card that scrolls back into view shows it again without a new picture. A hidden frame must really be painted (not covered, not transparent, not off-screen), or Chrome paints it once a second. Live: person and agent share one Y.Doc per project in one Durable Object cell, synced over the existing WebSocket with state vectors; updates are idempotent, so the network may lose, duplicate or reorder them. Persistence lands before broadcast, so a restart can only lose what nobody was told about.

## Security model

- Artboard frames run on `sNN--artboard.<apex>` pool hostnames on an opaque origin; the editor never answers there, and only the frame page plus its static script are served on pool hosts. Outer refuses tenant names in the `--artboard` class (see `crates/outer-guards`).
- The live socket opens bare and carries the token in its FIRST MESSAGE (never the URL), with 5 s to authenticate; rotation bumps a generation that evicts old sockets by mark, not by close frame.
- The room never trusts a client update: it applies to the live document, checks an allowlist (root keys, canvas keys, manifest-shaped entries, plain `Y.Text` files), and undoes + refuses anything else.
- Budgets: per connection 30 updates/s sustained (burst 100), per project 64 tokens/s shared; over budget closes only the offender. MCP calls draw from the same budget.
- Provisioning is gated by a baked setup token for the proofs and 404s without it; real sign-in plugs in there (see REQUIRED).

## Accepted limits

2,000 files / 16 MB total / 256 KB per file; one message or update 512 KB (wire frames 1 MB); 200 canvas ops per agent call; 30 updates/s sustained per connection (burst 100); 500 unsent events per slow connection; 300 connections and 64 authenticating sockets (16/IP) per project; 5 s to authenticate. Past 16 MB the room refuses instead of growing. Character merges are the known CRDT limit (concurrent replacements of one value keep both inserts).

## REQUIRED before real users

- Replace the setup-token gate with account auth (only an authenticated account creates/opens a project; tokens go to its own tabs and agents), and re-run the whole proof matrix against the signed-in build.
- M1 (waiting sockets): authenticate at the upgrade so pending strangers can never fill the 64-slot cap and lock out token holders; keep no unauthenticated waiting room once the session decides.
- M3 (screenshot provider): screenshots come from the caller's own tab — the room must ask the MCP caller's connection, never the first claimant.
- Limits per address on the MCP and project routes.
- The edge sends the pool hosts (`s01` to `s32--artboard`) to Studio only, with the Host header intact.

## Proofs and how to run them

`server/live/proof/`: `audience.ts` (10 checks), `adversarial.ts` (31), `keystroke.ts` (2,000 chars + kills, expects exact bytes), `run.ts` (60 s converged load), `agent-job.ts` (7 MCP calls, 2 applied). Each header names its invocation: build with `VITE_STUDIO_SETUP_TOKEN=... vp build`, serve with `vp preview`, run the proof against it. The last full matrix (Areia `023d3c1`, Cello 0.8.0, each twice): audience 10/10, adversarial 31/31, keystroke exact through 2 kills and 2 redeploys, load converged, agent-job OK. Browser suites need Playwright's Chromium (1.65.1 bundles Chrome 159, past the 157 the HTML-in-canvas suites need); runners have no GPU and suites fall back to SwiftShader — the pictures frame budgets (p95 < 1.5 s, max < 2.5 s) were verified green there on 4 cores, so no suite carries a second software limit.

## Benchmark

`bench/canvas.ts` drives real artboards through `canvas[data-picture]` at 0/70/270/970 copies; see its header. Measured on one machine with a GPU at 1920x1080 (p95 per frame while moving, 16.7 ms is 60 fps):

| Artboards | Moving | All pictures | Edit to pixels (p95) | Memory |
|---|---|---|---|---|
| 30 | 16.8 ms | 0.7 s | 33 ms | 745 MB |
| 100 | 16.8 ms | 1.1 s | 44 ms | 720 MB |
| 300 | 16.8 ms | 6.5 s | 34 ms | 698 MB |
| 1,000 | 83 ms | 33 s | 46 ms | 821 MB |

Do not re-add the dropped workarounds (two-phase pictures, stale-scale drops, boot/warm-up graces, backoff ladders, adaptive deadlines, shot trace fields, `?frames=` tuning) without a failing test.
