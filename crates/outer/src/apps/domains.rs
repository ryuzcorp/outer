//! Custom domains (spec §7.7, Pro, one per app): validation, the
//! `app_domain` rows, and the Cloudflare for SaaS calls behind the MCP
//! `add_domain` / `remove_domain` / `list_domains` tools, the console
//! Settings card, the app proxy, and `delete_app`.
//!
//! `add_domain` registers the hostname as a Cloudflare for SaaS custom
//! hostname with HTTP DCV, stores the row as `pending`, and returns the DNS
//! records the user creates at their provider
//! (`CNAME <hostname> → <cname_target>`). `refresh_domain` re-reads the
//! hostname from Cloudflare (the GET endpoint is the source of truth for
//! onboarding state) and moves the row `pending → active|failed`. The proxy
//! serves only `active` rows; `pending`/`failed` ones get a setup page.

use crate::apps::data_intent::{self, DomainArmError, DomainIntent, DomainOperation};
use crate::apps::migration::WriteDenied;
use crate::cloudflare::purge_host_cache;
use crate::cloudflare::{CfError, CustomHostname, CustomHostnames};

/// One custom domain on an app, as agents and the console see it.
#[derive(Debug, Clone)]
pub struct DomainView {
    pub hostname: String,
    pub status: String,
    pub ssl_status: String,
    /// Where the user's CNAME points (`domains.<platform domain>`).
    pub cname_target: String,
    /// TXT records to create at the user's DNS (ownership + DCV), if known.
    pub txt_records: Vec<TxtRecord>,
    /// Why a `failed` domain failed (the Cloudflare status text).
    pub reason: Option<String>,
}

/// One TXT record the user creates at their DNS provider.
#[derive(Debug, Clone)]
pub struct TxtRecord {
    pub name: String,
    pub value: String,
}

/// Why a domain call was refused. Every variant carries the human text: the
/// MCP layer maps it to a `ToolError`, the console to `{error, message,
/// user_message}` with the same codes.
#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    /// The hostname breaks the shape rules or names something reserved.
    #[error("{0}")]
    InvalidArgument(String),
    /// Free plan: custom domains are Pro-only (spec §7.7).
    #[error("custom domains need Outer Pro")]
    ProRequired,
    /// The app already has its one domain.
    #[error("app {0:?} already has custom domain {1:?}")]
    AlreadyHas(String, String),
    /// The hostname is taken: by another app here, or by some zone at
    /// Cloudflare already.
    #[error("hostname {0:?} is already registered")]
    Conflict(String),
    /// No such domain on the app.
    #[error("no custom domain {0:?} on app {1:?}")]
    NotFound(String, String),
    /// The app is being moved, or an earlier custom-domain change still has
    /// an unresolved remote outcome. Never a transient hideable state: the
    /// caller must retry the same change or wait for the operation.
    #[error("{0}")]
    Busy(String),
    /// The server has no Cloudflare zone configured, or Cloudflare failed.
    #[error("{0}")]
    Unavailable(String),
    /// The database or something else broke mid-call.
    #[error("internal: {0}")]
    Internal(String),
}

pub fn internal(err: impl Into<anyhow::Error>) -> DomainError {
    DomainError::Internal(format!("{:#}", err.into()))
}

impl DomainError {
    /// The spec §8.3 code the MCP tool and the console endpoint report.
    pub fn code(&self) -> &'static str {
        match self {
            DomainError::InvalidArgument(_) => "invalid_argument",
            DomainError::ProRequired => "payment_required",
            DomainError::AlreadyHas(_, _) => "invalid_argument",
            DomainError::Conflict(_) => "invalid_argument",
            DomainError::NotFound(_, _) => "not_found",
            DomainError::Busy(_) => "conflict",
            DomainError::Unavailable(_) => "internal",
            DomainError::Internal(_) => "internal",
        }
    }

    /// The human sentence the agent relays word for word (spec §8.3). Plans
    /// are named, never priced: commerce guidelines forbid promoting an
    /// upgrade on the agent surface.
    pub fn user_message(&self, plans_url: &str) -> String {
        match self {
            DomainError::InvalidArgument(_)
            | DomainError::AlreadyHas(_, _)
            | DomainError::Conflict(_)
            | DomainError::NotFound(_, _)
            | DomainError::Busy(_) => self.to_string(),
            DomainError::ProRequired => format!(
                "Custom domains are a Pro feature, not included on the Free plan — plans: {plans_url}."
            ),
            DomainError::Unavailable(_) => self.to_string(),
            DomainError::Internal(_) => "Something broke on Outer's side; try again in a bit.".to_string(),
        }
    }
}

/// Lowercase, strip one trailing dot, then enforce the DNS shape: ≤ 253
/// chars total, labels of 1–63 `[a-z0-9-]` not starting or ending with `-`.
/// Non-ASCII is refused with a pointer at the punycode form (no IDN
/// conversion server-side: what the user registers must be exactly what the
/// DNS and the `Host` header carry). IPs never qualify (a custom domain is
/// a name the user points at us with a CNAME).
pub fn normalize_hostname(raw: &str) -> Result<String, DomainError> {
    let host = raw.trim().trim_matches('.').to_lowercase();
    let bad = |why: &str| DomainError::InvalidArgument(format!("bad hostname {raw:?}: {why}"));
    if host.is_empty() || host.len() > 253 {
        return Err(bad("use a DNS name of 1-253 characters"));
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Err(bad(
            "use a DNS name, not an IP address (point a CNAME at us instead)",
        ));
    }
    if !host.is_ascii() {
        return Err(bad(
            "international names must use their punycode (xn--) form, exactly as registered in DNS",
        ));
    }
    let mut labels = 0;
    for label in host.split('.') {
        labels += 1;
        if label.is_empty() || label.len() > 63 {
            return Err(bad("each dot-separated label must be 1-63 characters"));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(bad("labels may only hold letters, digits and hyphens"));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(bad("labels may not start or end with a hyphen"));
        }
    }
    if labels < 2 {
        return Err(bad("use a full domain name like app.example.com"));
    }
    Ok(host)
}

/// Refuse our own platform and app hosts: a custom domain may never be
/// `outer.now`, a subdomain of it, an app host, or the CNAME target
/// itself (which would loop back onto the fallback origin).
pub fn check_platform(
    hostname: &str,
    platform_domain: &str,
    apps_domain: &str,
    cname_target: &str,
) -> Result<(), DomainError> {
    let clean = |d: &str| d.trim().trim_matches('.').to_lowercase();
    let platform = clean(platform_domain);
    let apps = clean(apps_domain);
    let under = |suffix: &str| {
        !suffix.is_empty() && (hostname == suffix || hostname.ends_with(&format!(".{suffix}")))
    };
    if under(&platform) || (apps != platform && under(&apps)) {
        return Err(DomainError::InvalidArgument(format!(
            "bad hostname {hostname:?}: custom domains can't be the platform domain or a subdomain of it"
        )));
    }
    if under(&cname_target.to_lowercase()) {
        return Err(DomainError::InvalidArgument(format!(
            "bad hostname {hostname:?}: that name serves Outer itself"
        )));
    }
    Ok(())
}

/// Where the user's CNAME points (spec §7.7): the zone's CNAME target,
/// which the operator points at the fallback origin.
pub fn cname_target(platform_domain: &str) -> String {
    format!("domains.{}", platform_domain.trim().trim_matches('.'))
}

fn view_of(
    hostname: String,
    status: String,
    ssl_status: String,
    reason: Option<String>,
    cname: String,
    live: Option<&CustomHostname>,
) -> DomainView {
    let mut txt_records = Vec::new();
    if let Some(live) = live {
        for rec in [&live.ownership_txt, &live.dcv_txt].into_iter().flatten() {
            if !rec.name.is_empty() && !rec.value.is_empty() {
                txt_records.push(TxtRecord {
                    name: rec.name.clone(),
                    value: rec.value.clone(),
                });
            }
        }
    }
    DomainView {
        hostname,
        status,
        ssl_status,
        reason,
        cname_target: cname,
        txt_records,
    }
}

/// The stored row for `hostname`, if any.
pub async fn stored(
    pool: &sqlx::SqlitePool,
    hostname: &str,
) -> Result<Option<StoredDomain>, DomainError> {
    sqlx::query_as::<_, StoredDomain>(
        "SELECT hostname, app_id, cf_custom_hostname_id, status, created_at FROM app_domain WHERE hostname = ?1",
    )
    .bind(hostname)
    .fetch_optional(pool)
    .await
    .map_err(internal)
}

/// One `app_domain` row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct StoredDomain {
    pub hostname: String,
    pub app_id: String,
    pub cf_custom_hostname_id: String,
    pub status: String,
    pub created_at: i64,
}

/// The app's domain row, if it has one (one per app, spec §7.7).
pub async fn stored_for_app(
    pool: &sqlx::SqlitePool,
    app_id: &str,
) -> Result<Option<StoredDomain>, DomainError> {
    sqlx::query_as::<_, StoredDomain>(
        "SELECT hostname, app_id, cf_custom_hostname_id, status, created_at \
         FROM app_domain WHERE app_id = ?1 ORDER BY created_at, rowid LIMIT 1",
    )
    .bind(app_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)
}

/// Add `hostname` to the app: Pro gate, shape rules, the one-per-app cap,
/// then the Cloudflare custom hostname (HTTP DCV). Returns the view with
/// the DNS records to show the user. The row lands `pending` (Cloudflare
/// validates the hostname and issues the certificate asynchronously);
/// `refresh_domain` moves it to `active`.
pub async fn add_domain(
    pool: &sqlx::SqlitePool,
    cf: Option<&CustomHostnames>,
    platform_domain: &str,
    apps_domain: &str,
    plan: &str,
    app: &crate::apps::App,
    hostname_raw: &str,
) -> Result<DomainView, DomainError> {
    if plan != "pro" {
        return Err(DomainError::ProRequired);
    }
    let hostname = normalize_hostname(hostname_raw)?;
    let target = cname_target(platform_domain);
    check_platform(&hostname, platform_domain, apps_domain, &target)?;
    if let Some(existing) = stored_for_app(pool, &app.id).await? {
        return Err(DomainError::AlreadyHas(app.slug.clone(), existing.hostname));
    }
    if stored(pool, &hostname).await?.is_some() {
        return Err(DomainError::Conflict(hostname));
    }
    let Some(cf) = cf else {
        return Err(DomainError::Unavailable(
            "custom domains aren't configured on this server (no Cloudflare zone)".to_string(),
        ));
    };
    // The durable admission is committed before the first Cloudflare call.
    // A resumed intent must look the hostname up first: the earlier request
    // may already have created the claim even though its acknowledgement was
    // lost. Only a definite empty lookup permits a second create.
    let intent = data_intent::arm_domain(pool, &app.id, DomainOperation::Add, &hostname, None)
        .await
        .map_err(|err| arm_error(app, err))?;
    let (created, origin) = if intent.resumed() {
        match cf.find_by_hostname(&hostname).await {
            Ok(Some(existing)) => {
                if existing.hostname != hostname {
                    tracing::warn!(
                        hostname = %hostname,
                        found = %existing.hostname,
                        "custom-domain resume lookup answered a different hostname; intent stays armed"
                    );
                    return Err(internal(anyhow::anyhow!(
                        "Cloudflare lookup for {hostname:?} answered {:?}",
                        existing.hostname
                    )));
                }
                if matches!(
                    existing.outer_app.as_deref(),
                    Some(owner) if owner != app.id
                ) {
                    // The claim is another app's: this add had no effect.
                    // Release our own intent and report the same conflict a
                    // fresh 409 would, without touching the foreign claim.
                    release_intent(pool, &intent).await;
                    return Err(DomainError::Conflict(hostname));
                }
                claim_adoption_allowed(pool, &app.id, &hostname, &existing).await?;
                (existing, CreateOrigin::Adopted)
            }
            Ok(None) => (
                create_or_release(pool, cf, &intent, &hostname).await?,
                CreateOrigin::Created,
            ),
            Err(err) => {
                // A lookup failure is not evidence the first POST never
                // landed. Leave the intent armed and do not issue a second
                // create.
                tracing::warn!(
                    hostname = %hostname,
                    error = %format!("{err:#}"),
                    "custom-domain resume lookup failed; intent stays armed"
                );
                return Err(DomainError::Unavailable(
                    "Couldn't verify the previous custom-domain request at Cloudflare; try again in a bit."
                        .to_string(),
                ));
            }
        }
    } else {
        (
            create_or_release(pool, cf, &intent, &hostname).await?,
            CreateOrigin::Created,
        )
    };

    match settle_add(pool, &intent, &created).await? {
        SettleAdd::Settled => {}
        SettleAdd::Held => {
            return Err(DomainError::Busy(format!(
                "app {:?} is being moved; custom-domain changes are refused until the operation ends",
                app.slug
            )));
        }
        SettleAdd::Occluded { existing } => {
            // We created this claim but cannot use it: remove our own
            // Cloudflare hostname, and clear the intent only after that
            // delete is acknowledged. An adopted claim belongs to someone
            // else; never delete it.
            if origin == CreateOrigin::Created {
                match cf.delete(&created.id).await {
                    Ok(()) => release_intent(pool, &intent).await,
                    Err(err) => {
                        tracing::warn!(
                            hostname = %hostname,
                            error = %format!("{err:#}"),
                            "custom-domain conflict compensation failed; intent stays armed"
                        );
                        return Err(map_cf(err));
                    }
                }
            }
            return Err(match existing {
                Some(existing) => DomainError::AlreadyHas(app.slug.clone(), existing),
                None => DomainError::Conflict(hostname),
            });
        }
    }

    // The POST may omit validation records: one GET fills in the DNS
    // records to show the user. A failed GET keeps the settled row; the
    // records arrive on the next refresh.
    let live = cf.get(&created.id).await.ok();
    let (status, ssl_status) = live
        .as_ref()
        .map(status_of)
        .unwrap_or_else(|| status_of(&created));
    if let Some(live) = &live {
        let (live_status, _) = status_of(live);
        if live_status != status_of(&created).0 {
            // A live POST-ack status change is a cache update, not part of
            // settlement; it never writes under a fence or across a row
            // whose identity changed.
            let _ = commit_status_exact(pool, &app.id, &hostname, &created.id, &live_status).await;
        }
    }
    Ok(view_of(
        hostname,
        status,
        ssl_status,
        None,
        target,
        live.as_ref(),
    ))
}

/// Decide whether a found Cloudflare claim may be adopted by this app.
///
/// A tagged claim is only adoptable by the app it names. A legacy untagged
/// claim may be an earlier attempt of ours, but only when no other app
/// already holds a settled row or another armed add for the same hostname;
/// anything ambiguous stays `Busy` with the intent armed.
async fn claim_adoption_allowed(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    hostname: &str,
    existing: &CustomHostname,
) -> Result<(), DomainError> {
    match existing.outer_app.as_deref() {
        Some(owner) if owner == app_id => Ok(()),
        Some(_) => Err(DomainError::Conflict(hostname.to_string())),
        None => {
            if legacy_claim_is_ambiguous(pool, app_id, hostname).await? {
                tracing::warn!(
                    hostname = %hostname,
                    intent_app = %app_id,
                    "legacy untagged claim is ambiguous; intent stays armed"
                );
                return Err(DomainError::Busy(format!(
                    "the existing custom hostname for {hostname:?} is ambiguous; an operator must resolve it"
                )));
            }
            Ok(())
        }
    }
}

/// A legacy untagged claim may be an earlier attempt of ours, but only when
/// no other app already holds a settled row or another armed add for the
/// same hostname. The answer is used by adoption and by purge teardown.
async fn legacy_claim_is_ambiguous(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    hostname: &str,
) -> Result<bool, DomainError> {
    let other_row: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM app_domain WHERE hostname = ?1 AND app_id <> ?2 LIMIT 1")
            .bind(hostname)
            .bind(app_id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    let other_intent: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM app_domain_intent \
         WHERE hostname = ?1 AND app_id <> ?2 AND operation = 'add' LIMIT 1",
    )
    .bind(hostname)
    .bind(app_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    Ok(other_row.is_some() || other_intent.is_some())
}

/// Whether the Cloudflare claim behind a settlement was created by this
/// attempt or adopted from an earlier lost acknowledgement. Only our own
/// create may be compensated with a delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreateOrigin {
    Created,
    Adopted,
}

/// The result of trying to commit one add settlement.
enum SettleAdd {
    Settled,
    /// The app's admission markers changed before the settlement committed;
    /// the intent and any claim stay for a retry.
    Held,
    /// The app already has a different domain row, or the hostname is held
    /// by another app. The intent stays armed; the caller decides whether
    /// its own created claim must be compensated.
    Occluded {
        existing: Option<String>,
    },
}

async fn create_or_release(
    pool: &sqlx::SqlitePool,
    cf: &CustomHostnames,
    intent: &DomainIntent,
    hostname: &str,
) -> Result<CustomHostname, DomainError> {
    match cf.create(hostname, intent.app_id()).await {
        Ok(created) => Ok(created),
        Err(err) => {
            let no_effect = cf_proven_no_effect(&err);
            let conflict = matches!(&err, CfError::Conflict(_));
            // A fresh intent cannot have created the claim this call is
            // conflicting with; a resumed one may own it, so only the fresh
            // case is a proven no-effect outcome.
            if no_effect || (conflict && !intent.resumed()) {
                release_intent(pool, intent).await;
            }
            Err(map_cf(err))
        }
    }
}

/// Clear an intent only for an outcome that proved no authoritative
/// Cloudflare effect. A failed clear is logged and leaves the row armed.
async fn release_intent(pool: &sqlx::SqlitePool, intent: &DomainIntent) {
    if let Err(err) = data_intent::clear_domain(pool, intent).await {
        tracing::warn!(
            app = %intent.app_id(),
            hostname = %intent.hostname(),
            intent = %intent.intent_id(),
            error = %format!("{err:#}"),
            "could not clear a proven no-effect custom-domain intent"
        );
    }
}

/// Commit one add settlement: exactly one app_domain row for this app and
/// hostname, plus the exact intent delete, in one immediate transaction.
async fn settle_add(
    pool: &sqlx::SqlitePool,
    intent: &DomainIntent,
    created: &CustomHostname,
) -> Result<SettleAdd, DomainError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(internal)?;
    if !markers_none(&mut tx, intent.app_id())
        .await
        .map_err(internal)?
    {
        tx.rollback().await.map_err(internal)?;
        return Ok(SettleAdd::Held);
    }
    let existing: Option<(String, String)> =
        sqlx::query_as("SELECT hostname, cf_custom_hostname_id FROM app_domain WHERE app_id = ?1")
            .bind(intent.app_id())
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
    if let Some((hostname, cf_id)) = existing {
        if hostname == intent.hostname() && cf_id == created.id {
            if !data_intent::clear_domain_conn(&mut tx, intent)
                .await
                .map_err(internal)?
            {
                tx.rollback().await.map_err(internal)?;
                return Err(internal(anyhow::anyhow!(
                    "domain intent {:?} vanished while settling an existing row",
                    intent.intent_id()
                )));
            }
            tx.commit().await.map_err(internal)?;
            return Ok(SettleAdd::Settled);
        }
        tx.rollback().await.map_err(internal)?;
        return Ok(SettleAdd::Occluded {
            existing: Some(hostname),
        });
    }
    let other: Option<i64> = sqlx::query_scalar("SELECT 1 FROM app_domain WHERE hostname = ?1")
        .bind(intent.hostname())
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;
    if other.is_some() {
        tx.rollback().await.map_err(internal)?;
        return Ok(SettleAdd::Occluded { existing: None });
    }
    let inserted = sqlx::query(
        "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(intent.hostname())
    .bind(intent.app_id())
    .bind(&created.id)
    .bind(status_of(created).0)
    .bind(crate::apps::now_ms())
    .execute(&mut *tx)
    .await;
    if let Err(err) = inserted {
        tx.rollback().await.map_err(internal)?;
        if is_unique_violation(&err) {
            return Ok(SettleAdd::Occluded { existing: None });
        }
        return Err(internal(err));
    }
    if !data_intent::clear_domain_conn(&mut tx, intent)
        .await
        .map_err(internal)?
    {
        tx.rollback().await.map_err(internal)?;
        return Err(internal(anyhow::anyhow!(
            "domain intent {:?} vanished while settling a new row",
            intent.intent_id()
        )));
    }
    tx.commit().await.map_err(internal)?;
    Ok(SettleAdd::Settled)
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.is_unique_violation())
}

/// True only when the app is not migrating and holds no lifecycle operation.
async fn markers_none(
    conn: &mut sqlx::SqliteConnection,
    app_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT migration_state, lifecycle_operation_id FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(matches!(row, Some((state, None)) if state == "none"))
}

/// True only when the app is not migrating and still holds exactly the
/// admitted purge operation, which is also still a purge row.
async fn purge_markers(
    conn: &mut sqlx::SqliteConnection,
    app_id: &str,
    operation_id: &str,
) -> Result<bool, sqlx::Error> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT migration_state, lifecycle_operation_id FROM app WHERE id = ?1")
            .bind(app_id)
            .fetch_optional(&mut *conn)
            .await?;
    if !matches!(
        row,
        Some((state, Some(lifecycle))) if state == "none" && lifecycle == operation_id
    ) {
        return Ok(false);
    }
    let kind: Option<String> = sqlx::query_scalar(
        "SELECT kind FROM app_lifecycle_op WHERE operation_id = ?1 AND app_id = ?2",
    )
    .bind(operation_id)
    .bind(app_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(kind.as_deref() == Some("purge"))
}

/// Re-read the app's domain from Cloudflare and move the stored status.
/// Returns the fresh view (with DNS records while still pending).
pub async fn refresh_domain(
    pool: &sqlx::SqlitePool,
    cf: Option<&CustomHostnames>,
    platform_domain: &str,
    app: &crate::apps::App,
) -> Result<DomainView, DomainError> {
    let row = stored_for_app(pool, &app.id)
        .await?
        .ok_or_else(|| DomainError::NotFound(String::new(), app.slug.clone()))?;
    let target = cname_target(platform_domain);
    let Some(cf) = cf else {
        return Ok(view_of(
            row.hostname,
            row.status,
            String::new(),
            None,
            target,
            None,
        ));
    };
    match cf.get(&row.cf_custom_hostname_id).await {
        Ok(live) => {
            let (status, ssl_status) = status_of(&live);
            let reason = (!live.is_active() && live.is_failed())
                .then(|| reason_of(&live))
                .flatten();
            if status != row.status {
                // DB-only cache update: same app, hostname and Cloudflare id,
                // in one immediate transaction. A fence or a replaced row
                // skips the write; it never promotes a status from a reread.
                let _ = commit_status_exact(
                    pool,
                    &row.app_id,
                    &row.hostname,
                    &row.cf_custom_hostname_id,
                    &status,
                )
                .await;
            }
            Ok(view_of(
                row.hostname,
                status,
                ssl_status,
                reason,
                target,
                Some(&live),
            ))
        }
        Err(CfError::NotFound) => {
            // Deleted at Cloudflare outside Outer: the row can never go
            // active. Mark it failed so the user sees why, instead of
            // polling a hostname that no longer exists. The write still
            // needs the exact row and no fence.
            let _ = commit_status_exact(
                pool,
                &row.app_id,
                &row.hostname,
                &row.cf_custom_hostname_id,
                "failed",
            )
            .await;
            Ok(view_of(
                row.hostname,
                "failed".to_string(),
                String::new(),
                Some("the custom hostname was removed at Cloudflare; remove it here and add it again".to_string()),
                target,
                None,
            ))
        }
        Err(err) => Err(map_cf(err)),
    }
}

/// Commit a Cloudflare-derived status only onto the exact stored row, and
/// only while the app is not fenced and holds no lifecycle operation.
async fn commit_status_exact(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    hostname: &str,
    cf_custom_hostname_id: &str,
    status: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if !markers_none(&mut *tx, app_id).await? {
        tx.rollback().await?;
        return Ok(false);
    }
    let updated = sqlx::query(
        "UPDATE app_domain SET status = ?1 \
         WHERE hostname = ?2 AND app_id = ?3 AND cf_custom_hostname_id = ?4",
    )
    .bind(status)
    .bind(hostname)
    .bind(app_id)
    .bind(cf_custom_hostname_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if updated != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// The app's domain with stored status only (no Cloudflare round trip),
/// for `list_domains` when the caller wants it cheap. The console and MCP
/// list paths use [`refresh_domain`] instead so the badges are live.
pub async fn list_domains(
    pool: &sqlx::SqlitePool,
    platform_domain: &str,
    app: &crate::apps::App,
) -> Result<Vec<DomainView>, DomainError> {
    let target = cname_target(platform_domain);
    let row = stored_for_app(pool, &app.id).await?;
    Ok(row
        .map(|r| view_of(r.hostname, r.status, String::new(), None, target, None))
        .into_iter()
        .collect())
}

/// Remove the app's domain: the Cloudflare delete must be acknowledged
/// (a 404 there is success — the hostname is gone either way), then the
/// exact stored row and its intent go in one immediate transaction, then the
/// edge cache for the host is purged. A Cloudflare outage keeps the row and
/// the armed intent: a dangling claim must stay addressable.
/// `expected` is the caller's `hostname`, when given: it must match the
/// stored row (normalized both sides) or the call is refused.
pub async fn remove_domain(
    pool: &sqlx::SqlitePool,
    cf: Option<&CustomHostnames>,
    purge: Option<&crate::cloudflare::CachePurge>,
    app: &crate::apps::App,
    expected: Option<&str>,
) -> Result<String, DomainError> {
    let row = stored_for_app(pool, &app.id)
        .await?
        .ok_or_else(|| DomainError::NotFound(String::new(), app.slug.clone()))?;
    if let Some(want) = expected {
        let want = normalize_hostname(want)?;
        if want != row.hostname {
            return Err(DomainError::InvalidArgument(format!(
                "{:?} has custom domain {:?}, not {want:?}",
                app.slug, row.hostname
            )));
        }
    }
    let intent = data_intent::arm_domain(
        pool,
        &app.id,
        DomainOperation::Remove,
        &row.hostname,
        Some(&row.cf_custom_hostname_id),
    )
    .await
    .map_err(|err| arm_error(app, err))?;
    if let Some(cf) = cf {
        match cf.delete(&row.cf_custom_hostname_id).await {
            Ok(()) => {}
            Err(err) => {
                if cf_proven_no_effect(&err) {
                    release_intent(pool, &intent).await;
                }
                return Err(map_cf(err));
            }
        }
    }
    settle_remove(pool, &intent, None).await?;
    purge_host_cache(purge, &row.hostname).await;
    Ok(row.hostname)
}

/// Commit one exact row delete plus its intent delete. `purge_operation`
/// selects the batch admission: Some(op) requires the app to still hold that
/// exact purge; None requires no migration and no lifecycle operation.
async fn settle_remove(
    pool: &sqlx::SqlitePool,
    intent: &DomainIntent,
    purge_operation: Option<&str>,
) -> Result<(), DomainError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(internal)?;
    let marker_ok = match purge_operation {
        Some(operation_id) => purge_markers(&mut tx, intent.app_id(), operation_id)
            .await
            .map_err(internal)?,
        None => markers_none(&mut tx, intent.app_id())
            .await
            .map_err(internal)?,
    };
    if !marker_ok {
        tx.rollback().await.map_err(internal)?;
        return Err(DomainError::Busy(format!(
            "app {:?} changed while its custom domain was being removed; retry the removal",
            intent.app_id()
        )));
    }
    let deleted = sqlx::query(
        "DELETE FROM app_domain \
         WHERE hostname = ?1 AND app_id = ?2 AND cf_custom_hostname_id = ?3",
    )
    .bind(intent.hostname())
    .bind(intent.app_id())
    .bind(intent.cf_custom_hostname_id().unwrap_or_default())
    .execute(&mut *tx)
    .await
    .map_err(internal)?
    .rows_affected();
    if deleted != 1 {
        tx.rollback().await.map_err(internal)?;
        return Err(DomainError::Busy(format!(
            "the stored custom domain for app {:?} changed while it was being removed; refresh and retry",
            intent.app_id()
        )));
    }
    if !data_intent::clear_domain_conn(&mut tx, intent)
        .await
        .map_err(internal)?
    {
        tx.rollback().await.map_err(internal)?;
        return Err(internal(anyhow::anyhow!(
            "domain intent {:?} vanished while settling a removal",
            intent.intent_id()
        )));
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

/// Delete every domain on an app during its admitted lifecycle purge.
/// `delete_app` calls this before dropping the app row. Each stored
/// hostname arms its own intent under the exact purge operation, its
/// Cloudflare delete must be acknowledged, and its exact row plus intent
/// settle together. The function returns an error with the remaining rows
/// and intents intact when the app's markers change or a remote call is
/// unresolved, so a retry under the same operation resumes the set.
pub async fn remove_all_for_app(
    pool: &sqlx::SqlitePool,
    cf: Option<&CustomHostnames>,
    purge: Option<&crate::cloudflare::CachePurge>,
    app_id: &str,
    operation_id: &str,
) -> Result<u64, DomainError> {
    verify_purge_admission(pool, app_id, operation_id).await?;
    // An add whose acknowledgement was lost has an armed intent but no
    // app_domain row. Resolve it under the same purge before the row pass:
    // adopt/delete only a claim tagged to this app, and clear the intent
    // only after a definite lookup and (when present) an acknowledged
    // delete.
    let add_intents: Vec<String> = sqlx::query_scalar(
        "SELECT hostname FROM app_domain_intent          WHERE app_id = ?1 AND operation = 'add' ORDER BY armed_at, rowid",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    for hostname in add_intents {
        let Some(cf) = cf else {
            return Err(DomainError::Unavailable(
                "an armed custom-domain add cannot be resolved without a Cloudflare zone"
                    .to_string(),
            ));
        };
        let intent = data_intent::resume_domain_add_purge(pool, app_id, &hostname, operation_id)
            .await
            .map_err(|err| arm_error_id(app_id, err, None))?;
        match cf.find_by_hostname(&hostname).await {
            Ok(Some(claim)) => match claim.outer_app.as_deref() {
                Some(owner) if owner != app_id => {
                    // The claim is another app's, so this add had no effect.
                    // Release our own intent and leave the foreign claim.
                    settle_add_intent_purge(pool, &intent, operation_id).await?;
                    continue;
                }
                Some(_) => {
                    if let Err(err) = cf.delete(&claim.id).await {
                        return Err(map_cf(err));
                    }
                }
                None => {
                    if legacy_claim_is_ambiguous(pool, app_id, &hostname).await? {
                        tracing::warn!(
                            hostname = %hostname,
                            app = %app_id,
                            "purge found an ambiguous untagged claim; intent stays armed"
                        );
                        return Err(DomainError::Busy(format!(
                            "the custom hostname {hostname:?} is ambiguous; an operator must resolve it before the purge"
                        )));
                    }
                    if let Err(err) = cf.delete(&claim.id).await {
                        return Err(map_cf(err));
                    }
                }
            },
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    hostname = %hostname,
                    app = %app_id,
                    error = %format!("{err:#}"),
                    "purge add-intent lookup failed; intent stays armed"
                );
                return Err(DomainError::Busy(format!(
                    "could not verify the pending custom hostname {hostname:?} at Cloudflare; retry the purge"
                )));
            }
        }
        settle_add_intent_purge(pool, &intent, operation_id).await?;
    }
    let rows: Vec<StoredDomain> = sqlx::query_as::<_, StoredDomain>(
        "SELECT hostname, app_id, cf_custom_hostname_id, status, created_at \
         FROM app_domain WHERE app_id = ?1 ORDER BY created_at, rowid",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let mut removed = 0;
    for row in &rows {
        let intent = data_intent::arm_domain_purge(
            pool,
            app_id,
            &row.hostname,
            &row.cf_custom_hostname_id,
            operation_id,
        )
        .await
        .map_err(|err| arm_error_id(app_id, err, None))?;
        if let Some(cf) = cf {
            if let Err(err) = cf.delete(&row.cf_custom_hostname_id).await {
                // Even a proven no-effect refusal leaves the row and intent
                // for the operator: a purge must not drop its only
                // Cloudflare identity without an acknowledged delete.
                return Err(map_cf(err));
            }
        }
        settle_remove(pool, &intent, Some(operation_id)).await?;
        purge_host_cache(purge, &row.hostname).await;
        removed += 1;
    }
    Ok(removed)
}

/// Remove every native domain on an app for a plan demotion or ownership
/// transfer. This is not a purge: it uses the normal per-domain intent
/// admission, so an app under a migration or lifecycle operation refuses
/// before any Cloudflare call and leaves every row and claim intact. The
/// caller logs a failure and defers; a later downgrade/transfer retry
/// removes the set. Row-only by design: an armed add with no row is not
/// resolved here; the purge path (or an operator) owns that claim.
pub async fn strip_domains_for_demotion(
    pool: &sqlx::SqlitePool,
    cf: Option<&CustomHostnames>,
    purge: Option<&crate::cloudflare::CachePurge>,
    app_id: &str,
) -> Result<u64, DomainError> {
    let rows: Vec<StoredDomain> = sqlx::query_as::<_, StoredDomain>(
        "SELECT hostname, app_id, cf_custom_hostname_id, status, created_at \
         FROM app_domain WHERE app_id = ?1 ORDER BY created_at, rowid",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let mut removed = 0;
    for row in &rows {
        let intent = data_intent::arm_domain(
            pool,
            app_id,
            DomainOperation::Remove,
            &row.hostname,
            Some(&row.cf_custom_hostname_id),
        )
        .await
        .map_err(|err| arm_error_id(app_id, err, None))?;
        if let Some(cf) = cf {
            match cf.delete(&row.cf_custom_hostname_id).await {
                Ok(()) => {}
                Err(err) => {
                    if cf_proven_no_effect(&err) {
                        release_intent(pool, &intent).await;
                    }
                    return Err(map_cf(err));
                }
            }
        }
        settle_remove(pool, &intent, None).await?;
        purge_host_cache(purge, &row.hostname).await;
        removed += 1;
    }
    Ok(removed)
}

/// Clear one armed add intent after its purge lookup/deletion settled.
/// No `app_domain` row exists for an unsettled add; the intent itself is
/// the only identity to clear, under the same purge marker check.
async fn settle_add_intent_purge(
    pool: &sqlx::SqlitePool,
    intent: &DomainIntent,
    operation_id: &str,
) -> Result<(), DomainError> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(internal)?;
    if !purge_markers(&mut tx, intent.app_id(), operation_id)
        .await
        .map_err(internal)?
    {
        tx.rollback().await.map_err(internal)?;
        return Err(DomainError::Busy(format!(
            "app {:?} changed while its pending custom-domain add was being resolved; retry the purge",
            intent.app_id()
        )));
    }
    if !data_intent::clear_domain_conn(&mut tx, intent)
        .await
        .map_err(internal)?
    {
        tx.rollback().await.map_err(internal)?;
        return Err(internal(anyhow::anyhow!(
            "domain add intent {:?} vanished while settling a purge",
            intent.intent_id()
        )));
    }
    tx.commit().await.map_err(internal)?;
    Ok(())
}

async fn verify_purge_admission(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    operation_id: &str,
) -> Result<(), DomainError> {
    let found: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM app a JOIN app_lifecycle_op op \
         ON op.operation_id = a.lifecycle_operation_id \
         WHERE a.id = ?1 AND a.lifecycle_operation_id = ?2 \
           AND op.app_id = ?1 AND op.kind = 'purge'",
    )
    .bind(app_id)
    .bind(operation_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    if found.is_none() {
        return Err(internal(anyhow::anyhow!(
            "custom-domain teardown for app {app_id:?} is not admitted by purge operation \
             {operation_id:?}"
        )));
    }
    Ok(())
}

fn arm_error(app: &crate::apps::App, err: DomainArmError) -> DomainError {
    arm_error_id(&app.id, err, Some(&app.slug))
}

fn arm_error_id(app_id: &str, err: DomainArmError, slug: Option<&str>) -> DomainError {
    let label = slug.unwrap_or(app_id);
    match err {
        DomainArmError::Denied(WriteDenied::UnknownApp(_)) => {
            DomainError::NotFound(String::new(), label.to_string())
        }
        DomainArmError::Denied(WriteDenied::Migrating { .. }) => DomainError::Busy(format!(
            "app {label:?} is being moved; custom-domain changes are refused until the operation ends"
        )),
        DomainArmError::Held { .. } => DomainError::Busy(format!(
            "app {label:?} already has an unresolved custom-domain change; retry that change first"
        )),
        DomainArmError::Denied(WriteDenied::Internal(err)) | DomainArmError::Internal(err) => {
            internal(err)
        }
    }
}

fn cf_proven_no_effect(err: &CfError) -> bool {
    matches!(
        err,
        CfError::Rejected(_) | CfError::Auth(_) | CfError::RateLimited
    )
}

/// The app an `active` custom domain routes to, if `host` is one. Pending
/// and failed domains never serve (the proxy answers a setup page).
pub async fn resolve_active(
    pool: &sqlx::SqlitePool,
    host: &str,
) -> Result<Option<crate::apps::App>, DomainError> {
    let host = host.trim().trim_matches('.').to_lowercase();
    let app_id: Option<String> = sqlx::query_scalar(
        "SELECT app_id FROM app_domain WHERE hostname = ?1 AND status = 'active'",
    )
    .bind(&host)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    match app_id {
        None => Ok(None),
        Some(id) => crate::apps::get_by_id(pool, &id).await.map_err(internal),
    }
}

/// The app's domain status for the proxy's setup page (`None` = no domain
/// at all, or a differently-cased unknown host).
pub async fn pending_status(
    pool: &sqlx::SqlitePool,
    host: &str,
) -> Result<Option<String>, DomainError> {
    let host = host.trim().trim_matches('.').to_lowercase();
    sqlx::query_scalar::<_, String>("SELECT status FROM app_domain WHERE hostname = ?1")
        .bind(&host)
        .fetch_optional(pool)
        .await
        .map_err(internal)
}

/// Every `active` custom hostname on `app_id`, for the deploy purge.
pub async fn active_hosts(pool: &sqlx::SqlitePool, app_id: &str) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT hostname FROM app_domain WHERE app_id = ?1 AND status = 'active'",
    )
    .bind(app_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// Stored status from the live Cloudflare state: `active` only when the
/// hostname AND the certificate are both live; `failed` when either side
/// reports failure; else still `pending`.
fn status_of(live: &CustomHostname) -> (String, String) {
    let status = if live.is_active() {
        "active"
    } else if live.is_failed() {
        "failed"
    } else {
        "pending"
    }
    .to_string();
    (status, live.ssl_status.clone())
}

fn reason_of(live: &CustomHostname) -> Option<String> {
    if live.status == "active" {
        match live.ssl_status.as_str() {
            "validation_timed_out" => Some(
                "the certificate wasn't validated in time — check the DNS records below, then refresh"
                    .to_string(),
            ),
            other => Some(format!("certificate issue: {other} — check the DNS records below, then refresh")),
        }
    } else {
        Some(format!(
            "hostname validation issue: {} — check the DNS records below, then refresh",
            live.status
        ))
    }
}

fn map_cf(err: crate::cloudflare::CfError) -> DomainError {
    use crate::cloudflare::CfError as E;
    match err {
        E::Conflict(detail) => DomainError::Conflict(detail),
        E::Rejected(reason) => {
            DomainError::InvalidArgument(format!("Cloudflare won't accept this hostname: {reason}"))
        }
        E::NotFound => DomainError::Unavailable("the custom hostname is gone at Cloudflare".to_string()),
        E::Auth(detail) => DomainError::Unavailable(format!(
            "Cloudflare refused the custom-hostname request (check the API token permissions): {detail}"
        )),
        E::MetadataDenied => DomainError::Unavailable(
            "Cloudflare custom metadata is not enabled for this API token; a tagged claim cannot be written"
                .to_string(),
        ),
        E::RateLimited => {
            DomainError::Unavailable("Cloudflare rate-limited the request; try again in a bit".to_string())
        }
        E::Api(detail) | E::Transport(detail) => {
            DomainError::Unavailable(format!("Cloudflare request failed: {detail}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloudflare::fake_saas::FakeSaaS;
    use serde_json::json;

    /// Cloudflare's own refusal of a hostname (HTTP 400, e.g. a reserved
    /// domain) is the caller's input problem: `invalid_argument` with
    /// Cloudflare's reason, not an `internal` outage.
    #[test]
    fn cloudflare_rejections_are_invalid_arguments() {
        let err = map_cf(crate::cloudflare::CfError::Rejected(
            "Custom hostnames ending in example.com, example.net, or example.org are prohibited."
                .to_string(),
        ));
        assert_eq!(err.code(), "invalid_argument");
        assert!(
            err.user_message("https://outer.now/account/plans")
                .contains("example.com"),
            "{}",
            err.user_message("https://outer.now/account/plans")
        );
        assert!(
            !err.user_message("https://outer.now/account/plans")
                .contains("400"),
            "{}",
            err.user_message("https://outer.now/account/plans")
        );
    }
    #[test]
    fn pro_refusal_names_the_plans_page_without_a_price() {
        let over = DomainError::ProRequired.user_message("https://outer.now/account/plans");
        assert!(over.contains("https://outer.now/account/plans"), "{over}");
        assert!(!over.contains('$'), "{over}");
        assert!(!over.to_lowercase().contains("checkout"), "{over}");
    }

    async fn pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        (dir, pool)
    }

    async fn app(pool: &sqlx::SqlitePool, id: &str, slug: &str, owner: &str) -> crate::apps::App {
        sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?1, ?2, 0, 0, 0)")
            .bind(format!("u-{owner}")).bind(format!("{owner}@example.com"))
            .execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, last_activity_at, created_at) \
             VALUES (?1, ?2, ?3, 200001, 21001, 31001, 'unlisted', 0, 0)",
        )
        .bind(id).bind(slug).bind(format!("u-{owner}"))
        .execute(pool).await.unwrap();
        crate::apps::get_by_slug(pool, slug).await.unwrap().unwrap()
    }

    #[test]
    fn hostnames_normalize_and_reject() {
        assert_eq!(
            normalize_hostname("Shop.Example.COM.").unwrap(),
            "shop.example.com"
        );
        for bad in [
            "",
            "a",
            "1.2.3.4",
            "::1",
            "has space.com",
            "under_score.com",
            "-lead.com",
            "trail-.com",
            "two..dots.com",
        ] {
            assert!(normalize_hostname(bad).is_err(), "{bad:?}");
        }
        // Non-ASCII is refused with a pointer at the punycode form.
        assert!(normalize_hostname("münchen.de").is_err());
        // The punycode form itself is plain ASCII labels, so it is fine.
        assert_eq!(
            normalize_hostname("xn--mnchen-3ya.de").unwrap(),
            "xn--mnchen-3ya.de"
        );
        // Platform, app hosts and the CNAME target never qualify.
        let bad = |h: &str| check_platform(h, "outer.now", "outer.localhost", "domains.outer.now");
        assert!(bad("outer.now").is_err());
        assert!(bad("a.outer.now").is_err());
        assert!(bad("grocery.outer.localhost").is_err());
        assert!(bad("outer.localhost").is_err());
        assert!(bad("domains.outer.now").is_err());
        assert!(bad("shop.example.com").is_ok());
        assert_eq!(cname_target("outer.now"), "domains.outer.now");
        assert_eq!(cname_target(".outer.now."), "domains.outer.now");
    }

    #[tokio::test]
    async fn create_pending_then_active_then_removed() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();

        // Free plan: refused before anything reaches Cloudflare.
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "free",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::ProRequired));
        assert_eq!(err.code(), "payment_required");
        assert!(fake.calls("POST").is_empty());

        // Pro: pending row + POST shape + DNS records from the follow-up GET.
        let view = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "Shop.Example.COM.",
        )
        .await
        .unwrap();
        assert_eq!(view.hostname, "shop.example.com");
        assert_eq!(view.status, "pending");
        assert_eq!(view.cname_target, "domains.outer.now");
        assert!(!view.txt_records.is_empty(), "GET fills in the TXT records");
        let posts = fake.calls("POST");
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["hostname"], "shop.example.com");
        assert_eq!(posts[0]["ssl"]["method"], "http");

        // One per app: the second name is refused locally (no new POST).
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "other.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::AlreadyHas(_, _)));
        assert_eq!(fake.calls("POST").len(), 1);

        // Pending hostnames never route.
        assert!(resolve_active(&pool, "shop.example.com")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            pending_status(&pool, "shop.example.com")
                .await
                .unwrap()
                .as_deref(),
            Some("pending")
        );

        // Cloudflare finishes: refresh flips the row to active.
        fake.state.lock().unwrap().status.insert(
            "cf-shop.example.com".to_string(),
            ("active".to_string(), "active".to_string()),
        );
        let view = refresh_domain(&pool, Some(&cf), "outer.now", &app)
            .await
            .unwrap();
        assert_eq!(view.status, "active");
        assert!(resolve_active(&pool, "shop.example.com")
            .await
            .unwrap()
            .is_some());

        // A wrong hostname is refused before anything is deleted.
        let err = remove_domain(&pool, Some(&cf), None, &app, Some("other.example.com"))
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::InvalidArgument(_)));
        assert!(fake.calls("DELETE").is_empty());
        // Removal deletes at Cloudflare, drops the row, and stops routing.
        let removed = remove_domain(&pool, Some(&cf), None, &app, Some("shop.example.com"))
            .await
            .unwrap();
        assert_eq!(removed, "shop.example.com");
        assert_eq!(fake.calls("DELETE").len(), 1);
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_none());
        assert!(resolve_active(&pool, "shop.example.com")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn hostname_taken_elsewhere_is_a_conflict() {
        let (_dir, pool) = pool().await;
        let a = app(&pool, "app-1", "grocery", "ana").await;
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, last_activity_at, created_at) \
             VALUES ('app-2', 'deli', 'u-ana', 200002, 21002, 31002, 'unlisted', 0, 0)",
        )
        .execute(&pool).await.unwrap();
        let b = crate::apps::get_by_slug(&pool, "deli")
            .await
            .unwrap()
            .unwrap();
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();

        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &a,
            "shop.example.com",
        )
        .await
        .unwrap();
        // Another app's hostname: refused locally, no second POST.
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &b,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Conflict(_)));
        assert_eq!(fake.calls("POST").len(), 1);

        // Cloudflare-side conflict (hostname on some other zone): surfaces
        // as Conflict, and no row lands.
        fake.state.lock().unwrap().fail_with.insert(
            "POST".to_string(),
            (409, serde_json::json!({"success": false, "errors": [{"code": 1013, "message": "hostname already exists"}]})),
        );
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &b,
            "fresh.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Conflict(_)));
        assert!(stored(&pool, "fresh.example.com").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn cloudflare_failures_map_to_unavailable() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();

        // No zone configured (localhost dev): refused without a request.
        let err = add_domain(
            &pool,
            None,
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)));

        // Bad token: the permission hint reaches the operator message.
        fake.state.lock().unwrap().fail_with.insert(
            "POST".to_string(),
            (403, serde_json::json!({"success": false, "errors": [{"code": 10000, "message": "auth failed"}]})),
        );
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)));
        assert!(err.to_string().contains("API token"));

        // Refresh of a hostname deleted at Cloudflare: failed, with a reason.
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "kept.example.com",
        )
        .await
        .unwrap();
        fake.state.lock().unwrap().fail_with.insert(
            "GET".to_string(),
            (404, serde_json::json!({"success": false, "errors": []})),
        );
        let view = refresh_domain(&pool, Some(&cf), "outer.now", &app)
            .await
            .unwrap();
        assert_eq!(view.status, "failed");
        assert!(view.reason.unwrap().contains("removed at Cloudflare"));
    }

    #[tokio::test]
    async fn remove_all_for_app_cleans_everything() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        // A batch teardown is admitted only by this app's own purge.
        let refused = remove_all_for_app(
            &pool,
            Some(&cf),
            None,
            &app.id,
            "00000000-0000-4000-8000-000000000000",
        )
        .await
        .unwrap_err();
        assert!(matches!(refused, DomainError::Internal(_)), "{refused}");
        assert_eq!(fake.calls("DELETE").len(), 0, "no effect before admission");
        let operation = crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            &app.slug,
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let removed = remove_all_for_app(&pool, Some(&cf), None, &app.id, &operation.operation_id)
            .await
            .unwrap();
        assert_eq!(removed, 1);
        assert_eq!(fake.calls("DELETE").len(), 1);
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            0
        );
    }

    /// A create whose acknowledgement was lost must be adopted by name on
    /// resume, never created a second time.
    #[tokio::test]
    async fn crash_after_create_before_settle_resumes_without_duplicate_post() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        // The first request armed the intent and reached Cloudflare; its
        // response never came back.
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        cf.create("shop.example.com", &app.id).await.unwrap();
        assert_eq!(fake.calls("POST").len(), 1);

        let view = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        assert_eq!(view.hostname, "shop.example.com");
        assert_eq!(
            fake.calls("POST").len(),
            1,
            "resume must adopt the existing hostname, not POST again"
        );
        let row = stored_for_app(&pool, &app.id).await.unwrap().unwrap();
        assert_eq!(row.cf_custom_hostname_id, "cf-shop.example.com");
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            0
        );
    }

    /// A delete whose acknowledgement was lost leaves the row and intent
    /// armed; the retry re-issues the idempotent delete and settles.
    #[tokio::test]
    async fn lost_delete_ack_settles_on_retry() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        let row = stored_for_app(&pool, &app.id).await.unwrap().unwrap();
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            DomainOperation::Remove,
            &row.hostname,
            Some(&row.cf_custom_hostname_id),
        )
        .await
        .unwrap();
        // Cloudflare deleted it; the acknowledgement was lost.
        cf.delete(&row.cf_custom_hostname_id).await.unwrap();
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_some());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            1
        );

        let removed = remove_domain(&pool, Some(&cf), None, &app, None)
            .await
            .unwrap();
        assert_eq!(removed, "shop.example.com");
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            0
        );
    }

    /// An admitted lifecycle purge between the remote delete and the settle
    /// refuses the settlement and leaves both the row and the intent for a
    /// retry under the same operation.
    #[tokio::test]
    async fn lifecycle_fence_mid_operation_leaves_intent_and_rows_intact() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        let row = stored_for_app(&pool, &app.id).await.unwrap().unwrap();
        let intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            DomainOperation::Remove,
            &row.hostname,
            Some(&row.cf_custom_hostname_id),
        )
        .await
        .unwrap();
        cf.delete(&row.cf_custom_hostname_id).await.unwrap();
        crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            &app.slug,
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();

        let err = remove_domain(&pool, Some(&cf), None, &app, None)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Busy(_)), "{err}");
        assert!(
            stored_for_app(&pool, &app.id).await.unwrap().is_some(),
            "the exact row stays"
        );
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            1,
            "the intent stays"
        );
        assert_eq!(
            intent.cf_custom_hostname_id(),
            Some(row.cf_custom_hostname_id.as_str())
        );
    }

    /// An add resume under a lifecycle fence still refuses before a second
    /// Cloudflare create, leaving the intent armed.
    #[tokio::test]
    async fn add_resume_refuses_under_a_lifecycle_fence() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        cf.create("shop.example.com", &app.id).await.unwrap();
        crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            &app.slug,
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Busy(_)), "{err}");
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            1
        );
    }

    async fn second_app(pool: &sqlx::SqlitePool, id: &str, slug: &str) -> crate::apps::App {
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, visibility, \
             last_activity_at, created_at) \
             VALUES (?1, ?2, 'u-ana', 200002, 21002, 31002, 'unlisted', 0, 0)",
        )
        .bind(id)
        .bind(slug)
        .execute(pool)
        .await
        .unwrap();
        crate::apps::get_by_slug(pool, slug).await.unwrap().unwrap()
    }

    async fn untagged_claim(fake: &FakeSaaS, hostname: &str) -> CustomHostname {
        fake.state
            .lock()
            .unwrap()
            .created
            .insert(hostname.to_string(), format!("cf-{hostname}"));
        fake.cf().find_by_hostname(hostname).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn cross_app_tagged_claim_releases_as_conflict() {
        let (_dir, pool) = pool().await;
        let a = app(&pool, "app-a", "groceries", "ana").await;
        let b = second_app(&pool, "app-b", "deli").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        let _a_intent = crate::apps::data_intent::arm_domain(
            &pool,
            &a.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        cf.create("shop.example.com", &a.id).await.unwrap();
        let _b_intent = crate::apps::data_intent::arm_domain(
            &pool,
            &b.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();

        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &b,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Conflict(_)), "{err}");
        assert!(stored_for_app(&pool, &b.id).await.unwrap().is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &b.id)
                .await
                .unwrap(),
            0,
            "a foreign tag proves B's add had no effect, so its intent is released"
        );
        assert_eq!(
            fake.calls("POST").len(),
            1,
            "B never issued a second create"
        );

        // A tagged claim is adoptable by A and settles without a POST.
        let view = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &a,
            "shop.example.com",
        )
        .await
        .unwrap();
        assert_eq!(view.hostname, "shop.example.com");
        assert_eq!(fake.calls("POST").len(), 1);
        let row = stored_for_app(&pool, &a.id).await.unwrap().unwrap();
        assert_eq!(row.cf_custom_hostname_id, "cf-shop.example.com");
        assert!(cf
            .find_by_hostname("shop.example.com")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn legacy_untagged_claim_is_ambiguous_with_another_settled_row() {
        let (_dir, pool) = pool().await;
        let a = app(&pool, "app-a", "groceries", "ana").await;
        let b = second_app(&pool, "app-b", "deli").await;
        let fake = FakeSaaS::start().await;
        let claim = untagged_claim(&fake, "shop.example.com").await;
        assert!(claim.outer_app.is_none());
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', ?1, 'cf-shop.example.com', 'active', 0)",
        )
        .bind(&a.id)
        .execute(&pool)
        .await
        .unwrap();
        let err = claim_adoption_allowed(&pool, &b.id, "shop.example.com", &claim)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Busy(_)), "{err}");
    }

    #[tokio::test]
    async fn legacy_untagged_claim_is_ambiguous_with_another_armed_add() {
        let (_dir, pool) = pool().await;
        let a = app(&pool, "app-a", "groceries", "ana").await;
        let b = second_app(&pool, "app-b", "deli").await;
        let fake = FakeSaaS::start().await;
        let claim = untagged_claim(&fake, "shop.example.com").await;
        let _a_intent = crate::apps::data_intent::arm_domain(
            &pool,
            &a.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        let err = claim_adoption_allowed(&pool, &b.id, "shop.example.com", &claim)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Busy(_)), "{err}");
    }

    #[tokio::test]
    async fn legacy_untagged_claim_adopts_only_when_unambiguous() {
        let (_dir, pool) = pool().await;
        let b = app(&pool, "app-b", "deli", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        let claim = untagged_claim(&fake, "shop.example.com").await;
        claim_adoption_allowed(&pool, &b.id, "shop.example.com", &claim)
            .await
            .unwrap();
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &b.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        let view = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &b,
            "shop.example.com",
        )
        .await
        .unwrap();
        assert_eq!(view.hostname, "shop.example.com");
        assert_eq!(
            stored_for_app(&pool, &b.id)
                .await
                .unwrap()
                .unwrap()
                .cf_custom_hostname_id,
            "cf-shop.example.com"
        );
        assert_eq!(fake.calls("POST").len(), 0);
    }

    #[tokio::test]
    async fn lookup_failure_holds_the_add_intent() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        cf.create("shop.example.com", &app.id).await.unwrap();
        fake.state.lock().unwrap().fail_with.insert(
            "GET".to_string(),
            (500, json!({"success": false, "errors": []})),
        );
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)), "{err}");
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            fake.calls("POST").len(),
            1,
            "no second create on a failed lookup"
        );
    }

    #[tokio::test]
    async fn multi_match_lookup_is_an_error_and_holds_the_intent() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        cf.create("shop.example.com", &app.id).await.unwrap();
        fake.state.lock().unwrap().duplicate_matches = true;
        let err = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)), "{err}");
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn refresh_does_not_write_under_a_fence() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        fake.state.lock().unwrap().status.insert(
            "cf-shop.example.com".to_string(),
            ("active".to_string(), "active".to_string()),
        );
        sqlx::query("UPDATE app SET migration_state = 'migrating' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let view = refresh_domain(&pool, Some(&cf), "outer.now", &app)
            .await
            .unwrap();
        assert_eq!(view.status, "active");
        let stored = stored_for_app(&pool, &app.id).await.unwrap().unwrap();
        assert_eq!(
            stored.status, "pending",
            "a fenced refresh reports live state but writes no cache"
        );
    }

    #[tokio::test]
    async fn stored_for_app_is_deterministic() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        for (hostname, created_at) in [("later.example.com", 10), ("older.example.com", 5)] {
            sqlx::query(
                "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
                 VALUES (?1, ?2, ?3, 'pending', ?4)",
            )
            .bind(hostname)
            .bind(&app.id)
            .bind(format!("cf-{hostname}"))
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }
        let row = stored_for_app(&pool, &app.id).await.unwrap().unwrap();
        assert_eq!(row.hostname, "older.example.com");
    }

    #[tokio::test]
    async fn purge_partial_set_resumes_under_the_same_operation() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        for (hostname, created_at) in [("one.example.com", 0), ("two.example.com", 1)] {
            sqlx::query(
                "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
                 VALUES (?1, ?2, ?3, 'active', ?4)",
            )
            .bind(hostname)
            .bind(&app.id)
            .bind(format!("cf-{hostname}"))
            .bind(created_at)
            .execute(&pool)
            .await
            .unwrap();
        }
        let operation = crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            &app.slug,
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        fake.state.lock().unwrap().fail_with.insert(
            "DELETE".to_string(),
            (500, json!({"success": false, "errors": []})),
        );
        let err = remove_all_for_app(&pool, Some(&cf), None, &app.id, &operation.operation_id)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)), "{err}");
        let (rows, intents): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM app_domain WHERE app_id = ?1), \
                    (SELECT COUNT(*) FROM app_domain_intent WHERE app_id = ?1)",
        )
        .bind(&app.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (rows, intents),
            (2, 1),
            "the failed row and its intent stay"
        );

        let removed = remove_all_for_app(&pool, Some(&cf), None, &app.id, &operation.operation_id)
            .await
            .unwrap();
        assert_eq!(removed, 2);
        let (rows, intents): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM app_domain WHERE app_id = ?1), \
                    (SELECT COUNT(*) FROM app_domain_intent WHERE app_id = ?1)",
        )
        .bind(&app.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((rows, intents), (0, 0));
    }

    #[tokio::test]
    async fn demotion_strips_domains() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        let removed = strip_domains_for_demotion(&pool, Some(&cf), None, &app.id)
            .await
            .unwrap();
        assert_eq!(removed, 1);
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn demotion_defers_under_a_fence_without_touching_the_row() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE app SET migration_state = 'migrating' WHERE id = ?1")
            .bind(&app.id)
            .execute(&pool)
            .await
            .unwrap();
        let err = strip_domains_for_demotion(&pool, Some(&cf), None, &app.id)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Busy(_)), "{err}");
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_some());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn config_error_404_is_not_a_successful_delete() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        fake.state.lock().unwrap().fail_with.insert(
            "DELETE".to_string(),
            (
                404,
                json!({"success": false, "errors": [{"code": 7003, "message": "unknown"}]}),
            ),
        );
        let err = remove_domain(&pool, Some(&cf), None, &app, None)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)), "{err}");
        assert!(stored_for_app(&pool, &app.id).await.unwrap().is_some());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn config_error_404_on_get_is_unavailable() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        fake.state.lock().unwrap().fail_with.insert(
            "GET".to_string(),
            (
                404,
                json!({"success": false, "errors": [{"code": 7003, "message": "unknown"}]}),
            ),
        );
        let err = refresh_domain(&pool, Some(&cf), "outer.now", &app)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Unavailable(_)), "{err}");
        assert_eq!(
            stored_for_app(&pool, &app.id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "pending"
        );
    }

    #[tokio::test]
    async fn metadata_1413_retries_once_untagged() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        fake.state.lock().unwrap().metadata_denied = true;
        let cf = fake.cf();
        let view = add_domain(
            &pool,
            Some(&cf),
            "outer.now",
            "outer.localhost",
            "pro",
            &app,
            "shop.example.com",
        )
        .await
        .unwrap();
        assert_eq!(view.hostname, "shop.example.com");
        assert_eq!(
            fake.calls("POST").len(),
            2,
            "the tagged POST is refused with 1413 and retried once without metadata"
        );
        let row = stored_for_app(&pool, &app.id).await.unwrap().unwrap();
        assert_eq!(row.cf_custom_hostname_id, "cf-shop.example.com");
        assert!(
            fake.state
                .lock()
                .unwrap()
                .outer_app
                .get("cf-shop.example.com")
                .is_none(),
            "the successful retry is untagged"
        );
    }

    #[tokio::test]
    async fn purge_releases_a_foreign_tagged_claim_intent() {
        let (_dir, pool) = pool().await;
        let a = app(&pool, "app-a", "groceries", "ana").await;
        let b = second_app(&pool, "app-b", "deli").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        cf.create("shop.example.com", &a.id).await.unwrap();
        let _b_intent = crate::apps::data_intent::arm_domain(
            &pool,
            &b.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        let operation = crate::apps::lifecycle::admit(
            &pool,
            &b.id,
            &b.slug,
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let removed = remove_all_for_app(&pool, Some(&cf), None, &b.id, &operation.operation_id)
            .await
            .unwrap();
        assert_eq!(removed, 0);
        assert_eq!(fake.calls("DELETE").len(), 0, "A's claim is untouched");
        assert!(cf
            .find_by_hostname("shop.example.com")
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &b.id)
                .await
                .unwrap(),
            0,
            "B's own intent is released"
        );
    }

    #[tokio::test]
    async fn purge_deletes_an_unambiguous_untagged_claim() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        fake.state.lock().unwrap().created.insert(
            "shop.example.com".to_string(),
            "cf-shop.example.com".to_string(),
        );
        let _intent = crate::apps::data_intent::arm_domain(
            &pool,
            &app.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        let operation = crate::apps::lifecycle::admit(
            &pool,
            &app.id,
            &app.slug,
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let removed = remove_all_for_app(&pool, Some(&cf), None, &app.id, &operation.operation_id)
            .await
            .unwrap();
        assert_eq!(removed, 0);
        assert_eq!(fake.calls("DELETE").len(), 1);
        assert!(cf
            .find_by_hostname("shop.example.com")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &app.id)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn purge_refuses_an_ambiguous_untagged_claim() {
        let (_dir, pool) = pool().await;
        let a = app(&pool, "app-a", "groceries", "ana").await;
        let b = second_app(&pool, "app-b", "deli").await;
        let fake = FakeSaaS::start().await;
        let cf = fake.cf();
        fake.state.lock().unwrap().created.insert(
            "shop.example.com".to_string(),
            "cf-shop.example.com".to_string(),
        );
        let _a_intent = crate::apps::data_intent::arm_domain(
            &pool,
            &a.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        let _b_intent = crate::apps::data_intent::arm_domain(
            &pool,
            &b.id,
            DomainOperation::Add,
            "shop.example.com",
            None,
        )
        .await
        .unwrap();
        let operation = crate::apps::lifecycle::admit(
            &pool,
            &b.id,
            &b.slug,
            crate::apps::lifecycle::Kind::Purge,
            None,
            None,
        )
        .await
        .unwrap();
        let err = remove_all_for_app(&pool, Some(&cf), None, &b.id, &operation.operation_id)
            .await
            .unwrap_err();
        assert!(matches!(err, DomainError::Busy(_)), "{err}");
        assert_eq!(fake.calls("DELETE").len(), 0);
        assert_eq!(
            crate::apps::data_intent::unsettled_domain(&pool, &b.id)
                .await
                .unwrap(),
            1
        );
    }
}
