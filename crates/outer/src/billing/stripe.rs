//! Stripe REST calls and webhook signature verification (spec §14.2).
//!
//! Raw `reqwest`, form-encoded, no SDK — the same posture as the Cloudflare
//! API calls. Docs: <https://docs.stripe.com/api/checkout/sessions/create>
//! and <https://docs.stripe.com/webhooks/signature>. The pinned API version
//! rides on every call as `Stripe-Version`.

use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};

/// Pinned Stripe API version ([changelog](https://docs.stripe.com/changelog)).
/// Newer versions can rename or drop fields, so every call names the one
/// this code was written against instead of drifting with the account default.
pub const STRIPE_API_VERSION: &str = "2025-08-27.basil";

/// How far a webhook's `t=` may drift from now (spec §14.2: 5 minutes).
pub const SIGNATURE_TOLERANCE_SECS: i64 = 300;

/// What creating a Checkout Session hands back: the URL the human opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutSession {
    pub id: String,
    pub url: String,
}
/// How a stored subscription reads at Stripe right now (see
/// [`StripeClient::subscription_liveness`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionLiveness {
    /// Still billable, carrying the live object (for its `created` stamp).
    Live(serde_json::Value),
    /// A 404 `resource_missing` or a terminal status: nothing left to bill.
    Gone,
}

/// Percent-encode one `application/x-www-form-urlencoded` value: UTF-8
/// bytes, `A-Za-z0-9*-._` pass through, space becomes `+`, the rest `%XX`
/// uppercase. Only what the checkout/portal forms need — not a general URL
/// encoder.
pub fn form_encode(raw: &str) -> String {
    const UNRESERVED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789*-._";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if UNRESERVED.contains(byte) {
            out.push(*byte as char);
        } else if *byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The `POST /v1/checkout/sessions` body (spec §14.2): subscription mode,
/// the Pro price, the account as client reference and metadata, the payer's
/// email, Stripe Tax on, billing address required, `payment_method_collection`
/// pinned to `if_required` so a $0 subscription (a 100%-off promotion code)
/// needs no card while any amount due still collects one, at most one
/// discount — a promotion code (`discounts[0][promotion_code]`, resolved
/// from the human-typed code) wins over the launch coupon
/// (`discounts[0][coupon]`, only while the promo runs in Stripe) because
/// Stripe rejects both together — and the seller identity as
/// `custom_text[submit][message]` when one is passed (read from the host
/// legal dir per checkout; `None` on localhost dev without the dir sends no
/// custom text). Pure so tests pin the exact params against a fake Stripe
/// instead of the network.
///
/// A stored `customer` reuses that Stripe customer so a second checkout can
/// never open a second customer record; Stripe rejects `customer` and
/// `customer_email` together
/// (docs: <https://docs.stripe.com/api/checkout/sessions/create>), so the
/// email rides along only when there is no customer yet.
#[allow(clippy::too_many_arguments)]
pub fn checkout_form(
    price: &str,
    account_id: &str,
    email: &str,
    customer: Option<&str>,
    success_url: &str,
    coupon: Option<&str>,
    promotion_code: Option<&str>,
    notice: Option<&str>,
) -> String {
    let mut pairs = vec![
        ("mode", "subscription".to_string()),
        ("line_items[0][price]", price.to_string()),
        ("line_items[0][quantity]", "1".to_string()),
        ("client_reference_id", account_id.to_string()),
        ("metadata[account_id]", account_id.to_string()),
    ];
    if let Some(customer) = customer {
        pairs.push(("customer", customer.to_string()));
    } else {
        pairs.push(("customer_email", email.to_string()));
    }
    pairs.push(("success_url", success_url.to_string()));
    pairs.push(("automatic_tax[enabled]", "true".to_string()));
    pairs.push(("billing_address_collection", "required".to_string()));
    pairs.push(("payment_method_collection", "if_required".to_string()));
    if let Some(promotion) = promotion_code {
        pairs.push(("discounts[0][promotion_code]", promotion.to_string()));
    } else if let Some(coupon) = coupon {
        pairs.push(("discounts[0][coupon]", coupon.to_string()));
    }
    if let Some(notice) = notice {
        pairs.push(("custom_text[submit][message]", notice.to_string()));
    }
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", form_encode(key), form_encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The `POST /v1/billing_portal/sessions` body: the customer plus where
/// Stripe returns them afterwards. Pure for the same reason as above.
pub fn portal_form(customer_id: &str, return_url: &str) -> String {
    format!(
        "customer={}&return_url={}",
        form_encode(customer_id),
        form_encode(return_url)
    )
}

/// Pull `{id, url}` out of a Checkout or Portal Session response. Stripe
/// answers more fields; only these two matter here.
pub fn session_url(body: &str) -> anyhow::Result<CheckoutSession> {
    let value: serde_json::Value = serde_json::from_str(body)?;
    let id = value
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("stripe session response has no id"))?;
    let url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("stripe session response has no url"))?;
    Ok(CheckoutSession {
        id: id.to_string(),
        url: url.to_string(),
    })
}

/// How long a coupon lookup stays cached inside the client (spec §14.2):
/// the promo switch reads Stripe, not config, but a checkout must never
/// wait on Stripe twice in a row for the same answer.
const PROMO_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

/// The last coupon lookup: whether the launch promo was live, and when
/// Stripe said so. Lives inside [`StripeClient`] (shared through its
/// `Arc`), never global.
#[derive(Debug, Clone, Copy)]
struct PromoCache {
    active: bool,
    at: Option<std::time::Instant>,
}

/// Stripe API calls with the secret key. `api_base` is
/// `https://api.stripe.com` in production and a test double in tests.
#[derive(Clone)]
pub struct StripeClient {
    http: reqwest::Client,
    secret_key: String,
    price_pro: String,
    launch_coupon: Option<String>,
    api_base: String,
    promo: std::sync::Arc<std::sync::Mutex<PromoCache>>,
}

impl std::fmt::Debug for StripeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StripeClient")
            .field("price_pro", &self.price_pro)
            .field("secret_key", &"<redacted>")
            .field(
                "launch_coupon",
                &self.launch_coupon.as_ref().map(|_| "<redacted>"),
            )
            .field("api_base", &self.api_base)
            .finish()
    }
}

impl StripeClient {
    /// Outer's configured Pro price (`STRIPE_PRICE_PRO`): the webhook
    /// upgrade paths match subscription items against it.
    pub fn price_pro(&self) -> &str {
        &self.price_pro
    }

    pub fn new(
        secret_key: String,
        price_pro: String,
        launch_coupon: Option<String>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()?,
            secret_key,
            price_pro,
            launch_coupon,
            api_base: "https://api.stripe.com".to_string(),
            promo: std::sync::Arc::new(std::sync::Mutex::new(PromoCache {
                active: false,
                at: None,
            })),
        })
    }

    /// A sandbox key (`sk_test_…`): Checkout takes Stripe's test cards
    /// and nothing is charged.
    pub fn is_test_mode(&self) -> bool {
        self.secret_key.starts_with("sk_test_")
    }

    /// Tests point the client at a local double instead of Stripe.
    #[cfg(test)]
    pub fn with_base(mut self, base: String) -> Self {
        self.api_base = base;
        self
    }

    fn auth(&self) -> String {
        let credentials = format!("{}:", self.secret_key);
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials)
        )
    }

    async fn post(&self, path: &str, form: &str) -> anyhow::Result<String> {
        let (status, body) = self.post_raw(path, form).await?;
        if !status.is_success() {
            return Err(anyhow::anyhow!("stripe {path} answered {status}: {body}"));
        }
        Ok(body)
    }

    /// The same POST with the status kept: the promotion path maps a client
    /// error to [`CheckoutError::InvalidCode`] (the code's own restrictions —
    /// product, currency, minimum amount, a redemption race — rejected it),
    /// so a dead code reads as invalid, not as a Stripe outage.
    async fn post_raw(
        &self,
        path: &str,
        form: &str,
    ) -> anyhow::Result<(reqwest::StatusCode, String)> {
        let res = self
            .http
            .post(format!("{}{path}", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form.to_string())
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await?;
        Ok((status, body))
    }

    /// The current subscription object, `GET /v1/subscriptions/{id}` (docs:
    /// <https://docs.stripe.com/api/subscriptions/retrieve>). Webhook
    /// events can arrive out of order, so the route refetches the object
    /// for `customer.subscription.created/updated` and applies that instead
    /// of the (possibly stale) event payload. Same auth and `Stripe-Version`
    /// as the `post` calls above.
    pub async fn retrieve_subscription(&self, id: &str) -> anyhow::Result<serde_json::Value> {
        let res = self
            .http
            .get(format!("{}/v1/subscriptions/{id}", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await?;
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "stripe /v1/subscriptions/{id} answered {status}: {body}"
            ));
        }
        Ok(serde_json::from_str(&body)?)
    }
    /// Cancel a subscription immediately, `DELETE /v1/subscriptions/{id}`
    /// (docs: <https://docs.stripe.com/api/subscriptions/cancel>). Account
    /// deletion calls this before dropping any row, so a live Pro
    /// subscription never outlives its account and keeps billing. Stripe's
    /// default for an immediate cancel applies: no automatic refund. An
    /// already-canceled or already-missing subscription (Stripe 404
    /// `resource_missing`, or a body that already says `canceled`) is
    /// success — there is nothing left to bill. Every other failure is an
    /// error the caller fails closed on. `idempotency_key` (one per account
    /// and subscription) makes a retried delete safe.
    pub async fn cancel_subscription(
        &self,
        id: &str,
        idempotency_key: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let res = self
            .http
            .delete(format!("{}/v1/subscriptions/{id}", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .header("Idempotency-Key", idempotency_key)
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await?;
        if status.is_success() {
            return Ok(serde_json::from_str(&body)?);
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
            if value.get("status").and_then(serde_json::Value::as_str) == Some("canceled") {
                return Ok(value);
            }
            let missing = value
                .get("error")
                .and_then(|err| err.get("code"))
                .and_then(serde_json::Value::as_str)
                == Some("resource_missing");
            if missing && status == reqwest::StatusCode::NOT_FOUND {
                return Ok(serde_json::json!({"id": id, "status": "canceled"}));
            }
        }
        Err(anyhow::anyhow!(
            "stripe DELETE /v1/subscriptions/{id} answered {status}: {body}"
        ))
    }
    /// How a stored subscription reads at Stripe right now: `GET
    /// /v1/subscriptions/{id}` (same call as [`Self::retrieve_subscription`]).
    /// `Live` carries the object; `Gone` is a 404 `resource_missing` or a
    /// terminal status (`canceled`, `incomplete_expired` — the same rule as
    /// [`Self::list_subscriptions`]). Anything else (transport, 5xx, a
    /// surprising 404, an unparseable body) is an error the caller fails
    /// closed on: callers must never read "gone" from an outage.
    pub async fn subscription_liveness(&self, id: &str) -> anyhow::Result<SubscriptionLiveness> {
        let res = self
            .http
            .get(format!("{}/v1/subscriptions/{id}", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            let missing = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|value| {
                    value
                        .get("error")
                        .and_then(|err| err.get("code"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                == Some("resource_missing".to_string());
            if missing {
                return Ok(SubscriptionLiveness::Gone);
            }
            return Err(anyhow::anyhow!(
                "stripe /v1/subscriptions/{id} answered {status}: {body}"
            ));
        }
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "stripe /v1/subscriptions/{id} answered {status}: {body}"
            ));
        }
        let value: serde_json::Value = serde_json::from_str(&body)?;
        let live = value
            .get("status")
            .and_then(serde_json::Value::as_str)
            .is_none_or(|s| s != "canceled" && s != "incomplete_expired");
        if live {
            Ok(SubscriptionLiveness::Live(value))
        } else {
            Ok(SubscriptionLiveness::Gone)
        }
    }

    /// The newest paid invoice for a subscription, if any: `GET
    /// /v1/invoices?subscription={id}&status=paid&limit=1` (docs:
    /// <https://docs.stripe.com/api/invoices/list>). The duplicate-subscription
    /// cleanup refunds this invoice's payment intent. `None` is "nothing paid
    /// yet" (a trial with no charge); transport, 5xx and unparseable bodies
    /// are errors the caller fails closed on.
    pub async fn latest_paid_invoice(
        &self,
        subscription_id: &str,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        let query = format!(
            "subscription={}&status=paid&limit=1",
            form_encode(subscription_id)
        );
        let res = self
            .http
            .get(format!("{}/v1/invoices?{query}", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await?;
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "stripe GET /v1/invoices?subscription=… answered {status}: {body}"
            ));
        }
        let page: serde_json::Value = serde_json::from_str(&body)?;
        Ok(page
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|data| data.first())
            .cloned())
    }

    /// Refund a paid invoice's payment intent (or its charge when the invoice
    /// carries no intent), `POST /v1/refunds` (docs:
    /// <https://docs.stripe.com/api/refunds/create>). The duplicate-
    /// subscription cleanup calls this once per duplicate with a
    /// per-account-subscription-invoice idempotency key, so a retried webhook
    /// reuses the refund instead of paying twice. Passing neither payment is
    /// a caller bug (an error, never a blind full refund: the call always
    /// names exactly one payment).
    pub async fn create_refund(
        &self,
        payment_intent: Option<&str>,
        charge: Option<&str>,
        idempotency_key: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let (field, payment) = match (payment_intent, charge) {
            (Some(intent), _) => ("payment_intent", intent),
            (None, Some(charge)) => ("charge", charge),
            (None, None) => {
                return Err(anyhow::anyhow!(
                    "stripe POST /v1/refunds needs a payment_intent or charge"
                ));
            }
        };
        let res = self
            .http
            .post(format!("{}/v1/refunds", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .header("Idempotency-Key", idempotency_key)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("{field}={}", form_encode(payment)))
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await?;
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "stripe POST /v1/refunds answered {status}: {body}"
            ));
        }
        Ok(serde_json::from_str(&body)?)
    }

    /// Every subscription id on a Stripe customer that can still bill:
    /// `GET /v1/subscriptions?customer={id}&status=all` (docs:
    /// <https://docs.stripe.com/api/subscriptions/list>), following
    /// `has_more` with `starting_after`. `canceled` and
    /// `incomplete_expired` are dropped — nothing is left to bill there.
    /// Account deletion cancels each id it returns (plus the stored one),
    /// so a second live subscription from before Outer stored exactly one
    /// can never outlive the account. Any failure is an error the caller
    /// fails closed on; an empty customer genuinely bills nothing.
    pub async fn list_subscriptions(&self, customer_id: &str) -> anyhow::Result<Vec<String>> {
        let mut ids = Vec::new();
        let mut starting_after: Option<String> = None;
        loop {
            let mut query = format!("customer={}&status=all&limit=100", form_encode(customer_id));
            if let Some(cursor) = &starting_after {
                query.push_str("&starting_after=");
                query.push_str(&form_encode(cursor));
            }
            let res = self
                .http
                .get(format!("{}/v1/subscriptions?{query}", self.api_base))
                .header("Authorization", self.auth())
                .header("Stripe-Version", STRIPE_API_VERSION)
                .send()
                .await?;
            let status = res.status();
            let body = res.text().await?;
            if !status.is_success() {
                return Err(anyhow::anyhow!(
                    "stripe GET /v1/subscriptions?customer=… answered {status}: {body}"
                ));
            }
            let page: serde_json::Value = serde_json::from_str(&body)?;
            let data = page
                .get("data")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            for sub in &data {
                let live = sub
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|s| s != "canceled" && s != "incomplete_expired");
                if live {
                    if let Some(id) = sub.get("id").and_then(serde_json::Value::as_str) {
                        ids.push(id.to_string());
                    }
                }
            }
            let more = page
                .get("has_more")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            starting_after = data
                .last()
                .and_then(|sub| sub.get("id"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            if !more || starting_after.is_none() {
                break;
            }
        }
        Ok(ids)
    }

    /// Whether the launch promo is live in Stripe right now: a coupon id is
    /// configured and `GET /v1/coupons/{id}` says `valid: true` (docs:
    /// <https://docs.stripe.com/api/coupons/retrieve>). The owner ends the
    /// promo in Stripe (delete or expire the coupon); this read is the only
    /// switch. A 404 or `valid: false` means the promo is over, and any
    /// other failure (network, 5xx, unparseable body) also reads as over
    /// with a `warn`: a promo must never block a sale. Lookups cache for
    /// [`PROMO_CACHE_TTL`] inside the client, never globally.
    pub async fn launch_discount_active(&self) -> bool {
        let id = match self.launch_coupon.as_deref() {
            Some(id) => id.to_string(),
            None => return false,
        };
        if let Ok(cache) = self.promo.lock() {
            if let Some(at) = cache.at {
                if at.elapsed() < PROMO_CACHE_TTL {
                    return cache.active;
                }
            }
        }
        let active = self.coupon_is_valid(&id).await;
        if let Ok(mut cache) = self.promo.lock() {
            *cache = PromoCache {
                active,
                at: Some(std::time::Instant::now()),
            };
        }
        active
    }

    /// One coupon read behind [`Self::launch_discount_active`]: true only
    /// on a 200 whose body says `valid: true`. Never errors — every failure
    /// mode logs and reads as "promo over".
    async fn coupon_is_valid(&self, id: &str) -> bool {
        let res = self
            .http
            .get(format!("{}/v1/coupons/{id}", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .send()
            .await;
        let res = match res {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!(
                    "stripe coupon lookup failed: {err:#}; checkout proceeds at full price"
                );
                return false;
            }
        };
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::NOT_FOUND {
            // Deleted in the dashboard: the promo is over, quietly.
            return false;
        }
        if !status.is_success() {
            tracing::warn!(
                "stripe coupon lookup answered {status}: {body}; checkout proceeds at full price"
            );
            return false;
        }
        match serde_json::from_str::<serde_json::Value>(&body) {
            Ok(value) => value
                .get("valid")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            Err(err) => {
                tracing::warn!(
                    "stripe coupon lookup unparseable: {err:#}; checkout proceeds at full price"
                );
                false
            }
        }
    }

    /// One Pro subscription checkout for `account_id` (spec §14.2). The
    /// human finishes on Stripe's page and the webhook upgrades the account;
    /// nothing here touches the `user` row. A stored `customer` reuses that
    /// Stripe customer (Stripe rejects `customer` with `customer_email`,
    /// so the email is only sent when there is no customer yet). When
    /// `promo_code` names a usable promotion code, the session carries that
    /// promotion instead of the launch coupon (never both); an
    /// unknown/inactive/expired/exhausted code — or a lookup failure —
    /// refuses with [`CheckoutError::InvalidCode`] and no session is
    /// minted. Without a code the launch coupon rides along only while
    /// [`Self::launch_discount_active`] says the promo runs. `notice` is
    /// the host's `checkout-notice.txt` (or `None` on localhost dev without
    /// the legal dir): the seller identity the law requires before a paid
    /// contract, shown as `custom_text[submit][message]`.
    pub async fn create_checkout_session(
        &self,
        account_id: &str,
        email: &str,
        customer: Option<&str>,
        success_url: &str,
        notice: Option<&str>,
        promo_code: Option<&str>,
    ) -> Result<CheckoutSession, CheckoutError> {
        let discount: Option<CheckoutDiscount> = match promo_code
            .map(str::trim)
            .filter(|code| !code.is_empty())
        {
            Some(raw) => {
                let code = normalize_promo_code(raw).ok_or(CheckoutError::InvalidCode)?;
                match self.resolve_promotion_code(&code).await {
                    Ok(Some(id)) => Some(CheckoutDiscount::Promotion(id)),
                    Ok(None) => return Err(CheckoutError::InvalidCode),
                    Err(err) => {
                        tracing::warn!(
                            "stripe promotion lookup for a typed code failed: {err:#}; refusing checkout"
                        );
                        return Err(CheckoutError::InvalidCode);
                    }
                }
            }
            None => {
                let coupon = if self.launch_discount_active().await {
                    self.launch_coupon.as_deref()
                } else {
                    None
                };
                coupon.map(CheckoutDiscount::Coupon)
            }
        };
        let promotion_requested = matches!(discount, Some(CheckoutDiscount::Promotion(_)));
        let (coupon, promotion) = match &discount {
            Some(CheckoutDiscount::Coupon(coupon)) => (Some(*coupon), None),
            Some(CheckoutDiscount::Promotion(id)) => (None, Some(id.as_str())),
            None => (None, None),
        };
        let form = checkout_form(
            &self.price_pro,
            account_id,
            email,
            customer,
            success_url,
            coupon,
            promotion,
            notice,
        );
        if promotion_requested {
            let (status, body) = self
                .post_raw("/v1/checkout/sessions", &form)
                .await
                .map_err(CheckoutError::Stripe)?;
            if status.is_client_error() {
                tracing::warn!(
                    "stripe refused a promotion checkout with {status}: {body}; reading the code as invalid"
                );
                return Err(CheckoutError::InvalidCode);
            }
            if !status.is_success() {
                return Err(anyhow::anyhow!(
                    "stripe /v1/checkout/sessions answered {status}: {body}"
                )
                .into());
            }
            return session_url(&body).map_err(CheckoutError::Stripe);
        }
        session_url(&self.post("/v1/checkout/sessions", &form).await?)
            .map_err(CheckoutError::Stripe)
    }

    /// Resolve a normalized promotion code to its Stripe id (`GET
    /// `/v1/promotion_codes?code=<code>&active=true&limit=1`, same auth and
    /// pinned `Stripe-Version` as every other call). `Ok(None)` means the
    /// code is unknown or unusable (inactive, expired, exhausted, or a dead
    /// coupon); `Err` is transport only. Never resolves coupon ids: the
    /// lookup is by promotion code, so a raw coupon id finds nothing.
    async fn resolve_promotion_code(&self, code: &str) -> anyhow::Result<Option<String>> {
        let query = format!("code={}&active=true&limit=1", form_encode(code));
        let res = self
            .http
            .get(format!("{}/v1/promotion_codes?{query}", self.api_base))
            .header("Authorization", self.auth())
            .header("Stripe-Version", STRIPE_API_VERSION)
            .send()
            .await?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "stripe /v1/promotion_codes answered {status}: {body}"
            ));
        }
        let value: serde_json::Value = serde_json::from_str(&body)?;
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        let usable = value
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|data| data.first())
            .filter(|promo| promotion_usable(promo, now_secs))
            .and_then(|promo| promo.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        Ok(usable)
    }
    /// One Customer Portal session for an existing subscriber.
    pub async fn create_portal_session(
        &self,
        customer_id: &str,
        return_url: &str,
    ) -> anyhow::Result<CheckoutSession> {
        let form = portal_form(customer_id, return_url);
        session_url(&self.post("/v1/billing_portal/sessions", &form).await?)
    }
}

/// How long a human-typed promotion code may be: Stripe codes are short
/// (the owner-issued ones are well under this); anything longer is a typo
/// or a paste gone wrong, refused before it ever reaches Stripe.
pub const PROMO_CODE_MAX_LEN: usize = 32;

/// What the checkout's `discount` carries: either the launch coupon id or a
/// resolved promotion-code id. Stripe rejects both on one session, so the
/// code always wins when the human typed one.
enum CheckoutDiscount<'a> {
    Coupon(&'a str),
    Promotion(String),
}

/// Normalize a human-typed promotion code the way Stripe matches it:
/// trimmed and uppercased (codes read case-insensitively), ASCII letters,
/// digits, `-` and `_` only, `1..=PROMO_CODE_MAX_LEN` chars. `None` means
/// the input is not a code at all — the caller refuses it with the
/// user-facing message instead of calling Stripe. A raw coupon id is never
/// accepted here: only promotion codes resolve, so coupon ids cannot be
/// redeemed directly.
pub fn normalize_promo_code(raw: &str) -> Option<String> {
    let code = raw.trim().to_uppercase();
    if code.is_empty() || code.len() > PROMO_CODE_MAX_LEN {
        return None;
    }
    if !code
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    Some(code)
}

/// Whether a promotion-code object from `GET /v1/promotion_codes` is still
/// redeemable: active, unexpired, under its redemption cap, and carrying a
/// coupon Stripe still calls valid. `now_secs` is unix time so tests pin
/// expiry without sleeping.
fn promotion_usable(promo: &serde_json::Value, now_secs: i64) -> bool {
    if promo.get("active").and_then(serde_json::Value::as_bool) != Some(true) {
        return false;
    }
    if let Some(expires) = promo.get("expires_at").and_then(serde_json::Value::as_i64) {
        if now_secs >= expires {
            return false;
        }
    }
    let maxed = match (
        promo
            .get("max_redemptions")
            .and_then(serde_json::Value::as_u64),
        promo
            .get("times_redeemed")
            .and_then(serde_json::Value::as_u64),
    ) {
        (Some(max), Some(used)) => used >= max,
        (Some(_), None) => false,
        _ => false,
    };
    if maxed {
        return false;
    }
    let coupon_valid = promo
        .get("coupon")
        .and_then(|coupon| coupon.get("valid"))
        .and_then(serde_json::Value::as_bool);
    coupon_valid != Some(false)
}

/// Why a checkout was refused before any Stripe session existed.
#[derive(Debug, thiserror::Error)]
pub enum CheckoutError {
    /// The human-typed code is unknown, inactive, expired, exhausted, or
    /// malformed — or the lookup itself failed. The endpoints render this
    /// as "That code isn't valid": a code never falls back to full price
    /// (or to the launch coupon) silently, and a lookup outage never
    /// mints a session the human did not ask for.
    #[error("That code isn't valid")]
    InvalidCode,
    /// Stripe refused the session itself: the endpoints answer 503.
    #[error(transparent)]
    Stripe(#[from] anyhow::Error),
}

/// Why a webhook call is refused before it reaches the event table.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignatureError {
    #[error("missing Stripe-Signature header")]
    Missing,
    #[error("malformed Stripe-Signature header")]
    Malformed,
    #[error("webhook timestamp is outside the 5-minute tolerance")]
    Stale,
    #[error("no v1 signature matches")]
    Mismatch,
}

/// Check `Stripe-Signature` over the raw body (spec §14.2): HMAC-SHA256 with
/// the webhook secret over `t.payload`, 5-minute tolerance, constant-time
/// compare, every `v1=` in the header tried. `header` is the raw header
/// value, `payload` the exact request bytes, `now_secs` unix time (a
/// parameter so tests pin expiry without sleeping).
pub fn verify_signature(
    secret: &str,
    header: Option<&str>,
    payload: &[u8],
    now_secs: i64,
) -> Result<(), SignatureError> {
    let header = header.ok_or(SignatureError::Missing)?;
    let mut timestamp: Option<i64> = None;
    let mut signatures: Vec<Vec<u8>> = Vec::new();
    for part in header.split(',') {
        let (key, value) = part.split_once('=').ok_or(SignatureError::Malformed)?;
        match key.trim() {
            "t" => {
                timestamp = Some(
                    value
                        .trim()
                        .parse()
                        .map_err(|_| SignatureError::Malformed)?,
                );
            }
            "v1" => {
                signatures.push(hex::decode(value.trim()).map_err(|_| SignatureError::Malformed)?);
            }
            _ => {}
        }
    }
    let timestamp = timestamp.ok_or(SignatureError::Malformed)?;
    if signatures.is_empty() {
        return Err(SignatureError::Malformed);
    }
    if (now_secs - timestamp).abs() > SIGNATURE_TOLERANCE_SECS {
        return Err(SignatureError::Stale);
    }
    let mut mac =
        Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("hmac takes any key length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(payload);
    let expected = mac.finalize().into_bytes();
    if signatures
        .iter()
        .any(|sig| constant_time_eq::constant_time_eq(sig, expected.as_slice()))
    {
        Ok(())
    } else {
        Err(SignatureError::Mismatch)
    }
}

/// Sign a test header: `t=…,v1=…` for `payload` at `now_secs`.
#[cfg(test)]
pub fn sign_test_header(secret: &str, payload: &[u8], now_secs: i64) -> String {
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(now_secs.to_string().as_bytes());
    mac.update(b".");
    mac.update(payload);
    format!(
        "t={now_secs},v1={}",
        hex::encode(mac.finalize().into_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_form_pins_the_spec_params() {
        let form = checkout_form(
            "price_pro",
            "acct-1",
            "me@example.com",
            None,
            "https://outer.now/billing/done",
            Some("launch50"),
            None,
            Some("Seller: Example Sp. z o.o."),
        );
        for param in [
            "mode=subscription",
            "line_items%5B0%5D%5Bprice%5D=price_pro",
            "line_items%5B0%5D%5Bquantity%5D=1",
            "client_reference_id=acct-1",
            "metadata%5Baccount_id%5D=acct-1",
            "customer_email=me%40example.com",
            "success_url=https%3A%2F%2Fouter.now%2Fbilling%2Fdone",
            "automatic_tax%5Benabled%5D=true",
            "billing_address_collection=required",
            "payment_method_collection=if_required",
            "discounts%5B0%5D%5Bcoupon%5D=launch50",
            // The seller identity rides verbatim as custom_text[submit][message].
            "custom_text%5Bsubmit%5D%5Bmessage%5D=Seller%3A+Example+Sp.+z+o.o.",
        ] {
            assert!(form.contains(param), "missing {param} in {form}");
        }
    }

    /// No legal dir on localhost dev: no notice, so the form carries no
    /// `custom_text` at all.
    #[test]
    fn checkout_form_omits_custom_text_without_a_notice() {
        let form = checkout_form(
            "price_pro",
            "acct-1",
            "me@example.com",
            None,
            "https://outer.now/billing/done",
            None,
            None,
            None,
        );
        assert!(
            !form.contains("custom_text"),
            "unexpected custom_text in {form}"
        );
    }

    #[test]
    fn checkout_form_omits_the_coupon_when_the_promo_is_over() {
        let form = checkout_form(
            "price_pro",
            "acct-1",
            "me@example.com",
            None,
            "https://outer.now/billing/done",
            None,
            None,
            None,
        );
        assert!(!form.contains("coupon"), "unexpected coupon in {form}");
        assert!(form.contains("automatic_tax%5Benabled%5D=true"), "{form}");
    }
    /// A stored customer reuses that Stripe customer instead of opening a
    /// second one: `customer=` goes out and `customer_email` stays home
    /// (Stripe rejects both together).
    #[test]
    fn checkout_form_reuses_a_stored_customer() {
        let form = checkout_form(
            "price_pro",
            "acct-1",
            "me@example.com",
            Some("cus_1"),
            "https://outer.now/billing/done",
            None,
            None,
            None,
        );
        assert!(form.contains("customer=cus_1"), "{form}");
        assert!(!form.contains("customer_email"), "{form}");
    }
    /// A resolved promotion code rides as `discounts[0][promotion_code]`
    /// instead of the launch coupon: Stripe rejects both together, so the
    /// code always wins when the human typed one.
    #[test]
    fn checkout_form_carries_a_promotion_instead_of_the_coupon() {
        let form = checkout_form(
            "price_pro",
            "acct-1",
            "me@example.com",
            None,
            "https://outer.now/billing/done",
            Some("launch50"),
            Some("promo_1"),
            None,
        );
        assert!(
            form.contains("discounts%5B0%5D%5Bpromotion_code%5D=promo_1"),
            "{form}"
        );
        assert!(!form.contains("coupon"), "unexpected coupon in {form}");
        assert!(
            form.contains("payment_method_collection=if_required"),
            "{form}"
        );
    }

    #[test]
    fn normalize_promo_code_trims_uppercases_and_limits() {
        assert_eq!(
            normalize_promo_code("  example-code_1 "),
            Some("EXAMPLE-CODE_1".to_string())
        );
        assert_eq!(normalize_promo_code(""), None);
        assert_eq!(normalize_promo_code("   "), None);
        assert_eq!(normalize_promo_code("has space"), None);
        assert_eq!(normalize_promo_code("semi;colon"), None);
        assert_eq!(normalize_promo_code(&"a".repeat(33)), None);
        assert_eq!(normalize_promo_code(&"a".repeat(32)), Some("A".repeat(32)));
    }

    #[test]
    fn portal_form_carries_customer_and_return() {
        let form = portal_form("cus_1", "https://outer.now/console");
        assert_eq!(
            form,
            "customer=cus_1&return_url=https%3A%2F%2Fouter.now%2Fconsole"
        );
    }

    #[test]
    fn session_url_parses_id_and_url() {
        let session = session_url(
            r#"{"id":"cs_test_1","object":"checkout.session","url":"https://checkout.stripe.com/pay/cs_test_1"}"#,
        )
        .unwrap();
        assert_eq!(session.id, "cs_test_1");
        assert_eq!(session.url, "https://checkout.stripe.com/pay/cs_test_1");
    }

    #[test]
    fn signature_round_trip_verifies() {
        let payload = br#"{"id":"evt_1","type":"invoice.paid"}"#;
        let header = sign_test_header("whsec_test", payload, 1_700_000_000);
        verify_signature("whsec_test", Some(&header), payload, 1_700_000_000).unwrap();
    }

    #[test]
    fn signature_rejects_a_wrong_secret() {
        let payload = br#"{"id":"evt_1"}"#;
        let header = sign_test_header("whsec_right", payload, 1_700_000_000);
        assert_eq!(
            verify_signature("whsec_wrong", Some(&header), payload, 1_700_000_000),
            Err(SignatureError::Mismatch)
        );
    }

    #[test]
    fn signature_rejects_an_expired_timestamp() {
        let payload = br#"{"id":"evt_1"}"#;
        let header = sign_test_header("whsec_test", payload, 1_700_000_000);
        assert_eq!(
            verify_signature(
                "whsec_test",
                Some(&header),
                payload,
                1_700_000_000 + SIGNATURE_TOLERANCE_SECS + 1
            ),
            Err(SignatureError::Stale)
        );
        // One second inside the tolerance still passes.
        verify_signature(
            "whsec_test",
            Some(&header),
            payload,
            1_700_000_000 + SIGNATURE_TOLERANCE_SECS,
        )
        .unwrap();
    }

    #[test]
    fn signature_accepts_any_matching_v1() {
        let payload = br#"{"id":"evt_1"}"#;
        let good = sign_test_header("whsec_test", payload, 1_700_000_000);
        let good_sig = good.split_once("v1=").unwrap().1;
        let header = format!("t=1700000000,v1={},v1={good_sig}", "0".repeat(64));
        verify_signature("whsec_test", Some(&header), payload, 1_700_000_000).unwrap();
    }

    #[test]
    fn signature_rejects_garbage() {
        assert_eq!(
            verify_signature("s", None, b"{}", 0),
            Err(SignatureError::Missing)
        );
        assert_eq!(
            verify_signature("s", Some("not-a-signature"), b"{}", 0),
            Err(SignatureError::Malformed)
        );
        assert_eq!(
            verify_signature("s", Some("t=abc,v1=00"), b"{}", 0),
            Err(SignatureError::Malformed)
        );
        assert_eq!(
            verify_signature("s", Some("t=1700000000"), b"{}", 1_700_000_000),
            Err(SignatureError::Malformed)
        );
    }

    /// One recorded `POST /v1/refunds`: the path, the idempotency key and
    /// the raw form body.
    type RecordedRefund = (String, Option<String>, String);

    /// A loopback double for `api.stripe.com`: records the request line,
    /// auth/version headers and raw form body, then answers the canned
    /// session JSON, like the loopback fakes elsewhere in this codebase.
    struct RecordedCall {
        path: String,
        auth: Option<String>,
        version: Option<String>,
        body: String,
    }

    /// What the fake's `GET /v1/coupons/{id}` answers: the promo states the
    /// lookup must distinguish (live, deleted, expired, Stripe outage).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CouponReply {
        Valid,
        Deleted,
        Invalid,
        Broken,
    }

    /// What the fake's `GET /v1/promotion_codes` answers: a usable code,
    /// the unknown/inactive/expired/exhausted refusals, or a Stripe outage.
    /// Payloads use the placeholder code `EXAMPLE-CODE`, never a real one.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum PromoReply {
        Usable,
        Unknown,
        Inactive,
        Expired,
        Exhausted,
        Broken,
    }

    struct FakeStripe {
        base: String,
        sub_body: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        invoices: std::sync::Arc<std::sync::Mutex<String>>,
        refunds: std::sync::Arc<std::sync::Mutex<Vec<RecordedRefund>>>,
        calls: std::sync::Arc<std::sync::Mutex<Vec<RecordedCall>>>,
        coupon_calls: std::sync::Arc<std::sync::Mutex<Vec<RecordedCall>>>,
        coupon_hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        promo_calls: std::sync::Arc<std::sync::Mutex<Vec<RecordedCall>>>,
        fail_checkout: std::sync::Arc<std::sync::Mutex<bool>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeStripe {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeStripe {
        async fn start() -> Self {
            Self::start_with(CouponReply::Valid).await
        }

        async fn start_with(coupon: CouponReply) -> Self {
            Self::start_with_promo(coupon, PromoReply::Usable).await
        }

        async fn start_with_promo(coupon: CouponReply, promo: PromoReply) -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let coupon_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let promo_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let fail_checkout = std::sync::Arc::new(std::sync::Mutex::new(false));
            let seen = calls.clone();
            let seen_coupons = coupon_calls.clone();
            let seen_promos = promo_calls.clone();
            let failing_checkout = fail_checkout.clone();
            let seen_hits = hits.clone();
            let sub_body = std::sync::Arc::new(std::sync::Mutex::<Option<String>>::new(None));
            let served_sub = sub_body.clone();
            let invoices = std::sync::Arc::new(std::sync::Mutex::new(
                "{\"object\":\"list\",\"data\":[{\"id\":\"in_1\",\"object\":\"invoice\",\"status\":\"paid\",\"payment_intent\":\"pi_1\"}],\"has_more\":false}".to_string(),
            ));
            let served_invoices = invoices.clone();
            let refunds = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen_refunds = refunds.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((conn, _)) = listener.accept().await else {
                        return;
                    };
                    let seen = seen.clone();
                    let seen_coupons = seen_coupons.clone();
                    let seen_promos = seen_promos.clone();
                    let failing_checkout = failing_checkout.clone();
                    let seen_hits = seen_hits.clone();
                    let served_sub = served_sub.clone();
                    let served_invoices = served_invoices.clone();
                    let seen_refunds = seen_refunds.clone();
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(conn);
                        let mut request_line = String::new();
                        if lines.read_line(&mut request_line).await.is_err() {
                            return;
                        }
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let path = parts.next().unwrap_or_default().to_string();
                        let mut auth = None;
                        let mut version = None;
                        let mut content_length = 0;
                        let mut idempotency_key: Option<String> = None;
                        loop {
                            let mut line = String::new();
                            if lines.read_line(&mut line).await.is_err() {
                                return;
                            }
                            let line = line.trim_end();
                            if line.is_empty() {
                                break;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                match name.trim().to_ascii_lowercase().as_str() {
                                    "authorization" => auth = Some(value.trim().to_string()),
                                    "stripe-version" => version = Some(value.trim().to_string()),
                                    "content-length" => {
                                        content_length = value.trim().parse().unwrap_or(0)
                                    }
                                    "idempotency-key" => {
                                        idempotency_key = Some(value.trim().to_string())
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if lines.read_exact(&mut body).await.is_err() {
                            return;
                        }
                        // The promo switch reads here; checkout POSTs record below.
                        if method == "GET" && path.starts_with("/v1/coupons/") {
                            seen_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            seen_coupons.lock().unwrap().push(RecordedCall {
                                path,
                                auth,
                                version,
                                body: String::new(),
                            });
                            let (status, payload) = match coupon {
                                CouponReply::Valid => ("HTTP/1.1 200 OK", "{\"id\":\"launch50\",\"object\":\"coupon\",\"valid\":true,\"percent_off\":50,\"duration\":\"forever\"}".to_string()),
                                CouponReply::Deleted => ("HTTP/1.1 404 Not Found", "{\"error\":{\"message\":\"No such coupon: 'launch50'\",\"type\":\"invalid_request_error\"}}".to_string()),
                                CouponReply::Invalid => ("HTTP/1.1 200 OK", "{\"id\":\"launch50\",\"object\":\"coupon\",\"valid\":false,\"percent_off\":50,\"duration\":\"forever\"}".to_string()),
                                CouponReply::Broken => ("HTTP/1.1 500 Internal Server Error", "{\"error\":{\"message\":\"boom\"}}".to_string()),
                            };
                            let response = format!("{status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}", payload.len());
                            let mut stream = lines.into_inner();
                            let _ = stream.write_all(response.as_bytes()).await;
                            return;
                        }
                        // A promotion-code lookup by code; the first data
                        // entry decides. Placeholder code `EXAMPLE-CODE`
                        // everywhere, never a real one.
                        if method == "GET" && path.starts_with("/v1/promotion_codes") {
                            seen_promos.lock().unwrap().push(RecordedCall {
                                path,
                                auth,
                                version,
                                body: String::new(),
                            });
                            let usable = "{\"object\":\"list\",\"data\":[{\"id\":\"promo_1\",\"object\":\"promotion_code\",\"active\":true,\"code\":\"EXAMPLE-CODE\",\"coupon\":{\"id\":\"coup_1\",\"object\":\"coupon\",\"valid\":true}}],\"has_more\":false}";
                            let (status, payload) = match promo {
                                PromoReply::Usable => ("HTTP/1.1 200 OK", usable.to_string()),
                                PromoReply::Unknown => ("HTTP/1.1 200 OK", "{\"object\":\"list\",\"data\":[],\"has_more\":false}".to_string()),
                                PromoReply::Inactive => ("HTTP/1.1 200 OK", "{\"object\":\"list\",\"data\":[{\"id\":\"promo_2\",\"object\":\"promotion_code\",\"active\":false,\"code\":\"EXAMPLE-CODE\",\"coupon\":{\"id\":\"coup_1\",\"object\":\"coupon\",\"valid\":true}}],\"has_more\":false}".to_string()),
                                PromoReply::Expired => ("HTTP/1.1 200 OK", "{\"object\":\"list\",\"data\":[{\"id\":\"promo_3\",\"object\":\"promotion_code\",\"active\":true,\"code\":\"EXAMPLE-CODE\",\"expires_at\":1,\"coupon\":{\"id\":\"coup_1\",\"object\":\"coupon\",\"valid\":true}}],\"has_more\":false}".to_string()),
                                PromoReply::Exhausted => ("HTTP/1.1 200 OK", "{\"object\":\"list\",\"data\":[{\"id\":\"promo_4\",\"object\":\"promotion_code\",\"active\":true,\"code\":\"EXAMPLE-CODE\",\"max_redemptions\":1,\"times_redeemed\":1,\"coupon\":{\"id\":\"coup_1\",\"object\":\"coupon\",\"valid\":true}}],\"has_more\":false}".to_string()),
                                PromoReply::Broken => ("HTTP/1.1 500 Internal Server Error", "{\"error\":{\"message\":\"boom\"}}".to_string()),
                            };
                            let response = format!("{status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}", payload.len());
                            let mut stream = lines.into_inner();
                            let _ = stream.write_all(response.as_bytes()).await;
                            return;
                        }
                        // A staged subscription answers liveness reads;
                        // otherwise the canned session below (which parses
                        // as a live subscription).
                        if method == "GET" && path.starts_with("/v1/subscriptions/") {
                            let staged: Option<String> = served_sub.lock().unwrap().clone();
                            if let Some(sub) = staged {
                                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sub}", sub.len());
                                let mut stream = lines.into_inner();
                                let _ = stream.write_all(response.as_bytes()).await;
                                return;
                            }
                        }
                        // The newest-paid-invoice lookup serves the staged
                        // page (one paid invoice by default).
                        if method == "GET" && path.starts_with("/v1/invoices") {
                            let page = served_invoices.lock().unwrap().clone();
                            seen.lock().unwrap().push(RecordedCall {
                                path: path.clone(),
                                auth,
                                version,
                                body: String::new(),
                            });
                            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{page}", page.len());
                            let mut stream = lines.into_inner();
                            let _ = stream.write_all(response.as_bytes()).await;
                            return;
                        }
                        // Refund creations record path, key and body, then
                        // answer a succeeded refund.
                        if method == "POST" && path == "/v1/refunds" {
                            seen_refunds.lock().unwrap().push((
                                path,
                                idempotency_key,
                                String::from_utf8_lossy(&body).into_owned(),
                            ));
                            let refund =
                                "{\"id\":\"re_1\",\"object\":\"refund\",\"status\":\"succeeded\"}";
                            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{refund}", refund.len());
                            let mut stream = lines.into_inner();
                            let _ = stream.write_all(response.as_bytes()).await;
                            return;
                        }
                        // A staged checkout refusal: Stripe answering 4xx on
                        // the session (the code's own restrictions, a
                        // redemption race) reads as an invalid code on the
                        // promotion path, an outage anywhere else.
                        if method == "POST"
                            && path == "/v1/checkout/sessions"
                            && *failing_checkout.lock().unwrap()
                        {
                            seen.lock().unwrap().push(RecordedCall {
                                path,
                                auth,
                                version,
                                body: String::from_utf8_lossy(&body).into_owned(),
                            });
                            let err = "{\"error\":{\"message\":\"That promotion code cannot be redeemed.\",\"type\":\"card_error\"}}";
                            let response = format!("HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{err}", err.len());
                            let mut stream = lines.into_inner();
                            let _ = stream.write_all(response.as_bytes()).await;
                            return;
                        }
                        seen.lock().unwrap().push(RecordedCall {
                            path,
                            auth,
                            version,
                            body: String::from_utf8_lossy(&body).into_owned(),
                        });
                        let session = "{\"id\":\"cs_test_1\",\"object\":\"checkout.session\",\"url\":\"https://checkout.stripe.com/pay/cs_test_1\"}";
                        let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{session}", session.len());
                        let mut stream = lines.into_inner();
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                calls,
                sub_body,
                invoices,
                refunds,
                coupon_calls,
                coupon_hits: hits,
                promo_calls,
                fail_checkout,
                task,
            }
        }

        fn only(&self) -> RecordedCall {
            let mut calls = self.calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "expected one Stripe call, got {}",
                calls.len()
            );
            calls.pop().unwrap()
        }

        fn coupon_lookups(&self) -> usize {
            self.coupon_hits.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn coupon_only(&self) -> RecordedCall {
            let mut calls = self.coupon_calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "expected one coupon lookup, got {}",
                calls.len()
            );
            calls.pop().unwrap()
        }
        fn promo_only(&self) -> RecordedCall {
            let mut calls = self.promo_calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "expected one promotion lookup, got {}",
                calls.len()
            );
            calls.pop().unwrap()
        }
        fn set_fail_checkout(&self, fail: bool) {
            *self.fail_checkout.lock().unwrap() = fail;
        }
        fn session_posts(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
        fn refunds(&self) -> Vec<RecordedRefund> {
            self.refunds.lock().unwrap().clone()
        }

        fn set_subscription_body(&self, body: &str) {
            *self.sub_body.lock().unwrap() = Some(body.to_string());
        }

        fn set_invoices(&self, page: &str) {
            *self.invoices.lock().unwrap() = page.to_string();
        }
    }

    fn test_client(base: String, coupon: Option<&str>) -> StripeClient {
        StripeClient::new(
            "sk_test_1".to_string(),
            "price_pro".to_string(),
            coupon.map(str::to_string),
        )
        .unwrap()
        .with_base(base)
    }

    #[tokio::test]
    async fn checkout_posts_subscription_tax_and_coupon() {
        let fake = FakeStripe::start().await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        let session = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                Some("Seller: Example Sp. z o.o."),
                None,
            )
            .await
            .unwrap();
        assert_eq!(session.url, "https://checkout.stripe.com/pay/cs_test_1");
        let call = fake.only();
        assert_eq!(call.path, "/v1/checkout/sessions");
        // Secret key as HTTP Basic, pinned API version on every call.
        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("sk_test_1:")
        );
        assert_eq!(call.auth.as_deref(), Some(expected_auth.as_str()));
        assert_eq!(call.version.as_deref(), Some(STRIPE_API_VERSION));
        // Spec §14.2 params: subscription, tax, address, coupon, account.
        for param in [
            "mode=subscription",
            "line_items%5B0%5D%5Bprice%5D=price_pro",
            "automatic_tax%5Benabled%5D=true",
            "billing_address_collection=required",
            "payment_method_collection=if_required",
            "discounts%5B0%5D%5Bcoupon%5D=launch50",
            "client_reference_id=acct-1",
            "metadata%5Baccount_id%5D=acct-1",
            "customer_email=me%40example.com",
            "custom_text%5Bsubmit%5D%5Bmessage%5D=Seller%3A+Example+Sp.+z+o.o.",
        ] {
            assert!(
                call.body.contains(param),
                "missing {param} in {}",
                call.body
            );
        }
    }

    #[tokio::test]
    async fn checkout_omits_the_coupon_when_the_promo_is_over() {
        let fake = FakeStripe::start().await;
        let client = test_client(fake.base.clone(), None);
        client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                None,
            )
            .await
            .unwrap();
        let call = fake.only();
        assert!(
            !call.body.contains("coupon"),
            "unexpected coupon in {}",
            call.body
        );
        assert!(
            call.body.contains("automatic_tax%5Benabled%5D=true"),
            "{}",
            call.body
        );
    }

    /// A live coupon in Stripe rides on the checkout, and the lookup reuses
    /// the checkout auth and pinned API version.
    #[tokio::test]
    async fn checkout_applies_a_live_coupon() {
        let fake = FakeStripe::start_with(CouponReply::Valid).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        assert!(client.launch_discount_active().await);
        let session = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(session.url, "https://checkout.stripe.com/pay/cs_test_1");
        let lookup = fake.coupon_only();
        assert_eq!(lookup.path, "/v1/coupons/launch50");
        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("sk_test_1:")
        );
        assert_eq!(lookup.auth.as_deref(), Some(expected_auth.as_str()));
        assert_eq!(lookup.version.as_deref(), Some(STRIPE_API_VERSION));
        let call = fake.only();
        assert_eq!(call.path, "/v1/checkout/sessions");
        assert!(
            call.body.contains("discounts%5B0%5D%5Bcoupon%5D=launch50"),
            "{}",
            call.body
        );
    }

    /// The owner deleted the coupon in the dashboard: checkout still
    /// succeeds, at full price.
    #[tokio::test]
    async fn checkout_ignores_a_deleted_coupon() {
        let fake = FakeStripe::start_with(CouponReply::Deleted).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        assert!(!client.launch_discount_active().await);
        let session = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(session.url, "https://checkout.stripe.com/pay/cs_test_1");
        let call = fake.only();
        assert!(
            !call.body.contains("coupon"),
            "unexpected coupon in {}",
            call.body
        );
        assert!(
            call.body.contains("automatic_tax%5Benabled%5D=true"),
            "{}",
            call.body
        );
    }

    /// An expired coupon (`valid: false`) ends the promo the same way.
    #[tokio::test]
    async fn checkout_ignores_an_invalid_coupon() {
        let fake = FakeStripe::start_with(CouponReply::Invalid).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        assert!(!client.launch_discount_active().await);
        client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                None,
            )
            .await
            .unwrap();
        let call = fake.only();
        assert!(
            !call.body.contains("coupon"),
            "unexpected coupon in {}",
            call.body
        );
    }

    /// A Stripe 500 on the coupon lookup never blocks the sale: full price,
    /// checkout still minted.
    #[tokio::test]
    async fn checkout_survives_a_coupon_lookup_outage() {
        let fake = FakeStripe::start_with(CouponReply::Broken).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        assert!(!client.launch_discount_active().await);
        let session = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(session.url, "https://checkout.stripe.com/pay/cs_test_1");
        let call = fake.only();
        assert!(
            !call.body.contains("coupon"),
            "unexpected coupon in {}",
            call.body
        );
    }

    /// A typed promotion code resolves against Stripe and rides the session
    /// as `discounts[0][promotion_code]` instead of the launch coupon; the
    /// typed code is trimmed and uppercased first, and the lookup reuses
    /// the checkout auth and pinned API version. The placeholder
    /// `EXAMPLE-CODE` stands in for the real code everywhere.
    #[tokio::test]
    async fn checkout_with_a_code_uses_the_promotion_instead_of_the_coupon() {
        let fake = FakeStripe::start_with_promo(CouponReply::Valid, PromoReply::Usable).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        let session = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                Some("  example-code "),
            )
            .await
            .unwrap();
        assert_eq!(session.url, "https://checkout.stripe.com/pay/cs_test_1");
        let lookup = fake.promo_only();
        assert!(
            lookup.path.starts_with("/v1/promotion_codes"),
            "{}",
            lookup.path
        );
        assert!(lookup.path.contains("code=EXAMPLE-CODE"), "{}", lookup.path);
        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("sk_test_1:")
        );
        assert_eq!(lookup.auth.as_deref(), Some(expected_auth.as_str()));
        assert_eq!(lookup.version.as_deref(), Some(STRIPE_API_VERSION));
        let call = fake.only();
        assert_eq!(call.path, "/v1/checkout/sessions");
        assert!(
            call.body
                .contains("discounts%5B0%5D%5Bpromotion_code%5D=promo_1"),
            "{}",
            call.body
        );
        assert!(
            !call.body.contains("coupon"),
            "unexpected coupon in {}",
            call.body
        );
        assert!(
            call.body.contains("payment_method_collection=if_required"),
            "{}",
            call.body
        );
    }

    /// An unknown code refuses with `InvalidCode` ("That code isn't valid")
    /// and mints no Checkout Session at all.
    #[tokio::test]
    async fn checkout_with_an_unknown_code_refuses_without_a_session() {
        let fake = FakeStripe::start_with_promo(CouponReply::Valid, PromoReply::Unknown).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        let err = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                Some("EXAMPLE-CODE"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CheckoutError::InvalidCode), "{err:?}");
        assert_eq!(err.to_string(), "That code isn't valid");
        assert_eq!(fake.session_posts(), 0);
    }

    /// Inactive, expired and exhausted codes refuse the same way: no
    /// session, no silent fallback to the launch coupon.
    #[tokio::test]
    async fn checkout_with_unusable_codes_refuses_without_a_session() {
        for promo in [
            PromoReply::Inactive,
            PromoReply::Expired,
            PromoReply::Exhausted,
        ] {
            let fake = FakeStripe::start_with_promo(CouponReply::Valid, promo).await;
            let client = test_client(fake.base.clone(), Some("launch50"));
            let err = client
                .create_checkout_session(
                    "acct-1",
                    "me@example.com",
                    None,
                    "https://outer.now/billing/done",
                    None,
                    Some("EXAMPLE-CODE"),
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, CheckoutError::InvalidCode),
                "{promo:?}: {err:?}"
            );
            assert_eq!(fake.session_posts(), 0);
        }
    }

    /// A lookup outage on a typed code refuses instead of minting a session
    /// the human did not ask for (the launch-coupon path never silently
    /// stands in for a code); a malformed code never reaches Stripe at all.
    #[tokio::test]
    async fn checkout_with_a_broken_or_malformed_code_refuses() {
        let fake = FakeStripe::start_with_promo(CouponReply::Valid, PromoReply::Broken).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        let err = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                Some("EXAMPLE-CODE"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CheckoutError::InvalidCode), "{err:?}");
        assert_eq!(fake.session_posts(), 0);
        let malformed = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                Some("not a code!"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(malformed, CheckoutError::InvalidCode),
            "{malformed:?}"
        );
        assert_eq!(fake.session_posts(), 0);
    }

    /// Stripe refusing the session with 4xx after a usable lookup (the
    /// code's own restrictions, a max_redemptions race) reads as an invalid
    /// code, not as an outage: the human sees "That code isn't valid".
    #[tokio::test]
    async fn checkout_with_a_code_maps_a_session_4xx_to_invalid_code() {
        let fake = FakeStripe::start_with_promo(CouponReply::Valid, PromoReply::Usable).await;
        fake.set_fail_checkout(true);
        let client = test_client(fake.base.clone(), Some("launch50"));
        let err = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                Some("EXAMPLE-CODE"),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CheckoutError::InvalidCode), "{err:?}");
        assert_eq!(err.to_string(), "That code isn't valid");
    }

    /// The same 4xx with no code in play stays an outage: a launch-coupon
    /// checkout answers 503, never "invalid".
    #[tokio::test]
    async fn checkout_without_a_code_maps_a_session_4xx_to_an_outage() {
        let fake = FakeStripe::start_with(CouponReply::Valid).await;
        fake.set_fail_checkout(true);
        let client = test_client(fake.base.clone(), Some("launch50"));
        let err = client
            .create_checkout_session(
                "acct-1",
                "me@example.com",
                None,
                "https://outer.now/billing/done",
                None,
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, CheckoutError::Stripe(_)), "{err:?}");
    }

    /// The redeemability gate behind the lookup: active with a valid coupon
    /// passes; inactive, expired, exhausted, or dead-coupon promos do not.
    #[test]
    fn promotion_usable_rejects_unusable_promos() {
        let now = 1_700_000_000;
        let usable = serde_json::json!({"active": true, "coupon": {"valid": true}});
        assert!(promotion_usable(&usable, now));
        for dead in [
            serde_json::json!({"active": false, "coupon": {"valid": true}}),
            serde_json::json!({"active": true, "expires_at": now, "coupon": {"valid": true}}),
            serde_json::json!({"active": true, "max_redemptions": 1, "times_redeemed": 1, "coupon": {"valid": true}}),
            serde_json::json!({"active": true, "coupon": {"valid": false}}),
        ] {
            assert!(!promotion_usable(&dead, now), "{dead}");
        }
    }

    /// Back-to-back checkouts share one coupon lookup while the cache is
    /// fresh: the promo switch costs one Stripe read, not one per sale.
    #[tokio::test]
    async fn coupon_lookup_caches_inside_the_client() {
        let fake = FakeStripe::start_with(CouponReply::Valid).await;
        let client = test_client(fake.base.clone(), Some("launch50"));
        for _ in 0..2 {
            client
                .create_checkout_session(
                    "acct-1",
                    "me@example.com",
                    None,
                    "https://outer.now/billing/done",
                    None,
                    None,
                )
                .await
                .unwrap();
        }
        assert_eq!(fake.coupon_lookups(), 1);
    }

    #[tokio::test]
    async fn portal_posts_customer_and_return_url() {
        let fake = FakeStripe::start().await;
        let client = test_client(fake.base.clone(), None);
        client
            .create_portal_session("cus_1", "https://outer.now/console")
            .await
            .unwrap();
        let call = fake.only();
        assert_eq!(call.path, "/v1/billing_portal/sessions");
        assert!(call.body.contains("customer=cus_1"), "{}", call.body);
        assert!(
            call.body
                .contains("return_url=https%3A%2F%2Fouter.now%2Fconsole"),
            "{}",
            call.body
        );
    }

    #[test]
    fn debug_redacts_the_secret_key() {
        let client = StripeClient::new(
            "sk_live_redact_me".to_string(),
            "price_pro".to_string(),
            Some("launch_coupon_redact_me".to_string()),
        )
        .unwrap();
        let shown = format!("{client:?}");
        assert!(!shown.contains("sk_live_redact_me"), "{shown}");
        assert!(
            !shown.contains("launch_coupon_redact_me"),
            "coupon redacted: {shown}"
        );
        assert!(shown.contains("<redacted>"), "{shown}");
    }

    /// What [`FakeCancel`] recorded: the DELETE method, path, and
    /// idempotency key.
    type SeenDelete = Option<(String, String, Option<String>)>;

    /// A loopback double just for `DELETE /v1/subscriptions/{id}`: records
    /// the request line plus the idempotency key, then answers the canned
    /// status and body.
    struct FakeCancel {
        base: String,
        seen: std::sync::Arc<std::sync::Mutex<SeenDelete>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeCancel {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeCancel {
        async fn start(status: &'static str, body: &'static str) -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
            let recorded = seen.clone();
            let task = tokio::spawn(async move {
                let Ok((conn, _)) = listener.accept().await else {
                    return;
                };
                let mut lines = tokio::io::BufReader::new(conn);
                let mut request_line = String::new();
                if lines.read_line(&mut request_line).await.is_err() {
                    return;
                }
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut idempotency = None;
                loop {
                    let mut line = String::new();
                    if lines.read_line(&mut line).await.is_err() {
                        return;
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.trim().eq_ignore_ascii_case("idempotency-key") {
                            idempotency = Some(value.trim().to_string());
                        }
                    }
                }
                *recorded.lock().unwrap() = Some((method, path, idempotency));
                let response = format!(
                    "{status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let mut stream = lines.into_inner();
                let _ = stream.write_all(response.as_bytes()).await;
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                seen,
                task,
            }
        }
    }

    #[tokio::test]
    async fn cancel_deletes_with_an_idempotency_key() {
        let fake = FakeCancel::start(
            "HTTP/1.1 200 OK",
            r#"{"id":"sub_1","object":"subscription","status":"canceled"}"#,
        )
        .await;
        let client = test_client(fake.base.clone(), None);
        let sub = client
            .cancel_subscription("sub_1", "delete-account-a1")
            .await
            .unwrap();
        assert_eq!(sub.get("status").and_then(|s| s.as_str()), Some("canceled"));
        let (method, path, key) = fake.seen.lock().unwrap().clone().unwrap();
        assert_eq!(method, "DELETE");
        assert_eq!(path, "/v1/subscriptions/sub_1");
        assert_eq!(key.as_deref(), Some("delete-account-a1"));
    }

    #[tokio::test]
    async fn cancel_treats_a_missing_subscription_as_success() {
        let fake = FakeCancel::start(
            "HTTP/1.1 404 Not Found",
            r#"{"error":{"code":"resource_missing","message":"No such subscription: 'sub_1'","type":"invalid_request_error"}}"#,
        )
        .await;
        let client = test_client(fake.base.clone(), None);
        let sub = client
            .cancel_subscription("sub_1", "delete-account-a1")
            .await
            .unwrap();
        assert_eq!(sub.get("status").and_then(|s| s.as_str()), Some("canceled"));
    }

    #[tokio::test]
    async fn cancel_treats_an_already_canceled_body_as_success() {
        let fake = FakeCancel::start(
            "HTTP/1.1 400 Bad Request",
            r#"{"id":"sub_1","object":"subscription","status":"canceled"}"#,
        )
        .await;
        let client = test_client(fake.base.clone(), None);
        client
            .cancel_subscription("sub_1", "delete-account-a1")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cancel_surfaces_a_stripe_outage() {
        let fake = FakeCancel::start(
            "HTTP/1.1 500 Internal Server Error",
            r#"{"error":{"message":"boom"}}"#,
        )
        .await;
        let client = test_client(fake.base.clone(), None);
        let err = client
            .cancel_subscription("sub_1", "delete-account-a1")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("DELETE /v1/subscriptions/sub_1"),
            "{err:#}"
        );
    }
    /// Liveness reads the live object: the default canned session parses as
    /// live, a staged canceled subscription as gone.
    #[tokio::test]
    async fn liveness_reports_live_and_gone() {
        let fake = FakeStripe::start().await;
        let client = test_client(fake.base.clone(), None);
        match client.subscription_liveness("sub_1").await.unwrap() {
            SubscriptionLiveness::Live(object) => {
                assert_eq!(
                    object.get("id").and_then(serde_json::Value::as_str),
                    Some("cs_test_1")
                );
            }
            SubscriptionLiveness::Gone => panic!("expected live"),
        }
        fake.set_subscription_body(r#"{"id":"sub_1","status":"canceled"}"#);
        assert_eq!(
            client.subscription_liveness("sub_1").await.unwrap(),
            SubscriptionLiveness::Gone
        );
        fake.set_subscription_body(r#"{"id":"sub_1","status":"incomplete_expired"}"#);
        assert_eq!(
            client.subscription_liveness("sub_1").await.unwrap(),
            SubscriptionLiveness::Gone
        );
    }

    /// A 404 `resource_missing` is gone; anything else (a surprising 404, a
    /// 5xx) is an error the caller fails closed on, never a quiet "gone".
    #[tokio::test]
    async fn liveness_treats_missing_as_gone_and_outage_as_error() {
        let fake = FakeCancel::start(
            "HTTP/1.1 404 Not Found",
            r#"{"error":{"code":"resource_missing","message":"No such subscription: 'sub_1'","type":"invalid_request_error"}}"#,
        )
        .await;
        let client = test_client(fake.base.clone(), None);
        assert_eq!(
            client.subscription_liveness("sub_1").await.unwrap(),
            SubscriptionLiveness::Gone
        );
        let fake = FakeCancel::start(
            "HTTP/1.1 500 Internal Server Error",
            r#"{"error":{"message":"boom"}}"#,
        )
        .await;
        let client = test_client(fake.base.clone(), None);
        client.subscription_liveness("sub_1").await.unwrap_err();
    }

    /// The newest paid invoice lookup returns the first list entry, and
    /// `None` when nothing was paid yet.
    #[tokio::test]
    async fn latest_paid_invoice_returns_newest_paid() {
        let fake = FakeStripe::start().await;
        let client = test_client(fake.base.clone(), None);
        let invoice = client
            .latest_paid_invoice("sub_1")
            .await
            .unwrap()
            .expect("default page carries a paid invoice");
        assert_eq!(
            invoice
                .get("payment_intent")
                .and_then(serde_json::Value::as_str),
            Some("pi_1")
        );
        let call = fake.only();
        assert!(
            call.path.starts_with("/v1/invoices?"),
            "unexpected path {}",
            call.path
        );
        assert!(call.path.contains("subscription=sub_1"), "{}", call.path);
        assert!(call.path.contains("status=paid"), "{}", call.path);
        fake.set_invoices(r#"{"object":"list","data":[],"has_more":false}"#);
        assert!(client.latest_paid_invoice("sub_9").await.unwrap().is_none());
    }

    /// Refunds name exactly one payment with the caller's idempotency key;
    /// naming none is a caller bug, never a blind full refund.
    #[tokio::test]
    async fn refund_posts_payment_intent_with_idempotency_key() {
        let fake = FakeStripe::start().await;
        let client = test_client(fake.base.clone(), None);
        let refund = client
            .create_refund(Some("pi_1"), None, "duplicate-subscription-refund-a1-in_1")
            .await
            .unwrap();
        assert_eq!(
            refund.get("status").and_then(serde_json::Value::as_str),
            Some("succeeded")
        );
        let refund = client
            .create_refund(None, Some("ch_1"), "duplicate-subscription-refund-a1-in_2")
            .await
            .unwrap();
        assert_eq!(
            refund.get("status").and_then(serde_json::Value::as_str),
            Some("succeeded")
        );
        let calls = fake.refunds();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "/v1/refunds");
        assert_eq!(
            calls[0].1.as_deref(),
            Some("duplicate-subscription-refund-a1-in_1")
        );
        assert!(calls[0].2.contains("payment_intent=pi_1"), "{}", calls[0].2);
        assert_eq!(
            calls[1].1.as_deref(),
            Some("duplicate-subscription-refund-a1-in_2")
        );
        assert!(calls[1].2.contains("charge=ch_1"), "{}", calls[1].2);
        client
            .create_refund(None, None, "duplicate-subscription-refund-a1-in_3")
            .await
            .unwrap_err();
        assert_eq!(fake.refunds().len(), 2, "no call on caller bug");
    }

    /// A loopback double just for `GET /v1/subscriptions?...`: records
    /// every request path, then answers the queued pages in order.
    struct FakeList {
        base: String,
        paths: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeList {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl FakeList {
        async fn start(pages: Vec<&'static str>) -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let seen = paths.clone();
            let pages = std::sync::Arc::new(std::sync::Mutex::new(pages));
            let task = tokio::spawn(async move {
                loop {
                    let Ok((conn, _)) = listener.accept().await else {
                        return;
                    };
                    let seen = seen.clone();
                    let pages = pages.clone();
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(conn);
                        let mut request_line = String::new();
                        if lines.read_line(&mut request_line).await.is_err() {
                            return;
                        }
                        let path = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_string();
                        // Skip to the blank line ending the headers.
                        loop {
                            let mut line = String::new();
                            if lines.read_line(&mut line).await.is_err() {
                                return;
                            }
                            if line.trim().is_empty() {
                                break;
                            }
                        }
                        seen.lock().unwrap().push(path);
                        let body = pages.lock().unwrap().remove(0);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let mut stream = lines.into_inner();
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self {
                base: format!("http://127.0.0.1:{port}"),
                paths,
                task,
            }
        }
    }

    #[tokio::test]
    async fn list_keeps_billable_subs_and_follows_has_more() {
        let fake = FakeList::start(vec![
            r#"{"object":"list","data":[{"id":"sub_1","status":"active"},{"id":"sub_gone","status":"canceled"}],"has_more":true}"#,
            r#"{"object":"list","data":[{"id":"sub_2","status":"trialing"},{"id":"sub_exp","status":"incomplete_expired"}],"has_more":false}"#,
        ])
        .await;
        let client = test_client(fake.base.clone(), None);
        let ids = client.list_subscriptions("cus_1").await.unwrap();
        assert_eq!(ids, vec!["sub_1".to_string(), "sub_2".to_string()]);
        let paths = fake.paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 2);
        assert!(paths[0].contains("customer=cus_1"), "{}", paths[0]);
        assert!(paths[0].contains("status=all"), "{}", paths[0]);
        assert!(!paths[0].contains("starting_after"), "{}", paths[0]);
        // The cursor is the last item on the page even when it filters out.
        assert!(paths[1].contains("starting_after=sub_gone"), "{}", paths[1]);
    }

    #[tokio::test]
    async fn list_surfaces_a_stripe_outage() {
        let fake = FakeCancel::start(
            "HTTP/1.1 500 Internal Server Error",
            r#"{"error":{"message":"boom"}}"#,
        )
        .await;
        let client = test_client(fake.base.clone(), None);
        let err = client.list_subscriptions("cus_1").await.unwrap_err();
        assert!(err.to_string().contains("GET /v1/subscriptions"), "{err:#}");
    }
}
