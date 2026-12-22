---
title: Run inside the Cello runtime
description: Follow Cello fetch, state, binding, network, and memory rules.
---

## Obey the runtime contract

1. Keep no module-scope state across requests; read fresh state per request.
2. Export `fetch` handlers only.
3. Workers AI comes through the `ai` binding (the cohosted proxy, not Cloudflare). Request no Vectorize or Cache bindings.
4. Treat `caches.default` as always missing; never rely on the Cache API.
5. Stream large downloads instead of buffering them into memory; fetched responses count against app memory.

## Stay inside the network sandbox

1. Never target loopback, private ranges, link-local, or metadata addresses.
2. Avoid SMTP ports 25, 465, and 587; send mail through the `send_email` binding, the keyless owner-notify URL, or an HTTP email API with a secret.
3. Need a cloud provider without storing a static key? Declare `oidc_tokens` or `federated_credentials` and call with the minted short-lived credential instead of a stored secret. See [Workload identity](/agents/security/workload-identity).

For the person-side walkthrough, see [How deploys work](/deploy/how-deploys-work).
