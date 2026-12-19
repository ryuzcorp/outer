//! The abuse report (`/.outer/report`, spec §15.2): one product handler
//! shared by the public proxy relay and the signed edge decision server.
//!
//! The form, validation, per-client rate budget, `moderation_check` queue
//! row and after-live crawl trigger live here so the two entry points can
//! never drift. The callers differ only in how they obtain the body and the
//! attested client: the relay streams the request through the public host,
//! the edge receives both inside Noite's signed v2 hook body. Everything
//! after that — including the no-store/noindex disposition — is identical.

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use sqlx::SqlitePool;

use crate::apps;
use crate::auth::limits;
use crate::config::CrawlConfig;
use crate::http::proxy::CrawlHooks;
use crate::moderation::crawl;

/// The canonical product-owned report path on every app host.
pub const PATH: &str = "/.outer/report";
/// The legacy alias the relay has always answered (unchanged there).
pub const LEGACY_PATH: &str = "/_outer/report";
/// Most report form bytes either entry point accepts, before decoding.
pub const MAX_BODY_BYTES: usize = 16 * 1024;

/// One report-handler answer, before transport headers are attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The GET form.
    Form,
    /// A queued report.
    Received,
    /// A form that failed validation, carrying the human sentence.
    Invalid(&'static str),
    /// The decoded form exceeded [`MAX_BODY_BYTES`].
    TooLarge,
    /// The client's hourly report budget is spent.
    TooMany { retry_after: u64 },
    /// The report path with a method it does not answer (relay parity:
    /// other methods used to fall through to "no such page").
    NotFound,
}

/// A rendered reply: status, body and nothing transport-specific. The relay
/// wraps it in a [`Response`] with [`response`]; the edge maps it into its
/// signed answer without cookies or redirects.
pub struct Rendered {
    pub status: StatusCode,
    pub content_type: &'static str,
    pub body: String,
    pub retry_after: Option<u64>,
}

impl Reply {
    pub fn render(self) -> Rendered {
        let html = |status: StatusCode, body: String| Rendered {
            status,
            content_type: "text/html; charset=utf-8",
            body,
            retry_after: None,
        };
        let plain = |status: StatusCode, body: &str| Rendered {
            status,
            content_type: "text/plain; charset=utf-8",
            body: body.to_string(),
            retry_after: None,
        };
        match self {
            Reply::Form => html(StatusCode::OK, form_html()),
            Reply::Received => html(StatusCode::OK, received_html()),
            Reply::Invalid(message) => html(
                StatusCode::BAD_REQUEST,
                format!(
                    "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
                     <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
                     <title>Report not sent</title></head>\
                     <body><main><h1>Report not sent</h1>\
                     <p>{}</p><p><a href=\"{PATH}\">Back to the form</a></p>\
                     </main></body></html>",
                    html_escape(message)
                ),
            ),
            Reply::TooLarge => plain(StatusCode::PAYLOAD_TOO_LARGE, "report too large"),
            Reply::TooMany { retry_after } => Rendered {
                retry_after: Some(retry_after),
                ..plain(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many reports; try again later",
                )
            },
            Reply::NotFound => plain(StatusCode::NOT_FOUND, "no such page"),
        }
    }
}

/// The public relay's answer: the one private, non-indexable disposition
/// both entry points agree on.
pub fn response(reply: Reply) -> Response {
    let rendered = reply.render();
    let mut builder = Response::builder()
        .status(rendered.status)
        .header("cache-control", "no-store")
        .header("x-robots-tag", "noindex, nofollow")
        .header("content-type", rendered.content_type);
    if let Some(retry_after) = rendered.retry_after {
        builder = builder.header("retry-after", retry_after.to_string());
    }
    builder.body(Body::from(rendered.body)).unwrap()
}

fn form_html() -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>Report this app</title></head>\
         <body><main><h1>Report this app</h1>\
         <p>If this app is phishing, abusive or otherwise harmful, tell us. \
         A human reviews every report.</p>\
         <form method=\"post\" action=\"{PATH}\">\
         <p><label>What is wrong?<br><select name=\"reason\">\
         <option value=\"phishing\">Phishing or fake login</option>\
         <option value=\"profanity\">Hate or severe profanity</option>\
         <option value=\"spam\">Spam or scam</option>\
         <option value=\"abuse\">Abuse or harassment</option>\
         <option value=\"other\">Something else</option>\
         </select></label></p>\
         <p><label>What did you see?<br>\
         <textarea name=\"details\" rows=\"6\" cols=\"48\" required></textarea></label></p>\
         <p><button type=\"submit\">Send report</button></p></form>\
         <p>Prefer email? Write to abuse@outer.now.</p>\
         </main></body></html>"
    )
}

fn received_html() -> String {
    "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
     <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
     <title>Report received</title></head>\
     <body><main><h1>Thanks — report received</h1>\
     <p>A human reviews every report. If the app is harmful, it will be \
     held or suspended soon.</p></main></body></html>"
        .to_string()
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
/// A report may start an immediate re-crawl only for a clean, awake app:
/// a sleeping fleet is never woken by a report, and a held or suspended
/// app keeps the sweep/admin path until its state clears.
fn report_crawl_due(app: &apps::App) -> bool {
    app.moderation_state == apps::ModerationState::Ok && app.asleep_since.is_none()
}

/// Validate, rate-limit per client, record the `report` row and kick off a
/// re-crawl when the hooks are wired. The quota claim and queue insert share
/// one `BEGIN IMMEDIATE` transaction, so a failed queue write never spends a
/// client's report slot. `Err` is an internal failure (rate ledger or queue
/// write): the relay answers 500 and the edge fails closed, never with a
/// fabricated report status.
pub async fn submit(
    pool: &SqlitePool,
    app: &apps::App,
    client: Option<&str>,
    bytes: &[u8],
    crawl_hooks: Option<&CrawlHooks>,
    now: i64,
) -> anyhow::Result<Reply> {
    if bytes.len() > MAX_BODY_BYTES {
        return Ok(Reply::TooLarge);
    }
    let fields = crawl::parse_form(bytes);
    let (reason, details) = match crawl::normalize_report(
        fields.get("reason").map(String::as_str).unwrap_or(""),
        fields.get("details").map(String::as_str).unwrap_or(""),
    ) {
        Ok(pair) => pair,
        Err(message) => return Ok(Reply::Invalid(message)),
    };
    let per_hour = crawl_hooks
        .map(|hooks| hooks.cfg.reports_per_hour)
        .unwrap_or_else(|| CrawlConfig::default().reports_per_hour);
    let subject = format!("report-ip:{}", client.unwrap_or("unknown"));
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(retry_after) =
        limits::check_and_record_in(&mut tx, &subject, "report", per_hour, 3_600_000, now).await?
    {
        tx.commit().await?;
        return Ok(Reply::TooMany { retry_after });
    }
    if let Err(err) = crawl::record_report_in(
        &mut tx,
        &app.id,
        app.last_deploy_sha.as_deref(),
        &reason,
        &details,
        now,
    )
    .await
    {
        let _ = tx.rollback().await;
        return Err(err);
    }
    tx.commit().await?;
    // Crawl the reported app right away when the hooks are wired (failures
    // fail open; the sweep retries). Without hooks the row still queues for
    // the admin and the sweep. The hooks and the one crawl policy are the
    // proxy's; this module starts no task of its own. A sleeping app is
    // never woken by a report crawl.
    if let Some(hooks) = crawl_hooks.cloned() {
        if report_crawl_due(app) {
            let pool = pool.clone();
            let owned = app.clone();
            tokio::spawn(async move {
                let Some((fetch, page_root)) =
                    crawl::fetch_for(&owned, hooks.hosted.as_ref(), hooks.cfg.page_timeout)
                else {
                    return;
                };
                match crawl::crawl_app_at(
                    &pool,
                    &owned,
                    &fetch,
                    hooks.jev.as_ref(),
                    &hooks.cfg,
                    now,
                    &page_root,
                )
                .await
                {
                    Ok((_result, effects)) => {
                        crawl::apply_effects(&hooks.effects, &owned, &effects).await;
                    }
                    Err(err) => {
                        tracing::warn!(slug = %owned.slug, error = %format!("{err:#}"), "report-triggered crawl failed");
                    }
                }
            });
        }
    }
    Ok(Reply::Received)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apps::Visibility;
    use sqlx::SqlitePool;

    fn app() -> apps::App {
        apps::App {
            id: "app-1".to_string(),
            slug: "shop".to_string(),
            owner_id: "a1".to_string(),
            name: None,
            uid: None,
            port: None,
            internal_port: None,
            visibility: Visibility::Public,
            moderation_state: apps::ModerationState::Ok,
            desired_state: crate::apps::serving::DesiredState::Running,
            paused_reason: None,
            asleep_since: None,
            last_request_at: None,
            last_deploy_sha: Some("a".repeat(40)),
            last_activity_at: 0,
            expired_at: None,
            downgraded_stopped_at: None,
            created_at: 0,
            always_on: false,
            access_mode: crate::access::AccessMode::Open,
            access_hash: None,
            access_version: 0,
            adults_only: false,
            notify_owner: true,
            notify_token_gen: 0,
            browser_telemetry: false,
            platform: crate::platform::PlatformKind::Noite,
            noite_project_id: Some("h-1".to_string()),
            preview_sha: None,
            preview_updated_at: None,
            preview_port: None,
            preview_internal_port: None,
        }
    }

    async fn pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) \
             VALUES ('a1', 'owner@example.com', 0, 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        (dir, pool)
    }

    async fn reports(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM moderation_check WHERE stage = 'report'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn form_and_submit_share_validation_and_queue_one_row() {
        let (_dir, pool) = pool().await;
        let form = Reply::Form.render();
        assert_eq!(form.status, StatusCode::OK);
        assert!(form.body.contains(&format!("action=\"{PATH}\"")));

        let reply = submit(
            &pool,
            &app(),
            Some("203.0.113.9"),
            b"reason=phishing&details=fake+login",
            None,
            1_000,
        )
        .await
        .unwrap();
        assert_eq!(reply, Reply::Received);
        assert_eq!(reports(&pool).await, 1);

        let reply = submit(
            &pool,
            &app(),
            Some("203.0.113.9"),
            b"reason=%3Cscript%3E&details=x",
            None,
            1_000,
        )
        .await
        .unwrap();
        assert!(matches!(reply, Reply::Invalid(_)));
        assert_eq!(reports(&pool).await, 1, "an invalid report queues nothing");
    }

    #[tokio::test]
    async fn per_client_budget_and_size_cap_are_in_the_shared_handler() {
        let (_dir, pool) = pool().await;
        for i in 0..5 {
            let reply = submit(
                &pool,
                &app(),
                Some("203.0.113.9"),
                b"reason=spam&details=x",
                None,
                1_000 + i,
            )
            .await
            .unwrap();
            assert_eq!(reply, Reply::Received, "report {i}");
        }
        let second = submit(
            &pool,
            &app(),
            Some("203.0.113.9"),
            b"reason=spam&details=y",
            None,
            1_010,
        )
        .await
        .unwrap();
        assert!(matches!(second, Reply::TooMany { .. }));

        // A different attested client has its own budget.
        let other = submit(
            &pool,
            &app(),
            Some("198.51.100.7"),
            b"reason=spam&details=z",
            None,
            1_010,
        )
        .await
        .unwrap();
        assert_eq!(other, Reply::Received);

        let oversized = vec![b'a'; MAX_BODY_BYTES + 1];
        let reply = submit(&pool, &app(), Some("203.0.113.9"), &oversized, None, 1_020)
            .await
            .unwrap();
        assert_eq!(reply, Reply::TooLarge);
    }

    #[tokio::test]
    async fn failed_queue_insert_leaves_the_report_quota_unspent() {
        let (_dir, pool) = pool().await;
        sqlx::query(
            "CREATE TRIGGER fail_report_insert BEFORE INSERT ON moderation_check \
             WHEN NEW.stage = 'report' \
             BEGIN SELECT RAISE(ABORT, 'queue unavailable'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let failed = submit(
            &pool,
            &app(),
            Some("203.0.113.9"),
            b"reason=spam&details=x",
            None,
            1_000,
        )
        .await;
        assert!(failed.is_err(), "the queue write must fail the request");
        assert_eq!(reports(&pool).await, 0, "no report row was queued");
        let claimed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rate_limit_events \
             WHERE subject = 'report-ip:203.0.113.9' AND action = 'report'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(claimed, 0, "a failed queue write spends no quota slot");

        sqlx::query("DROP TRIGGER fail_report_insert")
            .execute(&pool)
            .await
            .unwrap();
        for i in 0..5 {
            let reply = submit(
                &pool,
                &app(),
                Some("203.0.113.9"),
                b"reason=spam&details=x",
                None,
                1_000 + i,
            )
            .await
            .unwrap();
            assert_eq!(reply, Reply::Received, "corrected retry {i}");
        }
        let sixth = submit(
            &pool,
            &app(),
            Some("203.0.113.9"),
            b"reason=spam&details=x",
            None,
            1_010,
        )
        .await
        .unwrap();
        assert!(matches!(sixth, Reply::TooMany { .. }));
        assert_eq!(reports(&pool).await, 5);
    }

    #[tokio::test]
    async fn concurrent_reports_claim_each_slot_at_most_once() {
        let (_dir, pool) = pool().await;
        let mut handles = Vec::new();
        for i in 0..12 {
            let pool = pool.clone();
            let app = app();
            handles.push(tokio::spawn(async move {
                submit(
                    &pool,
                    &app,
                    Some("203.0.113.9"),
                    b"reason=spam&details=x",
                    None,
                    1_000 + i,
                )
                .await
            }));
        }
        let mut received = 0;
        let mut limited = 0;
        for handle in handles {
            match handle.await.unwrap().unwrap() {
                Reply::Received => received += 1,
                Reply::TooMany { .. } => limited += 1,
                other => panic!("unexpected reply {other:?}"),
            }
        }
        assert_eq!((received, limited), (5, 7));
        assert_eq!(reports(&pool).await, 5);
        let claimed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM rate_limit_events \
             WHERE subject = 'report-ip:203.0.113.9' AND action = 'report'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(claimed, 5);
    }

    #[test]
    fn report_crawl_never_wakes_a_sleeping_app() {
        assert!(report_crawl_due(&app()), "an awake, clean app crawls now");
        let mut sleeping = app();
        sleeping.asleep_since = Some(1);
        assert!(!report_crawl_due(&sleeping), "a report must not wake it");
        let mut held = app();
        held.moderation_state = apps::ModerationState::Held;
        assert!(!report_crawl_due(&held));
    }
}
