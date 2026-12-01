---
title: Take payments with Stripe
description: Checkout with your own Stripe key, verified webhooks under /webhooks/, paid orders in D1.
---

**Verdict: bring your own Stripe key; Outer never touches the money.** The app creates Checkout Sessions with its own secret key, Stripe hosts the card form and the customer pays there, and Stripe POSTs a signed event to the app's webhook endpoint. The app verifies the signature and records the paid order in D1.

The fastest path is the example: `add_example stripe-checkout` adds a one-product Checkout page plus a verified `/webhooks/stripe` endpoint that records paid orders. The rest of this page explains what it wires and why.

## Store two secrets

Never commit keys. Set them outside the code and read them as Worker env vars on the next deploy ([Secrets](/agents/security/secrets)):

- `set_secret {app, key: "STRIPE_SECRET_KEY", value: "sk_test_…"}` (MCP), or Console → Secrets. Test-mode keys start `sk_test_`; live keys start `sk_live_`.
- `set_secret {app, key: "STRIPE_WEBHOOK_SECRET", value: "whsec_…"}` — from the Stripe Dashboard, Developers → Webhooks, after adding the endpoint below.

Declare both in the server modules that read them so `env` typechecks (`env` from `cloudflare:workers` is `Cloudflare.Env`, which projects extend by redeclaration):

```ts
declare global {
  namespace Cloudflare {
    interface Env {
      STRIPE_SECRET_KEY?: string;
      STRIPE_WEBHOOK_SECRET?: string;
    }
  }
}
```

## Send buyers to Checkout

The buy action runs server-side with the secret key and redirects to Stripe — no publishable key, no client SDK, no card data through the app:

```ts
// pages/checkout.server.ts
import { env } from "cloudflare:workers";
import { defineHandler } from "void";

export const action = defineHandler(async (c) => {
  const secret = env.STRIPE_SECRET_KEY;
  if (!secret) {
    return c.json({ errors: { buy: "Payments are not configured yet." } }, 503);
  }
  const origin = new URL(c.req.url).origin;
  const res = await fetch("https://api.stripe.com/v1/checkout/sessions", {
    method: "POST",
    headers: {
      Authorization: `Bearer ${secret}`,
      "Content-Type": "application/x-www-form-urlencoded",
    },
    body: new URLSearchParams({
      "payment_method_types[]": "card",
      mode: "payment",
      "line_items[0][price_data][currency]": "usd",
      "line_items[0][price_data][product_data][name]": "Example print",
      "line_items[0][price_data][unit_amount]": "2500",
      "line_items[0][quantity]": "1",
      success_url: `${origin}/checkout?paid=1`,
      cancel_url: `${origin}/checkout?canceled=1`,
    }),
  });
  if (!res.ok) {
    return c.json({ errors: { buy: "Couldn't start checkout — try again." } }, 502);
  }
  const session = (await res.json()) as { url?: string };
  if (typeof session.url !== "string") {
    return c.json({ errors: { buy: "Couldn't start checkout — try again." } }, 502);
  }
  return c.redirect(session.url);
});
```

Amounts are integer cents (`2500` is $25.00). The success page state (`?paid=1`) is a courtesy — the D1 order row written by the webhook is the record.

## Verify every webhook

Register the endpoint in the Stripe Dashboard as `https://<slug>.outer.now/webhooks/stripe`, listening to `checkout.session.completed`. Every POST carries a `Stripe-Signature` header: `t=<unix seconds>,v1=<hex HMAC-SHA256 of "t.payload" keyed by the webhook secret>`, possibly with several `v1` values during a rotation. Verification is mandatory — an unverified endpoint lets anyone forge a paid order:

```ts
// routes/webhooks/stripe.ts
import { env } from "cloudflare:workers";
import { defineHandler } from "void";

const TOLERANCE_S = 300;

async function hmacHex(secret: string, data: string): Promise<string> {
  const key = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(secret),
    { name: "HMAC", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const sig = await crypto.subtle.sign("HMAC", key, new TextEncoder().encode(data));
  return [...new Uint8Array(sig)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function timingSafe(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}

async function verifies(payload: string, header: string | null, secret: string): Promise<boolean> {
  if (!header) return false;
  const parts = Object.fromEntries(header.split(",").map((p) => p.split("=", 2) as [string, string]));
  const t = Number(parts["t"]);
  if (!Number.isFinite(t) || Math.abs(Date.now() / 1000 - t) > TOLERANCE_S) return false;
  const candidates = header.split(",").filter((p) => p.startsWith("v1=")).map((p) => p.slice(3));
  for (const v1 of candidates) {
    if (timingSafe(await hmacHex(secret, `${t}.${payload}`), v1)) return true;
  }
  return false;
}

export const POST = defineHandler(async (c) => {
  const secret = env.STRIPE_WEBHOOK_SECRET;
  const payload = await c.req.text(); // the raw body: Stripe signs these exact bytes
  if (!secret || !(await verifies(payload, c.req.header("stripe-signature"), secret))) {
    return c.json({ error: "bad signature" }, 400);
  }
  const event = JSON.parse(payload) as { type?: string; data?: { object?: Record<string, unknown> } };
  if (event.type === "checkout.session.completed") {
    const session = event.data?.object ?? {};
    // ... insert into D1 (session id UNIQUE, INSERT OR IGNORE: Stripe retries)
  }
  return c.json({ received: true });
});
```

Rules: read the raw body with `c.req.text()` (parsed JSON re-serialises differently and breaks the HMAC); reject stale timestamps past 5 minutes; compare in constant time; answer 400 on a bad signature so Stripe shows the failure; make the insert idempotent because Stripe retries unanswered events.

## The webhook path rule

A PIN/password gate (the visitor gate) would otherwise answer Stripe's POST with the unlock page, so payments could never be confirmed. Machine requests to webhook paths bypass the visitor gate — and nothing else:

- Only paths under `/webhooks/` (plus the bare `/webhooks`), on every host that serves the app.
- Only non-GET/HEAD methods. A GET on a webhook path still gets the lock page, so browsers and crawlers never see app content there.
- The bypass only forwards: no unlock cookie is granted or minted. A forged POST reaches the app exactly like any other forwarded request, which is why signature verification is mandatory.

The adults-only gate has no bypass: an 18+ app still asks Stripe's POST for age confirmation, so webhooks only work on apps without it. The D1 insert is the record, and the bypass wakes a sleeping fleet first: Free apps wake inside Stripe's delivery timeout, but keep the checkout page light so the wake starts from the buyer's visit, not the webhook.
