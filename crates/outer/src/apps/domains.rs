//! Custom domains (spec §7.7, Pro, one per app): hostname validation,
//! the shared [`DomainView`] the hosted claim flow formats, and the
//! legacy `app_domain` reads the proxy still uses.
//!
//! Registration and provisioning are hosted: Noite owns the claim and
//! its Cloudflare custom hostname (`platform::settings`), and Outer
//! records verified hosts in `app_hosted_domain` through the policy
//! reconcile. The proxy reads below resolve only legacy `app_domain`
//! rows; hosted custom hosts resolve through the hosted edge and
//! decision path, not these rows, until the proxy-fronting slice moves.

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
    /// The hosted domain service failed or refused the request.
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
/// itself (which would loop back onto the fallback origin). A first label
/// ending in `--artboard` under our own domains is refused with its own
/// error: those hosts belong to Studio's artboard frame pool. A
/// customer's own domain may use whatever labels it likes.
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
    let under_ours = under(&platform) || (apps != platform && under(&apps));
    if under_ours
        && hostname
            .split('.')
            .next()
            .is_some_and(|first| first.ends_with(outer_guards::ARTBOARD_HOST_SUFFIX))
    {
        return Err(DomainError::InvalidArgument(format!(
            "bad hostname {hostname:?}: names ending in --artboard under Outer's own domains belong to Studio's artboard frames; use your own domain instead"
        )));
    }
    if under_ours {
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

#[cfg(test)]
mod tests {
    use super::*;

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
        // The artboard class under our own domains names its own refusal;
        // a customer's own domain may use the suffix freely.
        let artboard =
            |h: &str| check_platform(h, "outer.now", "outer.localhost", "domains.outer.now");
        for h in ["s01--artboard.outer.now", "foo--artboard.outer.localhost"] {
            let err = artboard(h).unwrap_err().to_string();
            assert!(err.contains("--artboard"), "{h:?}: {err:?}");
        }
        assert!(artboard("foo--artboard.example.com").is_ok());
        assert!(artboard("artboard.example.com").is_ok());
        assert_eq!(cname_target("outer.now"), "domains.outer.now");
        assert_eq!(cname_target(".outer.now."), "domains.outer.now");
    }

    /// The retained proxy reads: only `active` legacy rows route, and a
    /// known-but-inactive host still reports its stored status.
    #[tokio::test]
    async fn active_rows_route_and_pending_rows_report_status() {
        let (_dir, pool) = pool().await;
        let app = app(&pool, "app-1", "grocery", "ana").await;
        sqlx::query(
            "INSERT INTO app_domain (hostname, app_id, cf_custom_hostname_id, status, created_at) \
             VALUES ('shop.example.com', ?1, 'legacy-1', 'pending', 0)",
        )
        .bind(&app.id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(resolve_active(&pool, "shop.example.com")
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            pending_status(&pool, "Shop.Example.COM.")
                .await
                .unwrap()
                .as_deref(),
            Some("pending")
        );
        sqlx::query("UPDATE app_domain SET status = 'active' WHERE hostname = 'shop.example.com'")
            .execute(&pool)
            .await
            .unwrap();
        let routed = resolve_active(&pool, "shop.example.com")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routed.id, app.id);
        assert_eq!(
            pending_status(&pool, "shop.example.com")
                .await
                .unwrap()
                .as_deref(),
            Some("active")
        );
        assert!(pending_status(&pool, "unknown.example.com")
            .await
            .unwrap()
            .is_none());
    }
}
