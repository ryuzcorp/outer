---
title: Call clouds without storing keys
description: Mint workload JWTs and exchange them for short-lived provider credentials.
---

**Verdict: workload identity first, stored secrets only for the rest.** Declare `oidc_tokens` or `federated_credentials` in `void.config.ts` and rebuild. The entries are shape-checked (unknown keys refuse), and Cello enforces them at deploy. Asset-only projects cannot declare Worker bindings — either kind fails deploy there.

Identity bindings need a Noite pin that passes them through: if a deploy refuses `oidc_tokens` or `federated_credentials` as unknown, the platform upgrade has not landed yet — keep the config and retry after the next pin.

## Mint your own JWTs

```ts
// void.config.ts
export default defineConfig({
  cloudflare: {
    oidc_tokens: [{ binding: "AUTH", audience: "api.example.com" }],
  },
});
```

Server code calls `env.AUTH.getToken()` for a fresh 5-minute JWT per call (`aud` is exactly the declared audience, `sub` names the Worker). Rules: `binding` is a Worker binding name (`_`/`$`/letter first, then word chars, at most 128 bytes, never `__proto__`); `audience` is 1–2048 printable-ASCII-no-whitespace bytes; `alg` is `ES256` (default) or `RS256`. `verify` the token on your own API only against the project's pinned issuer and `sub`.

## Exchange for provider credentials

```ts
// void.config.ts
export default defineConfig({
  cloudflare: {
    federated_credentials: [
      { binding: "AWS", provider: "aws", role_arn: "arn:aws:iam::123456789012:role/app-worker", region: "us-east-1" },
    ],
  },
});
```

Server code calls `env.AWS.fetch(url, init)`: the host strips caller credentials, mints the short-lived provider credential, and sends it. Never store the exchanged credential; fetch per call. Rules per provider:

| Provider | Required | Optional |
| --- | --- | --- |
| `aws` | `role_arn` (full `arn:aws:iam::<12-digit>:role/<name>`), `region` | `audience` (defaults `sts.amazonaws.com`) |
| `gcp` | `workload_identity_provider` (`projects/<number>/locations/global/workloadIdentityPools/<pool>/providers/<provider>`) | `service_account`, `scopes`, `subject`, `target_url`, `audience` |
| `anthropic` | `organization_id` (lowercase UUID), `federation_rule_id` (`fdrl_…`) | `workspace_id` (`wrkspc_…`), `service_account_id` (`svac_…`), `audience` |
| `openai` | `identity_provider_id`, `service_account_id` | `audience` |

## When a stored secret is still right

Anything without a federation path — Resend, Stripe, third-party HTTP APIs — keeps using `set_secret` ([Secrets](/agents/security/secrets)). Stored keys keep working and deploy exactly as before; prefer the binding only where the provider above covers the call.
