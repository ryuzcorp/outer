//! Plans, Stripe links and webhook transitions (spec §3, §14.2).
//!
//! The plan comes only from webhooks: nothing else upgrades an account.
//! `stripe.rs` holds the Stripe REST client and signature check; this module
//! holds everything around them: whether billing is enabled, the per-account
//! checkout-starter links refusals carry, the `user` row transitions, the
//! downgrade path, and the past-due grace sweep.
//!
//! Downgrade (spec §3, details in `downgrade.rs`): the two oldest apps stay
//! live and the rest stop (`desired_state`), stamped with the downgrade
//! date for the 30-day retention. Custom hostnames are deleted on every
//! owned app, public apps go back to `unlisted` (stored `public` must not
//! survive on Free), and Pro bindings fail the next deploy with the usual
//! clear error. Collaborator rows stay but grant nothing on Free
//! (collaborators are Pro-only, enforced by `collaborators::role`);
//! keep-warm flags stay stored but ignored on Free.
pub mod downgrade;
pub mod stripe;
pub use downgrade::RetentionDeps;

use sqlx::SqlitePool;

use crate::auth::EmailSender;
use crate::config::StripeConfig;
use hmac::{Hmac, KeyInit, Mac};

/// Seven days of Pro after a missed payment, then the downgrade rules
/// (spec §14.2). Stored as `user.graceUntil` (unix seconds).
pub const GRACE_SECS: i64 = 7 * 24 * 3600;

/// How long a refusal's checkout-starter link stays valid. Long enough to
/// survive an agent relaying it to a human; the click mints a fresh Stripe
/// session, so expiry only bounds replay, not the subscription.
pub const CHECKOUT_TOKEN_SECS: i64 = 7 * 24 * 3600;

/// The day-5 reminder goes out when this much grace is left. The hourly
/// sweep fires once inside the one-hour window.
pub const REMINDER_LOW_SECS: i64 = 47 * 3600;
pub const REMINDER_HIGH_SECS: i64 = 48 * 3600;

/// Billing as the tools, console and webhook see it. Built once in `main`
/// from config; never global.
#[derive(Clone)]
pub enum BillingState {
    /// `STRIPE_*` unset (localhost dev): checkout, portal and the webhook
    /// refuse, and refusals point at the console plan card.
    Disabled { platform_base: String },
    /// Billing live: Stripe calls plus the per-account link signer.
    Enabled {
        client: stripe::StripeClient,
        /// `STRIPE_WEBHOOK_SECRET`: verifying `Stripe-Signature`.
        webhook_secret: String,
        platform_base: String,
        sign_key: Vec<u8>,
    },
}

impl std::fmt::Debug for BillingState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled { platform_base } => f
                .debug_struct("Disabled")
                .field("platform_base", platform_base)
                .finish(),
            Self::Enabled {
                client,
                platform_base,
                ..
            } => f
                .debug_struct("Enabled")
                .field("client", client)
                .field("webhook_secret", &"<redacted>")
                .field("platform_base", platform_base)
                .field("sign_key", &"<redacted>")
                .finish(),
        }
    }
}

impl BillingState {
    /// From config plus the platform base URL
    /// (`{scheme}://{domain}{port_suffix}`).
    pub fn from_config(
        stripe: &StripeConfig,
        platform_base: String,
        sign_key: Vec<u8>,
    ) -> anyhow::Result<Self> {
        if !stripe.enabled() {
            return Ok(Self::Disabled { platform_base });
        }
        let client = stripe::StripeClient::new(
            stripe.secret_key.clone().unwrap_or_default(),
            stripe.price_pro.clone().unwrap_or_default(),
            stripe.launch_coupon.clone(),
        )?;
        Ok(Self::Enabled {
            client,
            webhook_secret: stripe.webhook_secret.clone().unwrap_or_default(),
            platform_base,
            sign_key,
        })
    }

    pub fn enabled(&self) -> bool {
        matches!(self, Self::Enabled { .. })
    }

    /// Stripe is running on sandbox keys: the Console tells people to pay
    /// with a test card.
    pub fn test_mode(&self) -> bool {
        matches!(self, Self::Enabled { client, .. } if client.is_test_mode())
    }

    fn platform_base(&self) -> &str {
        match self {
            Self::Disabled { platform_base } => platform_base,
            Self::Enabled { platform_base, .. } => platform_base,
        }
    }

    /// The `upgrade_url` every `payment_required` and `quota_exceeded`
    /// refusal carries. When billing is live it is a per-account
    /// checkout-starter link: the click verifies the signed token and mints
    /// a fresh Stripe session, so the link never goes stale the way a stored
    /// `checkout.stripe.com` URL would. When billing is disabled it is the
    /// console plan card, which says billing isn't wired yet.
    pub fn upgrade_url(&self, account_id: &str, now_secs: i64) -> String {
        match self {
            Self::Disabled { platform_base } => format!("{platform_base}/console"),
            Self::Enabled {
                platform_base,
                sign_key,
                ..
            } => format!(
                "{}/billing/checkout?t={}",
                platform_base,
                sign_checkout_token(sign_key, account_id, now_secs + CHECKOUT_TOKEN_SECS)
            ),
        }
    }

    /// Whether the launch promo is live in Stripe right now (spec §14.2):
    /// the same cached lookup checkout uses, so every surface advertises
    /// the $4 price only while it applies. Disabled billing never runs a
    /// promo.
    pub async fn launch_discount_active(&self) -> bool {
        match self {
            Self::Disabled { .. } => false,
            Self::Enabled { client, .. } => client.launch_discount_active().await,
        }
    }

    /// Mint a live Checkout Session URL for the human to open (the MCP
    /// `upgrade` tool and the console Plan card). A stored `customer`
    /// reuses that Stripe customer so the session cannot open a second
    /// customer record; without one the `email` starts it. `notice` is the
    /// host's `checkout-notice.txt` (or `None` without the legal dir): the
    /// seller identity shown on the Stripe page as
    /// `custom_text[submit][message]`. `promo_code` is the human-typed
    /// promotion code, resolved against Stripe: a usable code replaces the
    /// launch coupon on the session, anything else refuses with
    /// [`stripe::CheckoutError::InvalidCode`] and no session. `None` when
    /// disabled.
    pub async fn checkout_url(
        &self,
        account_id: &str,
        email: &str,
        customer: Option<&str>,
        notice: Option<&str>,
        promo_code: Option<&str>,
    ) -> Option<Result<stripe::CheckoutSession, stripe::CheckoutError>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => {
                let success_url = format!("{}/billing/done", self.platform_base());
                Some(
                    client
                        .create_checkout_session(
                            account_id,
                            email,
                            customer,
                            &success_url,
                            notice,
                            promo_code,
                        )
                        .await,
                )
            }
        }
    }

    /// The link the past-due mails carry: a per-account portal-starter
    /// sibling of [`Self::upgrade_url`]. Portal session URLs are
    /// short-lived, so the click verifies the signed token and mints a
    /// fresh one, the way the checkout starter does. When billing is
    /// disabled it is the console plan card.
    pub fn portal_link_url(&self, account_id: &str, now_secs: i64) -> String {
        match self {
            Self::Disabled { platform_base } => format!("{platform_base}/console"),
            Self::Enabled {
                platform_base,
                sign_key,
                ..
            } => format!(
                "{}/billing/portal?t={}",
                platform_base,
                sign_portal_token(sign_key, account_id, now_secs + CHECKOUT_TOKEN_SECS)
            ),
        }
    }

    /// Mint a live Customer Portal URL. `None` when disabled.
    pub async fn portal_url(
        &self,
        customer_id: &str,
    ) -> Option<anyhow::Result<stripe::CheckoutSession>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => {
                let return_url = format!("{}/console", self.platform_base());
                Some(client.create_portal_session(customer_id, &return_url).await)
            }
        }
    }

    fn sign_key(&self) -> Option<&[u8]> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { sign_key, .. } => Some(sign_key),
        }
    }

    /// The secret the webhook route verifies `Stripe-Signature` with.
    /// `None` when billing is disabled — the webhook refuses outright.
    pub fn webhook_secret(&self) -> Option<&str> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { webhook_secret, .. } => Some(webhook_secret),
        }
    }
    /// Outer's configured Pro price: `None` (disabled billing) fails
    /// every upgrade closed.
    pub fn pro_price(&self) -> Option<&str> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => Some(client.price_pro()),
        }
    }

    /// The live subscription object for a webhook event, `None` when
    /// billing is disabled. The route fetches this before `apply_event`
    /// opens its transaction, so no network happens inside the DB lock.
    pub async fn retrieve_subscription(
        &self,
        id: &str,
    ) -> Option<anyhow::Result<serde_json::Value>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => Some(client.retrieve_subscription(id).await),
        }
    }

    /// Cancel a live subscription before its account is deleted, `None` when
    /// billing is disabled (localhost dev: no Stripe to bill, so the delete
    /// proceeds). An already-canceled or already-missing subscription is
    /// success (see [`stripe::StripeClient::cancel_subscription`]); every
    /// other failure is `Some(Err)` and the caller fails closed.
    pub async fn cancel_subscription(
        &self,
        id: &str,
        idempotency_key: &str,
    ) -> Option<anyhow::Result<serde_json::Value>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => {
                Some(client.cancel_subscription(id, idempotency_key).await)
            }
        }
    }
    /// How the stored subscription reads at Stripe right now, `None` when
    /// billing is disabled (localhost dev: no Stripe truth to read). The
    /// duplicate-subscription cleanup fails closed on `Some(Err)` and treats
    /// `Gone` as "adopt the new one".
    pub async fn subscription_liveness(
        &self,
        id: &str,
    ) -> Option<anyhow::Result<stripe::SubscriptionLiveness>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => Some(client.subscription_liveness(id).await),
        }
    }

    /// The duplicate's newest paid invoice, if any, `None` when billing is
    /// disabled. The cleanup refunds its payment intent; `None` (a trial
    /// with no charge yet) means cancel only.
    pub async fn latest_paid_invoice(
        &self,
        subscription_id: &str,
    ) -> Option<anyhow::Result<Option<serde_json::Value>>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => Some(client.latest_paid_invoice(subscription_id).await),
        }
    }

    /// Refund a duplicate's paid invoice, `None` when billing is disabled.
    /// Called with a per-account-subscription-invoice idempotency key, so a
    /// retried webhook reuses the refund instead of paying twice.
    pub async fn create_refund(
        &self,
        payment_intent: Option<&str>,
        charge: Option<&str>,
        idempotency_key: &str,
    ) -> Option<anyhow::Result<serde_json::Value>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => Some(
                client
                    .create_refund(payment_intent, charge, idempotency_key)
                    .await,
            ),
        }
    }

    /// Every still-billable subscription id on a Stripe customer, `None`
    /// when billing is disabled (localhost dev: nothing to cancel against).
    /// An empty customer bills nothing. Any failure is `Some(Err)` and the
    /// caller fails closed.
    pub async fn list_subscriptions(
        &self,
        customer_id: &str,
    ) -> Option<anyhow::Result<Vec<String>>> {
        match self {
            Self::Disabled { .. } => None,
            Self::Enabled { client, .. } => Some(client.list_subscriptions(customer_id).await),
        }
    }

    /// Verify a `GET /billing/checkout?t=` token back to its account.
    pub fn verify_checkout_token(&self, token: &str, now_secs: i64) -> Option<String> {
        let key = self.sign_key()?;
        verify_checkout_token(key, token, now_secs)
    }

    /// Verify a `GET /billing/portal?t=` token back to its account.
    pub fn verify_portal_token(&self, token: &str, now_secs: i64) -> Option<String> {
        let key = self.sign_key()?;
        verify_portal_token(key, token, now_secs)
    }
}

/// Whether a new Checkout Session for this account would double-bill: the
/// plan is Pro and Stripe still holds a live subscription for it. `active`,
/// `past_due` and canceled-at-period-end (`canceled` while still Pro) all
/// still bill or are still Pro, so these accounts go to the Customer Portal
/// instead of a fresh checkout.
pub fn has_live_subscription(plan: &str, subscription: Option<&str>) -> bool {
    plan == "pro" && subscription.map(|sub| !sub.is_empty()).unwrap_or(false)
}

/// Sign `{account_id}.{exp}.{hmac}` for a checkout-starter link. The HMAC
/// covers a domain-separated body so a token minted for one purpose never
/// verifies as another (the alert unsubscribe tokens sign a different body).
pub fn sign_checkout_token(sign_key: &[u8], account_id: &str, exp_secs: i64) -> String {
    sign_link_token(b"billing-checkout-v1.", sign_key, account_id, exp_secs)
}

/// The reverse: the account the token was minted for, or `None` on any
/// mismatch, malformed token or expiry.
pub fn verify_checkout_token(sign_key: &[u8], token: &str, now_secs: i64) -> Option<String> {
    verify_link_token(b"billing-checkout-v1.", sign_key, token, now_secs)
}

/// Sign `{account_id}.{exp}.{hmac}` for a portal-starter link: the same
/// shape as the checkout starter, but a different domain so a checkout
/// token never verifies as a portal token and back.
pub fn sign_portal_token(sign_key: &[u8], account_id: &str, exp_secs: i64) -> String {
    sign_link_token(b"billing-portal-v1.", sign_key, account_id, exp_secs)
}

/// The reverse: the account the portal token was minted for, or `None` on
/// any mismatch, malformed token or expiry.
pub fn verify_portal_token(sign_key: &[u8], token: &str, now_secs: i64) -> Option<String> {
    verify_link_token(b"billing-portal-v1.", sign_key, token, now_secs)
}

/// One HMAC over a domain-separated body for both starter links.
fn sign_link_token(domain: &[u8], sign_key: &[u8], account_id: &str, exp_secs: i64) -> String {
    let mut mac =
        Hmac::<sha2::Sha256>::new_from_slice(sign_key).expect("hmac takes any key length");
    mac.update(domain);
    mac.update(account_id.as_bytes());
    mac.update(b".");
    mac.update(exp_secs.to_string().as_bytes());
    format!(
        "{account_id}.{exp_secs}.{}",
        hex::encode(mac.finalize().into_bytes())
    )
}

/// The reverse behind both verifiers: the account the token was minted
/// for, or `None` on any mismatch, malformed token or expiry.
fn verify_link_token(domain: &[u8], sign_key: &[u8], token: &str, now_secs: i64) -> Option<String> {
    let (account_id, rest) = token.split_once('.')?;
    let (exp, _) = rest.split_once('.')?;
    if account_id.is_empty() || account_id.len() > 200 {
        return None;
    }
    let exp_secs: i64 = exp.parse().ok()?;
    if exp_secs <= now_secs {
        return None;
    }
    let expected = sign_link_token(domain, sign_key, account_id, exp_secs);
    if constant_time_eq::constant_time_eq(token.as_bytes(), expected.as_bytes()) {
        Some(account_id.to_string())
    } else {
        None
    }
}

/// What a webhook call needs beyond the pool: the mailer for past-due mail,
/// billing for the upgrade links that mail carries, and the edge handles
/// the downgrade path strips Pro extras through (SaaS hostnames, cache
/// purges, app-host names).
pub struct WebhookCtx<'a> {
    pub pool: &'a SqlitePool,
    pub sender: &'a EmailSender,
    pub billing: &'a BillingState,
    pub saas: Option<crate::cloudflare::CustomHostnames>,
    pub purge: Option<crate::cloudflare::CachePurge>,
    pub apps_domain: String,
    /// The installed per-app egress policy: plan transitions reclassify
    /// uids, so they reinstall it at once (best-effort).
    pub egress: crate::fleet::egress::EgressFirewall,
}

/// How the webhook answered: applied, or already seen. `stopped` names the
/// slugs the route must stop fleets for after a downgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied {
        account_id: Option<String>,
        stopped: Vec<String>,
    },
    Duplicate,
}

/// What one event did to a `user` row: the account, plus the slugs a
/// downgrade stopped.
struct Transition {
    account_id: Option<String>,
    stopped: Vec<String>,
}

impl Transition {
    fn kept(account_id: Option<String>) -> Self {
        Self {
            account_id,
            stopped: Vec::new(),
        }
    }
}

/// What the webhook route worked out about a duplicate subscription before
/// `apply_event` opened its transaction (see
/// [`resolve_duplicate_subscription`]): which subscription the plan row
/// must name, and what already happened at Stripe. The transaction
/// revalidates against the row it actually locked (a concurrent event may
/// have moved it) and records the matching `account_action` audit row
/// atomically with the event.
#[derive(Debug, Clone)]
pub struct DuplicateCleanup {
    /// The account carrying both subscriptions.
    pub account_id: String,
    /// The subscription the plan row must name afterwards: the stored one
    /// when it is still live (kept with no Stripe call against it), else
    /// the event's, adopted below.
    pub kept_subscription: String,
    /// The stored subscription the decision superseded: `None` when the row
    /// named nothing. The transaction only applies the decision while the
    /// row still names this — a concurrent event moved it otherwise, and
    /// the event is recorded without touching the plan.
    pub superseded_subscription: Option<String>,
    /// The event's duplicate, already canceled at Stripe (`None` when the
    /// stored subscription was already gone or ending and nothing needed
    /// canceling).
    pub canceled_subscription: Option<String>,
    /// The canceled duplicate's latest paid invoice, already refunded
    /// (`None` when there was no paid invoice to refund).
    pub refunded_invoice: Option<String>,
}

/// A subscription status that can still bill: everything but the two
/// terminal states (the same rule `StripeClient::list_subscriptions` drops
/// by — nothing is left to bill there).
fn subscription_is_live(status: &str) -> bool {
    status != "canceled" && status != "incomplete_expired"
}

/// Cancel one side of a duplicate and refund its latest paid invoice: the
/// cancel's per-account-subscription key and the refund's
/// per-account-subscription-invoice key make a retried webhook safe (Stripe
/// reuses the cancel/refund instead of moving money twice). Returns the
/// refunded invoice id, or `None` when nothing was paid yet (a trial with
/// no charge). Any Stripe failure is an error: the route 500s, nothing is
/// recorded, and Stripe retries.
async fn cancel_and_refund_duplicate(
    billing: &BillingState,
    account_id: &str,
    subscription_id: &str,
) -> anyhow::Result<Option<String>> {
    let no_billing = || anyhow::anyhow!("billing is not enabled");
    let cancel_key = format!("duplicate-subscription-{account_id}-{subscription_id}");
    match billing
        .cancel_subscription(subscription_id, &cancel_key)
        .await
    {
        Some(Ok(_)) => {}
        Some(Err(err)) => {
            return Err(err.context(format!(
                "duplicate cleanup: cancel {subscription_id} failed"
            )));
        }
        None => return Err(no_billing()),
    }
    let invoice = match billing.latest_paid_invoice(subscription_id).await {
        Some(Ok(invoice)) => invoice,
        Some(Err(err)) => {
            return Err(err.context(format!(
                "duplicate cleanup: latest invoice for {subscription_id} failed"
            )));
        }
        None => return Err(no_billing()),
    };
    let Some(invoice) = invoice else {
        return Ok(None);
    };
    let invoice_id = invoice
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let intent = invoice.get("payment_intent").and_then(str_or_id);
    let charge = invoice.get("charge").and_then(str_or_id);
    if intent.is_none() && charge.is_none() {
        return Ok(None);
    }
    let refund_key = format!("duplicate-subscription-refund-{account_id}-{invoice_id}");
    match billing.create_refund(intent, charge, &refund_key).await {
        Some(Ok(_)) => Ok(Some(invoice_id)),
        Some(Err(err)) => {
            Err(err.context(format!("duplicate cleanup: refund {invoice_id} failed")))
        }
        None => Err(no_billing()),
    }
}

/// Work out a duplicate subscription before `apply_event` opens its
/// transaction. Two concurrent Checkouts while Free can both be paid, and
/// pre-guard duplicates exist: when an upgrade-shaped webhook
/// (`created`/`updated` to `active`/`trialing`, or `checkout.completed`)
/// names a different subscription than the account's stored one, and the
/// stored one is still live at Stripe, the stored subscription is kept —
/// no Stripe call ever touches it — and the event's subscription is
/// canceled immediately and its latest paid invoice refunded, so the
/// customer is not double-charged. When the stored one is not live
/// anymore, or is already ending (a portal cancel at period end), the new
/// one is adopted as today (no Stripe writes, just the decision).
///
/// Everything Stripe happens here, before any database write, so the fail-
/// safe matches the existing webhook convention: a Stripe failure is an
/// error (the route 500s with nothing recorded and Stripe retries; the
/// idempotency keys above make the retry safe), while a recorded event
/// always has its duplicate already dead. The transaction revalidates the
/// decision against the locked row (see `DuplicateCleanup`).
///
/// Banned accounts, foreign-price subscriptions (never cancel someone's
/// unrelated subscription) and dead event objects all resolve to `None`:
/// today's record-and-ignore path handles them.
pub async fn resolve_duplicate_subscription(
    billing: &BillingState,
    pool: &SqlitePool,
    event_type: &str,
    object: &serde_json::Value,
    checkout_subscription: Option<&serde_json::Value>,
    now_secs: i64,
) -> anyhow::Result<Option<DuplicateCleanup>> {
    // The upgrade-shaped event's subscription object plus how its account
    // resolves — the same lookups the transitions below redo in-transaction.
    let (event_sub_id, event_sub, account_id) = match event_type {
        "customer.subscription.created" | "customer.subscription.updated" => {
            let status = object_str(object, "status").unwrap_or_default();
            if !matches!(status, "active" | "trialing") {
                return Ok(None);
            }
            let id = object_str(object, "id").unwrap_or_default();
            if id.is_empty() {
                return Ok(None);
            }
            // The price gate runs below (after the user load); the account
            // resolves through the stored customer first, like
            // `apply_subscription`.
            (id.to_string(), object, None)
        }
        "checkout.session.completed" => {
            // The same guards as `apply_checkout_completed`: subscription
            // mode, a paid status, Outer's account reference, the refetched
            // subscription answering the session's id, and Outer's Pro price.
            if object_str(object, "mode") != Some("subscription") {
                return Ok(None);
            }
            if !matches!(
                object_str(object, "payment_status"),
                Some("paid") | Some("no_payment_required")
            ) {
                return Ok(None);
            }
            let account = object_str(object, "client_reference_id").or_else(|| {
                object
                    .get("metadata")
                    .and_then(|meta| object_str(meta, "account_id"))
            });
            let Some(account) = account else {
                return Ok(None);
            };
            let subscription_id = object.get("subscription").and_then(str_or_id);
            let Some(checkout_subscription) = checkout_subscription else {
                return Ok(None);
            };
            if subscription_id.is_none_or(|id| {
                checkout_subscription
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    != Some(id)
            }) {
                return Ok(None);
            }
            let Some(pro_price) = billing.pro_price() else {
                return Ok(None);
            };
            if !subscription_has_price(checkout_subscription, pro_price) {
                return Ok(None);
            }
            (
                subscription_id.unwrap_or_default().to_string(),
                checkout_subscription,
                Some(account.to_string()),
            )
        }
        _ => return Ok(None),
    };
    if event_sub_id.is_empty() {
        return Ok(None);
    }
    let mut conn = pool.acquire().await?;
    let user = match &account_id {
        Some(account) => user_by_id(&mut conn, account).await?,
        None => {
            let customer = event_sub.get("customer").and_then(str_or_id);
            let user = match customer {
                Some(customer) => user_by_customer(&mut conn, customer).await?,
                None => None,
            };
            match user {
                Some(user) => Some(user),
                None => user_by_subscription(&mut conn, &event_sub_id).await?,
            }
        }
    };
    drop(conn);
    let Some(user) = user else {
        return Ok(None);
    };
    if user.banned_now(now_secs) {
        return Ok(None);
    }
    let stored = user.subscription.as_deref().filter(|s| !s.is_empty());
    let Some(stored) = stored else {
        // The first subscription adopts through the normal path.
        return Ok(None);
    };
    if stored == event_sub_id {
        return Ok(None);
    }
    if account_id.is_none() {
        let Some(pro_price) = billing.pro_price() else {
            return Ok(None);
        };
        if !is_pro_subscription(event_sub, Some(pro_price)) {
            return Ok(None);
        }
    }
    // A late event for an already-dead subscription is today's stale skip:
    // only a live event can be one side of a duplicate.
    if !event_sub
        .get("status")
        .and_then(serde_json::Value::as_str)
        .is_some_and(subscription_is_live)
    {
        return Ok(None);
    }
    let stored_object = match billing.subscription_liveness(stored).await {
        Some(Ok(stripe::SubscriptionLiveness::Live(object))) => Some(object),
        Some(Ok(stripe::SubscriptionLiveness::Gone)) => None,
        Some(Err(err)) => {
            return Err(err.context(format!(
                "duplicate cleanup: stored subscription {stored} liveness failed"
            )));
        }
        None => {
            return Err(anyhow::anyhow!("duplicate cleanup: billing is not enabled"));
        }
    };
    // M3: a stored subscription already ending (a portal cancel at period
    // end) is not a keeper: adopt the new subscription as today, with no
    // Stripe writes — the old one dies on its own and the overlap is the
    // customer's own resubscribe.
    if let Some(object) = &stored_object {
        if object
            .get("cancel_at_period_end")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(Some(DuplicateCleanup {
                account_id: user.id,
                kept_subscription: event_sub_id,
                superseded_subscription: Some(stored.to_string()),
                canceled_subscription: None,
                refunded_invoice: None,
            }));
        }
    }
    let Some(_) = stored_object else {
        // The stored subscription is dead at Stripe: adopt the new one as
        // today (no Stripe writes, just the decision the transaction
        // applies by bypassing its stale guard).
        return Ok(Some(DuplicateCleanup {
            account_id: user.id,
            kept_subscription: event_sub_id,
            superseded_subscription: Some(stored.to_string()),
            canceled_subscription: None,
            refunded_invoice: None,
        }));
    };
    // Both sides live: the stored subscription wins — keep it with no
    // Stripe call against it — and cancel+refund the event's subscription
    // immediately, whatever the arrival order or `created` stamps.
    let refunded = cancel_and_refund_duplicate(billing, &user.id, &event_sub_id).await?;
    Ok(Some(DuplicateCleanup {
        account_id: user.id,
        kept_subscription: stored.to_string(),
        superseded_subscription: Some(stored.to_string()),
        canceled_subscription: Some(event_sub_id),
        refunded_invoice: refunded,
    }))
}
/// Apply one webhook event exactly once (spec §14.2). The event row and
/// every plan transition land in one transaction, so a failed apply leaves
/// no row and the handler 500s so Stripe retries; a retry then re-applies
/// the whole transition instead of hitting a row the first attempt left
/// behind. Concurrent duplicates still apply exactly once: the second
/// inserter blocks on the first's write lock, then sees the row and
/// returns `Duplicate`.
///
/// Side effects outside the database (Cloudflare hostname deletes, edge
/// purges, the day-0 past-due mail; fleet stops ride the route after
/// `Applied`) run only after the commit, so they never fire for a
/// rolled-back transition and never twice for one event. They are all
/// best-effort (`warn`, never `Err` — the precedent is the day-0 mail and
/// `remove_all_for_app`'s "drop the row anyway"): a 5xx therefore always
/// means nothing was applied and no side effect ran, and the retry
/// re-runs the full transition including its side effects.
/// Checkout objects carry the account id from the session; the rest resolve
/// through the stored customer/subscription ids. `checkout_subscription` is
/// the live subscription the route refetched for the checkout (session
/// payloads never carry line items); `None` fails the upgrade closed.
/// `cleanup` is the route's [`resolve_duplicate_subscription`] decision for
/// this event (`None` when the event is not one side of a duplicate): the
/// transaction applies it against the locked row and audits it atomically
/// with the event.
pub async fn apply_event(
    ctx: &WebhookCtx<'_>,
    event_id: &str,
    event_type: &str,
    object: &serde_json::Value,
    checkout_subscription: Option<&serde_json::Value>,
    cleanup: Option<&DuplicateCleanup>,
    now_secs: i64,
) -> anyhow::Result<ApplyOutcome> {
    let mut tx = ctx.pool.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO stripe_event (id, type, received_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(event_id)
    .bind(event_type)
    .bind(now_secs)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        tx.rollback().await?;
        return Ok(ApplyOutcome::Duplicate);
    }
    let mut pending = PendingEffects::default();
    let pro_price = ctx.billing.pro_price();
    let transition = match event_type {
        "checkout.session.completed" => {
            apply_checkout_completed(
                &mut tx,
                object,
                checkout_subscription,
                cleanup,
                pro_price,
                now_secs,
            )
            .await?
        }
        "customer.subscription.created" | "customer.subscription.updated" => {
            apply_subscription(
                &mut tx,
                &mut pending,
                &ctx.apps_domain,
                object,
                cleanup,
                pro_price,
                now_secs,
            )
            .await?
        }
        "customer.subscription.deleted" => {
            apply_subscription_deleted(&mut tx, &mut pending, &ctx.apps_domain, object, now_secs)
                .await?
        }
        "invoice.paid" => apply_invoice_paid(&mut tx, object, now_secs).await?,
        "invoice.payment_failed" => {
            apply_payment_failed(&mut tx, &mut pending, object, now_secs).await?
        }
        // Outer's checkout never produces these: `checkout_form` passes no
        // `payment_method_types`, so sessions take cards (immediate outcome
        // — docs: <https://docs.stripe.com/payments/payment-methods>),
        // never the delayed methods these events report on (docs:
        // <https://docs.stripe.com/api/events/types>). Recorded + ignored.
        "checkout.session.async_payment_succeeded" | "checkout.session.async_payment_failed" => {
            Transition::kept(None)
        }
        _ => Transition::kept(None),
    };
    tx.commit().await?;
    pending
        .run_after_commit(
            ctx.saas.as_ref(),
            ctx.purge.as_ref(),
            ctx.sender,
            ctx.billing,
            now_secs,
        )
        .await;
    // A plan may have changed: reinstall so the owner's uids move rate
    // class at once (best-effort; the sweep tick is the backstop).
    if transition.account_id.is_some() {
        ctx.egress.refresh(ctx.pool).await;
    }
    Ok(ApplyOutcome::Applied {
        account_id: transition.account_id,
        stopped: transition.stopped,
    })
}

/// Work the webhook owes the outside world after its transaction commits.
/// Collected inside the transaction (ids and hostnames are read from the
/// rows the transaction is about to change), executed after the commit.
#[derive(Default)]
struct PendingEffects {
    /// `(cf_custom_hostname_id, hostname)`: best-effort SaaS deletes.
    cf_deletes: Vec<(String, String)>,
    /// Edge hosts to purge (custom hostnames and app hosts).
    purges: Vec<String>,
    /// Day-0 past-due mail: `(account_id, email)`.
    past_due_mail: Option<(String, String)>,
}

impl PendingEffects {
    async fn run_after_commit(
        &self,
        saas: Option<&crate::cloudflare::CustomHostnames>,
        purge: Option<&crate::cloudflare::CachePurge>,
        sender: &EmailSender,
        billing: &BillingState,
        now_secs: i64,
    ) {
        for (cf_id, hostname) in &self.cf_deletes {
            if let Some(saas) = saas {
                if let Err(err) = saas.delete(cf_id).await {
                    tracing::warn!(
                        hostname = %hostname,
                        error = %format!("{err:#}"),
                        "stripe webhook: custom hostname delete failed after commit; row is already dropped"
                    );
                }
            }
        }
        for host in &self.purges {
            crate::cloudflare::purge_host_cache(purge, host).await;
        }
        if let Some((account_id, email)) = &self.past_due_mail {
            // Day-0 mail (spec §14.2): the send may fail and the plan
            // change stands, like the collaborator invite.
            let portal = billing.portal_link_url(account_id, now_secs);
            let text = format!(
                "Your Outer Pro payment failed. Update your payment details within 7 days to keep Pro (20 apps, 1,000 changes a day): {portal}\n\nAfter 7 days your account returns to Free: every app but your two oldest stops, and Pro features pause until you resubscribe. An app access gate stays on until you turn it off. Your code and data stay."
            );
            if let Err(err) = sender
                .send_text(email, "Outer Pro payment failed — 7 days to update", &text)
                .await
            {
                tracing::warn!(account = %account_id, "past-due day-0 email failed: {err:#}");
            }
        }
    }
}

struct UserBilling {
    id: String,
    email: String,
    grace_until: Option<i64>,
    subscription: Option<String>,
    /// Downgraded after its subscription ended: `subscription` then names
    /// that ended subscription, kept so its late events can be recognized.
    ended: bool,
    banned: i64,
    ban_expires: Option<i64>,
}

impl UserBilling {
    /// Whether the account is currently banned (L-42): `banned` set and the
    /// ban not yet expired. A NULL `banExpires` never expires (the operator
    /// ban writes NULL), mirroring the OAuth session check.
    fn banned_now(&self, now_secs: i64) -> bool {
        self.banned != 0 && self.ban_expires.is_none_or(|until| now_secs < until)
    }
}

/// The subscription an invoice belongs to. From API version `2025-03-31`
/// (we pin `2025-08-27.basil`) Stripe moved it from the top-level
/// `subscription` to `parent.subscription_details.subscription`; read the
/// new place first and accept the old one.
fn invoice_subscription(invoice: &serde_json::Value) -> Option<&str> {
    invoice
        .pointer("/parent/subscription_details/subscription")
        .and_then(str_or_id)
        .or_else(|| invoice.get("subscription").and_then(str_or_id))
}

/// A Stripe id-or-object field: `"cus_1"` or `{"id": "cus_1"}`.
fn str_or_id(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::String(id) => Some(id),
        serde_json::Value::Object(_) => value.get("id").and_then(serde_json::Value::as_str),
        _ => None,
    }
}

/// One `user` row as the transitions read it. Everything runs inside the
/// event transaction, so the readers take the open connection.
#[derive(sqlx::FromRow)]
struct UserRow {
    id: String,
    email: String,
    #[sqlx(rename = "graceUntil")]
    grace_until: Option<i64>,
    #[sqlx(rename = "stripeSubscriptionId")]
    subscription: Option<String>,
    ended: bool,
    banned: i64,
    #[sqlx(rename = "banExpires")]
    ban_expires: Option<i64>,
}

fn to_billing(row: UserRow) -> UserBilling {
    UserBilling {
        id: row.id,
        email: row.email,
        grace_until: row.grace_until,
        subscription: row.subscription,
        ended: row.ended,
        banned: row.banned,
        ban_expires: row.ban_expires,
    }
}

async fn user_by_id(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
) -> anyhow::Result<Option<UserBilling>> {
    let row: Option<UserRow> = sqlx::query_as(
        "SELECT id, email, graceUntil, stripeSubscriptionId, banned, banExpires, \
         (plan = 'free' AND planStatus = 'canceled') AS ended FROM user WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(to_billing))
}

async fn user_by_customer(
    conn: &mut sqlx::SqliteConnection,
    customer: &str,
) -> anyhow::Result<Option<UserBilling>> {
    let row: Option<UserRow> = sqlx::query_as(
        "SELECT id, email, graceUntil, stripeSubscriptionId, banned, banExpires, \
         (plan = 'free' AND planStatus = 'canceled') AS ended FROM user \
         WHERE stripeCustomerId = ?1",
    )
    .bind(customer)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(to_billing))
}

fn object_str<'o>(object: &'o serde_json::Value, key: &str) -> Option<&'o str> {
    object.get(key).and_then(serde_json::Value::as_str)
}

async fn user_by_subscription(
    conn: &mut sqlx::SqliteConnection,
    subscription: &str,
) -> anyhow::Result<Option<UserBilling>> {
    let row: Option<UserRow> = sqlx::query_as(
        "SELECT id, email, graceUntil, stripeSubscriptionId, banned, banExpires, \
         (plan = 'free' AND planStatus = 'canceled') AS ended FROM user \
         WHERE stripeSubscriptionId = ?1",
    )
    .bind(subscription)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(to_billing))
}

/// Promote to Pro with the Stripe ids attached. Upgrades take effect on the
/// next tool call because every quota gate reads the live `user` row.
/// Re-upgrading cancels a pending downgrade purge (the stamps clear) and
/// any inactivity expiry (the owner is exempt while subscribed), and
/// restarts the apps the downgrade stopped. Apps stopped by an operator
/// (a ban) carry no downgrade stamp and stay stopped.
async fn set_pro(
    conn: &mut sqlx::SqliteConnection,
    account_id: &str,
    customer: Option<&str>,
    subscription: Option<&str>,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE user SET plan = 'pro', planStatus = 'active', \
         stripeCustomerId = COALESCE(?2, stripeCustomerId), \
         stripeSubscriptionId = COALESCE(?3, stripeSubscriptionId), \
         graceUntil = NULL WHERE id = ?1",
    )
    .bind(account_id)
    .bind(customer)
    .bind(subscription)
    .execute(&mut *conn)
    .await?;
    // The CASE reads the pre-update row (SQLite evaluates every SET right
    // side first), so only apps the downgrade stopped — the ones carrying
    // its stamp — flip back to running; a ban stop carries no stamp and
    // stays stopped. The banned check is defense in depth: a stale stamp
    // (or a ban that raced the stamp) must never hand service back to a
    // banned owner's app on a late checkout.
    sqlx::query(
        "UPDATE app SET desired_state = CASE WHEN downgraded_stopped_at IS NOT NULL \
                                     AND NOT EXISTS (SELECT 1 FROM user \
                                                     WHERE id = ?1 AND banned = 1) \
                                     THEN 'running' ELSE desired_state END, \
         downgraded_stopped_at = NULL, \
         downgrade_purge_warned_at = NULL, expired_at = NULL, \
         inactivity_notices = 0 WHERE owner_id = ?1",
    )
    .bind(account_id)
    .execute(&mut *conn)
    .await?;
    crate::platform::policy::mark_owner(&mut *conn, account_id, false, crate::apps::now_ms())
        .await?;
    Ok(())
}

/// L-42: clear a banned account's downgrade stamps. The operator ban parks
/// every owned app as an operator stop with no stamp (`ban_account`); a
/// stamp that survives the ban (a raced write) would otherwise flip the
/// stopped page to the plan text ("upgrade to reactivate") the next time an
/// upgrade-shaped event lands and finds the account banned. The plan row
/// itself is untouched — this only keeps the operator stop text.
async fn clear_downgrade_stamps(
    conn: &mut sqlx::SqliteConnection,
    account_id: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE app SET downgraded_stopped_at = NULL, downgrade_purge_warned_at = NULL \
         WHERE owner_id = ?1",
    )
    .bind(account_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Stale-event guard for upgrades, symmetric to the downgrade guard: skip
/// when the row names a different subscription than the event (a delayed
/// `active`/`paid` for a canceled subscription must not re-promote the
/// account). `None` on either side proceeds: a first subscription, or an
/// object without the field, keeps today's behavior.
fn upgrade_is_stale(user: &UserBilling, event: Option<&str>) -> bool {
    match (user.subscription.as_deref(), event) {
        // An event for a subscription other than the account's current one.
        (Some(current), Some(event)) if current != event => true,
        // A late event for the subscription whose end downgraded the
        // account: it must not bring Pro back. Resubscribing goes through
        // `checkout.session.completed`, which names the new subscription.
        (Some(_), Some(_)) => user.ended,
        _ => false,
    }
}

/// Whether a subscription object bills the configured price: one of its
/// items names it (`items.data[].price.id`, expanded or bare — docs:
/// <https://docs.stripe.com/api/subscriptions/object>).
fn subscription_has_price(subscription: &serde_json::Value, price: &str) -> bool {
    subscription
        .get("items")
        .and_then(|items| items.get("data"))
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .any(|item| item.get("price").and_then(str_or_id) == Some(price))
        })
        .unwrap_or(false)
}

/// The upgrade half of the O-5 price gate: `active`/`trialing` (and
/// `past_due`, which promotes into grace) apply only to Outer's Pro
/// product. `None` price fails closed.
fn is_pro_subscription(subscription: &serde_json::Value, pro_price: Option<&str>) -> bool {
    pro_price
        .map(|price| subscription_has_price(subscription, price))
        .unwrap_or(false)
}

/// Which side of a [`DuplicateCleanup`] the transaction may act on, decided
/// against the locked row (see `duplicate_tx_state`).
enum DuplicateTx {
    /// The kept subscription is already stored, or a concurrent event moved
    /// the row: record the event only, never adopt on a stale read.
    RecordOnly,
    /// The row still names the superseded subscription and the kept one is
    /// this event: run the normal upgrade path.
    Adopt,
}

/// Apply the route's duplicate decision to the locked row. `None` (no
/// decision, or one for another account) runs the normal path; otherwise the
/// row must still name the superseded subscription and the kept one must be
/// this event for the upgrade to run — every other shape records the event
/// without touching the plan.
fn duplicate_tx_state(
    user: &UserBilling,
    cleanup: Option<&DuplicateCleanup>,
    event_sub: Option<&str>,
) -> Option<DuplicateTx> {
    let cleanup = cleanup.filter(|c| c.account_id == user.id)?;
    if user.subscription.as_deref() == Some(cleanup.kept_subscription.as_str()) {
        Some(DuplicateTx::RecordOnly)
    } else if user.subscription.as_deref() == cleanup.superseded_subscription.as_deref()
        && event_sub == Some(cleanup.kept_subscription.as_str())
    {
        Some(DuplicateTx::Adopt)
    } else {
        Some(DuplicateTx::RecordOnly)
    }
}

/// The `account_action` row for a duplicate cleanup, inside the event
/// transaction so the audit and the event commit atomically: a 5xx always
/// means neither landed and Stripe retries. Surfaced in the Console
/// account history under the affected account.
async fn audit_duplicate_cleanup(
    conn: &mut sqlx::SqliteConnection,
    cleanup: &DuplicateCleanup,
    now_secs: i64,
) -> anyhow::Result<()> {
    let kept = cleanup.kept_subscription.as_str();
    let summary = match (
        cleanup.canceled_subscription.as_deref(),
        cleanup.refunded_invoice.as_deref(),
    ) {
        (Some(canceled), Some(invoice)) => {
            format!("duplicate subscription {canceled} canceled and invoice {invoice} refunded; kept {kept}")
        }
        (Some(canceled), None) => {
            format!("duplicate subscription {canceled} canceled (no paid invoice to refund); kept {kept}")
        }
        (None, _) => {
            let stored = cleanup.superseded_subscription.as_deref().unwrap_or("");
            format!("adopted subscription {kept}; stored {stored} was ending or no longer live at Stripe")
        }
    };
    crate::accounts::try_record_account_action_in_tx(
        conn,
        &cleanup.account_id,
        "billing_duplicate_cleanup",
        &summary,
        "ok",
        None,
        now_secs * 1000,
    )
    .await?;
    Ok(())
}

/// Promote on a genuine Outer checkout only (field docs:
/// <https://docs.stripe.com/api/checkout/sessions/object>):
/// `mode == "subscription"` (a one-time payment has no subscription to end
/// it), `payment_status` of `paid` or `no_payment_required` ($0 first
/// invoice, e.g. a 100%-off coupon), the account from `client_reference_id`
/// or `metadata.account_id` (no customer/email fallback: customers are
/// shared across every product in the Stripe account), and a session
/// subscription whose live object — refetched by the route, since session
/// payloads never carry line items — bills the configured Pro price.
/// Anything else is recorded and ignored (200, so Stripe does not retry).
async fn apply_checkout_completed(
    conn: &mut sqlx::SqliteConnection,
    object: &serde_json::Value,
    checkout_subscription: Option<&serde_json::Value>,
    cleanup: Option<&DuplicateCleanup>,
    pro_price: Option<&str>,
    now_secs: i64,
) -> anyhow::Result<Transition> {
    if object_str(object, "mode") != Some("subscription") {
        return Ok(Transition::kept(None));
    }
    if !matches!(
        object_str(object, "payment_status"),
        Some("paid") | Some("no_payment_required")
    ) {
        return Ok(Transition::kept(None));
    }
    let account = object_str(object, "client_reference_id").or_else(|| {
        object
            .get("metadata")
            .and_then(|meta| object_str(meta, "account_id"))
    });
    let Some(account) = account else {
        return Ok(Transition::kept(None));
    };
    let subscription_id = object.get("subscription").and_then(str_or_id);
    let Some(checkout_subscription) = checkout_subscription else {
        return Ok(Transition::kept(None));
    };
    // The refetch answers the session's subscription id; refuse a wiring
    // mistake rather than upgrading on someone else's object.
    if subscription_id.is_none_or(|id| {
        checkout_subscription
            .get("id")
            .and_then(serde_json::Value::as_str)
            != Some(id)
    }) {
        return Ok(Transition::kept(None));
    }
    let Some(pro_price) = pro_price else {
        return Ok(Transition::kept(None));
    };
    if !subscription_has_price(checkout_subscription, pro_price) {
        return Ok(Transition::kept(None));
    }
    let Some(user) = user_by_id(&mut *conn, account).await? else {
        return Ok(Transition::kept(None));
    };
    // L-42: a banned payer stays Free — the event above is still recorded,
    // so Stripe stops retrying, but no upgrade (and no fleet restart via
    // `set_pro`) ever follows. A stale downgrade stamp is cleared so the
    // parked apps keep the operator stop text.
    if user.banned_now(now_secs) {
        clear_downgrade_stamps(&mut *conn, &user.id).await?;
        return Ok(Transition::kept(Some(user.id)));
    }
    // A duplicate cleanup for this account decides the outcome: the kept
    // subscription already stored (or the row moved under the route's
    // decision) records the event without touching the plan; only an
    // unchanged row adopting the event's subscription falls through to the
    // upgrade below. Either way the cleanup is audited atomically with the
    // event.
    let cleanup = cleanup.filter(|c| c.account_id == user.id);
    let adopt = match duplicate_tx_state(&user, cleanup, subscription_id) {
        None => false,
        Some(DuplicateTx::RecordOnly) => {
            let cleanup = cleanup.expect("duplicate decision matched above");
            audit_duplicate_cleanup(&mut *conn, cleanup, now_secs).await?;
            return Ok(Transition::kept(Some(user.id)));
        }
        Some(DuplicateTx::Adopt) => true,
    };
    let customer = object.get("customer").and_then(str_or_id);
    // The locked row must be empty, already name the event's subscription,
    // or name an ended one (a resubscribe after the downgrade, which adopts
    // as today): anything else is an unresolved duplicate — the
    // second event would otherwise overwrite the first. Fail closed with
    // nothing recorded instead: the retry re-resolves into the dedup path
    // and cancels+refunds the newer side.
    if !adopt {
        if let Some(stored) = user.subscription.as_deref().filter(|s| !s.is_empty()) {
            if Some(stored) != subscription_id && !user.ended {
                return Err(anyhow::anyhow!(
                    "checkout for {} conflicts with stored subscription; retry re-resolves",
                    subscription_id.unwrap_or_default()
                ));
            }
        }
    }
    set_pro(&mut *conn, &user.id, customer, subscription_id).await?;
    if adopt {
        let cleanup = cleanup.expect("duplicate decision matched above");
        audit_duplicate_cleanup(&mut *conn, cleanup, now_secs).await?;
    }
    Ok(Transition::kept(Some(user.id)))
}

async fn apply_subscription(
    conn: &mut sqlx::SqliteConnection,
    pending: &mut PendingEffects,
    apps_domain: &str,
    object: &serde_json::Value,
    cleanup: Option<&DuplicateCleanup>,
    pro_price: Option<&str>,
    now_secs: i64,
) -> anyhow::Result<Transition> {
    let id = object_str(object, "id").unwrap_or_default();
    let customer = object.get("customer").and_then(str_or_id);
    let status = object_str(object, "status").unwrap_or_default();
    let cancel_at_period_end = object
        .get("cancel_at_period_end")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let user = match customer {
        Some(customer) => user_by_customer(&mut *conn, customer).await?,
        None => None,
    };
    let user = match user {
        Some(user) => Some(user),
        None => {
            if id.is_empty() {
                None
            } else {
                user_by_subscription(&mut *conn, id).await?
            }
        }
    };
    let Some(user) = user else {
        return Ok(Transition::kept(None));
    };
    // L-42: a banned account is never promoted or graced — the event stays
    // recorded, but the plan row is untouched. Downgrades (`canceled`,
    // `unpaid`, `deleted`) still run: they only ever remove Pro extras.
    // A stale downgrade stamp is cleared so the parked apps keep the
    // operator stop text whatever order events land in (see
    // `clear_downgrade_stamps`).
    if matches!(status, "active" | "trialing" | "past_due") && user.banned_now(now_secs) {
        clear_downgrade_stamps(&mut *conn, &user.id).await?;
        return Ok(Transition::kept(Some(user.id)));
    }
    let event_sub = if id.is_empty() { None } else { Some(id) };
    // A duplicate cleanup for this account decides the outcome (see the
    // checkout path): the kept subscription already stored (or the row
    // moved under the route's decision) records the event without touching
    // the plan; only an unchanged row adopting the event's subscription
    // runs the upgrade below, bypassing the stale guard that would
    // otherwise refuse the superseded id.
    let cleanup = cleanup.filter(|c| c.account_id == user.id);
    let adopt = match duplicate_tx_state(&user, cleanup, event_sub) {
        None => false,
        Some(DuplicateTx::RecordOnly) => {
            let cleanup = cleanup.expect("duplicate decision matched above");
            audit_duplicate_cleanup(&mut *conn, cleanup, now_secs).await?;
            return Ok(Transition::kept(Some(user.id)));
        }
        Some(DuplicateTx::Adopt) => true,
    };
    // A downgrade stops every app but the two oldest; the route stops their
    // fleets from the returned slugs.
    let mut stopped = Vec::new();
    match status {
        "active" | "trialing" => {
            // O-5: only Outer's Pro product promotes; a foreign `active`
            // on a shared customer changes nothing (no downgrade either).
            if !is_pro_subscription(object, pro_price) {
                return Ok(Transition::kept(Some(user.id)));
            }
            if !adopt && upgrade_is_stale(&user, event_sub) {
                return Ok(Transition::kept(Some(user.id)));
            }
            set_pro(&mut *conn, &user.id, customer, event_sub).await?;
            if adopt {
                let cleanup = cleanup.expect("duplicate decision matched above");
                audit_duplicate_cleanup(&mut *conn, cleanup, now_secs).await?;
            }
            // A portal cancel leaves the subscription `active` until the
            // period ends, flagged `cancel_at_period_end`: Pro stays, and the
            // plan card says it ends. Undoing the cancel clears the flag and
            // `set_pro` above restores `active`.
            if cancel_at_period_end {
                sqlx::query("UPDATE user SET planStatus = 'canceled' WHERE id = ?1")
                    .bind(&user.id)
                    .execute(&mut *conn)
                    .await?;
            }
        }
        "past_due" => {
            // O-5: `past_due` promotes into grace, so the same price gate.
            if !is_pro_subscription(object, pro_price) {
                return Ok(Transition::kept(Some(user.id)));
            }
            if upgrade_is_stale(&user, event_sub) {
                return Ok(Transition::kept(Some(user.id)));
            }
            // First past-due event starts the 7-day grace clock; a repeat
            // keeps the earlier deadline instead of extending it.
            let grace = match user.grace_until {
                Some(existing) => existing,
                None => now_secs + GRACE_SECS,
            };
            sqlx::query(
                "UPDATE user SET plan = 'pro', planStatus = 'past_due', \
                 stripeCustomerId = COALESCE(?2, stripeCustomerId), \
                 stripeSubscriptionId = COALESCE(?3, stripeSubscriptionId), \
                 graceUntil = ?4 WHERE id = ?1",
            )
            .bind(&user.id)
            .bind(customer)
            .bind(event_sub)
            .bind(grace)
            .execute(&mut *conn)
            .await?;
        }
        "canceled" => {
            if cancel_at_period_end {
                // Canceled at period end: Pro until the `deleted` event
                // arrives, visibly marked so the plan card can say so.
                sqlx::query("UPDATE user SET planStatus = 'canceled' WHERE id = ?1")
                    .bind(&user.id)
                    .execute(&mut *conn)
                    .await?;
            } else {
                stopped = plan_downgrade(
                    &mut *conn,
                    pending,
                    apps_domain,
                    &user.id,
                    event_sub,
                    now_secs,
                )
                .await?;
            }
        }
        // `unpaid` means Stripe exhausted its retries: the grace the
        // `invoice.payment_failed` events started is over in practice, so
        // the downgrade rules apply now (documented choice).
        "unpaid" => {
            stopped = plan_downgrade(
                &mut *conn,
                pending,
                apps_domain,
                &user.id,
                event_sub,
                now_secs,
            )
            .await?;
        }
        // `incomplete`, `incomplete_expired`, `paused` and anything new:
        // recorded above, no plan change.
        _ => {}
    }
    Ok(Transition {
        account_id: Some(user.id),
        stopped,
    })
}

async fn apply_subscription_deleted(
    conn: &mut sqlx::SqliteConnection,
    pending: &mut PendingEffects,
    apps_domain: &str,
    object: &serde_json::Value,
    now_secs: i64,
) -> anyhow::Result<Transition> {
    let id = object_str(object, "id").unwrap_or_default();
    let customer = object.get("customer").and_then(str_or_id);
    let user = match customer {
        Some(customer) => user_by_customer(&mut *conn, customer).await?,
        None => None,
    };
    let user = match user {
        Some(user) => Some(user),
        None => {
            if id.is_empty() {
                None
            } else {
                user_by_subscription(&mut *conn, id).await?
            }
        }
    };
    let Some(user) = user else {
        return Ok(Transition::kept(None));
    };
    let event_sub = if id.is_empty() { None } else { Some(id) };
    let stopped = plan_downgrade(
        &mut *conn,
        pending,
        apps_domain,
        &user.id,
        event_sub,
        now_secs,
    )
    .await?;
    Ok(Transition {
        account_id: Some(user.id),
        stopped,
    })
}

async fn apply_invoice_paid(
    conn: &mut sqlx::SqliteConnection,
    object: &serde_json::Value,
    now_secs: i64,
) -> anyhow::Result<Transition> {
    let customer = object.get("customer").and_then(str_or_id);
    let subscription = invoice_subscription(object);
    // O-5: a one-off invoice has no subscription to end it, so it must
    // never make Pro — ignore it even for a known customer.
    if subscription.is_none() {
        let user = match customer {
            Some(customer) => user_by_customer(&mut *conn, customer).await?,
            None => None,
        };
        return Ok(Transition::kept(user.map(|user| user.id)));
    }
    let user = match customer {
        Some(customer) => user_by_customer(&mut *conn, customer).await?,
        None => None,
    };
    let user = match user {
        Some(user) => Some(user),
        None => match subscription {
            Some(subscription) => user_by_subscription(&mut *conn, subscription).await?,
            None => None,
        },
    };
    let Some(user) = user else {
        return Ok(Transition::kept(None));
    };
    // L-42: a banned account is never promoted — the event stays recorded,
    // but the plan row is untouched. A stale downgrade stamp is cleared so
    // the parked apps keep the operator stop text.
    if user.banned_now(now_secs) {
        clear_downgrade_stamps(&mut *conn, &user.id).await?;
        return Ok(Transition::kept(Some(user.id)));
    }
    if upgrade_is_stale(&user, subscription) {
        return Ok(Transition::kept(Some(user.id)));
    }
    set_pro(&mut *conn, &user.id, customer, subscription).await?;
    Ok(Transition::kept(Some(user.id)))
}

async fn apply_payment_failed(
    conn: &mut sqlx::SqliteConnection,
    pending: &mut PendingEffects,
    object: &serde_json::Value,
    now_secs: i64,
) -> anyhow::Result<Transition> {
    let customer = object.get("customer").and_then(str_or_id);
    let subscription = invoice_subscription(object);
    // O-5, same as `invoice.paid`: a one-off failure must not start grace.
    if subscription.is_none() {
        let user = match customer {
            Some(customer) => user_by_customer(&mut *conn, customer).await?,
            None => None,
        };
        return Ok(Transition::kept(user.map(|user| user.id)));
    }
    let user = match customer {
        Some(customer) => user_by_customer(&mut *conn, customer).await?,
        None => None,
    };
    let user = match user {
        Some(user) => Some(user),
        None => match subscription {
            Some(subscription) => user_by_subscription(&mut *conn, subscription).await?,
            None => None,
        },
    };
    let Some(user) = user else {
        return Ok(Transition::kept(None));
    };
    // L-42: a banned account never enters grace (and gets no dunning mail)
    // — the event stays recorded, but the plan row is untouched. A stale
    // downgrade stamp is cleared so the parked apps keep the operator stop
    // text.
    if user.banned_now(now_secs) {
        clear_downgrade_stamps(&mut *conn, &user.id).await?;
        return Ok(Transition::kept(Some(user.id)));
    }
    if upgrade_is_stale(&user, subscription) {
        return Ok(Transition::kept(Some(user.id)));
    }
    let grace = match user.grace_until {
        Some(existing) => existing,
        None => now_secs + GRACE_SECS,
    };
    sqlx::query(
        "UPDATE user SET plan = 'pro', planStatus = 'past_due', \
         stripeCustomerId = COALESCE(?2, stripeCustomerId), \
         stripeSubscriptionId = COALESCE(?3, stripeSubscriptionId), \
         graceUntil = ?4 WHERE id = ?1",
    )
    .bind(&user.id)
    .bind(customer)
    .bind(subscription)
    .bind(grace)
    .execute(&mut *conn)
    .await?;
    // The mail goes out after the commit (see `PendingEffects`).
    pending.past_due_mail = Some((user.id.clone(), user.email.clone()));
    Ok(Transition::kept(Some(user.id)))
}

/// Downgrade to Free (spec §3): custom hostnames go and public apps go
/// back to unlisted on every owned app, the two oldest apps stay live and
/// the rest stop, stamped with the downgrade date for the 30-day
/// retention. The subscription link clears, the customer id stays for
/// resubscribe and the portal. `expected_sub` guards against a stale
/// event clobbering a newer subscription: skip when the row names a
/// different subscription. Owns its transaction and runs the Cloudflare
/// deletes and edge purges after the commit; the webhook path calls
/// `plan_downgrade` inside the event transaction instead. Returns the
/// stopped slugs so the caller can stop their fleets.
pub async fn downgrade_account(
    ctx: &WebhookCtx<'_>,
    account_id: &str,
    expected_sub: Option<&str>,
    now_secs: i64,
) -> anyhow::Result<Vec<String>> {
    let mut tx = ctx.pool.begin().await?;
    let mut pending = PendingEffects::default();
    let stopped = plan_downgrade(
        &mut tx,
        &mut pending,
        &ctx.apps_domain,
        account_id,
        expected_sub,
        now_secs,
    )
    .await?;
    tx.commit().await?;
    pending
        .run_after_commit(
            ctx.saas.as_ref(),
            ctx.purge.as_ref(),
            ctx.sender,
            ctx.billing,
            now_secs,
        )
        .await;
    // The owner is free now: reinstall so their uids move rate class at
    // once (best-effort; the sweep tick is the backstop).
    ctx.egress.refresh(ctx.pool).await;
    Ok(stopped)
}

/// The database half of a downgrade: every row change lands in the
/// caller's transaction and every outside call is collected into
/// `pending` for after the commit. See `apply_event` for why the split
/// matters (a failed apply must leave no event row and run nothing).
async fn plan_downgrade(
    conn: &mut sqlx::SqliteConnection,
    pending: &mut PendingEffects,
    apps_domain: &str,
    account_id: &str,
    expected_sub: Option<&str>,
    now_secs: i64,
) -> anyhow::Result<Vec<String>> {
    // O-5: the downgrade belongs to the subscription the row names. A
    // foreign subscription's change — including a delete for an account
    // whose row names no subscription at all — must never touch the
    // account: skip unless the stored id equals the event's.
    if let Some(expected) = expected_sub {
        let current: Option<Option<String>> =
            sqlx::query_scalar("SELECT stripeSubscriptionId FROM user WHERE id = ?1")
                .bind(account_id)
                .fetch_optional(&mut *conn)
                .await?;
        if current.flatten().as_deref() != Some(expected) {
            return Ok(Vec::new());
        }
    }
    sqlx::query(
        // The ended subscription id stays on the row: late events for it are
        // recognized as stale instead of re-promoting the account.
        "UPDATE user SET plan = 'free', planStatus = 'canceled', graceUntil = NULL \
         WHERE id = ?1",
    )
    .bind(account_id)
    .execute(&mut *conn)
    .await?;
    // The row half of `downgrade::strip_pro_extras`: drop every custom
    // hostname row and unlist every public app now; the SaaS deletes and
    // edge purges run after the commit from `pending`.
    #[derive(sqlx::FromRow)]
    struct ProApp {
        id: String,
        slug: String,
        visibility: String,
        platform: String,
    }
    #[derive(sqlx::FromRow)]
    struct StoredDomain {
        hostname: String,
        cf_custom_hostname_id: Option<String>,
    }
    // Oldest-first by creation time; `id` is a random UUID, so same-
    // millisecond apps tie on both — `rowid` breaks the tie by insertion
    // order, keeping the kept/stopped split stable.
    let apps: Vec<ProApp> = sqlx::query_as(
        "SELECT id, slug, visibility, platform FROM app WHERE owner_id = ?1 ORDER BY created_at ASC, id ASC, rowid ASC",
    )
    .bind(account_id)
    .fetch_all(&mut *conn)
    .await?;
    for app in &apps {
        let domains: Vec<StoredDomain> = sqlx::query_as(
            "SELECT hostname, cf_custom_hostname_id FROM app_domain WHERE app_id = ?1",
        )
        .bind(&app.id)
        .fetch_all(&mut *conn)
        .await?;
        for domain in &domains {
            // A hosted app's claims live in Noite; its local table is empty.
            // Never reach Cloudflare for a hosted row.
            if app.platform == "native" {
                if let Some(cf_id) = domain.cf_custom_hostname_id.as_deref() {
                    pending
                        .cf_deletes
                        .push((cf_id.to_string(), domain.hostname.clone()));
                }
                pending.purges.push(domain.hostname.clone());
            }
            sqlx::query("DELETE FROM app_domain WHERE hostname = ?1")
                .bind(&domain.hostname)
                .execute(&mut *conn)
                .await?;
        }
        if app.visibility == crate::apps::Visibility::Public.as_str() {
            // `unlisted` is never gated, so the plan argument is inert.
            sqlx::query("UPDATE app SET visibility = 'unlisted' WHERE id = ?1")
                .bind(&app.id)
                .execute(&mut *conn)
                .await?;
            if app.platform == "native" {
                pending.purges.push(format!("{}.{}", app.slug, apps_domain));
            }
        }
    }
    #[derive(sqlx::FromRow)]
    struct AppRow {
        id: String,
        slug: String,
        desired_state: String,
        platform: String,
    }
    let apps: Vec<AppRow> = sqlx::query_as(
        "SELECT id, slug, desired_state, platform FROM app WHERE owner_id = ?1 ORDER BY created_at ASC, id ASC, rowid ASC",
    )
    .bind(account_id)
    .fetch_all(&mut *conn)
    .await?;
    // The two kept oldest apps leave retention: previously stamped apps that
    // are now kept (the rest were stopped) have their purge canceled. Free
    // allows 2 apps (spec §3, owner-set 2026-10-26). Either way the
    // inactivity clock (spec §7.8, Q3) restarts at the downgrade: the owner
    // was exempt while Pro, so "no activity" on the row must not read as
    // months of Free silence.
    let now_ms = now_secs * 1000;
    for kept in apps.iter().take(2) {
        sqlx::query(
            "UPDATE app SET downgraded_stopped_at = NULL, \
             downgrade_purge_warned_at = NULL, last_activity_at = ?1 \
             WHERE id = ?2",
        )
        .bind(now_ms)
        .bind(&kept.id)
        .execute(&mut *conn)
        .await?;
    }
    let mut stopped = Vec::new();
    for app in apps.iter().skip(2) {
        // Only a running app becomes a downgrade stop. The CASE reads the
        // pre-update row, so an operator stop (a ban: `stopped` with no
        // stamp) keeps its NULL stamp — operator page, no plan restart,
        // no day-30 purge — and an app already stamped keeps its stamp.
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', \
             downgraded_stopped_at = CASE WHEN desired_state = 'running' THEN ?1 \
                                          ELSE downgraded_stopped_at END, \
             downgrade_purge_warned_at = CASE WHEN desired_state = 'running' THEN NULL \
                                              ELSE downgrade_purge_warned_at END, \
             last_activity_at = ?2 WHERE id = ?3",
        )
        .bind(now_secs)
        .bind(now_ms)
        .bind(&app.id)
        .execute(&mut *conn)
        .await?;
        if app.desired_state != "running" {
            continue;
        }
        // The stopped page is `no-store`, but the edge may still hold the
        // app's cached content: purge its host (a public app's host was
        // already queued above; keep one per host).
        let host = format!("{}.{}", app.slug, apps_domain);
        if app.platform == "native" && !pending.purges.contains(&host) {
            pending.purges.push(host);
        }
        // Only a native app has a local fleet to stop. A hosted app's state
        // is pushed by the hosted policy reconcile below.
        if app.platform == "native" {
            stopped.push(app.slug.clone());
        }
    }
    crate::platform::policy::mark_owner(&mut *conn, account_id, true, now_ms).await?;
    Ok(stopped)
}

/// One grace-sweep pass (called hourly): day-5 reminders inside the
/// one-hour window, downgrades at expiry. Returns `(reminded, downgraded)`.
pub async fn run_grace_sweep(
    billing: &BillingState,
    pool: &SqlitePool,
    sender: &EmailSender,
    egress: &crate::fleet::egress::EgressFirewall,
    delete_cfg: &crate::apps::delete::DeleteConfig,
    now_secs: i64,
) -> anyhow::Result<(usize, usize)> {
    if !billing.enabled() {
        return Ok((0, 0));
    }
    #[derive(sqlx::FromRow)]
    struct Row {
        id: String,
        email: String,
        #[sqlx(rename = "graceUntil")]
        grace_until: Option<i64>,
    }
    let users: Vec<Row> = sqlx::query_as(
        "SELECT id, email, graceUntil FROM user \
         WHERE plan = 'pro' AND planStatus = 'past_due' AND graceUntil IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    let mut reminded = 0;
    let mut downgraded = 0;
    for user in users {
        let Some(grace_until) = user.grace_until else {
            continue;
        };
        let remaining = grace_until - now_secs;
        if remaining <= 0 {
            let ctx = WebhookCtx {
                pool,
                sender,
                billing,
                saas: crate::cloudflare::CustomHostnames::from_purge(
                    delete_cfg.cache_purge.as_ref(),
                ),
                purge: delete_cfg.cache_purge.clone(),
                apps_domain: delete_cfg.apps_domain.clone(),
                egress: egress.clone(),
            };
            downgrade_account(&ctx, &user.id, None, now_secs).await?;
            downgraded += 1;
            let upgrade = billing.upgrade_url(&user.id, now_secs);
            let text = format!(
                "Your Outer Pro grace period ended and your account is back on Free: every app but your two oldest stopped, and Pro features paused. An app access gate stays on until you turn it off. Your code and data are kept. Resubscribe anytime: {upgrade}"
            );
            if let Err(err) = sender
                .send_text(&user.email, "Outer Pro ended — you're on Free", &text)
                .await
            {
                tracing::warn!(account = %user.id, "downgrade email failed: {err:#}");
            }
        } else if remaining > REMINDER_LOW_SECS && remaining <= REMINDER_HIGH_SECS {
            let portal = billing.portal_link_url(&user.id, now_secs);
            let text = format!(
                "Your Outer Pro payment is still failing — 2 days left before your account returns to Free. Update payment details: {portal}"
            );
            if let Err(err) = sender
                .send_text(&user.email, "Outer Pro ends in 2 days", &text)
                .await
            {
                tracing::warn!(account = %user.id, "past-due day-5 email failed: {err:#}");
            } else {
                reminded += 1;
            }
        }
    }
    Ok((reminded, downgraded))
}

/// The hourly past-due sweep, plus the downgrade-retention pass (day-23
/// warnings, day-30 purges through the shared `delete_app` path). A missed
/// tick only delays mail and the downgrade; the next tick catches up.
pub fn spawn_grace_sweep(
    billing: BillingState,
    pool: SqlitePool,
    sender: EmailSender,
    egress: crate::fleet::egress::EgressFirewall,
    retention: RetentionDeps,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(std::time::Duration::from_secs(3600));
        // The first tick fires immediately: `interval` is constructed
        // `MissedTickBehavior::Burst` by default, so a restart catches up.
        loop {
            timer.tick().await;
            let now_secs = chrono::Utc::now().timestamp();
            match run_grace_sweep(
                &billing,
                &pool,
                &sender,
                &egress,
                &retention.delete_cfg,
                now_secs,
            )
            .await
            {
                Ok((0, 0)) => {}
                Ok((reminded, downgraded)) => {
                    tracing::info!(
                        reminded,
                        downgraded,
                        "billing grace sweep: reminders and downgrades"
                    );
                }
                Err(err) => tracing::warn!("billing grace sweep failed: {err:#}"),
            }
            match downgrade::run_downgrade_retention(&pool, &sender, &billing, &retention, now_secs)
                .await
            {
                Ok((0, 0)) => {}
                Ok((warned, purged)) => {
                    tracing::info!(
                        warned,
                        purged,
                        "billing retention sweep: downgrade warnings and purges"
                    );
                }
                Err(err) => tracing::warn!("billing retention sweep failed: {err:#}"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::stripe::sign_test_header;
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    const NOW: i64 = 1_700_000_000;

    async fn pool() -> SqlitePool {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("billing.sqlite"))
            .await
            .unwrap();
        std::mem::forget(dir);
        pool
    }

    async fn seed_user(pool: &SqlitePool, id: &str, email: &str) {
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES (?1, ?2, 0, 0, 0)",
        )
        .bind(id)
        .bind(email)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_app(pool: &SqlitePool, id: &str, slug: &str, owner: &str, created_at: i64) {
        // Ports, like `create_app` assigns: `delete_app` needs them.
        let port: i64 = 20000 + (created_at % 1000);
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
             last_activity_at, created_at) \
             VALUES (?1, ?2, ?3, abs(random()) % 100000 + 300000, ?4, ?4 + 1, 0, ?5)",
        )
        .bind(id)
        .bind(slug)
        .bind(owner)
        .bind(port)
        .bind(created_at)
        .execute(pool)
        .await
        .unwrap();
    }

    fn capture() -> (EmailSender, Arc<Mutex<HashMap<String, String>>>) {
        let codes = Arc::new(Mutex::new(HashMap::new()));
        (
            EmailSender::Capture {
                codes: codes.clone(),
            },
            codes,
        )
    }

    fn enabled_billing() -> BillingState {
        BillingState::Enabled {
            client: stripe::StripeClient::new(
                "sk_test_1".to_string(),
                "price_pro".to_string(),
                Some("launch50".to_string()),
            )
            .unwrap(),
            webhook_secret: "whsec_test".to_string(),
            platform_base: "https://outer.now".to_string(),
            sign_key: b"test-sign-key".to_vec(),
        }
    }

    fn ctx<'a>(
        pool: &'a SqlitePool,
        sender: &'a EmailSender,
        billing: &'a BillingState,
    ) -> WebhookCtx<'a> {
        WebhookCtx {
            pool,
            sender,
            billing,
            saas: None,
            purge: None,
            apps_domain: "outer.now".to_string(),
            egress: crate::fleet::egress::EgressFirewall::disabled(),
        }
    }

    fn test_delete_cfg(data_dir: std::path::PathBuf) -> crate::apps::delete::DeleteConfig {
        crate::apps::delete::DeleteConfig {
            data_dir,
            cgroups: None,
            apps_domain: "outer.now".to_string(),
            cache_purge: None,
        }
    }

    async fn plan_of(pool: &SqlitePool, id: &str) -> (String, Option<String>, Option<i64>) {
        sqlx::query_as::<_, (String, Option<String>, Option<i64>)>(
            "SELECT plan, planStatus, graceUntil FROM user WHERE id = ?1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn apply(
        pool: &SqlitePool,
        sender: &EmailSender,
        billing: &BillingState,
        id: &str,
        kind: &str,
        object: serde_json::Value,
    ) -> ApplyOutcome {
        apply_event(
            &ctx(pool, sender, billing),
            id,
            kind,
            &object,
            None,
            None,
            NOW,
        )
        .await
        .unwrap()
    }

    /// A `checkout.session.completed` delivery with its refetched subscription.
    async fn apply_checkout(
        pool: &SqlitePool,
        sender: &EmailSender,
        billing: &BillingState,
        id: &str,
        session: serde_json::Value,
        subscription: serde_json::Value,
    ) -> ApplyOutcome {
        apply_event(
            &ctx(pool, sender, billing),
            id,
            "checkout.session.completed",
            &session,
            Some(&subscription),
            None,
            NOW,
        )
        .await
        .unwrap()
    }

    /// The refetched subscription shape the price gate reads (retrieve docs:
    /// <https://docs.stripe.com/api/subscriptions/retrieve>).
    fn pro_subscription(sub_id: &str, price: &str) -> serde_json::Value {
        serde_json::json!({
            "id": sub_id, "customer": "cus_1", "status": "active",
            "items": {"data": [{"price": {"id": price}}]},
        })
    }

    /// A checkout session the way Stripe delivers it (docs:
    /// <https://docs.stripe.com/api/checkout/sessions/object>).
    fn checkout_session(
        account: Option<&str>,
        mode: &str,
        payment_status: &str,
        subscription: Option<&str>,
    ) -> serde_json::Value {
        let mut session = serde_json::json!({
            "id": "cs_1", "mode": mode, "payment_status": payment_status,
            "customer": "cus_1", "subscription": subscription,
            "metadata": {},
        });
        if let Some(account) = account {
            session["client_reference_id"] = serde_json::Value::String(account.to_string());
            session["metadata"] = serde_json::json!({"account_id": account});
        }
        session
    }

    #[tokio::test]
    async fn checkout_completed_promotes_by_client_reference() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        let session = checkout_session(Some("a1"), "subscription", "paid", Some("sub_1"));
        let outcome = apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_1",
            session,
            pro_subscription("sub_1", "price_pro"),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied {
                account_id: Some(_),
                ..
            }
        ));
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("pro".to_string(), Some("active".to_string()), None)
        );
        let (customer, sub): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT stripeCustomerId, stripeSubscriptionId FROM user WHERE id = 'a1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(customer.as_deref(), Some("cus_1"));
        assert_eq!(sub.as_deref(), Some("sub_1"));
    }

    #[tokio::test]
    async fn checkout_completed_without_reference_is_ignored() {
        // O-5: no Outer reference — a foreign session naming our customer
        // (or email). Recorded, no plan change.
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query("UPDATE user SET stripeCustomerId = 'cus_1' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        let mut session = checkout_session(None, "subscription", "paid", Some("sub_9"));
        session["customer_email"] = serde_json::Value::String("a@example.com".to_string());
        let outcome = apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_2",
            session,
            pro_subscription("sub_9", "price_pro"),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied {
                account_id: None,
                ..
            }
        ));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
        assert_eq!(sub_of(&pool, "a1").await, None);
    }

    /// O-5: a one-time payment (`mode == "payment"`) has no subscription
    /// to end it, so it must never make Pro.
    #[tokio::test]
    async fn checkout_payment_mode_is_ignored() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        let session = checkout_session(Some("a1"), "payment", "paid", None);
        let outcome = apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_pay",
            session,
            pro_subscription("sub_1", "price_pro"),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied {
                account_id: None,
                ..
            }
        ));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
    }

    /// O-5: a foreign price (another product) fails the check: no Pro,
    /// no stored id.
    #[tokio::test]
    async fn checkout_foreign_price_is_ignored() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        let session = checkout_session(Some("a1"), "subscription", "paid", Some("sub_9"));
        let outcome = apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_foreign",
            session,
            pro_subscription("sub_9", "price_other"),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied {
                account_id: None,
                ..
            }
        ));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
        assert_eq!(sub_of(&pool, "a1").await, None);
    }

    /// O-5: an unpaid session (card declined) must not make Pro; the
    /// `past_due`/`invoice.payment_failed` paths own grace.
    #[tokio::test]
    async fn checkout_unpaid_is_ignored() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        let session = checkout_session(Some("a1"), "subscription", "unpaid", Some("sub_1"));
        let outcome = apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_unpaid",
            session,
            pro_subscription("sub_1", "price_pro"),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied {
                account_id: None,
                ..
            }
        ));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
    }

    /// O-5: `metadata.account_id` alone resolves the account.
    #[tokio::test]
    async fn checkout_completed_promotes_by_metadata() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        let mut session = checkout_session(Some("a1"), "subscription", "paid", Some("sub_1"));
        session
            .as_object_mut()
            .unwrap()
            .remove("client_reference_id");
        let outcome = apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_meta",
            session,
            pro_subscription("sub_1", "price_pro"),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied {
                account_id: Some(_),
                ..
            }
        ));
        assert_eq!(plan_of(&pool, "a1").await.0, "pro");
    }

    /// O-5: a 100%-off coupon reports `no_payment_required` for the $0
    /// first invoice; the subscription is still real and price-checked.
    #[tokio::test]
    async fn checkout_no_payment_required_promotes() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        let session = checkout_session(
            Some("a1"),
            "subscription",
            "no_payment_required",
            Some("sub_1"),
        );
        apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_coupon",
            session,
            pro_subscription("sub_1", "price_pro"),
        )
        .await;
        assert_eq!(plan_of(&pool, "a1").await.0, "pro");
        assert_eq!(sub_of(&pool, "a1").await.as_deref(), Some("sub_1"));
    }

    /// O-5: a foreign `active` on a known customer changes nothing — no
    /// Pro, no stored-id overwrite.
    #[tokio::test]
    async fn foreign_active_subscription_is_ignored() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query("UPDATE user SET stripeCustomerId = 'cus_1' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_foreign_active",
            "customer.subscription.updated",
            pro_subscription("sub_foreign", "price_other"),
        )
        .await;
        assert!(matches!(outcome, ApplyOutcome::Applied { .. }));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
        assert_eq!(sub_of(&pool, "a1").await, None);
    }

    /// O-5: a foreign `deleted` never downgrades — even with no stored id.
    #[tokio::test]
    async fn foreign_deleted_without_stored_subscription_downgrades_nothing() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query("UPDATE user SET stripeCustomerId = 'cus_1' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        seed_app(&pool, "app1", "one", "a1", 1).await;
        seed_app(&pool, "app2", "two", "a1", 2).await;
        seed_app(&pool, "app3", "three", "a1", 3).await;
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_foreign_deleted",
            "customer.subscription.deleted",
            serde_json::json!({"id": "sub_foreign", "customer": "cus_1"}),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied { stopped, .. } if stopped.is_empty()
        ));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
        let running: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app WHERE desired_state = 'running'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(running, 3, "no app stops on a foreign delete");
    }

    /// O-5: a one-off (non-subscription) invoice has no subscription to end
    /// it, so neither `paid` nor `payment_failed` may move the plan.
    #[tokio::test]
    async fn one_off_invoices_are_ignored() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query("UPDATE user SET stripeCustomerId = 'cus_1' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        for (id, kind) in [
            ("evt_oneoff_paid", "invoice.paid"),
            ("evt_oneoff_failed", "invoice.payment_failed"),
        ] {
            let outcome = apply(
                &pool,
                &sender,
                &billing,
                id,
                kind,
                serde_json::json!({"id": "in_9", "customer": "cus_1"}),
            )
            .await;
            assert!(matches!(outcome, ApplyOutcome::Applied { .. }), "{kind}");
        }
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
        assert_eq!(sub_of(&pool, "a1").await, None);
    }

    /// O-5 §3: Outer's card-only checkout never produces delayed-payment
    /// outcomes. They are recorded and ignored like any unknown type.
    #[tokio::test]
    async fn async_payment_events_are_ignored() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        for (id, kind) in [
            ("evt_async_ok", "checkout.session.async_payment_succeeded"),
            ("evt_async_fail", "checkout.session.async_payment_failed"),
        ] {
            let outcome = apply(
                &pool,
                &sender,
                &billing,
                id,
                kind,
                checkout_session(Some("a1"), "subscription", "paid", Some("sub_1")),
            )
            .await;
            assert!(
                matches!(
                    outcome,
                    ApplyOutcome::Applied {
                        account_id: None,
                        ..
                    }
                ),
                "{kind}"
            );
        }
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
    }

    #[tokio::test]
    async fn repeat_delivery_is_idempotent() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_app(&pool, "app1", "old", "a1", 1).await;
        seed_app(&pool, "app2", "mid", "a1", 2).await;
        seed_app(&pool, "app3", "new", "a1", 3).await;
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        let first = apply(
            &pool,
            &sender,
            &billing,
            "evt_9",
            "customer.subscription.deleted",
            object.clone(),
        )
        .await;
        let ApplyOutcome::Applied { stopped, .. } = first else {
            panic!("expected applied, got {first:?}");
        };
        // Two oldest (`old`, `mid`) stay live, `new` stops.
        assert_eq!(stopped, vec!["new".to_string()]);
        let state: String = sqlx::query_scalar("SELECT desired_state FROM app WHERE id = 'app3'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "stopped");
        let second = apply(
            &pool,
            &sender,
            &billing,
            "evt_9",
            "customer.subscription.deleted",
            object,
        )
        .await;
        assert_eq!(second, ApplyOutcome::Duplicate);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_9'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn stale_deleted_does_not_clobber_a_new_subscription() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', \
             stripeCustomerId = 'cus_1', stripeSubscriptionId = 'sub_2' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        apply(
            &pool,
            &sender,
            &billing,
            "evt_8",
            "customer.subscription.deleted",
            object,
        )
        .await;
        // Still Pro on the new subscription.
        assert_eq!(plan_of(&pool, "a1").await.0, "pro");
    }

    async fn sub_of(pool: &SqlitePool, id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT stripeSubscriptionId FROM user WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[test]
    fn debug_redacts_billing_secrets() {
        let billing = enabled_billing();
        let shown = format!("{billing:?}");
        for secret in ["sk_test_1", "whsec_test", "test-sign-key"] {
            assert!(!shown.contains(secret), "leaked {secret}: {shown}");
        }
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(shown.contains("https://outer.now"), "{shown}");
    }

    #[tokio::test]
    async fn failed_apply_records_nothing_and_retry_applies() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_app(&pool, "app1", "old", "a1", 1).await;
        seed_app(&pool, "app2", "new", "a1", 2).await;
        // Sabotage the plan write: the old record-first code leaves the
        // event row behind, so the retry answers `Duplicate` and the
        // account stays Pro.
        sqlx::query(
            "CREATE TRIGGER billing_no_user_update BEFORE UPDATE ON user \
             BEGIN SELECT RAISE(ABORT, 'billing-test'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        let failed = apply_event(
            &ctx(&pool, &sender, &billing),
            "evt_31",
            "customer.subscription.deleted",
            &object,
            None,
            None,
            NOW,
        )
        .await;
        assert!(failed.is_err(), "expected the sabotaged apply to fail");
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_31'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0, "a failed apply must leave no event row");
        sqlx::query("DROP TRIGGER billing_no_user_update")
            .execute(&pool)
            .await
            .unwrap();
        // Stripe's retry re-applies the whole transition instead of
        // hitting `Duplicate`.
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_31",
            "customer.subscription.deleted",
            object,
        )
        .await;
        assert!(matches!(outcome, ApplyOutcome::Applied { stopped, .. } if stopped.is_empty()));
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("free".to_string(), Some("canceled".to_string()), None)
        );
    }

    #[tokio::test]
    async fn concurrent_duplicate_deliveries_apply_once() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_app(&pool, "app1", "old", "a1", 1).await;
        seed_app(&pool, "app2", "new", "a1", 2).await;
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        let (first, second) = tokio::join!(
            apply(
                &pool,
                &sender,
                &billing,
                "evt_32",
                "customer.subscription.deleted",
                object.clone()
            ),
            apply(
                &pool,
                &sender,
                &billing,
                "evt_32",
                "customer.subscription.deleted",
                object
            )
        );
        let mut applied = 0;
        let mut duplicates = 0;
        for outcome in [first, second] {
            match outcome {
                ApplyOutcome::Applied { stopped, .. } => {
                    applied += 1;
                    assert!(stopped.is_empty(), "two apps fit the Free allowance");
                }
                ApplyOutcome::Duplicate => duplicates += 1,
            }
        }
        assert_eq!((applied, duplicates), (1, 1));
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = 'evt_32'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 1);
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
    }

    async fn canceled_then_resubscribed(
        pool: &SqlitePool,
        sender: &EmailSender,
        billing: &BillingState,
    ) {
        seed_user(pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(pool)
        .await
        .unwrap();
        apply(
            pool,
            sender,
            billing,
            "evt_40",
            "customer.subscription.deleted",
            serde_json::json!({"id": "sub_1", "customer": "cus_1"}),
        )
        .await;
        assert_eq!(plan_of(pool, "a1").await.0, "free");
        // A genuine resubscribe mints a new subscription through checkout.
        apply_checkout(
            pool,
            sender,
            billing,
            "evt_41",
            checkout_session(Some("a1"), "subscription", "paid", Some("sub_2")),
            pro_subscription("sub_2", "price_pro"),
        )
        .await;
        assert_eq!(plan_of(pool, "a1").await.0, "pro");
        assert_eq!(sub_of(pool, "a1").await.as_deref(), Some("sub_2"));
    }

    #[tokio::test]
    async fn resubscribe_upgrades_again() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        canceled_then_resubscribed(&pool, &sender, &billing).await;
    }

    #[tokio::test]
    async fn stale_active_after_resubscribe_does_not_clobber() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        canceled_then_resubscribed(&pool, &sender, &billing).await;
        // The delayed `active` for the deleted subscription must not
        // demote the account back onto the old subscription id.
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_42",
            "customer.subscription.updated",
            // Outer's price: the price gate passes and the staleness guard
            // below is what blocks the demotion.
            pro_subscription("sub_1", "price_pro"),
        )
        .await;
        assert!(matches!(outcome, ApplyOutcome::Applied { .. }));
        assert_eq!(plan_of(&pool, "a1").await.0, "pro");
        assert_eq!(sub_of(&pool, "a1").await.as_deref(), Some("sub_2"));
    }

    #[tokio::test]
    async fn late_upgrade_events_for_the_ended_subscription_stay_free() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        apply(
            &pool,
            &sender,
            &billing,
            "evt_50",
            "customer.subscription.deleted",
            serde_json::json!({"id": "sub_1", "customer": "cus_1"}),
        )
        .await;
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
        // Stripe may redeliver earlier events out of order after the delete.
        for (id, kind, object) in [
            (
                "evt_51",
                "customer.subscription.updated",
                // Outer's price: the price gate passes and the ended-account
                // staleness guard below is what blocks the re-promotion.
                pro_subscription("sub_1", "price_pro"),
            ),
            (
                "evt_52",
                "invoice.paid",
                serde_json::json!({"id": "in_1", "customer": "cus_1", "subscription": "sub_1"}),
            ),
            (
                "evt_53",
                "invoice.paid",
                // The pinned API version's real shape: no top-level
                // `subscription`, it sits under `parent`.
                serde_json::json!({
                    "id": "in_2", "customer": "cus_1", "subscription": null,
                    "parent": {"type": "subscription_details",
                               "subscription_details": {"subscription": "sub_1"}},
                }),
            ),
        ] {
            apply(&pool, &sender, &billing, id, kind, object).await;
            assert_eq!(plan_of(&pool, "a1").await.0, "free", "{kind} re-promoted");
        }
    }

    #[tokio::test]
    async fn stale_invoice_paid_after_resubscribe_does_not_clobber() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        canceled_then_resubscribed(&pool, &sender, &billing).await;
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_43",
            "invoice.paid",
            serde_json::json!({"id": "in_9", "customer": "cus_1", "subscription": "sub_1"}),
        )
        .await;
        assert!(matches!(outcome, ApplyOutcome::Applied { .. }));
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("pro".to_string(), Some("active".to_string()), None)
        );
        assert_eq!(sub_of(&pool, "a1").await.as_deref(), Some("sub_2"));
    }

    #[tokio::test]
    async fn past_due_starts_grace_and_repeats_keep_it() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query("UPDATE user SET stripeCustomerId = 'cus_1' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        let mut object = pro_subscription("sub_1", "price_pro");
        object["status"] = serde_json::Value::String("past_due".to_string());
        apply(
            &pool,
            &sender,
            &billing,
            "evt_3",
            "customer.subscription.updated",
            object.clone(),
        )
        .await;
        assert_eq!(
            plan_of(&pool, "a1").await,
            (
                "pro".to_string(),
                Some("past_due".to_string()),
                Some(NOW + GRACE_SECS)
            )
        );
        // A repeat event for the same subscription does not extend the clock.
        sqlx::query("UPDATE user SET graceUntil = ?1 WHERE id = 'a1'")
            .bind(NOW + 100)
            .execute(&pool)
            .await
            .unwrap();
        apply(
            &pool,
            &sender,
            &billing,
            "evt_4",
            "customer.subscription.updated",
            object,
        )
        .await;
        assert_eq!(plan_of(&pool, "a1").await.2, Some(NOW + 100));
    }

    #[tokio::test]
    async fn cancel_at_period_end_marks_but_keeps_pro() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let object = serde_json::json!({
            "id": "sub_1", "customer": "cus_1", "status": "canceled", "cancel_at_period_end": true,
        });
        apply(
            &pool,
            &sender,
            &billing,
            "evt_5",
            "customer.subscription.updated",
            object,
        )
        .await;
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("pro".to_string(), Some("canceled".to_string()), None)
        );
    }

    /// The shape Stripe really sends for a portal cancel: still `active`,
    /// flagged `cancel_at_period_end`. Pro stays and is marked as ending;
    /// undoing the cancel in the portal brings back plain `active`.
    #[tokio::test]
    async fn portal_cancel_marks_ending_and_undo_restores_active() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, flag, expected) in [("evt_6", true, "canceled"), ("evt_7", false, "active")] {
            let mut object = pro_subscription("sub_1", "price_pro");
            object["cancel_at_period_end"] = serde_json::Value::Bool(flag);
            apply(
                &pool,
                &sender,
                &billing,
                id,
                "customer.subscription.updated",
                object,
            )
            .await;
            assert_eq!(
                plan_of(&pool, "a1").await,
                ("pro".to_string(), Some(expected.to_string()), None),
                "cancel_at_period_end = {flag}"
            );
        }
    }

    #[tokio::test]
    async fn invoice_paid_restores_active_and_clears_grace() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'past_due', graceUntil = ?1, \
             stripeCustomerId = 'cus_1' WHERE id = 'a1'",
        )
        .bind(NOW + 10)
        .execute(&pool)
        .await
        .unwrap();
        let object =
            serde_json::json!({"id": "in_1", "customer": "cus_1", "subscription": "sub_1"});
        apply(&pool, &sender, &billing, "evt_6", "invoice.paid", object).await;
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("pro".to_string(), Some("active".to_string()), None)
        );
    }

    #[tokio::test]
    async fn payment_failed_starts_grace_and_mails_day_zero() {
        let pool = pool().await;
        let (sender, captured) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query("UPDATE user SET stripeCustomerId = 'cus_1' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        let object =
            serde_json::json!({"id": "in_2", "customer": "cus_1", "subscription": "sub_7"});
        apply(
            &pool,
            &sender,
            &billing,
            "evt_7",
            "invoice.payment_failed",
            object,
        )
        .await;
        assert_eq!(
            plan_of(&pool, "a1").await,
            (
                "pro".to_string(),
                Some("past_due".to_string()),
                Some(NOW + GRACE_SECS)
            )
        );
        let mail = captured
            .lock()
            .unwrap()
            .get("a@example.com")
            .cloned()
            .unwrap();
        assert!(mail.contains("7 days"), "{mail}");
        assert!(
            mail.contains("https://outer.now/billing/portal?t="),
            "{mail}"
        );
        assert!(!mail.contains("/billing/checkout"), "{mail}");
    }

    #[tokio::test]
    async fn unpaid_downgrades_immediately() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'past_due', stripeSubscriptionId = 'sub_1' \
             WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_app(&pool, "app1", "solo", "a1", 1).await;
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "unpaid"});
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_10",
            "customer.subscription.updated",
            object,
        )
        .await;
        assert!(matches!(outcome, ApplyOutcome::Applied { stopped, .. } if stopped.is_empty()));
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("free".to_string(), Some("canceled".to_string()), None)
        );
    }

    #[tokio::test]
    async fn unknown_events_are_recorded_and_ignored() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_x",
            "customer.tax_id.created",
            serde_json::json!({}),
        )
        .await;
        assert!(matches!(
            outcome,
            ApplyOutcome::Applied {
                account_id: None,
                ..
            }
        ));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
    }

    #[tokio::test]
    async fn grace_sweep_reminds_once_then_downgrades() {
        let pool = pool().await;
        let (sender, captured) = capture();
        let billing = enabled_billing();
        let delete_cfg = test_delete_cfg(std::env::temp_dir());
        // Day-5 window: 47.5 h of grace left.
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'past_due', graceUntil = ?1 WHERE id = 'a1'",
        )
        .bind(NOW + 47 * 3600 + 1800)
        .execute(&pool)
        .await
        .unwrap();
        let (reminded, downgraded) = run_grace_sweep(
            &billing,
            &pool,
            &sender,
            &crate::fleet::egress::EgressFirewall::disabled(),
            &delete_cfg,
            NOW,
        )
        .await
        .unwrap();
        assert_eq!((reminded, downgraded), (1, 0));
        assert_eq!(plan_of(&pool, "a1").await.0, "pro");
        let mail = captured
            .lock()
            .unwrap()
            .get("a@example.com")
            .cloned()
            .unwrap();
        assert!(mail.contains("2 days"), "{mail}");
        assert!(mail.contains("/billing/portal?t="), "{mail}");
        assert!(!mail.contains("/billing/checkout"), "{mail}");
        // Past expiry the next tick downgrades.
        sqlx::query("UPDATE user SET graceUntil = ?1 WHERE id = 'a1'")
            .bind(NOW - 1)
            .execute(&pool)
            .await
            .unwrap();
        seed_app(&pool, "app1", "solo", "a1", 1).await;
        let (reminded, downgraded) = run_grace_sweep(
            &billing,
            &pool,
            &sender,
            &crate::fleet::egress::EgressFirewall::disabled(),
            &delete_cfg,
            NOW,
        )
        .await
        .unwrap();
        assert_eq!((reminded, downgraded), (0, 1));
        assert_eq!(plan_of(&pool, "a1").await.0, "free");
    }

    #[tokio::test]
    async fn grace_sweep_is_a_noop_when_disabled() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = BillingState::Disabled {
            platform_base: "https://outer.now".to_string(),
        };
        let delete_cfg = test_delete_cfg(std::env::temp_dir());
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query("UPDATE user SET plan = 'pro', planStatus = 'past_due', graceUntil = ?1 WHERE id = 'a1'")
        .bind(NOW - 1)
        .execute(&pool)
        .await
        .unwrap();
        let (reminded, downgraded) = run_grace_sweep(
            &billing,
            &pool,
            &sender,
            &crate::fleet::egress::EgressFirewall::disabled(),
            &delete_cfg,
            NOW,
        )
        .await
        .unwrap();
        assert_eq!((reminded, downgraded), (0, 0));
    }

    #[test]
    fn checkout_tokens_round_trip_and_expire() {
        let key = b"test-sign-key";
        let token = sign_checkout_token(key, "a1", NOW + CHECKOUT_TOKEN_SECS);
        assert_eq!(
            verify_checkout_token(key, &token, NOW),
            Some("a1".to_string())
        );
        // Tampered account does not verify.
        assert_eq!(
            verify_checkout_token(key, &token.replace("a1.", "a2."), NOW),
            None
        );
        // Expired tokens never verify.
        assert_eq!(
            verify_checkout_token(key, &token, NOW + CHECKOUT_TOKEN_SECS + 1),
            None
        );
    }

    #[test]
    fn portal_tokens_round_trip_expire_and_stay_domained() {
        let key = b"test-sign-key";
        let token = sign_portal_token(key, "a1", NOW + CHECKOUT_TOKEN_SECS);
        assert_eq!(
            verify_portal_token(key, &token, NOW),
            Some("a1".to_string())
        );
        // Expired tokens never verify.
        assert_eq!(
            verify_portal_token(key, &token, NOW + CHECKOUT_TOKEN_SECS + 1),
            None
        );
        // Domain separation: a checkout token is not a portal token.
        let checkout = sign_checkout_token(key, "a1", NOW + CHECKOUT_TOKEN_SECS);
        assert_eq!(verify_portal_token(key, &checkout, NOW), None);
        assert_eq!(verify_checkout_token(key, &token, NOW), None);
    }

    #[test]
    fn portal_link_points_at_the_portal_starter() {
        let enabled = enabled_billing();
        let url = enabled.portal_link_url("a1", NOW);
        assert!(
            url.starts_with("https://outer.now/billing/portal?t=a1."),
            "{url}"
        );
        assert_eq!(
            enabled.verify_portal_token(url.rsplit('=').next().unwrap_or(""), NOW),
            Some("a1".to_string())
        );
        let disabled = BillingState::Disabled {
            platform_base: "https://outer.now".to_string(),
        };
        assert_eq!(
            disabled.portal_link_url("a1", NOW),
            "https://outer.now/console"
        );
    }

    #[test]
    fn live_subscription_needs_pro_and_a_subscription() {
        assert!(has_live_subscription("pro", Some("sub_1")));
        assert!(!has_live_subscription("free", Some("sub_1")));
        assert!(!has_live_subscription("pro", None));
        assert!(!has_live_subscription("pro", Some("")));
        assert!(!has_live_subscription("free", None));
    }

    #[test]
    fn upgrade_url_points_at_checkout_or_console() {
        let enabled = enabled_billing();
        let url = enabled.upgrade_url("a1", NOW);
        assert!(
            url.starts_with("https://outer.now/billing/checkout?t=a1."),
            "{url}"
        );
        let disabled = BillingState::Disabled {
            platform_base: "https://outer.now".to_string(),
        };
        assert_eq!(disabled.upgrade_url("a1", NOW), "https://outer.now/console");
    }

    #[tokio::test]
    async fn forty_first_change_is_refused_with_the_plans_page() {
        use crate::mcp::tools::{change_limit, claim_change};
        let pool = pool().await;
        seed_user(&pool, "a1", "a@example.com").await;
        let limit = change_limit("free") as usize;
        let plans = "https://outer.now/account/plans";
        for _ in 0..limit {
            claim_change(&pool, plans, "a1").await.unwrap();
        }
        let err = claim_change(&pool, plans, "a1").await.unwrap_err();
        assert_eq!(err.code, "quota_exceeded");
        // Commerce guidelines: an informational plans page, never a
        // checkout-starter link, and no price anywhere in the sentence.
        assert_eq!(
            err.extra
                .get("plans_url")
                .and_then(serde_json::Value::as_str),
            Some(plans)
        );
        assert!(err.extra.get("upgrade_url").is_none());
        let user = err.user_message.unwrap();
        assert!(user.contains(plans), "{user}");
        assert!(!user.contains('$'), "{user}");
        assert!(!user.to_lowercase().contains("checkout"), "{user}");
    }

    #[test]
    fn signed_payload_form_matches_stripe_docs() {
        // The signed payload `t.payload` and `t=…,v1=…` header form from
        // <https://docs.stripe.com/webhooks/signature>.
        let payload = br#"{"id": "evt_test_webhook", "object": "event"}"#;
        let header = sign_test_header("whsec_test", payload, NOW);
        assert!(header.starts_with("t=1700000000,v1="));
        stripe::verify_signature("whsec_test", Some(&header), payload, NOW).unwrap();
    }

    async fn seed_pro_with_apps(pool: &SqlitePool) {
        seed_user(pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'active', stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(pool)
        .await
        .unwrap();
        seed_app(pool, "app1", "old", "a1", 1).await;
        seed_app(pool, "app2", "new", "a1", 2).await;
        seed_app(pool, "app3", "newer", "a1", 3).await;
    }

    async fn app_state_of(
        pool: &SqlitePool,
        id: &str,
    ) -> (String, String, Option<i64>, Option<i64>) {
        sqlx::query_as::<_, (String, String, Option<i64>, Option<i64>)>(
            "SELECT desired_state, visibility, downgraded_stopped_at, \
             downgrade_purge_warned_at FROM app WHERE id = ?1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn downgrade_strips_domains_and_public_visibility() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_pro_with_apps(&pool).await;
        // `new` is public with a custom hostname; `old` is unlisted.
        sqlx::query("UPDATE app SET visibility = 'public' WHERE id = 'app2'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app2', 'ch_1', 'active', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_20",
            "customer.subscription.deleted",
            object,
        )
        .await;
        // Two oldest stay live, `newer` stops; extras are stripped everywhere.
        assert!(
            matches!(outcome, ApplyOutcome::Applied { stopped, .. } if stopped == vec!["newer".to_string()])
        );
        assert_eq!(
            app_state_of(&pool, "app1").await,
            ("running".to_string(), "unlisted".to_string(), None, None),
            "the kept oldest app stays live outside retention"
        );
        assert_eq!(
            app_state_of(&pool, "app2").await,
            ("running".to_string(), "unlisted".to_string(), None, None),
            "the second kept app stays live; public still goes back to unlisted"
        );
        let domains: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_domain")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(domains, 0, "the downgrade deletes the custom hostname");
    }

    #[tokio::test]
    async fn downgrade_marks_a_hosted_policy_and_never_stops_a_native_fleet_for_it() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_pro_with_apps(&pool).await;
        // The over-cap third app is hosted: it must not enter the native
        // fleet-stop list, but its durable policy row must ask for domains
        // to be demoted and the effective state to be pushed.
        sqlx::query(
            "UPDATE app SET platform = 'noite', noite_project_id = 'hosted-app3' WHERE id = 'app3'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_hosted_downgrade",
            "customer.subscription.deleted",
            object,
        )
        .await;
        assert!(
            matches!(outcome, ApplyOutcome::Applied { ref stopped, .. } if stopped.is_empty()),
            "a hosted app has no native fleet to stop"
        );
        let (generation, ready, demote): (i64, i64, i64) = sqlx::query_as(
            "SELECT generation, ready_generation, demote_domains FROM app_hosted_policy WHERE app_id = 'app3'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(generation > ready, "the downgrade is pending reconcile");
        assert_eq!(demote, 1, "the downgrade demotes hosted custom domains");
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_hosted_policy WHERE app_id != 'app3'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 0, "native apps get no hosted policy row");
    }

    #[tokio::test]
    async fn downgrade_leaves_an_operator_stop_unstamped() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_pro_with_apps(&pool).await;
        // `newer` is past the two-app cap and already stopped by an
        // operator: no downgrade stamp (a ban shape).
        sqlx::query("UPDATE app SET desired_state = 'stopped' WHERE id = 'app3'")
            .execute(&pool)
            .await
            .unwrap();
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_30",
            "customer.subscription.deleted",
            object,
        )
        .await;
        assert!(
            matches!(outcome, ApplyOutcome::Applied { ref stopped, .. } if stopped.is_empty()),
            "an operator stop is not a downgrade stop: {outcome:?}"
        );
        assert_eq!(
            app_state_of(&pool, "app3").await,
            ("stopped".to_string(), "unlisted".to_string(), None, None),
            "an operator stop keeps its NULL stamp, so the day-30 purge skips it"
        );
    }

    #[tokio::test]
    async fn downgrade_deletes_the_hostname_at_cloudflare() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_pro_with_apps(&pool).await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', 'app1', 'ch_9', 'active', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let fake = crate::cloudflare::fake_saas::FakeSaaS::start().await;
        let ctx = WebhookCtx {
            pool: &pool,
            sender: &sender,
            billing: &billing,
            saas: Some(fake.cf()),
            purge: None,
            apps_domain: "outer.now".to_string(),
            egress: crate::fleet::egress::EgressFirewall::disabled(),
        };
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1"});
        let outcome = apply_event(
            &ctx,
            "evt_22",
            "customer.subscription.deleted",
            &object,
            None,
            None,
            NOW,
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, ApplyOutcome::Applied { .. }),
            "expected applied, got {outcome:?}"
        );
        assert_eq!(
            fake.calls("DELETE").len(),
            1,
            "the SaaS hostname delete goes out on downgrade, same as remove_domain"
        );
        let domains: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app_domain")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(domains, 0);
    }

    fn retention_deps(
        dir: &std::path::Path,
    ) -> (
        RetentionDeps,
        EmailSender,
        Arc<Mutex<HashMap<String, String>>>,
    ) {
        let (sender, mailed) = capture();
        let data_dir = dir.to_path_buf();
        let deps = RetentionDeps {
            store: crate::store::Store::memory(),
            git: crate::git::GitConfig::new(data_dir.join("git"), None),
            sync: crate::git::GitSync::default(),
            fleets: crate::fleet::manager::FleetManager::new(
                crate::fleet::manager::ManagerSettings {
                    data_dir: data_dir.clone(),
                    cello_bin: "cello".to_string(),
                    storage: crate::fleet::manager::FleetStorage {
                        endpoint: "http://127.0.0.1:1".to_string(),
                        region: "us-east-1".to_string(),
                        bucket: "outer-billing-test".to_string(),
                        credentials: crate::store::credentials::CredentialSource::Static {
                            access_key_id: "outeraccess".to_string(),
                            secret_access_key: "outersecretoutersecretoutersecret12".to_string(),
                        },
                    },
                    cgroups: None,
                    memory_max_bytes: 0,
                    cpu_max: "50000 100000".to_string(),
                    sleep_after: std::time::Duration::ZERO,
                    credential_refresh_after: std::time::Duration::from_secs(6 * 86400),
                    wake_timeout: std::time::Duration::from_secs(2),
                    wake_concurrency: 1,
                    secrets_key: crate::secrets::SecretsKey::test_key(),
                    always_on_max: 1,
                    preview_max: 1,
                },
            ),
            deploys: crate::mcp::Deploys::fake(crate::mcp::FakeOutcome::success()),
            rollback_locks: crate::mcp::RollbackLocks::default(),
            delete_cfg: test_delete_cfg(data_dir),
            noite: None,
        };
        (deps, sender, mailed)
    }

    #[tokio::test]
    async fn downgrade_retention_warns_once_then_purges() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("retention.sqlite"))
            .await
            .unwrap();
        let billing = enabled_billing();
        let (deps, sender, mailed) = retention_deps(dir.path());
        seed_pro_with_apps(&pool).await;
        // Post-downgrade state: the account is Free, the stop is stamped.
        sqlx::query("UPDATE user SET plan = 'free' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        // Stopped 24 days ago: past the warning line, short of the purge.
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1 WHERE id = 'app2'",
        )
        .bind(NOW - 24 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        let (warned, purged) =
            downgrade::run_downgrade_retention(&pool, &sender, &billing, &deps, NOW)
                .await
                .unwrap();
        assert_eq!((warned, purged), (1, 0));
        assert_eq!(app_state_of(&pool, "app2").await.3, Some(NOW));
        let mail = mailed
            .lock()
            .unwrap()
            .get("a@example.com")
            .cloned()
            .unwrap();
        assert!(mail.contains("new") && mail.contains("7 days"), "{mail}");
        // The warning fires only once.
        let (warned, purged) =
            downgrade::run_downgrade_retention(&pool, &sender, &billing, &deps, NOW + 1)
                .await
                .unwrap();
        assert_eq!((warned, purged), (0, 0));
        // Past day 30 the app is purged through the shared delete path.
        let (warned, purged) = downgrade::run_downgrade_retention(
            &pool,
            &sender,
            &billing,
            &deps,
            NOW + 7 * 24 * 3600,
        )
        .await
        .unwrap();
        assert_eq!((warned, purged), (0, 1));
        let missing: Option<String> = sqlx::query_scalar("SELECT slug FROM app WHERE id = 'app2'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(missing, None);
        let redirect: Option<String> =
            sqlx::query_scalar("SELECT renamed_to FROM slug_redirect WHERE slug = 'new'")
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert_eq!(
            redirect, None,
            "the purge leaves no redirect behind for the freed slug"
        );
    }

    #[tokio::test]
    async fn retention_never_purges_without_a_delivered_warning() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("retention-no-warn.sqlite"))
            .await
            .unwrap();
        let billing = enabled_billing();
        let (deps, sender, _) = retention_deps(dir.path());
        seed_pro_with_apps(&pool).await;
        sqlx::query("UPDATE user SET plan = 'free' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        // Stopped 30 days ago, but the day-23 warning never went out (the
        // send failed): the pass mails late instead of purging.
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1 WHERE id = 'app2'",
        )
        .bind(NOW - 30 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        let (warned, purged) =
            downgrade::run_downgrade_retention(&pool, &sender, &billing, &deps, NOW)
                .await
                .unwrap();
        assert_eq!((warned, purged), (1, 0));
        let kept: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE id = 'app2'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(kept.as_deref(), Some("app2"));
        // A two-day-old warning still buys its week: no purge.
        sqlx::query("UPDATE app SET downgrade_purge_warned_at = ?1 WHERE id = 'app2'")
            .bind(NOW - 2 * 24 * 3600)
            .execute(&pool)
            .await
            .unwrap();
        let (warned, purged) =
            downgrade::run_downgrade_retention(&pool, &sender, &billing, &deps, NOW)
                .await
                .unwrap();
        assert_eq!((warned, purged), (0, 0));
        let kept: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE id = 'app2'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(kept.as_deref(), Some("app2"));
        // Seven days after the warning the purge goes ahead.
        sqlx::query("UPDATE app SET downgrade_purge_warned_at = ?1 WHERE id = 'app2'")
            .bind(NOW - 7 * 24 * 3600)
            .execute(&pool)
            .await
            .unwrap();
        let (warned, purged) =
            downgrade::run_downgrade_retention(&pool, &sender, &billing, &deps, NOW)
                .await
                .unwrap();
        assert_eq!((warned, purged), (0, 1));
        let gone: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE id = 'app2'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(gone, None);
    }

    #[tokio::test]
    async fn stale_retention_delete_is_refused_after_reupgrade() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("retention-stale.sqlite"))
            .await
            .unwrap();
        let billing = enabled_billing();
        let (deps, sender, _) = retention_deps(dir.path());
        seed_pro_with_apps(&pool).await;
        sqlx::query("UPDATE user SET plan = 'free' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1, \
             downgrade_purge_warned_at = ?1 WHERE id = 'app2'",
        )
        .bind(NOW - 30 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        let _ = (billing, sender);
        // The owner resubscribes between the pass's row list and the delete.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        let deleted = downgrade::delete_retained(
            &pool,
            &deps,
            "app2",
            "new",
            downgrade::Retention::Downgraded { now_secs: NOW },
        )
        .await
        .unwrap();
        assert!(
            !deleted,
            "a resubscribed owner's app must survive the stale delete"
        );
        let kept: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE id = 'app2'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(kept.as_deref(), Some("app2"));
    }

    #[tokio::test]
    async fn retention_delete_waits_out_a_fresh_warning_and_a_young_stop() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("retention-fresh.sqlite"))
            .await
            .unwrap();
        let (deps, _, _) = retention_deps(dir.path());
        seed_pro_with_apps(&pool).await;
        sqlx::query("UPDATE user SET plan = 'free' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        // Stopped 30 days ago but warned 2 days ago: the warning's week is
        // not out, so the direct delete refuses.
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1, \
             downgrade_purge_warned_at = ?2 WHERE id = 'app2'",
        )
        .bind(NOW - 30 * 24 * 3600)
        .bind(NOW - 2 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        let deleted = downgrade::delete_retained(
            &pool,
            &deps,
            "app2",
            "new",
            downgrade::Retention::Downgraded { now_secs: NOW },
        )
        .await
        .unwrap();
        assert!(!deleted, "a two-day-old warning still buys its week");
        // Warned long ago but stopped only 20 days ago: the stop itself is
        // not past due, so the direct delete refuses (N4).
        sqlx::query(
            "UPDATE app SET downgraded_stopped_at = ?1, \
             downgrade_purge_warned_at = ?2 WHERE id = 'app2'",
        )
        .bind(NOW - 20 * 24 * 3600)
        .bind(NOW - 10 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        let deleted = downgrade::delete_retained(
            &pool,
            &deps,
            "app2",
            "new",
            downgrade::Retention::Downgraded { now_secs: NOW },
        )
        .await
        .unwrap();
        assert!(!deleted, "a stop younger than 30 days must not purge");
        let kept: Option<String> = sqlx::query_scalar("SELECT id FROM app WHERE id = 'app2'")
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(kept.as_deref(), Some("app2"));
    }

    #[tokio::test]
    async fn retention_purges_are_capped_per_pass() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("retention-cap.sqlite"))
            .await
            .unwrap();
        let billing = enabled_billing();
        let (deps, sender, _) = retention_deps(dir.path());
        seed_pro_with_apps(&pool).await;
        // Deterministic uids/ports: `seed_app` draws the uid at random and
        // `uid` is UNIQUE, so 23 more random draws risk a spurious collision.
        for n in 0..23 {
            let n = n as i64;
            sqlx::query(
                "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
                 last_activity_at, created_at) \
                 VALUES (?1, ?2, 'a1', ?3, ?4, ?5, 0, ?6)",
            )
            .bind(format!("x{n}"))
            .bind(format!("cap{n}"))
            .bind(400_000 + n)
            .bind(40_000 + 2 * n)
            .bind(40_000 + 2 * n + 1)
            .bind(10 + n)
            .execute(&pool)
            .await
            .unwrap();
        }
        sqlx::query("UPDATE user SET plan = 'free' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        // 26 stopped apps, each warned a full week ago: all purge-due.
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1, \
             downgrade_purge_warned_at = ?2",
        )
        .bind(NOW - 30 * 24 * 3600)
        .bind(NOW - 7 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        let (warned, purged) =
            downgrade::run_downgrade_retention(&pool, &sender, &billing, &deps, NOW)
                .await
                .unwrap();
        assert_eq!((warned, purged), (0, 25));
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM app")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 26 - 25, "the rest wait for the next pass");
    }

    #[tokio::test]
    async fn reupgrade_cancels_the_pending_purge_and_restarts_the_stopped_app() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("reupgrade.sqlite"))
            .await
            .unwrap();
        let billing = enabled_billing();
        let (deps, sender, _) = retention_deps(dir.path());
        seed_pro_with_apps(&pool).await;
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1, \
             downgrade_purge_warned_at = ?1 WHERE id = 'app2'",
        )
        .bind(NOW - 24 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        // A ban stops an app with no downgrade stamp: an operator stop.
        sqlx::query("UPDATE app SET desired_state = 'stopped' WHERE id = 'app3'")
            .execute(&pool)
            .await
            .unwrap();
        // Resubscribe: the stamps clear, the downgrade's stop restarts, and
        // the retention pass stays quiet.
        // The account itself downgraded first (free/canceled names the ended
        // subscription), so the checkout below is a genuine resubscribe.
        sqlx::query("UPDATE user SET plan = 'free', planStatus = 'canceled' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        // Resubscribe through Outer's own checkout: account reference,
        // subscription mode, paid status and a Pro-priced subscription.
        apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_21",
            checkout_session(Some("a1"), "subscription", "paid", Some("sub_2")),
            pro_subscription("sub_2", "price_pro"),
        )
        .await;
        assert_eq!(app_state_of(&pool, "app2").await.2, None);
        let (warned, purged) = downgrade::run_downgrade_retention(
            &pool,
            &sender,
            &billing,
            &deps,
            NOW + 40 * 24 * 3600,
        )
        .await
        .unwrap();
        assert_eq!((warned, purged), (0, 0));
        assert_eq!(
            app_state_of(&pool, "app2").await.0,
            "running",
            "re-upgrading restarts the app the downgrade stopped"
        );
        assert_eq!(
            app_state_of(&pool, "app3").await.0,
            "stopped",
            "a ban stop carries no downgrade stamp and stays stopped"
        );
    }

    #[tokio::test]
    async fn ban_after_a_downgrade_stop_survives_a_late_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("ban.sqlite"))
            .await
            .unwrap();
        let billing = enabled_billing();
        let (sender, _) = capture();
        seed_pro_with_apps(&pool).await;
        // The downgrade stopped `new` and stamped it for the day-30 purge.
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1, \
             downgrade_purge_warned_at = ?1 WHERE id = 'app2'",
        )
        .bind(NOW - 24 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        // The ban then parks every owned app as an operator stop: no plan
        // stamp, nothing for the retention pass to purge.
        let disabled = BillingState::Disabled {
            platform_base: "https://outer.now".to_string(),
        };
        crate::moderation::admin::ban_account(&pool, &disabled, "a@example.com", "abuse")
            .await
            .unwrap();
        assert_eq!(
            app_state_of(&pool, "app2").await,
            ("stopped".to_string(), "unlisted".to_string(), None, None),
            "a ban clears the downgrade stamps"
        );
        // A checkout that lands after the ban (old mailed link, Stripe
        // retry) must not hand service back.
        apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_late",
            checkout_session(Some("a1"), "subscription", "paid", Some("sub_2")),
            pro_subscription("sub_2", "price_pro"),
        )
        .await;
        assert_eq!(
            app_state_of(&pool, "app2").await.0,
            "stopped",
            "the ban outranks the checkout"
        );
        let app = crate::apps::get_by_id(&pool, "app2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            crate::apps::serving::decide(&app),
            crate::apps::serving::Serving::Stopped(crate::apps::serving::StopCause::Operator)
        );
    }

    #[tokio::test]
    async fn a_banned_owner_stays_stopped_even_with_a_downgrade_stamp() {
        let pool = pool().await;
        let billing = enabled_billing();
        let (sender, _) = capture();
        seed_pro_with_apps(&pool).await;
        sqlx::query(
            "UPDATE app SET desired_state = 'stopped', downgraded_stopped_at = ?1 WHERE id = 'app2'",
        )
        .bind(NOW - 24 * 24 * 3600)
        .execute(&pool)
        .await
        .unwrap();
        // Defense in depth: a stamp that survives a ban (a raced write) must
        // not let `set_pro` restart the app.
        sqlx::query("UPDATE user SET banned = 1 WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_banned",
            checkout_session(Some("a1"), "subscription", "paid", Some("sub_2")),
            pro_subscription("sub_2", "price_pro"),
        )
        .await;
        assert_eq!(app_state_of(&pool, "app2").await.0, "stopped");
        let app = crate::apps::get_by_id(&pool, "app2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            crate::apps::serving::decide(&app),
            crate::apps::serving::Serving::Stopped(crate::apps::serving::StopCause::Operator)
        );
    }

    #[tokio::test]
    async fn downgrade_purges_the_stopped_apps_host() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_pro_with_apps(&pool).await;
        let fake = crate::cloudflare::fake::FakePurge::start().await;
        let purge = crate::cloudflare::CachePurge::new("zone-1".to_string(), "token-1".to_string())
            .with_api_base(fake.base_url.clone());
        let ctx = WebhookCtx {
            pool: &pool,
            sender: &sender,
            billing: &billing,
            saas: None,
            purge: Some(purge),
            apps_domain: "outer.now".to_string(),
            egress: crate::fleet::egress::EgressFirewall::disabled(),
        };
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "canceled"});
        let outcome = apply_event(
            &ctx,
            "evt_purge",
            "customer.subscription.deleted",
            &object,
            None,
            None,
            NOW,
        )
        .await
        .unwrap();
        assert!(
            matches!(outcome, ApplyOutcome::Applied { stopped, .. } if stopped == vec!["newer".to_string()])
        );
        // The stopped app's host is purged even though it is unlisted and
        // has no custom hostname.
        assert_eq!(fake.wait_for(1, std::time::Duration::from_secs(5)).await, 1);
        let requests = fake.requests.lock().unwrap();
        assert_eq!(
            requests[0].body,
            serde_json::json!({"hosts": ["newer.outer.now"]})
        );
    }

    #[tokio::test]
    async fn downgrade_keeps_the_two_oldest_same_millisecond_apps() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_user(&pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET plan = 'pro', planStatus = 'past_due', stripeSubscriptionId = 'sub_1' \
             WHERE id = 'a1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Five apps born in the same millisecond: `created_at` ties and the
        // random-UUID `id` ties with it, so insertion order (`rowid`)
        // decides which two stay live.
        for (i, slug) in ["one", "two", "three", "four", "five"].iter().enumerate() {
            let i = i as i64;
            sqlx::query(
                "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, \
                 last_activity_at, created_at) \
                 VALUES (?1, ?2, 'a1', ?3, ?4, ?5, 0, 1)",
            )
            .bind(format!("app{i}"))
            .bind(slug)
            .bind(300001 + i)
            .bind(20100 + i * 2)
            .bind(20101 + i * 2)
            .execute(&pool)
            .await
            .unwrap();
        }
        let object = serde_json::json!({"id": "sub_1", "customer": "cus_1", "status": "unpaid"});
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_tie",
            "customer.subscription.updated",
            object,
        )
        .await;
        let ApplyOutcome::Applied { stopped, .. } = outcome else {
            panic!("downgrade applies");
        };
        assert_eq!(
            stopped,
            vec!["three".to_string(), "four".to_string(), "five".to_string()],
            "the three youngest same-millisecond apps stop, in insertion order"
        );
        for slug in ["one", "two"] {
            let state: String = sqlx::query_scalar("SELECT desired_state FROM app WHERE slug = ?1")
                .bind(slug)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(state, "running", "{slug} is one of the two kept oldest");
        }
    }

    #[tokio::test]
    async fn downgrade_restarts_the_inactivity_clock() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        // Pro apps carry a zero activity stamp: no Free silence accrued.
        seed_pro_with_apps(&pool).await;
        let ctx = ctx(&pool, &sender, &billing);
        downgrade_account(&ctx, "a1", None, NOW).await.unwrap();
        // The clock starts at the downgrade date (spec §7.8, Q3), on the
        // kept apps and the stopped extras alike.
        let stamps: Vec<i64> =
            sqlx::query_scalar("SELECT last_activity_at FROM app WHERE owner_id = 'a1'")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(stamps, vec![NOW * 1000, NOW * 1000, NOW * 1000]);
    }

    #[tokio::test]
    async fn resubscribe_clears_inactivity_expiry() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_pro_with_apps(&pool).await;
        sqlx::query("UPDATE user SET plan = 'free', planStatus = 'canceled' WHERE id = 'a1'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE app SET expired_at = ?1, inactivity_notices = 7 WHERE id = 'app2'")
            .bind(NOW * 1000)
            .execute(&pool)
            .await
            .unwrap();
        // Resubscribe: the inactivity stamps clear with the downgrade ones
        // (the owner is exempt while subscribed).
        apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_22",
            checkout_session(Some("a1"), "subscription", "paid", Some("sub_2")),
            pro_subscription("sub_2", "price_pro"),
        )
        .await;
        let row: (Option<i64>, i64) =
            sqlx::query_as("SELECT expired_at, inactivity_notices FROM app WHERE id = 'app2'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row, (None, 0));
    }

    /// L-42: a banned account is never promoted — every upgrade-shaped
    /// event records its row (so Stripe stops retrying) but leaves the
    /// plan on Free.
    async fn seed_banned(pool: &SqlitePool) {
        seed_user(pool, "a1", "a@example.com").await;
        sqlx::query(
            "UPDATE user SET banned = 1, stripeCustomerId = 'cus_1', \
             stripeSubscriptionId = 'sub_1' WHERE id = 'a1'",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn event_count(pool: &SqlitePool, id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM stripe_event WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn banned_account_ignores_checkout_completed() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_banned(&pool).await;
        let outcome = apply_checkout(
            &pool,
            &sender,
            &billing,
            "evt_ban_checkout",
            checkout_session(Some("a1"), "subscription", "paid", Some("sub_1")),
            pro_subscription("sub_1", "price_pro"),
        )
        .await;
        assert!(
            matches!(
                outcome,
                ApplyOutcome::Applied {
                    account_id: Some(_),
                    ..
                }
            ),
            "the event still applies as recorded"
        );
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("free".to_string(), None, None),
            "a banned account never upgrades"
        );
        assert_eq!(event_count(&pool, "evt_ban_checkout").await, 1);
    }

    #[tokio::test]
    async fn banned_account_ignores_subscription_upgrades() {
        let pool = pool().await;
        let (sender, _) = capture();
        let billing = enabled_billing();
        seed_banned(&pool).await;
        for (id, kind, object) in [
            (
                "evt_ban_active",
                "customer.subscription.updated",
                serde_json::json!({
                    "id": "sub_1", "customer": "cus_1", "status": "active",
                    "items": {"data": [{"price": {"id": "price_pro"}}]},
                }),
            ),
            (
                "evt_ban_paid",
                "invoice.paid",
                serde_json::json!({"id": "in_1", "customer": "cus_1", "subscription": "sub_1"}),
            ),
        ] {
            let outcome = apply(&pool, &sender, &billing, id, kind, object).await;
            assert!(
                matches!(
                    outcome,
                    ApplyOutcome::Applied {
                        account_id: Some(_),
                        ..
                    }
                ),
                "{kind} still records its row"
            );
        }
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("free".to_string(), None, None),
            "a banned account never upgrades"
        );
        assert_eq!(event_count(&pool, "evt_ban_active").await, 1);
        assert_eq!(event_count(&pool, "evt_ban_paid").await, 1);
    }

    #[tokio::test]
    async fn banned_account_ignores_payment_failed() {
        let pool = pool().await;
        let (sender, codes) = capture();
        let billing = enabled_billing();
        seed_banned(&pool).await;
        let outcome = apply(
            &pool,
            &sender,
            &billing,
            "evt_ban_failed",
            "invoice.payment_failed",
            serde_json::json!({"id": "in_1", "customer": "cus_1", "subscription": "sub_1"}),
        )
        .await;
        assert!(
            matches!(
                outcome,
                ApplyOutcome::Applied {
                    account_id: Some(_),
                    ..
                }
            ),
            "the event still records its row"
        );
        assert_eq!(
            plan_of(&pool, "a1").await,
            ("free".to_string(), None, None),
            "a banned account never enters grace"
        );
        assert!(
            codes.lock().unwrap().get("a@example.com").is_none(),
            "a banned account gets no dunning mail"
        );
        assert_eq!(event_count(&pool, "evt_ban_failed").await, 1);
    }
}
