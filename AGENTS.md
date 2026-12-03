# Outer: agent working agreement

Outer is a personal software forge for AI agents. An agent talks MCP to Outer, Outer builds the user's Ilha + Void app and runs it on [Cello](https://cello.ryuz.eu), and serves it at `https://<slug>.outer.now`.

- **Design record:** the maintainer's spec at `~/Developer/vault/outer/spec.md` (not in this repo). Read it before changing behavior, and say so when a change departs from it.
- **Status:** live at `outer.now` (M0 done); milestone M1 (owner alpha) in progress.

## Commands

```bash
cargo fmt --all --check            # `cargo fmt --all` fixes it
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Local dev `serve` needs an S3-compatible bucket (cello has no in-memory
store, so `OUTER_STORE=memory` boots but apps never run). RustFS fills it:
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
  OUTER_DATA=/tmp/outer-local/data OUTER_EGRESS_FIREWALL=off \
  cargo run -- serve
# then: curl -H "Host: outer.localhost" http://127.0.0.1:8080/health → ok
```
(RustFS rejects the `auto` location constraint on bucket creation, hence
`--region us-east-1` there; signing still uses the default `auto` region.)
Localhost `serve` warns and runs without the per-app nft egress policy
(`table inet outer` needs root + `CAP_NET_ADMIN`); `OUTER_EGRESS_FIREWALL=off`
above silences it. Production refuses to boot without the policy.

CI (`.github/workflows/ci.yml`) runs those checks on every push to `main` and
on PRs. Pre-commit checks staged Rust and shell blobs, scans the staged diff
for secrets, and runs migration/pin/landing checks when those paths are staged.
Web console unit tests: `cd web && bun test pages/console` (also in CI's docs job).

## Hostile suite (spec §12.7 beta gate)

Hostile fixtures live in `e2e/hostile/` (`manifest.json` names every probe;
`worker.js` + `build-probe.mjs` + `r2-probe.mjs` try to escape). The harness
is `crates/outer/tests/hostile.rs`, in two layers:

- **Safe** (`cargo test --locked hostile`, runs in CI on PRs and pushes to
  `main` touching `fleet/`, `deploy/`, `store/credentials.rs` or the Dockerfile):
  generated sandbox config for each fixture category — nft ruleset, cgroup
  limits, the fleet's two credential grants (read-write state prefixes,
  read-only `deploy/` + `deploy-blobs/`, so no fleet credential can publish),
  reserved-env filter, loopback-only fleet command, data-dir layout.
- **Privileged** (`cargo test --locked -- --ignored hostile`, VPS only via
  `sudo scripts/hostile-suite.sh` — or, where no cargo exists,
  `scripts/hostile-probe-vps.sh` as root inside the container): runs the
  real fixtures through `run_sandboxed` as an app uid in a real cgroup leaf
  with the nft table installed, plus the R2 scope check with scoped creds
  (`--r2`). Needs root, cgroup v2 with delegation, nft and bun/node;
  anything missing skips loudly instead of passing. The build-probe uids
  come from inside the configured app range (`HOSTILE_UID_BASE`, default
  the top of `OUTER_APP_UID_RANGE`, so they never collide with real apps),
  and the harness refuses to pass unless the installed `inet outer` table
  covers the probe uid.

The `worker.js` `/probes` check needs a live Cello fleet with a deployed app
and stays a manual VPS step (see the script header). A PR that changes escape
relevant behavior adds a fixture probe first, then the containment.

## Layout

| Path | What |
| --- | --- |
| `crates/outer/src/main.rs` | Boot: config → store → snapshot restore → db → HTTP, then graceful shutdown |
| `crates/outer/src/config.rs` | The one `Config`, read from env. Every variable has one name, and `validate` lists all problems |
| `crates/outer/src/db/`, `crates/outer/migrations/` | SQLite pool and append-only migrations (never edit a shipped migration; names are `NNNN_snake_case.sql` in one contiguous `0001..N` sequence, enforced by `scripts/check-migrations.sh` in CI) |
| `crates/outer/src/http/` | Axum router: operator probes on the platform host, app proxy fallback for app hosts |
| `crates/outer/src/store/` | `Store` (R2 over S3, or in-memory) and the SQLite snapshot to the bucket |
| `crates/outer/src/git/` | Each app's repo: a bucket WAL (tip bundle + `MANIFEST.json`) and worktree-free commits |
| `crates/outer/src/fleet/` | Sandboxed processes, cgroup v2 leaves, nft egress rules, the Cello supervisor |
| `e2e/hostile/`, `crates/outer/tests/hostile.rs` | Hostile suite (§12.7): fixtures, manifest, two-layer harness |
| `scripts/hostile-suite.sh` | Integrator entry for the privileged hostile layer (VPS) |
## Rules

- **Borrowed code.** Outer lifts specific functions from Noite (`github.com/ryuzcorp/noite`, `apps/runner/src/host/`). A lifted file starts with `// Derived from noite apps/runner/src/host/<file>.rs @ <sha> (Apache-2.0).` and one line saying what changed. Lift a function, not a feature: anything Outer's spec doesn't have stays in Noite.
- **No global state.** Modules take explicit dependencies (`&Store`, paths, small config structs). `crates/outer/src/config.rs` is the only place that reads the environment.
- **Errors.** `anyhow` inside modules. Typed `thiserror` enums where a caller must branch (for example `git::commit::CommitError`).
- **Style** (Noite's "ryu" dialect): `let … else` over `?` inside expressions, positional `format!` arguments, early returns.
- **Tests.** Deterministic, no network, no root. Privileged paths (uid drop, real cgroupfs, nft) are `#[ignore]` with a reason. Test behavior a caller would notice, never wiring.
- **Git.** Maintainers push routine changes directly to `main` (one commit per item; PRs for outside contributors and risky changes). Enable the local hooks once per clone: `git config core.hooksPath .githooks` (shared across worktrees). `deploy/release.sh` requires green `ci` for that exact SHA's push to `main`; `OUTER_RELEASE_UNVERIFIED=1` overrides in an emergency.
