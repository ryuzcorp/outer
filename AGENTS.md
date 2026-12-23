# Outer: agent working agreement

Outer is a personal software forge for AI agents. An agent talks MCP to Outer, Outer builds the user's Ilha + Void app and runs it on the co-located Noite Managed Cloud instance (a full Noite platform; fleets and builds are Noite's; Cello runs underneath Noite), and serves it at `https://<slug>.outer.now`. Outer itself owns accounts, billing, moderation, templates and the consumer MCP — never processes, fleets or app traffic bytes (stack spec §6: the native fleet/deploy backend and Outer's Cello pin are deleted).

- **Design record:** the maintainer's spec at `~/Developer/vault/projects/outer/spec.md` (not in this repo). Read it before changing behavior, and say so when a change departs from it.
- **Status:** live at `outer.now` (M0 done); milestone M1 (owner alpha) in progress.

## Commands

```bash
cargo fmt --all --check            # `cargo fmt --all` fixes it
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Local dev `serve` uses an S3-compatible bucket for SQLite snapshots and
platform state (`OUTER_STORE=memory` boots for local UI/API tests). RustFS fills it:
```bash
docker run -d --name outer-rustfs -p 127.0.0.1:9000:9000 \
  -v outer-rustfs:/data rustfs/rustfs:latest server /data \
  --access-key localouter --secret-key localouter-secret-01
docker run --rm --network host \
  -e AWS_ACCESS_KEY_ID=localouter \
  -e AWS_SECRET_ACCESS_KEY=localouter-secret-01 \
  amazon/aws-cli:latest --endpoint-url http://127.0.0.1:9000 \
  --region us-east-1 s3 mb s3://outer
OUTER_STORE=r2 OUTER_R2_ENDPOINT=http://127.0.0.1:9000 \
  R2_ACCESS_KEY_ID=localouter R2_SECRET_ACCESS_KEY=localouter-secret-01 \
  OUTER_DATA=/tmp/outer-local/data cargo run -- serve
# then: curl -H "Host: outer.localhost" http://127.0.0.1:8080/health → ok
```
(RustFS rejects the `auto` location constraint on bucket creation, hence
`--region us-east-1` there; signing still uses the default `auto` region.)
Apps never run in Outer: without `OUTER_NOITE_GRANT_FILE` no Noite client is
configured and rows without a Noite project id are refused by platform
dispatch. Run the cloud Noite stack from `deploy/noite.compose.yaml` locally,
or use the CI contract fixtures under `e2e/`.

CI (`.github/workflows/ci.yml`) runs those checks on every push to `main` and
on PRs. Pre-commit checks staged Rust and shell blobs, scans the staged diff
for secrets, and runs migration/pin/landing checks when those paths are staged.
Web: `vp check` (root lint/fmt), `vp run -r test` (both apps), `vp run build`
(both apps in parallel, then assemble into `dist/site`), `vp run check:links`;
also in CI's docs job. Per-app: `vp -C apps/website run doctor`. The root
`vite.config.ts` owns lint/fmt/staged and the task graph; app configs keep
only their vitest blocks and build tasks. `packageManager` pins bun.
`dev:dashboard` serves the built console with canned API data on
127.0.0.1:4422 (`apps/dashboard/test/canned-server.ts`); `vp -C
apps/dashboard run dev` is the HMR dev server (no API data, skeletons).

## Noite cloud contract gates (stack spec §4)

Outer has no hostile harness of its own anymore: the legacy local
fleet/deploy backend is deleted, and hostile-tenancy enforcement and its
tests live in Noite (`NOITE_TENANCY=cloud`, stack spec §4.4). What Outer
gates on is the real contract with that cloud Noite instance, in CI
(`.github/workflows/ci.yml`), against pinned Noite images:

- **`noite-contract`** — platform lifecycle and the data round trip
  against a cloud Noite from `e2e/noite-contract.compose.yml`
  (`crates/outer/tests/noite_contract.rs`, `#[ignore]`d outside CI).
- **`noite-edge-contract`** — real-wire edge authorization plus the
  unprivileged Unix `edge-connector` transport (runs the built test
  binary as root; `OUTER_NOITE_EDGE_CONNECTOR_REQUIRED=1`).
- **`noite-app-contract`** — a product-created app shipped to the cloud
  Noite instance and served through Outer's proxy over the real edge
  connector.
- **`noite-publish-gate-contract`** — the real Noite → Outer publish
  gate on deploys (clean activates, flagged refused).

All four are required by `deploy/release.sh` (with `rust`, `docs`,
`shell`): a missing, skipped, pending or failed job refuses the release.
`e2e/noite-cloud-canary.sh` (workflow `.github/workflows/noite-cloud-canary.yml`)
is the separate, non-gating boot proof for the pinned
`deploy/noite.compose.yaml` cloud stack, including its public platform
hosts. A change to the Noite contract adds or extends the matching
`#[ignore]`d probe under `crates/outer/tests/noite_*.rs` plus its `e2e/`
fixture first, then the adapter.

## Outer Studio

Imported from Areia `aeb7762` as `apps/studio` (app `outer-studio`) plus
`packages/areia`. Layout: `apps/studio/editor/` (browser editor) and
`apps/studio/server/` (worker, incl. `server/live/` — one Y.Doc per
project) with `routes/`, `test/`, `bench/`; `packages/areia` is the
component model (`source`, `stage`, `live`, `compiler`, `website`).
Commands: `vp check` (root, Studio rules scoped by override),
`vp -C apps/studio run typecheck`, `vp -C packages/areia run test`,
one suite at a time with `vp -C apps/studio test run test/<file>.test.ts`.
Rules: TypeScript 7.1.2 stays (site is 6.0.3 — see the README); ports are
the 5250s; the committed `public/areia-frame.min.js` must equal a fresh
`bun ./build-frame.ts` (`check:frame` in CI). Security model in five
lines: frames run on pool hostnames the editor never answers on;
Outer refuses `--artboard` tenant names; the cookie holds Outer's own
access token (the worker keeps no sessions) and the live socket reproves
it at most once a minute; agents come only through `POST /agent` with the
shared secret; the room allowlists every update and undoes the rest, and
per-connection and per-project budgets close offenders only.
Full architecture, limits, proofs and the REQUIRED list before real
users: `apps/studio/README.md`.

## Layout

| Path | What |
| --- | --- |
| `crates/outer/src/main.rs` | Boot: config → store → snapshot restore → db → HTTP, then graceful shutdown |
| `crates/outer/src/config.rs` | The one `Config`, read from env. Every variable has one name, and `validate` lists all problems |
| `crates/outer/src/db/`, `crates/outer/migrations/` | SQLite pool and append-only migrations (never edit a shipped migration; names are `NNNN_snake_case.sql` in one contiguous `0001..N` sequence, enforced by `scripts/check-migrations.sh` in CI) |
| `crates/outer/src/http/` | Axum router: operator probes on the platform host, console on the platform host, app proxy fallback (forwards to Noite's loopback edge) for app hosts |
| `crates/outer/src/store/` | `Store` (R2 over S3, or in-memory) and the SQLite snapshot to the bucket |
| `crates/outer/src/platform/` | The Noite adapter: `/api/v1` client, commits/deploys/data, `platform/git/` (each app's repo: a bucket WAL (tip bundle + `MANIFEST.json`) and worktree-free commits), edge authorization + connector, publish gate, policy/usage/observe adapters. Rows without a Noite project id are refused by platform dispatch |
| `apps/studio/`, `packages/areia/` | Outer Studio: the Ilha component editor and the `areia` model package (see "Outer Studio" above and `apps/studio/README.md`) |
| `e2e/noite-*.compose.yml`, `e2e/noite-*.sh`, `crates/outer/tests/noite_*.rs` | Cloud Noite contract fixtures and `#[ignore]`d live probes (see "Noite cloud contract gates" above) |
| `deploy/noite.compose.yaml` | The co-located full Noite Managed Cloud instance (cloud profile, public platform hosts through the host Tunnel, loopback service API) pinned for prod; `deploy/compose.yaml` is Outer + the non-root edge connector |
## Rules

- **Borrowed code.** Outer lifts specific functions from Noite (`github.com/ryuzcorp/noite`, `apps/runner/src/host/`). A lifted file starts with `// Derived from noite apps/runner/src/host/<file>.rs @ <sha> (Apache-2.0).` and one line saying what changed. Lift a function, not a feature: anything Outer's spec doesn't have stays in Noite.
- **No global state.** Modules take explicit dependencies (`&Store`, paths, small config structs). `crates/outer/src/config.rs` is the only place that reads the environment.
- **Errors.** `anyhow` inside modules. Typed `thiserror` enums where a caller must branch (for example `platform::commit::CommitError`).
- **Style** (Noite's "ryu" dialect): `let … else` over `?` inside expressions, positional `format!` arguments, early returns.
- **Tests.** Deterministic, no network, no root. Live-Noite contract probes are `#[ignore]` with a reason and run only in their CI fixture jobs. Test behavior a caller would notice, never wiring.
- **Git.** Maintainers push routine changes directly to `main` (one commit per item; PRs for outside contributors and risky changes). Enable the local hooks once per clone: `git config core.hooksPath .githooks` (shared across worktrees). `deploy/release.sh` requires green `ci` for that exact SHA's push to `main` — `rust`, `docs`, `shell` and all four Noite contract jobs, with no skipped acceptance; `OUTER_RELEASE_UNVERIFIED=1` overrides in an emergency.
