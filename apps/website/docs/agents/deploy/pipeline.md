---
title: Follow the deploy pipeline
description: Move commits through queue, build, gate, migrations, and Cello deploy.
---

## Move through each pipeline step

1. Queue behind the host's single build semaphore (sized at half the CPUs); there is no per-owner or per-plan priority.
2. Check out the commit into the app's work directory with `checkout --force clean -ffdx -e node_modules`.
3. Run `bun install` (with `--frozen-lockfile` when a lockfile is present), skipped on matching `package.json`/`bun.lock` hashes; each step times out after 120 s. A frozen install that fails with `lockfile had changes` retries once without the flag in the same sandbox; the new or regenerated lockfile is committed back after a passing build and gate (step 5b below). Any other install failure (an unknown package, the network) fails the deploy with its own output and commits nothing.
4. Run `bun run build`; wrangler validation rejects unknown config keys by name (full list: [Accepted config keys](/agents/platform/config-keys)).
5. Pass the moderation gate; nothing uploads before it passes.
5b. Commit the install's new or regenerated `bun.lock` back to the app's repo as `Outer platform` (`Add bun.lock` for a missing lockfile, `Refresh bun.lock` for a stale one, both with `(package.json changed)`), so the next build installs frozen and reproducibly. The lockfile is committed only after a passing build and gate; previews and deploys that fail before that never touch main, while a later migrate or upload failure keeps the (valid) lockfile commit. The commit never fails the deploy; a moved head or an unreadable lockfile just leaves it to the next deploy.
6. Apply D1 migrations scoped by key: before upload when the live version declares every database being migrated, otherwise upload, wake, confirm the fleet adopted the new version over `POST /reload` (bounded at 60 s), then migrate. A fleet that never reports the new version fails the deploy at the migrate step without running `cello d1`.
7. Deploy with Cello, then poll fleet health; a failed step or health check keeps the previous version serving.
8. Expect wiped worktrees: sleep, failed builds, and deletes remove everything except `node_modules`.
## Watch a deploy to its terminal state

1. Watch `commit` move from `queued` through terminal states.
2. Pass `deploy_status {wait_secs: 50}` (capped at 50 s, under MCP client timeouts) to block until the deploy settles instead of polling in a loop; the answer carries `settled` (false means the wait lapsed, so pass `wait_secs` again). `OUTER_TOOL_WAIT_S` (default 50 s) is the server-side wait when no `wait_secs` is given.
3. Read outcomes as `success`, `failed` (step plus error plus ≤8 KiB tail plus structured `diagnostics` parsed from tsc, oxlint, Vite/esbuild and `bun test` output), or `blocked` (gate findings).

## Add or remove a dependency

Edit only `package.json` (add the package, bump or drop the version) and run the normal `stage`/`check`/`ship` flow — never hand-write `bun.lock`. A repo with no lockfile gets one created and committed; a stale one is refreshed the same way. `check` refreshes in the sandbox and reports `lockfile_refreshed: true`; shipping then deploys it and the platform commits the lockfile after the build and gate pass. A refresh that fails (an unknown package) fails the step with the package named, so read the error and fix `package.json`.

`bun.lock` reads through `read_files`, by path or by listing the tree. It stays out of `search_code` results unless `include_generated: true`, and out of the `open_app` tree — that is noise filtering, not access control.

## Verify without deploying

`check {app}` sends `script: "verify"` with the draft build: Noite installs, runs `bun run build`, then runs the app's `verify` package.json script (types, lint and tests) in the same sandbox, and the receipt reports both halves. It never deploys, never spends a code change, and charges build minutes. Formatting is never checked. It returns `pass` (build and `verify` both passed), `build_only` (the build passed but types, lint and tests were NOT checked — the tree has no `verify` script, or the platform ran none), `fail` or `stale`, with a `steps` array (`build` and `verify`, each with its truthful status) plus the same structured `diagnostics` a failed deploy carries.

`commit` deploys without running types, lint or tests, so `stage` → `check` → `ship` is the safe path: a green `check` is the only proof the draft builds and its tests pass before it ships as one commit.

An older app without a `verify` script gets `build_only` on every check. Add one line to `package.json` — no extra file needed — then stage it and re-check:

- app template: `"verify": "void prepare && tsc --noEmit && vp lint && vp test run"` (`void prepare` regenerates the routes types quickly, so `tsc --noEmit` works without a full build)
- website template: `"verify": "vp lint && vp test run && astro build && tsc --noEmit"` (mirrors its `typecheck` script, plus lint and tests)

For the person-side walkthrough, see [How deploys work](/deploy/how-deploys-work).
