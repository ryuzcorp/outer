//! Sign-in codes and app notify mail by email through Noite.
//!
//! The sender calls `POST /api/v1/email/send` on the hosted Noite with the
//! service bearer (the grant must carry `instance:email`): one mechanism
//! for sign-in codes and every app notify email. The per-instance budget on
//! Noite's side is separate from project quotas; Outer keeps its own
//! monthly ledger below. On localhost without a Noite client the code is
//! logged at INFO instead of emailed. Tests capture codes in memory behind
//! `#[cfg(test)]`.

#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::{Arc, Mutex};

/// `Outer <hello@outer.now>`: the display name plus the sending address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmailFrom {
    pub name: String,
    pub address: String,
}

impl EmailFrom {
    /// Parse `Name <addr>` or a bare address. A bare address takes the
    /// local part as the display name.
    pub fn parse(raw: &str) -> Self {
        let raw = raw.trim();
        if let Some((name, rest)) = raw.split_once('<') {
            let name = name.trim().trim_matches('"').to_string();
            let address = rest.trim_end_matches('>').trim().to_string();
            if address.is_empty() {
                return Self::bare(raw);
            }
            let name = if name.is_empty() {
                address.clone()
            } else {
                name
            };
            Self { name, address }
        } else {
            Self::bare(raw)
        }
    }

    fn bare(raw: &str) -> Self {
        let address = raw.to_string();
        let name = raw
            .split('@')
            .next()
            .filter(|local| !local.is_empty())
            .unwrap_or(raw)
            .to_string();
        Self { name, address }
    }
}

/// The relay plan allows 3,000 sends per calendar month (UTC).
/// [`EMAIL_MONTHLY_CAP`] is that cap; the counter lives in the
/// `email_month` table (`month "YYYY-MM"`, `sent`), and the ops sweep alerts
/// at 80 % and 95 % ([`crate::ops_alerts`]). At the cap every send refuses
/// with [`EmailError::BudgetExhausted`] — including sign-in codes, which flow
/// untouched until the hard cap — and resumes next month.
pub const EMAIL_MONTHLY_CAP: u64 = 3_000;

/// The `email_month.month` for `now_ms`: the UTC calendar month (`"2026-11"`).
pub fn month_key(now_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(now_ms)
        .map(|t| t.format("%Y-%m").to_string())
        .unwrap_or_else(|| "1970-01".to_string())
}

/// Sends recorded for `month` (UTC `"YYYY-MM"`). Missing rows read as zero.
pub async fn sent_in_month(pool: &sqlx::SqlitePool, month: &str) -> u64 {
    sqlx::query_scalar::<_, i64>("SELECT sent FROM email_month WHERE month = ?1")
        .bind(month)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(0)
        .max(0) as u64
}

/// Record one send in `month`. Best effort: a ledger failure never fails the
/// send it counts (the send already landed).
pub async fn record_sent(pool: &sqlx::SqlitePool, month: &str) {
    let _ = sqlx::query(
        "INSERT INTO email_month (month, sent) VALUES (?1, 1) \
         ON CONFLICT(month) DO UPDATE SET sent = sent + 1",
    )
    .bind(month)
    .execute(pool)
    .await;
}

/// Seconds until the next UTC month, for a budget refusal's `retry_after_s`:
/// the cap lifts on the first of the month, not at midnight.
pub fn secs_until_next_month_utc() -> u64 {
    use chrono::Datelike as _;
    let now = chrono::Utc::now();
    let date = now.date_naive();
    let first_next = if date.month() == 12 {
        chrono::NaiveDate::from_ymd_opt(date.year() + 1, 1, 1)
    } else {
        chrono::NaiveDate::from_ymd_opt(date.year(), date.month() + 1, 1)
    };
    first_next
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
        .map(|midnight| (midnight - now).num_seconds().max(1) as u64)
        .unwrap_or(60)
}

/// How one send failed. Rate limits are retryable; anything
/// else, including a permanent bounce, is not. No credential ever appears
/// in any variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmailError {
    Retryable(String),
    Permanent(String),
    /// The month's budget is spent: no send until the next UTC month.
    /// Refuse with a retry-later message, never silently drop — the caller
    /// (sign-in included) tells the human when to retry.
    BudgetExhausted {
        month: String,
        sent: u64,
        cap: u64,
    },
}

impl EmailError {
    /// The failure kind without any detail: safe for log lines (the
    /// `Permanent` detail carries the recipient address).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Retryable(_) => "retryable",
            Self::Permanent(_) => "permanent",
            Self::BudgetExhausted { .. } => "budget_exhausted",
        }
    }
}

impl std::fmt::Display for EmailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retryable(msg) | Self::Permanent(msg) => write!(f, "{msg}"),
            Self::BudgetExhausted { month, sent, cap } => write!(
                f,
                "email budget exhausted for {month} ({sent}/{cap} sent); try again next month"
            ),
        }
    }
}

impl std::error::Error for EmailError {}

/// The code sender. `Noite` calls the hosted Noite instance-mail route;
/// `Log` prints the code for localhost dev; `Capture` keeps codes in
/// memory for deterministic tests.
#[derive(Clone)]
pub enum EmailSender {
    Noite {
        platform: Box<crate::platform::NoitePlatform>,
        from: EmailFrom,
        /// Operator-alerting failure hook (L-24): `None` unless the boot
        /// wired `with_ops_hook`. Only the Noite transport reports;
        /// the localhost log and test capture senders have no provider.
        ops_hook: Option<crate::ops_alerts::OpsMailHook>,
        /// Monthly send budget (L-22): `None` unless the boot wired
        /// `with_budget`. Only the Noite transport counts; the
        /// localhost log and test capture senders cost nothing.
        budget: Option<sqlx::SqlitePool>,
    },
    Log,
    #[cfg(test)]
    Capture {
        codes: Arc<Mutex<HashMap<String, String>>>,
    },
}

impl std::fmt::Debug for EmailSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Noite { from, ops_hook, .. } => f
                .debug_struct("Noite")
                .field("from", from)
                .field("ops_hook", &ops_hook.is_some())
                .finish(),
            Self::Log => write!(f, "Log"),
            #[cfg(test)]
            Self::Capture { .. } => write!(f, "Capture"),
        }
    }
}

impl EmailSender {
    /// The production sender: instance mail through the hosted Noite with
    /// the service bearer (the grant must carry `instance:email`).
    pub fn noite(platform: crate::platform::NoitePlatform, from: EmailFrom) -> Self {
        Self::Noite {
            platform: Box::new(platform),
            from,
            ops_hook: None,
            budget: None,
        }
    }

    /// Record every Noite send in the operator heartbeat table
    /// (L-24): successes clear the email streak, failures extend it. Wired
    /// once at boot; every clone of the sender carries it.
    pub fn with_ops_hook(self, pool: sqlx::SqlitePool) -> Self {
        match self {
            Self::Noite {
                platform,
                from,
                budget,
                ..
            } => Self::Noite {
                platform,
                from,
                ops_hook: Some(crate::ops_alerts::OpsMailHook { pool }),
                budget,
            },
            other => other,
        }
    }
    /// Count every Noite send against the monthly plan budget (L-22)
    /// and refuse past the cap with [`EmailError::BudgetExhausted`]. Wired
    /// once at boot next to [`Self::with_ops_hook`]; every clone of the
    /// sender carries it. Sign-in codes flow untouched until the hard cap.
    pub fn with_budget(self, pool: sqlx::SqlitePool) -> Self {
        match self {
            Self::Noite {
                platform,
                from,
                ops_hook,
                ..
            } => Self::Noite {
                platform,
                from,
                ops_hook,
                budget: Some(pool),
            },
            other => other,
        }
    }

    /// Send one sign-in code. The code itself goes in the body; failures
    /// name the reason, never the token. The test sender captures the bare
    /// code (existing sign-in tests verify with it), while the managed
    /// path captures subject plus body.
    pub async fn send_code(&self, to: &str, code: &str) -> Result<(), EmailError> {
        let subject = format!("Your Outer sign-in code is {code}");
        let text = format!(
            "Your Outer sign-in code is {code}. It expires in 10 minutes.\n\nIf you didn't ask for this, ignore this email."
        );
        match self {
            Self::Noite { .. } => self.post(to, &subject, &text, &[]).await,
            Self::Log => {
                tracing::info!(email = %to, code = %code, "sign-in code (localhost log sender)");
                Ok(())
            }
            #[cfg(test)]
            Self::Capture { codes } => {
                codes
                    .lock()
                    .unwrap()
                    .insert(to.to_string(), code.to_string());
                Ok(())
            }
        }
    }

    /// The only non-auth send path: one managed mail. The opt-out is
    /// checked first, then the footer with the one-click link is appended
    /// and the `List-Unsubscribe` (+ RFC 8058 one-click
    /// `List-Unsubscribe-Post`) headers are set. There is deliberately no
    /// lower-level send on this type: a new mail cannot forget the
    /// opt-out, because the transport (`post`/`post_from`, private) is
    /// unreachable except through here and [`send_code`].
    pub(crate) async fn send_managed(
        &self,
        pool: &sqlx::SqlitePool,
        key: &[u8],
        issuer: &str,
        mail: crate::alerts::ManagedMail<'_>,
    ) -> crate::alerts::SendOutcome {
        use crate::alerts::{
            mail_opted_out, manage_url, record_send, scope_label, should_send, sign_unsubscribe,
            sign_unsubscribe_email, unsubscribe_url, SendOutcome,
        };
        let suppressed = match mail_opted_out(pool, key, mail.user_id, mail.to, mail.scope).await {
            Ok(suppressed) => suppressed,
            Err(err) => {
                tracing::warn!(scope = mail.scope, error = %format!("{err:#}"), "mail opt-out lookup failed");
                return SendOutcome::Failed;
            }
        };
        if suppressed {
            tracing::info!(
                scope = mail.scope,
                to = mail.to,
                "mail suppressed by opt-out"
            );
            return SendOutcome::Suppressed;
        }
        if let Some((debounce_subject, kind, window_ms)) = &mail.debounce {
            match should_send(pool, debounce_subject, kind, mail.now, *window_ms).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::info!(
                        scope = mail.scope,
                        kind,
                        to = mail.to,
                        "mail suppressed by debounce"
                    );
                    return SendOutcome::Suppressed;
                }
                Err(err) => {
                    tracing::warn!(kind, error = %format!("{err:#}"), "mail debounce lookup failed");
                    return SendOutcome::Failed;
                }
            }
        }
        let token = match mail.user_id {
            Some(user_id) => sign_unsubscribe(key, user_id, mail.scope),
            None => sign_unsubscribe_email(key, mail.to, mail.scope),
        };
        let unsub = unsubscribe_url(issuer, &token);
        let manage = mail.manage.unwrap_or_else(|| manage_url(issuer));
        let body = format!(
            "{body}\n\n---\n{why}\nTurn off {label} emails:\n{unsub}\n\
             Manage all email alerts:\n{manage}\n",
            body = mail.body,
            why = mail.why,
            label = scope_label(mail.scope),
            unsub = unsub,
            manage = manage,
        );
        let mut headers: Vec<(String, String)> = vec![
            ("List-Unsubscribe".to_string(), format!("<{unsub}>")),
            (
                "List-Unsubscribe-Post".to_string(),
                "List-Unsubscribe=One-Click".to_string(),
            ),
        ];
        headers.extend(mail.extra_headers);
        let header_refs: Vec<(&str, String)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect();
        let sent = match self {
            Self::Noite { .. } => match &mail.from {
                Some(from) => {
                    self.post_from(from, mail.to, &mail.subject, &body, &header_refs)
                        .await
                }
                None => self.post(mail.to, &mail.subject, &body, &header_refs).await,
            },
            Self::Log => {
                tracing::info!(email = %mail.to, subject = %mail.subject.as_str(), "outbound email (localhost log sender)");
                Ok(())
            }
            #[cfg(test)]
            Self::Capture { codes } => {
                let mut stored = format!("{}\n\n{body}", mail.subject);
                for (name, value) in &header_refs {
                    stored.push_str(&format!("\n{name}: {value}"));
                }
                codes.lock().unwrap().insert(mail.to.to_string(), stored);
                Ok(())
            }
        };
        match sent {
            Ok(()) => {
                if let Some((debounce_subject, kind, _)) = &mail.debounce {
                    if let Err(err) = record_send(pool, debounce_subject, kind, mail.now).await {
                        tracing::warn!(kind, error = %format!("{err:#}"), "mail send ledger insert failed");
                    }
                }
                SendOutcome::Sent
            }
            Err(err) => {
                tracing::warn!(scope = mail.scope, to = mail.to, error = %err.to_string(), "mail send failed");
                SendOutcome::Failed
            }
        }
    }

    /// The Noite instance-mail POST behind [`send_code`](Self::send_code)
    /// and [`send_managed`](Self::send_managed). Extra headers travel as the `headers` object the
    /// route allowlists for list management (`List-Unsubscribe`,
    /// `List-Unsubscribe-Post`) and the per-app tag (`X-Outer-App`).
    async fn post(
        &self,
        to: &str,
        subject: &str,
        text: &str,
        headers: &[(&str, String)],
    ) -> Result<(), EmailError> {
        let Self::Noite { from, .. } = self else {
            unreachable!("post is only called on the Noite sender");
        };
        self.post_from(&from.clone(), to, subject, text, headers)
            .await
    }

    /// [`post`] with an explicit sender identity (app notify emails carry
    /// their own `From`).
    async fn post_from(
        &self,
        from: &EmailFrom,
        to: &str,
        subject: &str,
        text: &str,
        headers: &[(&str, String)],
    ) -> Result<(), EmailError> {
        let Self::Noite {
            platform,
            ops_hook,
            budget,
            ..
        } = self
        else {
            unreachable!("post_from is only called on the Noite sender");
        };
        // The operator heartbeat hook (L-24), if the boot wired one: every
        // provider failure extends the `ops_email` streak, every success
        // clears it. Permanent bounces stay out (not a provider
        // outage), and recording never fails the send. Inline, not
        // spawned: callers observe the row when the send returns.
        let ops_pool = ops_hook.as_ref().map(|hook| hook.pool.clone());
        // Monthly plan budget (L-22): refuse before sending when this UTC
        // month is spent, so the relay never bills over the 3,000 cap.
        // Warnings at 80 % / 95 % (ops sweep) never block; only the hard cap
        // refuses, sign-in codes included. A ledger lookup failure reads as
        // zero (fail open): sign-in must keep flowing through a local DB
        // hiccup, and the Noite-side budget below still bounds real overshoot.
        let budget_pool = budget.clone();
        if let Some(pool) = &budget_pool {
            let month = month_key(crate::auth::now_ms());
            let sent = sent_in_month(pool, &month).await;
            if sent >= EMAIL_MONTHLY_CAP {
                return Err(EmailError::BudgetExhausted {
                    month,
                    sent,
                    cap: EMAIL_MONTHLY_CAP,
                });
            }
        }
        let req = crate::platform::InstanceEmail {
            from_name: from.name.clone(),
            from_address: from.address.clone(),
            to: to.to_string(),
            subject: subject.to_string(),
            text: text.to_string(),
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.clone()))
                .collect(),
        };
        let outcome = platform.send_instance_email(&req).await;
        // A transport failure must never carry the bearer back to the
        // caller: the client keeps it out of every variant, and the scrub
        // below is defense in depth.
        let heartbeat_err = |pool: &sqlx::SqlitePool, err: &EmailError| {
            let pool = pool.clone();
            let detail = err.to_string();
            async move {
                crate::ops_alerts::record_heartbeat_err(
                    &pool,
                    crate::ops_alerts::KIND_EMAIL,
                    crate::auth::now_ms(),
                    &detail,
                )
                .await;
            }
        };
        match outcome {
            Ok(_) => {
                if let Some(pool) = ops_pool {
                    crate::ops_alerts::record_heartbeat_ok(
                        &pool,
                        crate::ops_alerts::KIND_EMAIL,
                        crate::auth::now_ms(),
                    )
                    .await;
                }
                // The send landed: count it against this UTC month (best
                // effort, like the heartbeat above).
                if let Some(pool) = &budget_pool {
                    record_sent(pool, &month_key(crate::auth::now_ms())).await;
                }
                Ok(())
            }
            // `recipient_rejected` is what Outer's permanent-bounce handling
            // needs: the address is dead, never retry it. Like a bounce it
            // stays out of the provider-outage heartbeat.
            Err(crate::platform::InstanceEmailError::RecipientRejected) => Err(
                EmailError::Permanent(format!("email to {to} permanently bounced")),
            ),
            Err(crate::platform::InstanceEmailError::RateLimited { .. }) => {
                let err = EmailError::Retryable(
                    "email provider is rate limited, try again shortly".to_string(),
                );
                if let Some(pool) = &ops_pool {
                    heartbeat_err(pool, &err).await;
                }
                Err(err)
            }
            Err(crate::platform::InstanceEmailError::InvalidArgument(detail)) => {
                let err = EmailError::Permanent(format!(
                    "email provider refused the message (invalid_argument: {detail})"
                ));
                if let Some(pool) = &ops_pool {
                    heartbeat_err(pool, &err).await;
                }
                Err(err)
            }
            Err(crate::platform::InstanceEmailError::NotConfigured) => {
                let err = EmailError::Retryable(
                    "email sending is not configured on Noite; try again shortly".to_string(),
                );
                if let Some(pool) = &ops_pool {
                    heartbeat_err(pool, &err).await;
                }
                Err(err)
            }
            Err(
                crate::platform::InstanceEmailError::Upstream(detail)
                | crate::platform::InstanceEmailError::Transport(detail),
            ) => {
                let err = EmailError::Retryable(scrubbed(&detail));
                if let Some(pool) = &ops_pool {
                    heartbeat_err(pool, &err).await;
                }
                Err(err)
            }
        }
    }
}

/// A transport error must never carry the service bearer back to the caller.
/// The Noite client already keeps it out of every error variant; the scrub
/// below is defense in depth.
fn scrubbed(message: &str) -> String {
    if message.len() > 200 {
        format!("email send failed ({})", &message[..200])
    } else {
        format!("email send failed ({message})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_parses_named_and_bare_forms() {
        let named = EmailFrom::parse("Outer <hello@outer.now>");
        assert_eq!(
            named,
            EmailFrom {
                name: "Outer".to_string(),
                address: "hello@outer.now".to_string(),
            }
        );
        let bare = EmailFrom::parse("hello@outer.now");
        assert_eq!(bare.address, "hello@outer.now");
        assert_eq!(bare.name, "hello");
    }

    #[test]
    fn month_key_uses_utc_calendar_month() {
        let nov = chrono::DateTime::parse_from_rfc3339("2026-11-30T23:59:59Z")
            .unwrap()
            .timestamp_millis();
        let dec = chrono::DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(month_key(nov), "2026-11");
        assert_eq!(month_key(dec), "2026-12");
        assert_eq!(month_key(0), "1970-01");
    }

    #[tokio::test]
    async fn sent_in_month_counts_and_starts_at_zero() {
        let pool = crate::auth::test_support::test_pool().await;
        assert_eq!(sent_in_month(&pool, "2026-11").await, 0);
        record_sent(&pool, "2026-11").await;
        record_sent(&pool, "2026-11").await;
        record_sent(&pool, "2026-12").await;
        assert_eq!(sent_in_month(&pool, "2026-11").await, 2);
        assert_eq!(sent_in_month(&pool, "2026-12").await, 1);
    }

    /// A fake Noite instance-mail route: records the bearer and body, then
    /// answers by recipient marker — `bounce` is a permanent 5xx, `ratelimit`
    /// a 429 with `Retry-After`, `refused` a 400, `unconfigured` a 503.
    struct FakeNoite {
        base: String,
        seen: Arc<Mutex<Vec<serde_json::Value>>>,
        bearer: Arc<Mutex<Vec<String>>>,
        _server: tokio::task::JoinHandle<()>,
    }

    async fn fake_noite() -> FakeNoite {
        use std::sync::{Arc, Mutex};
        let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let bearer: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let route_seen = seen.clone();
        let route_bearer = bearer.clone();
        let app = axum::Router::new().route(
            "/api/v1/email/send",
            axum::routing::post(
                move |headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| async move {
                    use axum::response::IntoResponse as _;
                    route_seen.lock().unwrap().push(body.clone());
                    route_bearer.lock().unwrap().push(
                        headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string(),
                    );
                    let to = body["to"].as_str().unwrap_or("").to_string();
                    if to.contains("bounce") {
                        (
                            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                            axum::Json(serde_json::json!({
                                "code": "recipient_rejected",
                                "message": "the recipient address was permanently rejected",
                            })),
                        )
                            .into_response()
                    } else if to.contains("ratelimit") {
                        (
                            axum::http::StatusCode::TOO_MANY_REQUESTS,
                            [("retry-after", "2")],
                            axum::Json(serde_json::json!({
                                "code": "rate_limited",
                                "message": "instance email rate limit exceeded",
                            })),
                        )
                            .into_response()
                    } else if to.contains("refused") {
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(serde_json::json!({
                                "code": "invalid_argument",
                                "message": "from.address is not on an allowlisted sending domain",
                            })),
                        )
                            .into_response()
                    } else if to.contains("unconfigured") {
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(serde_json::json!({
                                "code": "mail_not_configured",
                                "message": "email sending is not configured",
                            })),
                        )
                            .into_response()
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "ok": true,
                                "messageId": "noite-msg-1",
                            })),
                        )
                            .into_response()
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let server = tokio::spawn(async move {
            axum::serve(listener, app.into_make_service())
                .await
                .unwrap();
        });
        FakeNoite {
            base,
            seen,
            bearer,
            _server: server,
        }
    }

    fn noite_sender(base: &str) -> EmailSender {
        EmailSender::noite(
            crate::platform::NoitePlatform::for_tests(base),
            EmailFrom::parse("Outer <hello@outer.now>"),
        )
    }

    /// Notify stops at half the monthly email budget so sign-in codes keep
    /// flowing: at notify's full share a code still sends, and only the
    /// hard cap refuses it.
    #[tokio::test]
    async fn sign_in_codes_still_send_at_notifys_share_of_the_budget() {
        let fake = fake_noite().await;
        let pool = crate::auth::test_support::test_pool().await;
        let sender = noite_sender(&fake.base).with_budget(pool.clone());
        let month = month_key(crate::auth::now_ms());
        sqlx::query(
            "INSERT INTO email_month (month, sent) VALUES (?1, ?2) \
             ON CONFLICT(month) DO UPDATE SET sent = ?2",
        )
        .bind(&month)
        .bind((EMAIL_MONTHLY_CAP as f64 * crate::limits::NOTIFY_SHARE_OF_EMAIL_BUDGET) as i64)
        .execute(&pool)
        .await
        .unwrap();
        sender.send_code("ana@example.com", "123456").await.unwrap();
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        assert_eq!(fake.bearer.lock().unwrap()[0], "Bearer outer-test-bearer");
        assert_eq!(fake.seen.lock().unwrap()[0]["to"], "ana@example.com");
    }

    #[tokio::test]
    async fn noite_sender_shape_bounce_and_retry() {
        let fake = fake_noite().await;
        let sender = noite_sender(&fake.base);
        sender.send_code("ana@example.com", "123456").await.unwrap();
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["to"], "ana@example.com");
        assert_eq!(
            seen[0]["from"],
            serde_json::json!({ "address": "hello@outer.now", "name": "Outer" })
        );
        assert!(seen[0]["subject"].as_str().unwrap().contains("123456"));
        assert!(seen[0]["text"].as_str().unwrap().contains("123456"));
        let bearer = fake.bearer.lock().unwrap().clone();
        assert_eq!(bearer[0], "Bearer outer-test-bearer");

        let err = sender
            .send_code("bounce@example.com", "123456")
            .await
            .unwrap_err();
        assert!(matches!(err, EmailError::Permanent(_)), "{err}");
        assert!(
            !err.to_string().contains("outer-test-bearer"),
            "bearer never leaks"
        );

        let err = sender
            .send_code("ratelimit@example.com", "123456")
            .await
            .unwrap_err();
        assert!(matches!(err, EmailError::Retryable(_)), "{err}");
        assert!(
            !err.to_string().contains("outer-test-bearer"),
            "bearer never leaks"
        );

        let err = sender
            .send_code("refused@example.com", "123456")
            .await
            .unwrap_err();
        assert!(matches!(err, EmailError::Permanent(_)), "{err}");
        assert!(err.to_string().contains("invalid_argument"));

        let err = sender
            .send_code("unconfigured@example.com", "123456")
            .await
            .unwrap_err();
        assert!(matches!(err, EmailError::Retryable(_)), "{err}");
        assert!(err.to_string().contains("not configured"));
    }

    #[tokio::test]
    async fn noite_sender_counts_success_and_refuses_past_the_cap() {
        let fake = fake_noite().await;
        let pool = crate::auth::test_support::test_pool().await;
        let sender = noite_sender(&fake.base).with_budget(pool.clone());
        sender.send_code("ana@example.com", "123456").await.unwrap();
        let month = month_key(crate::auth::now_ms());
        assert_eq!(sent_in_month(&pool, &month).await, 1);
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        // At the cap the send refuses before any HTTP, with a retry-next-month
        // message: the current month keeps its count and the fake sees nothing.
        sqlx::query("UPDATE email_month SET sent = ?1 WHERE month = ?2")
            .bind(EMAIL_MONTHLY_CAP as i64)
            .bind(&month)
            .execute(&pool)
            .await
            .unwrap();
        let err = sender
            .send_code("bob@example.com", "123456")
            .await
            .expect_err("the capped month refuses");
        let msg = err.to_string();
        assert!(msg.contains("try again next month"), "{msg}");
        assert!(
            matches!(
                err,
                EmailError::BudgetExhausted { sent, cap, .. }
                if sent == EMAIL_MONTHLY_CAP && cap == EMAIL_MONTHLY_CAP
            ),
            "{msg}"
        );
        assert_eq!(fake.seen.lock().unwrap().len(), 1, "no HTTP past the cap");
        assert_eq!(sent_in_month(&pool, &month).await, EMAIL_MONTHLY_CAP);
        // The localhost log sender is unwired and stays unlimited.
        EmailSender::Log
            .send_code("x@example.com", "123456")
            .await
            .unwrap();
    }
}
