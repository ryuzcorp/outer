---
title: Follow the deploy pipeline
description: Move commits through queue, build, gate, migrations, and Cello deploy.
---

## Move through each pipeline step

1. Queue behind the host's single build semaphore (sized at half the CPUs); there is no per-owner or per-plan priority.
2. Check out the commit into the app's work directory with `checkout --force clean -ffdx -e node_modules`.
3. Run `bun install` (with `--frozen-lockfile` when a lockfile is present), skipped on matching `package.json`/`bun.lock` hashes; each step times out after 120 s. A frozen install that fails on the lockfile retries once without the flag in the same sandbox, and the regenerated `bun.lock` is committed back to the app's repo as `Outer platform` (`Refresh bun.lock (package.json changed)`), so the next build installs frozen and reproducibly. Any other install failure (an unknown package, the network) fails the deploy with its own output and commits nothing.
4. Run `bun run build`; wrangler validation rejects unknown config keys by name (full list: [Accepted config keys](/agents/platform/config-keys)).
5. Pass the moderation gate; nothing uploads before it passes.
6. Apply D1 migrations scoped by key: before upload when the live version declares every database being migrated, otherwise upload, wake, confirm the fleet adopted the new version over `POST /reload` (bounded at 60 s), then migrate. A fleet that never reports the new version fails the deploy at the migrate step without running `cello d1`.
7. Deploy with Cello, then poll fleet health; a failed step or health check keeps the previous version serving.
8. Expect wiped worktrees: sleep, failed builds, and deletes remove everything except `node_modules`.

## Watch a deploy to its terminal state

1. Watch `commit` move from `queued` through terminal states.
2. Set `OUTER_TOOL_WAIT_S` (default 50 s) as the status wait; past it expect `building` and poll with `deploy_status wait: true`.
3. Read outcomes as `success`, `failed` (step plus error plus ≤8 KiB tail plus structured `diagnostics` parsed from tsc, oxlint, Vite/esbuild and `bun test` output), or `blocked` (gate findings).

## Add or remove a dependency

Edit only `package.json` (add the package, bump or drop the version) and run the normal `stage`/`check`/`ship` flow — never hand-write `bun.lock`. `check` refreshes a stale lockfile in the sandbox and reports `lockfile_refreshed: true`; shipping then deploys it and the platform commits the refreshed lockfile. A refresh that fails (an unknown package) fails the step with the package named, so read the error and fix `package.json`.

`bun.lock` reads through `read_files`, by path or by listing the tree. It stays out of `search_code` results unless `include_generated: true`, and out of the `open_app` tree — that is noise filtering, not access control.

## Verify without deploying

`check {app}` runs install, build, typecheck (`bun x tsc --noEmit` when the template has `tsconfig`), lint (oxlint when present) and `bun test` over the staged draft in the build sandbox. It never deploys, never spends a code change, and charges build minutes. It returns `pass`/`fail` with the same structured `diagnostics` a failed deploy carries.

For the person-side walkthrough, see [How deploys work](/deploy/how-deploys-work).
