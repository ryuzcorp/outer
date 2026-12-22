---
title: Declare bindings with accepted config keys
description: Accepted wrangler keys, scoped D1 migrations, and read-only DO previews.
---

## Stay inside the accepted keys

Set bindings in `void.config.ts` and rebuild; never hand-write `dist/wrangler.json`. Use only these top-level keys:

| Keys |
| --- |
| `$schema`, `name`, `main`, `no_bundle` |
| `compatibility_date`, `compatibility_flags` |
| `durable_objects`, `migrations`, `assets`, `services` |
| `triggers`, `vars`, `d1_databases`, `kv_namespaces` |
| `queues`, `workflows`, `r2_buckets`, `containers` |
| `ai`, `send_email`, `version_metadata`, `limits` |
| `oidc_tokens`, `federated_credentials` |
| `define`, `rules`, `worker_loaders` |

1. Expect any other key to fail the deploy naming the key (`Vectorize`, `Cache`, `hyperdrive`, `images` included — Cloudflare-only or loop-inducing, permanently refused).
2. `ai` calls the cohosted Workers AI proxy; `send_email` sends through the cohosted delivery proxy. Neither reaches Cloudflare directly.
3. `oidc_tokens` mints short-lived workload JWTs (`env.<BINDING>.getToken()`); `federated_credentials` exchanges them for short-lived provider credentials (`env.<BINDING>.fetch(...)`). Both entries are shape-checked and refuse unknown keys; Cello enforces at deploy. See [Workload identity](/agents/security/workload-identity).
4. Identity bindings need a Noite pin that passes them through: if a deploy refuses `oidc_tokens` or `federated_credentials` as unknown, the platform upgrade has not landed yet — keep the config and retry after the next pin.
5. Stay inside your plan's cron floor (hourly or slower on Free, down to a minute on Pro); the deploy pipeline does not enforce floors yet, so hold the line yourself.

## Preview Durable Object state read-only

1. Declare classes under `durable_objects` in `void.config.ts`.
2. Answer `GET /do/<scope>?read=1` by forwarding to `env.ROOMS.get(env.ROOMS.idFromName(scope))`.
3. Return a small JSON snapshot; keep it read-only (`?read=1` never creates, changes, or counts anything).
4. Return 404 for unrecognized scopes, stay under 5 s and 2 KB, and never include secrets.

For the person-side walkthrough, see [How deploys work](/deploy/how-deploys-work).
