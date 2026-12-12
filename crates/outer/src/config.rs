//! Configuration: one struct, read once from the environment at boot.
//!
//! Every variable has exactly one name, defaults live here, and `validate`
//! reports every problem at once instead of failing on the first.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where platform objects (git bundles, app storage, the state snapshot) live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreKind {
    /// Cloudflare R2 through its S3 API. Required off localhost.
    R2(R2Config),
    /// In-process map, lost on restart. Local development only.
    Memory,
}

#[derive(Clone, PartialEq, Eq)]
pub struct R2Config {
    /// `https://<account>.eu.r2.cloudflarestorage.com` for an EU bucket.
    pub endpoint: String,
    /// `auto` for R2 (`OUTER_R2_REGION`); S3-compatible dev stores want a real one.
    pub region: String,
    pub bucket: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl std::fmt::Debug for R2Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("R2Config")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .finish()
    }
}

/// Cloudflare credentials for minting scoped R2 temporary credentials
/// (spec §12.6). `None` means the parent R2 keys are used directly, which is
/// allowed only on localhost dev.
#[derive(Clone, PartialEq, Eq)]
pub struct CloudflareConfig {
    /// `CLOUDFLARE_ACCOUNT_ID`.
    pub account_id: String,
    /// `CLOUDFLARE_API_TOKEN`.
    pub api_token: String,
    /// `CLOUDFLARE_ZONE_ID` (optional): cache purge and custom hostnames
    /// target this zone. `None` skips the purge with a warn (localhost dev).
    pub zone_id: Option<String>,
    /// `OUTER_R2_CREDENTIAL_TTL_S`: minted credential lifetime.
    pub credential_ttl: Duration,
    /// `credential_ttl` minus one day, at least `credential_ttl / 2`: fleets
    /// older than this restart with fresh credentials before they expire.
    pub credential_refresh_after: Duration,
}

impl std::fmt::Debug for CloudflareConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudflareConfig")
            .field("account_id", &self.account_id)
            .field("api_token", &"<redacted>")
            .field("zone_id", &self.zone_id)
            .field("credential_ttl", &self.credential_ttl)
            .field("credential_refresh_after", &self.credential_refresh_after)
            .finish()
    }
}

/// Stripe billing credentials (spec §14.2, §18). Every field arrives under
/// one `STRIPE_*` name and is read here, the only env reader. All four
/// empty on a localhost dev domain means billing is disabled: checkout,
/// portal and the webhook refuse cleanly and refusals point at the console
/// secret and Pro price are required; the launch coupon is optional (unset,
/// deleted or expired in Stripe ends the promo, and existing subscribers
/// keep whatever Stripe says).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripeConfig {
    /// `STRIPE_SECRET_KEY` (`sk_…`): creating Checkout and Portal sessions.
    pub secret_key: Option<String>,
    /// `STRIPE_WEBHOOK_SECRET` (`whsec_…`): verifying `Stripe-Signature`.
    pub webhook_secret: Option<String>,
    /// `STRIPE_PRICE_PRO` (`price_…`): the $8/month Pro price.
    pub price_pro: Option<String>,
    /// `STRIPE_LAUNCH_COUPON` (optional): the 50 % launch coupon id, applied
    /// at checkout only while the coupon is live in Stripe.
    pub launch_coupon: Option<String>,
}

impl StripeConfig {
    /// True when billing can run: secret, webhook secret and price present.
    /// A set coupon alone never enables anything.
    pub fn enabled(&self) -> bool {
        self.secret_key.is_some() && self.webhook_secret.is_some() && self.price_pro.is_some()
    }

    /// True when nothing billing-related is configured (localhost dev).
    pub fn empty(&self) -> bool {
        self.secret_key.is_none()
            && self.webhook_secret.is_none()
            && self.price_pro.is_none()
            && self.launch_coupon.is_none()
    }
}
/// After-live moderation crawl (spec §15.2). Parsed here — the only env
/// reader — from `OUTER_CRAWL_*` plus `OUTER_MODERATION_BAD_HOSTS` and
/// `OUTER_REPORTS_PER_HOUR`; owned by [`Config::crawl`], shared by the
/// post-deploy hook, the report path and the periodic sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrawlConfig {
    /// Extra same-origin pages fetched per crawl after `/` (`OUTER_CRAWL_PAGES`, default 10).
    pub max_pages: usize,
    /// Per-page fetch timeout (`OUTER_CRAWL_TIMEOUT_S`, default 5, spec §15.2).
    pub page_timeout: Duration,
    /// Re-crawl awake public apps at least this often (`OUTER_CRAWL_PUBLIC_S`,
    /// default 86400: daily, spec §15.2).
    pub public_interval: Duration,
    /// Re-crawl awake unlisted apps at least this often (`OUTER_CRAWL_UNLISTED_S`,
    /// default 604800: weekly — the spec only mandates public, so unlisted
    /// gets a quieter sensible default; see the §15 dated note).
    pub unlisted_interval: Duration,
    /// Link hosts treated as known-bad for the phishing rules
    /// (`OUTER_MODERATION_BAD_HOSTS`, comma-separated, default empty: v1 has
    /// no feed, so only the operator's entries count; the brand+credential
    /// and off-origin-form signals work without it).
    pub bad_hosts: Vec<String>,
    /// Abuse reports accepted per client IP per hour on `/.outer/report`
    /// (`OUTER_REPORTS_PER_HOUR`, default 5).
    pub reports_per_hour: u32,
    /// Include hosted (Noite) apps in the after-live crawl
    /// (`OUTER_CRAWL_HOSTED`, default off). Their pages are fetched through
    /// the configured loopback Noite edge only while its external-ingress
    /// proof is fresh; enabling this without `OUTER_NOITE_EDGE` logs and
    /// leaves hosted apps uncrawled.
    pub hosted: bool,
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            max_pages: 10,
            page_timeout: Duration::from_secs(5),
            public_interval: Duration::from_secs(86_400),
            unlisted_interval: Duration::from_secs(7 * 86_400),
            bad_hosts: Vec::new(),
            reports_per_hour: 5,
            hosted: false,
        }
    }
}

/// Most `OUTER_REVIEW_LOGINS_FILE` entries accepted (one Argon2id hash each;
/// the list is the whole allowlist for password sign-in).
pub const MAX_REVIEW_LOGINS: usize = 20;

/// One operator-listed reviewer account (`OUTER_REVIEW_LOGINS_FILE`): the email
/// signs in with `password_hash` (Argon2id PHC) instead of an email code.
/// `Debug` prints only the email — the hash never reaches a log line.
#[derive(Clone, PartialEq, Eq)]
pub struct ReviewLogin {
    pub email: String,
    pub password_hash: String,
}

impl std::fmt::Debug for ReviewLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewLogin")
            .field("email", &self.email)
            .finish_non_exhaustive()
    }
}

/// One `OUTER_ADMIN_EMAILS` entry, normalized exactly like
/// [`crate::auth::normalize_email`](crate::auth::normalize_email): trim,
/// ASCII-lowercase, and strip one trailing dot on the domain (a `config`
/// helper because `auth` already depends on `config`, so the call cannot
/// go the other way).
fn normalize_admin_email(raw: &str) -> String {
    let email = raw.trim().to_ascii_lowercase();
    match email.rsplit_once('@') {
        Some((local, domain)) => {
            format!("{local}@{}", domain.strip_suffix('.').unwrap_or(domain))
        }
        None => email,
    }
}

/// Read `OUTER_REVIEW_LOGINS_FILE` and parse it: one `email:phc` per line
/// (PHC holds `$` and `,`; a newline separates entries). Blank lines and
/// lines whose first non-space character is `#` are ignored and every line is
/// trimmed. A file that cannot be read is a config problem naming the
/// variable and the io error kind, never the contents. Problems name the
/// variable and the line number and never echo the value.
fn read_review_logins(path: &Path, problems: &mut Vec<String>) -> Vec<ReviewLogin> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) => {
            problems.push(format!(
                "OUTER_REVIEW_LOGINS_FILE: cannot read {}: {}",
                path.display(),
                err.kind()
            ));
            return Vec::new();
        }
    };
    parse_review_logins(&raw, problems)
}

/// Parse the `OUTER_REVIEW_LOGINS_FILE` contents. Emails must be ASCII:
/// `normalize_email` lowercases ASCII only while `ensure_account` lowercases
/// Unicode, so a non-ASCII entry could never match the account it signs in
/// to. The hash must carry `Params::DEFAULT` (the cost `outer hash-password`
/// and the dummy PHC use); a cheaper PHC would weaken every reviewer
/// password.
fn parse_review_logins(raw: &str, problems: &mut Vec<String>) -> Vec<ReviewLogin> {
    let mut logins: Vec<ReviewLogin> = Vec::new();
    let mut accepted = 0usize;
    for (offset, line) in raw.lines().enumerate() {
        let line_number = offset + 1;
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        accepted += 1;
        if accepted > MAX_REVIEW_LOGINS {
            problems.push(format!(
                "OUTER_REVIEW_LOGINS_FILE lists more than {MAX_REVIEW_LOGINS} review accounts (line {line_number})"
            ));
            break;
        }
        let Some((email, hash)) = entry.split_once(':') else {
            problems.push(format!(
                "OUTER_REVIEW_LOGINS_FILE line {line_number}: expected email:phc separated by ':'"
            ));
            continue;
        };
        let email = email.trim().to_ascii_lowercase();
        if !email.is_ascii() {
            problems.push(format!(
                "OUTER_REVIEW_LOGINS_FILE line {line_number}: the part before ':' is not an ASCII email address"
            ));
            continue;
        }
        if !crate::auth::valid_email(&email) {
            problems.push(format!(
                "OUTER_REVIEW_LOGINS_FILE line {line_number}: the part before ':' is not an email address"
            ));
            continue;
        }
        if logins.iter().any(|login| login.email == email) {
            problems.push(format!(
                "OUTER_REVIEW_LOGINS_FILE line {line_number}: an earlier entry already lists this email"
            ));
            continue;
        }
        match argon2::password_hash::PasswordHash::new(hash.trim()) {
            Ok(parsed) if parsed.algorithm.as_str() != "argon2id" || parsed.hash.is_none() => {
                problems.push(format!(
                    "OUTER_REVIEW_LOGINS_FILE line {line_number}: the password hash must be an argon2id PHC string"
                ));
            }
            Ok(parsed) => {
                if !crate::access::has_default_argon2_cost(&parsed) {
                    problems.push(format!(
                        "OUTER_REVIEW_LOGINS_FILE line {line_number}: the password hash must use the default Argon2id cost; generate it with `outer hash-password`"
                    ));
                    continue;
                }
                logins.push(ReviewLogin {
                    email,
                    password_hash: hash.trim().to_string(),
                });
            }
            Err(_) => problems.push(format!(
                "OUTER_REVIEW_LOGINS_FILE line {line_number}: the password hash is not a PHC string"
            )),
        }
    }
    logins
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("domain", &self.domain)
            .field("data_dir", &self.data_dir)
            .field("site_dir", &self.site_dir)
            .field("well_known_dir", &self.well_known_dir)
            .field("listen", &self.listen)
            .field("host_id", &self.host_id)
            .field("store", &self.store)
            .field("cloudflare", &self.cloudflare)
            .field("signup_open", &self.signup_open)
            .field("ai_gateway", &self.ai_gateway)
            .field("admin_emails", &self.admin_emails)
            .field("review_logins", &self.review_logins)
            .field("outer_secret", &"<redacted>")
            .field("oauth_access_ttl", &self.oauth_access_ttl)
            .field("oauth_refresh_ttl", &self.oauth_refresh_ttl)
            .field("stripe", &"<redacted>")
            .field("oxfmt_bin", &self.oxfmt_bin)
            .field("log_filter", &self.log_filter)
            .field("runtime", &self.runtime)
            .field("crawl", &self.crawl)
            .field("ops", &self.ops)
            .field("noite", &self.noite)
            .field("hosted_only", &self.hosted_only)
            .finish()
    }
}

pub struct Config {
    /// Platform host; apps live at `<slug>.<domain>` (`OUTER_DOMAIN`).
    pub domain: String,
    /// Built web site served on the platform host (`OUTER_SITE_DIR`).
    pub site_dir: PathBuf,
    /// Host-served legal pages (`OUTER_LEGAL_DIR`, `None` on localhost dev):
    /// off localhost the dir must exist and hold `terms.html`,
    /// `privacy.html`, `terms.pl.html`, `privacy.pl.html` and
    /// `checkout-notice.txt`, served at `/terms`, `/privacy`, `/pl/terms`,
    /// `/pl/privacy` and (as `custom_text[submit][message]`) on every Stripe
    /// Checkout page. The files live only on the host, never in the repo,
    /// and are read per request so edits go live without a rollout.
    pub legal_dir: Option<PathBuf>,
    /// SQLite, git mirrors, worktrees and caches (`OUTER_DATA`).
    pub data_dir: PathBuf,
    /// Listener (`OUTER_LISTEN`): loopback-only off localhost (production
    /// ingress is the cloudflared tunnel on the host), anything on localhost
    /// dev.
    pub listen: SocketAddr,
    /// This host's identity for the snapshot owner fence (`OUTER_HOST_ID`).
    pub host_id: String,
    /// `OUTER_STORE=r2|memory` plus the R2 variables.
    pub store: StoreKind,
    /// Cloudflare pair for scoped R2 credentials (`None` = parent keys
    /// directly, localhost dev only). Read only with `OUTER_STORE=r2`.
    pub cloudflare: Option<CloudflareConfig>,
    /// `OUTER_SIGNUP=open|closed` (default closed): open admits anyone passing
    /// the abuse checks, closed admits only allowlisted and admin emails.
    pub signup_open: bool,
    /// Jev classification gateway (`OUTER_AI_GATEWAY`, default `outer`).
    pub ai_gateway: String,
    /// `OUTER_ADMIN_EMAILS`: comma-separated, normalized to lowercase.
    pub admin_emails: Vec<String>,
    /// `OUTER_REVIEW_LOGINS_FILE`: path to the file listing operator review
    /// accounts (one `email:phc` per line) that sign in with an Argon2id
    /// password on the console and OAuth pages. Empty = password sign-in is
    /// off.
    pub review_logins: Vec<ReviewLogin>,
    /// `OUTER_TERMS_VERSION`: changing it re-asks every account at next sign-in.
    pub terms_version: String,
    /// `OUTER_SECRET`: HMAC and AES key derivation. A dev value is refused
    /// off localhost.
    pub outer_secret: String,
    /// `OUTER_EMAIL_FROM` (default `Outer <hello@outer.now>`).
    pub email_from: String,
    /// `OUTER_NOTIFY_FROM` (no default): the address app notify emails
    /// send from, on a separate sending subdomain (for example
    /// `notify@notify.outer.now`). Unset means notify is unconfigured and
    /// `POST /v1/notify` answers 503 `notify_unavailable`.
    pub notify_from: Option<String>,
    /// WebMCP origin-trial token (`OUTER_WEBMCP_ORIGIN_TRIAL`, absent =
    /// none): when set, `/console*` responses carry it as an `Origin-Trial`
    /// header so Chrome enables WebMCP. The console's strict CSP is
    /// untouched.
    pub webmcp_origin_trial: Option<String>,
    /// Domain-verification files (`OUTER_WELL_KNOWN_DIR`, default
    /// `<data dir>/well-known`): `GET`/`HEAD /.well-known/<rest>` on the
    /// platform host serves `<dir>/<rest>` as `text/plain` when it is an
    /// existing regular file (read per request, so host edits go live
    /// without a rollout). A missing dir serves nothing and falls through
    /// to the site; never an error.
    pub well_known_dir: PathBuf,
    /// Google Connected Apps domain verification
    /// (`OUTER_GOOGLE_CONNECTED_APPS_TOKENS`, absent = none): when
    /// non-empty, `GET /.well-known/google-connected-apps` on the platform
    /// host serves the tokens as `{"verification_tokens":[...]}` JSON.
    pub google_connected_apps_tokens: Vec<String>,
    /// `OUTER_OAUTH_ACCESS_TTL_S` (default 3600).
    pub oauth_access_ttl: Duration,
    /// `OUTER_OAUTH_REFRESH_TTL_D` (default 90).
    pub oauth_refresh_ttl: Duration,
    /// `OUTER_TOOL_WAIT_S` (default 50): cap on one awaited tool call.
    pub tool_wait: Duration,
    /// `OUTER_OXFMT_BIN` (default `/usr/local/bin/oxfmt`): the platform-owned
    /// oxfmt binary that formats agent commits. Missing at runtime skips
    /// formatting (commit still works); localhost dev has none.
    pub oxfmt_bin: PathBuf,
    /// True when `OUTER_OXFMT_BIN` was set explicitly: a missing binary is
    /// a prod misconfiguration (`error!`), not the localhost default
    /// (`warn!`).
    pub oxfmt_bin_explicit: bool,
    /// Log filter directives (`RUST_LOG`, default `info`).
    pub log_filter: String,
    /// Stripe billing (`STRIPE_*`): `None` fields mean billing is disabled
    /// (localhost dev). Off localhost the secret, webhook secret and Pro
    /// price are required.
    pub stripe: StripeConfig,
    /// Running apps: allocation ranges, binaries, limits, sleep.
    pub runtime: RuntimeConfig,
    /// After-live moderation crawl (spec §15.2): page budget, timeouts,
    /// re-crawl cadences, the bad-host list and the report rate limit.
    pub crawl: CrawlConfig,
    /// Operator alerting (L-24): disk/queue/Jev thresholds and the
    /// per-kind mail cooldown (`OUTER_OPS_*`).
    pub ops: crate::ops_alerts::OpsAlertConfig,
    /// Hosted Noite client (`OUTER_NOITE_*`); `None` is native-only.
    pub noite: Option<NoiteConfig>,
    /// Hosted-only creation (`OUTER_HOSTED_ONLY`, default off): when on,
    /// every new app is created hosted on Noite (the dogfood set no longer
    /// decides) and boot refuses without `OUTER_NOITE_GRANT_FILE`. Native
    /// creation paths refuse instead of falling back. Off leaves today's
    /// dogfood/native routing untouched.
    pub hosted_only: bool,
    /// Edge decision-server socket (`OUTER_EDGE_AUTH_*`); `None` leaves the
    /// hook off, and noite-flagged apps that reach the proxy fail closed.
    pub edge_auth: Option<EdgeAuthConfig>,
    /// Publish-gate hook (`OUTER_PUBLISH_GATE_LISTEN` + secret, absent =
    /// no hook): Noite's synchronous post-build moderation callback.
    pub publish_gate: Option<PublishGateConfig>,
}

/// The protected Unix socket Noite's edge calls for an allow/deny answer
/// (stack spec §4.5; Noite's pinned v2 wire). Outer is the policy decision
/// server: it holds the per-app visitor gates, never answers with app bytes.
///
/// `OUTER_EDGE_AUTH_SOCKET` and `OUTER_EDGE_AUTH_SECRET` are a pair: setting
/// one alone refuses to boot. The socket parent must be a real directory
/// with no group/other permission bits, owned by root or this process, so a
/// tenant uid can neither traverse it nor replace the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeAuthConfig {
    /// Absolute Unix-socket path Outer binds (`OUTER_EDGE_AUTH_SOCKET`).
    pub socket: PathBuf,
    /// HMAC-SHA256 secret shared with Noite's edge
    /// (`OUTER_EDGE_AUTH_SECRET`): never logged, never in a URL.
    pub secret: String,
}

/// Hosted Noite backend (stack spec §7 phase 3, slice 1): how Outer reaches
/// the Noite `/v2` API it provisions dogfood apps on. `None` (no
/// `OUTER_NOITE_GRANT_FILE`) means native-only: every app stays on the
/// local fleet/git/store and nothing dials Noite.
/// The publish-gate hook (stack spec §4.6): the loopback HTTP endpoint
/// Noite calls synchronously after a build and before activation, with the
/// deploy coordinates and the extracted text manifest. Outer runs the native
/// pre-live moderation predicates over that manifest and answers
/// `allow | deny | hold`.
///
/// `OUTER_PUBLISH_GATE_LISTEN` and `OUTER_PUBLISH_GATE_SECRET` are a pair:
/// one without the other refuses boot. The listener must be a loopback
/// address with an explicit port, so tenant traffic can never reach it and
/// Noite's `NOITE_PUBLISH_GATE_URL` can only be the co-located hook. Absent
/// means no gate: Noite's consultation is unconfigured and deploys proceed
/// exactly as before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishGateConfig {
    /// The loopback TCP address Outer binds (`OUTER_PUBLISH_GATE_LISTEN`);
    /// Noite posts to `http://<listen>/v1/publish-gate`.
    pub listen: SocketAddr,
    /// HMAC-SHA256 secret shared with Noite (`OUTER_PUBLISH_GATE_SECRET`):
    /// never logged, never in a URL.
    pub secret: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoiteConfig {
    /// Hosted Noite API base (`OUTER_NOITE_API`, default
    /// `http://127.0.0.1:8080`): the loopback `/v2` on the Noite host.
    pub api_base: String,
    /// File holding the long-lived service-grant bearer
    /// (`OUTER_NOITE_GRANT_FILE`, no default): read at boot, never logged.
    /// The bearer lives in this file only, never in env or the repo.
    pub grant_file: std::path::PathBuf,
    /// Accounts whose new apps are created on Noite (`OUTER_NOITE_DOGFOOD`,
    /// comma-separated account ids, or `*` for every account; default
    /// empty): the hosted set.
    pub dogfood_accounts: Vec<String>,
    /// Expected origin of hosted snapshot download URLs
    /// (`OUTER_NOITE_OBJECT_ENDPOINT`, no default): Noite's configured
    /// `S3_PUBLIC_ENDPOINT`. A presigned download for a different origin is
    /// refused, so a misdirected or compromised `downloadUrl` cannot make
    /// Outer fetch an arbitrary host. Unset refuses snapshot downloads
    /// (listing/creating/restoring still work).
    pub object_endpoint: Option<String>,
    /// Where custom domains point their CNAME (`OUTER_NOITE_CNAME_TARGET`,
    /// optional): the Noite ingress/fallback target the operator sets up.
    /// Noite's `/v2` domain projection does not carry it yet (gap
    /// G-domain-dns), so the console shows this value while a claim is
    /// pending. Empty means the card tells the user to ask the operator.
    pub cname_target: Option<String>,
    /// Noite edge origin for phase-3 forwarding (`OUTER_NOITE_EDGE`, no
    /// default): `http://127.0.0.1:<port>`, loopback only. `None` forwards
    /// nothing: a noite-flagged app that reaches the proxy fails closed
    /// with 503 instead of ever falling back to a native fleet.
    pub edge_base: Option<String>,
    /// The only uid allowed to dial the loopback Noite edge
    /// (`OUTER_NOITE_EDGE_TRUSTED_UID`): must be this process's euid and
    /// outside the tenant app uid range. The shared deployment guard (a
    /// netfilter owner allowlist or a private namespace) must enforce it;
    /// a tenant uid that reaches the edge could spoof the trusted
    /// forwarding headers. With [`Self::edge_socket`] this is the dedicated
    /// connector uid and its kernel peer credential, not Outer's euid.
    pub edge_trusted_uid: Option<u32>,
    /// Dedicated Unix connector socket (`OUTER_NOITE_EDGE_SOCKET`, optional):
    /// root Outer forwards through a non-root connector that alone dials the
    /// loopback edge. When set, the forward never falls back to TCP.
    pub edge_socket: Option<std::path::PathBuf>,
}

impl NoiteConfig {
    /// The configured socket transport with the endpoint Outer expects the
    /// connector to reach. `None` keeps direct TCP. Config validation has
    /// already checked the path and origin, so a parse failure here means the
    /// caller bypassed `from_vars`; refuse the transport rather than guess.
    pub fn edge_socket_target(&self) -> Option<crate::platform::edge_client::EdgeSocket> {
        let path = self.edge_socket.clone()?;
        let peer_uid = self.edge_trusted_uid?;
        let origin =
            crate::platform::edge_client::parse_edge_origin(self.edge_base.as_deref()?).ok()?;
        Some(crate::platform::edge_client::EdgeSocket {
            path,
            peer_uid,
            expected: origin.addr,
        })
    }
}

/// Per-app egress firewall mode (`OUTER_EGRESS_FIREWALL`): `required`
/// refuses non-localhost boot when `off`. Retained from the native fleet
/// config for compatibility; hosted apps egress through Noite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressMode {
    Required,
    Off,
}

impl EgressMode {
    /// Parse the env value. Empty/missing means the default (`required`).
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|v| !v.is_empty()) {
            None | Some("required") => Ok(EgressMode::Required),
            Some("off") => Ok(EgressMode::Off),
            Some(other) => Err(format!(
                "OUTER_EGRESS_FIREWALL={other:?} is not one of: required, off"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// Apps live at `<slug>.<apps_domain>` (`OUTER_APPS_DOMAIN`, default `OUTER_DOMAIN`).
    pub apps_domain: String,
    /// Two loopback ports per app (`OUTER_FLEET_PORTS`, inclusive `lo-hi`).
    pub fleet_ports: (u16, u16),
    /// Per-app egress firewall (`OUTER_EGRESS_FIREWALL`, `required`|`off`,
    /// default `required`): `required` installs `table inet outer` at boot
    /// and refuses fleets and builds while it is missing; `off` skips it
    /// and is refused for non-localhost domains below.
    pub egress_firewall: EgressMode,
    /// One uid per app (`OUTER_APP_UID_RANGE`, inclusive; the image pre-creates it).
    pub app_uid_range: (u32, u32),
    /// Idle time before an app's fleet is stopped (`OUTER_SLEEP_AFTER_S`).
    pub sleep_after_secs: u64,
    /// `OUTER_CELLO_BIN`, `OUTER_BUN_BIN`, `OUTER_ESBUILD_BIN` (passed to cello).
    pub cello_bin: String,
    pub bun_bin: String,
    pub esbuild_bin: Option<String>,
    /// Global build slots (`OUTER_BUILD_CONCURRENCY`, default half the CPUs).
    pub build_concurrency: usize,
    /// Concurrent cold starts (`OUTER_WAKE_CONCURRENCY`).
    pub wake_concurrency: usize,
    /// Per-fleet `memory.max` (`OUTER_FLEET_MEMORY_MB`) and `cpu.max` (`OUTER_FLEET_CPU_MAX`).
    pub fleet_memory_mb: u64,
    pub fleet_cpu_max: String,
    /// Per-build-leaf `cpu.max` (`OUTER_BUILD_CPU_MAX`, default two CPUs):
    /// builds run the tenant's install/bundling uncapped by the fleet quota
    /// (half a core would stall them), but a hostile build still busy-loops
    /// under this quota instead of starving neighbours.
    pub build_cpu_max: String,
    /// At most this many always-on fleets stay awake at once
    /// (`OUTER_ALWAYS_ON_MAX`, default 10). Past the cap the oldest-idle
    /// flagged apps may still sleep, and the warm-up stops waking.
    /// Memory math (spec §12.1): ~11 GB awake budget; a Pro leaf caps at
    /// 1 GiB but idles near ~100 MB RSS, so 10 always-on fleets cost ~1 GB
    /// idle and leave headroom for on-demand wakes. The operator lowers it
    /// if M0 numbers say otherwise; 0 disables the protection entirely.
    pub always_on_max: usize,
    /// At most this many apps hold preview state at once
    /// (`OUTER_PREVIEW_MAX`, default 20). Preview fleets take the same
    /// per-fleet `memory.max` as live fleets (same plan limits), so the
    /// host cap is what bounds total preview memory; preview commits past
    /// it refuse with a retryable error. 0 disables previews entirely.
    pub preview_max: usize,
    /// Inactivity before a Free app stops with the `expired` page
    /// (`OUTER_INACTIVE_DAYS`, default 90, spec §7.8).
    pub inactive_days: u64,
    /// Grace after expiry while qualifying activity still restores the app
    /// (`OUTER_INACTIVE_GRACE_DAYS`, default 7, spec §7.8).
    pub inactive_grace_days: u64,
}

const DEFAULT_DOMAIN: &str = "outer.localhost";
const DEFAULT_LISTEN: &str = "127.0.0.1:8080";

/// One guard for the phase-3 forwarder uid: it is the only uid Noite's
/// external-ingress allowlist accepts on the loopback edge, so it must be
/// non-root (Noite refuses root) and outside the tenant range. Direct TCP is
/// dialed by this process, so it must also equal the euid; the Unix connector
/// mode names the dedicated connector uid instead.
fn edge_trusted_uid_problem(
    uid: u32,
    euid: u32,
    (low, high): (u32, u32),
    socket_mode: bool,
) -> Option<String> {
    if uid == 0 {
        return Some(
            "OUTER_NOITE_EDGE_TRUSTED_UID must be a non-root uid: Noite's external-ingress owner allowlist refuses root, and a root forwarder could impersonate any tenant"
                .to_string(),
        );
    }
    // Direct TCP is dialed by this process, so the admitted uid must be the
    // euid. With the Unix connector, Outer stays root and this is the
    // connector's non-root uid, proven by every socket dial's SO_PEERCRED.
    if !socket_mode && uid != euid {
        return Some(format!(
            "OUTER_NOITE_EDGE_TRUSTED_UID={uid} must equal this process's euid {euid} (the forwarder is the only admitted edge dialer)"
        ));
    }
    if (low..=high).contains(&uid) {
        return Some(format!(
            "OUTER_NOITE_EDGE_TRUSTED_UID={uid} is inside OUTER_APP_UID_RANGE {low}-{high}: a tenant uid must never be trusted to dial the loopback edge"
        ));
    }
    None
}

impl Config {
    pub fn from_env() -> Result<Config, Vec<String>> {
        let vars: BTreeMap<String, String> = std::env::vars().collect();
        Config::from_vars(&vars)
    }

    /// Parse and validate. Pure, so tests pass a map instead of the process env.
    pub fn from_vars(vars: &BTreeMap<String, String>) -> Result<Config, Vec<String>> {
        let get = |name: &str| vars.get(name).map(|v| v.trim()).filter(|v| !v.is_empty());
        let mut problems = Vec::new();
        // No rename shims: production restarts from a wiped database and a
        // fresh `outer.env`, so there are no carried-over names to catch.

        let domain = get("OUTER_DOMAIN")
            .unwrap_or(DEFAULT_DOMAIN)
            .to_ascii_lowercase();
        // Absolute from here: every downstream path (mirrors, worktrees,
        // fleet state, sidecars) is built under it, and several steps run
        // with a different cwd (the worktree, the sandbox root), where a
        // relative dir would resolve against the wrong place. Production
        // already passes an absolute dir, so this only changes localhost.
        let data_dir = absolutize(PathBuf::from(get("OUTER_DATA").unwrap_or("./data")));
        let site_dir = PathBuf::from(get("OUTER_SITE_DIR").unwrap_or("./web/dist"));
        let legal_dir = get("OUTER_LEGAL_DIR").map(PathBuf::from);
        let listen = match get("OUTER_LISTEN").unwrap_or(DEFAULT_LISTEN).parse() {
            Ok(addr) => addr,
            Err(_) => {
                problems.push(format!(
                    "OUTER_LISTEN={:?} is not a socket address (expected host:port, e.g. {DEFAULT_LISTEN})",
                    get("OUTER_LISTEN").unwrap_or_default()
                ));
                DEFAULT_LISTEN
                    .parse()
                    .expect("default listen address parses")
            }
        };
        // Removed in the tunnel cutover: TLS now terminates at Cloudflare and
        // the origin is reached through cloudflared, so a stale outer.env
        // carrying the old triple must fail loud here, never boot half-migrated.
        for name in ["OUTER_TLS_CERT", "OUTER_TLS_KEY", "OUTER_ORIGIN_PULL_CA"] {
            if get(name).is_some() {
                problems.push(format!(
                    "{name} was removed: the origin is now the Cloudflare Tunnel (cloudflared on the host forwards to the loopback listener); delete {name} from outer.env"
                ));
            }
        }
        let host_id = get("OUTER_HOST_ID")
            .map(str::to_string)
            .or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|h| h.trim().to_string())
            })
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "outer".to_string());

        let store = match get("OUTER_STORE").unwrap_or("r2") {
            "memory" => StoreKind::Memory,
            "r2" => {
                let mut required = |name: &str| match get(name) {
                    Some(v) => v.to_string(),
                    None => {
                        problems.push(format!("{name} is required when OUTER_STORE=r2"));
                        String::new()
                    }
                };
                StoreKind::R2(R2Config {
                    endpoint: required("OUTER_R2_ENDPOINT"),
                    region: get("OUTER_R2_REGION").unwrap_or("auto").to_string(),
                    bucket: required("OUTER_R2_BUCKET"),
                    access_key_id: required("R2_ACCESS_KEY_ID"),
                    secret_access_key: required("R2_SECRET_ACCESS_KEY"),
                })
            }
            other => {
                problems.push(format!("OUTER_STORE={other:?} is not one of: r2, memory"));
                StoreKind::Memory
            }
        };

        // Scoped R2 credentials (spec §12.6): read only with OUTER_STORE=r2,
        // so a stray CLOUDFLARE_* in a local memory-store env stays silent.
        let cloudflare = match &store {
            StoreKind::R2(_) => {
                let account_id = get("CLOUDFLARE_ACCOUNT_ID").map(str::to_string);
                let api_token = get("CLOUDFLARE_API_TOKEN").map(str::to_string);
                let ttl_secs = parse_num(
                    get("OUTER_R2_CREDENTIAL_TTL_S"),
                    "OUTER_R2_CREDENTIAL_TTL_S",
                    604_800u64,
                    &mut problems,
                );
                if !(3600..=604_800).contains(&ttl_secs) {
                    problems.push(format!(
                        "OUTER_R2_CREDENTIAL_TTL_S={ttl_secs} must be between 3600 and 604800 (Cloudflare caps temporary-credential TTL at 7 days)"
                    ));
                }
                let ttl = Duration::from_secs(ttl_secs);
                match (account_id, api_token) {
                    (Some(account_id), Some(api_token)) => Some(CloudflareConfig {
                        account_id,
                        api_token,
                        zone_id: get("CLOUDFLARE_ZONE_ID").map(str::to_string),
                        credential_ttl: ttl,
                        credential_refresh_after: credential_refresh_after(ttl),
                    }),
                    (None, None) => {
                        if !is_local_domain(&domain) {
                            for name in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_API_TOKEN"] {
                                problems.push(format!(
                                    "{name} is required when OUTER_STORE=r2 off localhost (fleets mint scoped R2 credentials; the parent keys never leave outer)"
                                ));
                            }
                        }
                        None
                    }
                    _ => {
                        problems.push(
                            "CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN must both be set or both be empty (got one of two)".to_string(),
                        );
                        None
                    }
                }
            }
            StoreKind::Memory => None,
        };
        let signup_open = match get("OUTER_SIGNUP").unwrap_or("closed") {
            "open" => true,
            "closed" => false,
            other => {
                problems.push(format!(
                    "OUTER_SIGNUP={other:?} is not one of: closed, open"
                ));
                false
            }
        };
        let ai_gateway = get("OUTER_AI_GATEWAY").unwrap_or("outer").to_string();
        let admin_emails = get("OUTER_ADMIN_EMAILS")
            .map(|raw| {
                raw.split(',')
                    .map(normalize_admin_email)
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let review_logins = get("OUTER_REVIEW_LOGINS_FILE")
            .map(|raw| read_review_logins(Path::new(raw), &mut problems))
            .unwrap_or_default();
        let terms_version = get("OUTER_TERMS_VERSION").map(str::to_string);
        let outer_secret = get("OUTER_SECRET").unwrap_or("dev").to_string();
        let email_from = get("OUTER_EMAIL_FROM")
            .unwrap_or("Outer <hello@outer.now>")
            .to_string();
        let notify_from = get("OUTER_NOTIFY_FROM")
            .map(|raw| raw.trim().to_string())
            .filter(|parsed| !parsed.is_empty());
        let webmcp_origin_trial = get("OUTER_WEBMCP_ORIGIN_TRIAL").map(str::to_string);
        let well_known_dir = get("OUTER_WELL_KNOWN_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("well-known"));
        let google_connected_apps_tokens = get("OUTER_GOOGLE_CONNECTED_APPS_TOKENS")
            .map(|raw| {
                raw.split(',')
                    .map(|t| t.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let oauth_access_ttl = Duration::from_secs(parse_num(
            get("OUTER_OAUTH_ACCESS_TTL_S"),
            "OUTER_OAUTH_ACCESS_TTL_S",
            3600u64,
            &mut problems,
        ));
        let oauth_refresh_ttl = Duration::from_secs(
            parse_num(
                get("OUTER_OAUTH_REFRESH_TTL_D"),
                "OUTER_OAUTH_REFRESH_TTL_D",
                90u64,
                &mut problems,
            ) * 86400,
        );
        let tool_wait = Duration::from_secs(parse_num(
            get("OUTER_TOOL_WAIT_S"),
            "OUTER_TOOL_WAIT_S",
            50u64,
            &mut problems,
        ));
        let log_filter = get("RUST_LOG").unwrap_or("info").to_string();
        if let Err(err) = tracing_subscriber::EnvFilter::try_new(&log_filter) {
            problems.push(format!(
                "RUST_LOG={log_filter:?} is not a valid filter: {err}"
            ));
        }

        let stripe = StripeConfig {
            secret_key: get("STRIPE_SECRET_KEY").map(str::to_string),
            webhook_secret: get("STRIPE_WEBHOOK_SECRET").map(str::to_string),
            price_pro: get("STRIPE_PRICE_PRO").map(str::to_string),
            launch_coupon: get("STRIPE_LAUNCH_COUPON").map(str::to_string),
        };

        let runtime = RuntimeConfig {
            apps_domain: get("OUTER_APPS_DOMAIN")
                .unwrap_or(domain.as_str())
                .to_ascii_lowercase(),
            fleet_ports: parse_range(
                get("OUTER_FLEET_PORTS"),
                "OUTER_FLEET_PORTS",
                (20000, 29999),
                &mut problems,
            ),
            app_uid_range: parse_range(
                get("OUTER_APP_UID_RANGE"),
                "OUTER_APP_UID_RANGE",
                (200_000, 201_023),
                &mut problems,
            ),
            egress_firewall: match EgressMode::parse(get("OUTER_EGRESS_FIREWALL")) {
                Ok(mode) => mode,
                Err(problem) => {
                    problems.push(problem);
                    EgressMode::Required
                }
            },
            sleep_after_secs: parse_num(
                get("OUTER_SLEEP_AFTER_S"),
                "OUTER_SLEEP_AFTER_S",
                1800,
                &mut problems,
            ),
            cello_bin: resolve_bin(
                get("OUTER_CELLO_BIN").unwrap_or("cello"),
                vars.get("PATH").map(String::as_str).unwrap_or(""),
            ),
            bun_bin: resolve_bin(
                get("OUTER_BUN_BIN").unwrap_or("bun"),
                vars.get("PATH").map(String::as_str).unwrap_or(""),
            ),
            esbuild_bin: get("OUTER_ESBUILD_BIN")
                .map(|bin| resolve_bin(bin, vars.get("PATH").map(String::as_str).unwrap_or(""))),
            build_concurrency: parse_num(
                get("OUTER_BUILD_CONCURRENCY"),
                "OUTER_BUILD_CONCURRENCY",
                std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1)),
                &mut problems,
            ),
            wake_concurrency: parse_num(
                get("OUTER_WAKE_CONCURRENCY"),
                "OUTER_WAKE_CONCURRENCY",
                4,
                &mut problems,
            ),
            fleet_memory_mb: parse_num(
                get("OUTER_FLEET_MEMORY_MB"),
                "OUTER_FLEET_MEMORY_MB",
                512,
                &mut problems,
            ),
            fleet_cpu_max: get("OUTER_FLEET_CPU_MAX")
                .unwrap_or("50000 100000")
                .to_string(),
            build_cpu_max: get("OUTER_BUILD_CPU_MAX")
                .unwrap_or("200000 100000")
                .to_string(),
            always_on_max: parse_num(
                get("OUTER_ALWAYS_ON_MAX"),
                "OUTER_ALWAYS_ON_MAX",
                10,
                &mut problems,
            ),
            preview_max: parse_num(
                get("OUTER_PREVIEW_MAX"),
                "OUTER_PREVIEW_MAX",
                20,
                &mut problems,
            ),
            inactive_days: parse_num(
                get("OUTER_INACTIVE_DAYS"),
                "OUTER_INACTIVE_DAYS",
                90,
                &mut problems,
            ),
            inactive_grace_days: parse_num(
                get("OUTER_INACTIVE_GRACE_DAYS"),
                "OUTER_INACTIVE_GRACE_DAYS",
                7,
                &mut problems,
            ),
        };
        let crawl = CrawlConfig {
            max_pages: parse_num(
                get("OUTER_CRAWL_PAGES"),
                "OUTER_CRAWL_PAGES",
                10,
                &mut problems,
            ),
            page_timeout: Duration::from_secs(parse_num(
                get("OUTER_CRAWL_TIMEOUT_S"),
                "OUTER_CRAWL_TIMEOUT_S",
                5,
                &mut problems,
            )),
            public_interval: Duration::from_secs(parse_num(
                get("OUTER_CRAWL_PUBLIC_S"),
                "OUTER_CRAWL_PUBLIC_S",
                86_400,
                &mut problems,
            )),
            unlisted_interval: Duration::from_secs(parse_num(
                get("OUTER_CRAWL_UNLISTED_S"),
                "OUTER_CRAWL_UNLISTED_S",
                7 * 86_400,
                &mut problems,
            )),
            bad_hosts: get("OUTER_MODERATION_BAD_HOSTS")
                .map(|raw| {
                    raw.split(',')
                        .map(|part| part.trim().to_ascii_lowercase())
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            reports_per_hour: parse_num(
                get("OUTER_REPORTS_PER_HOUR"),
                "OUTER_REPORTS_PER_HOUR",
                5,
                &mut problems,
            ),
            hosted: match get("OUTER_CRAWL_HOSTED") {
                None | Some("0") | Some("false") => false,
                Some("1") | Some("true") => true,
                Some(other) => {
                    problems.push(format!(
                        "OUTER_CRAWL_HOSTED={other:?} must be 1 or 0 (whether hosted Noite apps join the crawl sweep)"
                    ));
                    false
                }
            },
        };
        let ops = crate::ops_alerts::OpsAlertConfig {
            disk_free_pct: parse_num(
                get("OUTER_OPS_DISK_FREE_PCT"),
                "OUTER_OPS_DISK_FREE_PCT",
                10,
                &mut problems,
            ),
            disk_free_min_bytes: parse_num(
                get("OUTER_OPS_DISK_FREE_BYTES"),
                "OUTER_OPS_DISK_FREE_BYTES",
                5 * 1024 * 1024 * 1024,
                &mut problems,
            ),
            deploy_queue_depth: parse_num(
                get("OUTER_OPS_QUEUE_DEPTH"),
                "OUTER_OPS_QUEUE_DEPTH",
                50,
                &mut problems,
            ),
            jev_outage: Duration::from_secs(parse_num(
                get("OUTER_OPS_JEV_OUTAGE_S"),
                "OUTER_OPS_JEV_OUTAGE_S",
                900,
                &mut problems,
            )),
            cooldown: Duration::from_secs(parse_num(
                get("OUTER_OPS_COOLDOWN_S"),
                "OUTER_OPS_COOLDOWN_S",
                3600,
                &mut problems,
            )),
        };
        // Hosted-only creation gate: `1`/`true` forces every new app onto
        // Noite; unset/`0`/`false` is off (today's behaviour). Anything
        // else is a typo worth refusing at boot, like `OUTER_CRAWL_HOSTED`.
        let hosted_only = match get("OUTER_HOSTED_ONLY") {
            None | Some("0") | Some("false") => false,
            Some("1") | Some("true") => true,
            Some(other) => {
                problems.push(format!(
                    "OUTER_HOSTED_ONLY={other:?} must be 1 or 0 (hosted-only creation: every new app is created on Noite)"
                ));
                false
            }
        };
        // Hosted Noite is opt-in by grant file: without it every app is
        // native and nothing dials Noite. A dogfood list or API base
        // without the file is a misconfiguration, caught here — not a
        // silent native fallback.
        let noite = match get("OUTER_NOITE_GRANT_FILE") {
            None => {
                if get("OUTER_NOITE_DOGFOOD").is_some() {
                    problems.push(
                        "OUTER_NOITE_DOGFOOD is set but OUTER_NOITE_GRANT_FILE is not: dogfood needs the hosted Noite client"
                            .to_string(),
                    );
                }
                if get("OUTER_NOITE_API").is_some() {
                    problems.push(
                        "OUTER_NOITE_API is set but OUTER_NOITE_GRANT_FILE is not: the API base needs the service grant file"
                            .to_string(),
                    );
                }
                if get("OUTER_NOITE_OBJECT_ENDPOINT").is_some() {
                    problems.push(
                        "OUTER_NOITE_OBJECT_ENDPOINT is set but OUTER_NOITE_GRANT_FILE is not: the object endpoint is part of the hosted Noite setup"
                            .to_string(),
                    );
                }
                if get("OUTER_NOITE_CNAME_TARGET").is_some() {
                    problems.push(
                        "OUTER_NOITE_CNAME_TARGET is set but OUTER_NOITE_GRANT_FILE is not: custom-domain instructions need the hosted Noite client"
                            .to_string(),
                    );
                }
                if get("OUTER_NOITE_EDGE").is_some() {
                    problems.push(
                        "OUTER_NOITE_EDGE is set but OUTER_NOITE_GRANT_FILE is not: phase-3 forwarding is part of the hosted Noite setup"
                            .to_string(),
                    );
                }
                if hosted_only {
                    problems.push(
                        "OUTER_HOSTED_ONLY=1 requires OUTER_NOITE_GRANT_FILE: hosted-only mode refuses to boot without a configured Noite client (every new app is created hosted on Noite)"
                            .to_string(),
                    );
                }
                None
            }
            Some(path) => {
                let api_base = get("OUTER_NOITE_API")
                    .unwrap_or("http://127.0.0.1:8080")
                    .to_string();
                if !(api_base.starts_with("http://") || api_base.starts_with("https://")) {
                    problems.push(format!(
                        "OUTER_NOITE_API={api_base:?} must be an http(s) URL (the loopback Noite /v2 base)"
                    ));
                } else {
                    // Fail closed: the service grant is a powerful instance
                    // credential, so the client only ever dials the loopback
                    // Noite on this host — never a remote URL, even with the
                    // file set. `Url` normalises case and default ports; the
                    // host allowlist is exactly the loopback set.
                    let loopback = match url::Url::parse(&api_base)
                        .ok()
                        .and_then(|url| url.host_str().map(str::to_string))
                    {
                        Some(host) => {
                            // `host_str` keeps the IPv6 brackets (`[::1]`).
                            let bare = host.trim_start_matches('[').trim_end_matches(']');
                            matches!(
                                bare.to_lowercase().as_str(),
                                "127.0.0.1" | "::1" | "localhost"
                            )
                        }
                        None => false,
                    };
                    if !loopback {
                        problems.push(format!(
                            "OUTER_NOITE_API={api_base:?} must stay on loopback (127.0.0.1, ::1 or localhost): the service grant never travels to a remote host"
                        ));
                    }
                }
                // The presigned snapshot download origin Outer will fetch
                // from. Parsed here like Noite's own `S3_PUBLIC_ENDPOINT`
                // check, so a typo fails the boot instead of every download.
                let object_endpoint = get("OUTER_NOITE_OBJECT_ENDPOINT")
                    .map(str::trim)
                    .filter(|endpoint| !endpoint.is_empty())
                    .map(str::to_string);
                if let Some(endpoint) = &object_endpoint {
                    match url::Url::parse(endpoint) {
                        Ok(url)
                            if matches!(url.scheme(), "http" | "https")
                                && url.host_str().is_some()
                                && url.username().is_empty()
                                && url.password().is_none() => {}
                        _ => problems.push(format!(
                            "OUTER_NOITE_OBJECT_ENDPOINT={endpoint:?} must be an http(s) URL with a host and no credentials (Noite's S3_PUBLIC_ENDPOINT)"
                        )),
                    }
                }
                let edge_base = get("OUTER_NOITE_EDGE").map(str::trim).map(str::to_string);
                let edge_base = match &edge_base {
                    Some(edge) => match crate::platform::edge_client::parse_edge_origin(edge) {
                        // Normalize once (loopback IP literal, no DNS) so the
                        // proxy can concatenate a path.
                        Ok(origin) => Some(origin.base),
                        Err(reason) => {
                            problems.push(format!(
                                "OUTER_NOITE_EDGE={edge:?} must be an http:// origin with an explicit port on loopback (127.0.0.1, ::1 or localhost), e.g. http://127.0.0.1:8081: {reason}"
                            ));
                            None
                        }
                    },
                    None => None,
                };
                let edge_trusted_uid = match get("OUTER_NOITE_EDGE_TRUSTED_UID") {
                    None => {
                        if edge_base.is_some() {
                            problems.push(
                                "OUTER_NOITE_EDGE requires OUTER_NOITE_EDGE_TRUSTED_UID: the only uid the shared deployment guard admits to the loopback edge (a tenant uid must never reach it)"
                                    .to_string(),
                            );
                        }
                        None
                    }
                    Some(raw) => match raw.parse::<u32>() {
                        Ok(uid) => {
                            if edge_base.is_none() {
                                problems.push(
                                    "OUTER_NOITE_EDGE_TRUSTED_UID is set but OUTER_NOITE_EDGE is not: there is no forwarder to guard"
                                        .to_string(),
                                );
                            }
                            Some(uid)
                        }
                        Err(_) => {
                            problems.push(format!(
                                "OUTER_NOITE_EDGE_TRUSTED_UID={raw:?} must be a numeric uid"
                            ));
                            None
                        }
                    },
                };
                let edge_socket = match get("OUTER_NOITE_EDGE_SOCKET") {
                    None => None,
                    Some(raw) => {
                        let path = PathBuf::from(raw);
                        match crate::platform::edge_client::validate_socket_path(&path) {
                            Ok(()) => Some(path),
                            Err(reason) => {
                                problems.push(format!("OUTER_NOITE_EDGE_SOCKET={raw:?} {reason}"));
                                None
                            }
                        }
                    }
                };
                if edge_socket.is_some() {
                    if edge_base.is_none() {
                        problems.push(
                            "OUTER_NOITE_EDGE_SOCKET requires OUTER_NOITE_EDGE: the connector has no edge destination"
                                .to_string(),
                        );
                    }
                    if edge_trusted_uid.is_none() {
                        problems.push(
                            "OUTER_NOITE_EDGE_SOCKET requires OUTER_NOITE_EDGE_TRUSTED_UID: the connector uid is the only admitted socket peer"
                                .to_string(),
                        );
                    }
                }
                Some(NoiteConfig {
                    api_base,
                    grant_file: PathBuf::from(path),
                    dogfood_accounts: get("OUTER_NOITE_DOGFOOD")
                        .map(|raw| {
                            raw.split(',')
                                .map(|part| part.trim().to_string())
                                .filter(|part| !part.is_empty())
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default(),
                    object_endpoint,
                    edge_trusted_uid,
                    edge_socket,
                    cname_target: match get("OUTER_NOITE_CNAME_TARGET") {
                        None => None,
                        Some(raw) => match crate::apps::domains::normalize_hostname(raw) {
                            Ok(host) => Some(host),
                            Err(err) => {
                                problems.push(format!(
                                    "OUTER_NOITE_CNAME_TARGET={raw:?} must be a DNS hostname (e.g. domains.noite.now): {err}"
                                ));
                                None
                            }
                        },
                    },
                    edge_base,
                })
            }
        };
        // The edge decision server is opt-in by the socket+secret pair: one
        // without the other is a half-armed hook, never a silent fallback.
        let edge_auth = match (get("OUTER_EDGE_AUTH_SOCKET"), get("OUTER_EDGE_AUTH_SECRET")) {
            (None, None) => None,
            (Some(_), None) => {
                problems.push(
                    "OUTER_EDGE_AUTH_SOCKET is set but OUTER_EDGE_AUTH_SECRET is not: unsigned hook requests are refused"
                        .to_string(),
                );
                None
            }
            (None, Some(_)) => {
                problems.push(
                    "OUTER_EDGE_AUTH_SECRET is set but OUTER_EDGE_AUTH_SOCKET is not: the secret has no endpoint"
                        .to_string(),
                );
                None
            }
            (Some(socket), Some(secret)) => {
                let socket = PathBuf::from(socket);
                if let Err(err) = crate::platform::edge::validate_socket_parent(&socket) {
                    problems.push(format!("OUTER_EDGE_AUTH_SOCKET={socket:?}: {err}"));
                }
                if secret.len() < 32
                    || secret.len() > 512
                    || secret.chars().any(char::is_whitespace)
                {
                    problems.push(
                        "OUTER_EDGE_AUTH_SECRET must be 32-512 non-whitespace bytes (a random HMAC key shared with Noite's edge)"
                            .to_string(),
                    );
                }
                Some(EdgeAuthConfig {
                    socket,
                    secret: secret.to_string(),
                })
            }
        };
        // The publish gate is opt-in by the loopback listen+secret pair:
        // one without the other is a half-armed hook, and a non-loopback
        // listen would put an operator surface on tenant-reachable traffic.
        let publish_gate = match (
            get("OUTER_PUBLISH_GATE_LISTEN"),
            get("OUTER_PUBLISH_GATE_SECRET"),
        ) {
            (None, None) => None,
            (Some(_), None) => {
                problems.push(
                    "OUTER_PUBLISH_GATE_LISTEN is set but OUTER_PUBLISH_GATE_SECRET is not: unsigned hook requests are refused"
                        .to_string(),
                );
                None
            }
            (None, Some(_)) => {
                problems.push(
                    "OUTER_PUBLISH_GATE_SECRET is set but OUTER_PUBLISH_GATE_LISTEN is not: the secret has no endpoint"
                        .to_string(),
                );
                None
            }
            (Some(listen), Some(secret)) => {
                let listen = match listen.trim().parse::<SocketAddr>() {
                    Ok(addr) if addr.ip().is_loopback() && addr.port() != 0 => Some(addr),
                    _ => {
                        problems.push(format!(
                            "OUTER_PUBLISH_GATE_LISTEN={listen:?} must be a loopback IP with an explicit port, e.g. 127.0.0.1:8788"
                        ));
                        None
                    }
                };
                if secret.len() < 32
                    || secret.len() > 512
                    || secret.chars().any(char::is_whitespace)
                {
                    problems.push(
                        "OUTER_PUBLISH_GATE_SECRET must be 32-512 non-whitespace bytes (a random HMAC key shared with Noite)"
                            .to_string(),
                    );
                }
                listen.map(|listen| PublishGateConfig {
                    listen,
                    secret: secret.to_string(),
                })
            }
        };
        let config = Config {
            domain,
            data_dir,
            site_dir,
            legal_dir,
            listen,
            host_id,
            store,
            cloudflare,
            signup_open,
            ai_gateway,
            admin_emails,
            review_logins,
            terms_version: terms_version.unwrap_or_else(|| "dev".to_string()),
            outer_secret,
            email_from,
            webmcp_origin_trial,
            notify_from,
            well_known_dir,
            google_connected_apps_tokens,
            oauth_access_ttl,
            oauth_refresh_ttl,
            tool_wait,
            oxfmt_bin: PathBuf::from(resolve_bin(
                get("OUTER_OXFMT_BIN").unwrap_or("/usr/local/bin/oxfmt"),
                vars.get("PATH").map(String::as_str).unwrap_or(""),
            )),
            oxfmt_bin_explicit: get("OUTER_OXFMT_BIN").is_some(),
            log_filter,
            stripe,
            runtime,
            crawl,
            ops,
            noite,
            hosted_only,
            edge_auth,
            publish_gate,
        };
        problems.extend(config.validate());
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(problems)
        }
    }

    /// Cross-field rules that keep a production boot from running on dev settings.
    fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        // The phase-3 forward is a privileged decision path: the loopback
        // edge must be reachable only by this authority uid, never a tenant
        // uid that could spoof the trusted forwarding headers. The shared
        // deployment guard owns the netfilter/namespace rule; here we fail
        // closed unless the configured uid is this process and outside the
        // tenant range (no advisory warning).
        if let Some(noite) = &self.noite {
            if noite.edge_base.is_some() {
                #[cfg(unix)]
                {
                    // SAFETY: geteuid has no preconditions and cannot fail.
                    let euid = unsafe { libc::geteuid() };
                    let range = self.runtime.app_uid_range;
                    match noite.edge_trusted_uid {
                        None => problems.push(
                            "OUTER_NOITE_EDGE is set without OUTER_NOITE_EDGE_TRUSTED_UID"
                                .to_string(),
                        ),
                        Some(uid) => {
                            let socket_mode = noite.edge_socket.is_some();
                            if let Some(problem) =
                                edge_trusted_uid_problem(uid, euid, range, socket_mode)
                            {
                                problems.push(problem);
                            }
                        }
                    }
                }
            } else if noite.edge_trusted_uid.is_some() {
                problems.push(
                    "OUTER_NOITE_EDGE_TRUSTED_UID is set without OUTER_NOITE_EDGE".to_string(),
                );
            }
        }
        // The operator dir must be disjoint from the data dir, except the
        // default `<data>/well-known`: `/.well-known/` only serves safe
        // segments, but anything else under the data dir — the database
        // and its WAL, app mirrors, worktrees, caches, fleets, git
        // objects — would be served unauthenticated if the dir pointed at
        // the data dir, above it, or anywhere else inside it. Everything
        // derives from the canonicalized data dir, so a symlinked
        // `OUTER_DATA` cannot make a rule silently pass.
        {
            let data = canonical_or_absolute(&self.data_dir);
            let default = canonical_or_absolute(&data.join("well-known"));
            let well_known = canonical_or_absolute(&self.well_known_dir);
            if well_known != default
                && (data.starts_with(&well_known) || well_known.starts_with(&data))
            {
                problems.push(format!(
                    "OUTER_WELL_KNOWN_DIR={} must be the default {} or a directory fully outside the data dir {} (anything else would serve data-dir files unauthenticated at /.well-known/...)",
                    self.well_known_dir.display(),
                    default.display(),
                    data.display(),
                ));
            }
        }
        if !is_hostname(&self.domain) {
            problems.push(format!("OUTER_DOMAIN={:?} is not a hostname", self.domain));
        }
        if !self.is_local() && self.listen != SocketAddr::from(([127, 0, 0, 1], 8443)) {
            problems.push(format!(
                "OUTER_LISTEN={} must be exactly 127.0.0.1:8443 when OUTER_DOMAIN={} is not a localhost dev domain: the host nft output rule and the cloudflared ingress pin exactly that address, so any other listener (even loopback) bypasses the uid filter",
                self.listen, self.domain
            ));
        }
        if self.store == StoreKind::Memory && !self.is_local() {
            problems.push(format!(
                "OUTER_STORE=memory loses every app on restart and is refused for OUTER_DOMAIN={}; use r2",
                self.domain
            ));
        }
        if self.runtime.egress_firewall == EgressMode::Off && !self.is_local() {
            problems.push(format!(
                "OUTER_EGRESS_FIREWALL=off leaves app code unisolated and is refused for OUTER_DOMAIN={}; use required",
                self.domain
            ));
        }
        if self.runtime.inactive_days == 0 {
            problems.push(
                "OUTER_INACTIVE_DAYS=0 would delete Free apps at once; it must be at least 1"
                    .to_string(),
            );
        }
        if self.crawl.page_timeout.is_zero() {
            problems.push(
                "OUTER_CRAWL_TIMEOUT_S=0 would fail every page fetch at once; it must be at least 1"
                    .to_string(),
            );
        }
        if self.crawl.reports_per_hour == 0 {
            problems.push(
                "OUTER_REPORTS_PER_HOUR=0 would refuse every abuse report; it must be at least 1"
                    .to_string(),
            );
        }
        if !(1..=100).contains(&self.ops.disk_free_pct) {
            problems.push(format!(
                "OUTER_OPS_DISK_FREE_PCT={} is not a percent; it must be 1-100",
                self.ops.disk_free_pct
            ));
        }
        if self.ops.deploy_queue_depth < 1 {
            problems.push(format!(
                "OUTER_OPS_QUEUE_DEPTH={} would page on an empty queue; it must be at least 1",
                self.ops.deploy_queue_depth
            ));
        }
        if self.ops.jev_outage < Duration::from_secs(60) {
            problems.push(
                "OUTER_OPS_JEV_OUTAGE_S must be at least 60: a shorter window pages on one slow classify"
                    .to_string(),
            );
        }
        if self.ops.cooldown < Duration::from_secs(60) {
            problems.push(
                "OUTER_OPS_COOLDOWN_S must be at least 60: a shorter cooldown spams the admins"
                    .to_string(),
            );
        }
        if self.runtime.inactive_grace_days == 0 {
            problems.push(
                "OUTER_INACTIVE_GRACE_DAYS=0 would purge expired apps with no restore window; it must be at least 1"
                    .to_string(),
            );
        }
        if let StoreKind::R2(r2) = &self.store {
            if !r2.endpoint.is_empty() && !r2.endpoint.starts_with("https://") && !self.is_local() {
                problems.push(format!("OUTER_R2_ENDPOINT={:?} must be https", r2.endpoint));
            }
        }
        // `file_response` silently drops an unparseable token, which would
        // leave WebMCP unavailable despite a passing config check.
        if let Some(token) = &self.webmcp_origin_trial {
            if token.parse::<axum::http::HeaderValue>().is_err() {
                problems.push(format!(
                    "OUTER_WEBMCP_ORIGIN_TRIAL={token:?} is not a valid HTTP header value"
                ));
            }
        }
        // Google compares each verification token byte for byte:
        // whitespace, control characters or an oversized value only ever
        // fail the check.
        if self.google_connected_apps_tokens.len() > 10 {
            problems.push(format!(
                "OUTER_GOOGLE_CONNECTED_APPS_TOKENS has {} tokens; it must hold at most 10",
                self.google_connected_apps_tokens.len()
            ));
        }
        for token in &self.google_connected_apps_tokens {
            if token.is_empty() {
                problems.push(
                    "OUTER_GOOGLE_CONNECTED_APPS_TOKENS must not contain empty entries (split on ',', trimmed)"
                        .to_string(),
                );
            } else {
                if token.len() > 512 {
                    problems.push(format!(
                        "OUTER_GOOGLE_CONNECTED_APPS_TOKENS entry is {} bytes; each token must be at most 512",
                        token.len()
                    ));
                }
                if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
                    problems.push(
                        "OUTER_GOOGLE_CONNECTED_APPS_TOKENS entry must not contain whitespace or control characters (each token is served verbatim in the verification JSON)"
                            .to_string(),
                    );
                }
            }
        }
        if !self.is_local() && self.terms_version == "dev" {
            problems.push(
                "OUTER_TERMS_VERSION is required when OUTER_DOMAIN is not a localhost dev domain (changing it re-asks every account at next sign-in)"
                    .to_string(),
            );
        }
        // Legal pages (spec: terms + privacy, EN + PL) and the checkout
        // seller notice: off localhost the dir is required and must hold all
        // four pages plus `checkout-notice.txt`; the routes and every Stripe
        // Checkout Session read them per request, so host edits go live
        // without a rollout. Localhost dev without the dir serves a
        // placeholder instead and sends no `custom_text`.
        if !self.is_local() && self.legal_dir.is_none() {
            problems.push(
                "OUTER_LEGAL_DIR is required when OUTER_DOMAIN is not a localhost dev domain (the Terms and Privacy pages are served from host files, never committed to the repo)"
                    .to_string(),
            );
        }
        if let Some(dir) = &self.legal_dir {
            if !dir.is_dir() {
                problems.push(format!(
                    "OUTER_LEGAL_DIR={} is not a directory (it must hold terms.html, privacy.html, terms.pl.html, privacy.pl.html and checkout-notice.txt, served at /terms, /privacy, /pl/terms, /pl/privacy and on the Stripe Checkout page)",
                    dir.display()
                ));
            } else {
                for (file, route) in [
                    ("terms.html", "/terms"),
                    ("privacy.html", "/privacy"),
                    ("terms.pl.html", "/pl/terms"),
                    ("privacy.pl.html", "/pl/privacy"),
                ] {
                    if !dir.join(file).is_file() {
                        problems.push(format!(
                            "OUTER_LEGAL_DIR={} is missing {file} (served at {route})",
                            dir.display()
                        ));
                    }
                }
                // The seller identity the law requires before a paid contract:
                // trimmed plain text, 1..=1200 chars (Stripe's
                // `custom_text[submit][message]` limit). Required off
                // localhost; over-length is refused anywhere the dir is set,
                // so a bad host edit fails at boot instead of at Stripe.
                let notice_path = dir.join(crate::http::legal::CHECKOUT_NOTICE_FILE);
                if !notice_path.is_file() {
                    if !self.is_local() {
                        problems.push(format!(
                            "OUTER_LEGAL_DIR={} is missing {} (the seller identity shown on the Stripe Checkout page as custom_text[submit][message])",
                            dir.display(),
                            crate::http::legal::CHECKOUT_NOTICE_FILE,
                        ));
                    }
                } else {
                    match std::fs::read_to_string(&notice_path) {
                        Ok(raw) => {
                            let len = raw.trim().chars().count();
                            if len == 0 && !self.is_local() {
                                problems.push(format!(
                                    "OUTER_LEGAL_DIR={} {} is empty (it must hold 1..=1200 chars shown on the Stripe Checkout page as custom_text[submit][message])",
                                    dir.display(),
                                    crate::http::legal::CHECKOUT_NOTICE_FILE,
                                ));
                            } else if len > crate::http::legal::MAX_CHECKOUT_NOTICE_CHARS {
                                problems.push(format!(
                                    "OUTER_LEGAL_DIR={} {} is {len} chars (shown on the Stripe Checkout page as custom_text[submit][message], max {})",
                                    dir.display(),
                                    crate::http::legal::CHECKOUT_NOTICE_FILE,
                                    crate::http::legal::MAX_CHECKOUT_NOTICE_CHARS,
                                ));
                            }
                        }
                        Err(err) => problems.push(format!(
                            "OUTER_LEGAL_DIR={} {} cannot be read: {}",
                            dir.display(),
                            crate::http::legal::CHECKOUT_NOTICE_FILE,
                            err.kind(),
                        )),
                    }
                }
            }
        }
        if !self.is_local() && self.outer_secret == "dev" {
            problems.push(
 "OUTER_SECRET is required when OUTER_DOMAIN is not a localhost dev domain (HMAC and AES key derivation)"
 .to_string(),
 );
        }
        // Stripe billing (spec §14.2, §18): localhost dev runs disabled
        // (all four empty); off localhost the secret, webhook secret and
        // Pro price are required, and a half-set triple is a
        // misconfiguration either way. The launch coupon is optional: a
        // live coupon in Stripe applies the 50 % promo at checkout, and
        // the owner ends the promo there (existing subscribers keep
        // whatever Stripe says, spec Q4).
        if !self.is_local() {
            for (name, present) in [
                ("STRIPE_SECRET_KEY", self.stripe.secret_key.is_some()),
                (
                    "STRIPE_WEBHOOK_SECRET",
                    self.stripe.webhook_secret.is_some(),
                ),
                ("STRIPE_PRICE_PRO", self.stripe.price_pro.is_some()),
            ] {
                if !present {
                    problems.push(format!(
                        "{name} is required when OUTER_DOMAIN={} is not a localhost dev domain (Stripe Tax checkout, portal and webhooks)",
                        self.domain
                    ));
                }
            }
        } else if !self.stripe.empty() && !self.stripe.enabled() {
            problems.push(
                "partial Stripe config: STRIPE_SECRET_KEY, STRIPE_WEBHOOK_SECRET and STRIPE_PRICE_PRO must all be set or all be empty (STRIPE_LAUNCH_COUPON is optional)"
                    .to_string(),
            );
        }
        // L-26: open signup must never run on sandbox keys — anyone with a
        // test card would get free Pro. Closed signup keeps test keys for
        // staging; localhost dev never reaches this branch.
        if self.signup_open
            && !self.is_local()
            && self
                .stripe
                .secret_key
                .as_deref()
                .is_some_and(|key| key.starts_with("sk_test_") || key.starts_with("rk_test_"))
        {
            problems.push(
                "open signup needs live Stripe keys: STRIPE_SECRET_KEY starts with a test prefix (sk_test_ or rk_test_), so OUTER_SIGNUP=open would hand Pro to anyone with a test card; switch to a live key or keep OUTER_SIGNUP=closed"
                    .to_string(),
            );
        }

        if self.oauth_access_ttl.is_zero() {
            problems.push("OUTER_OAUTH_ACCESS_TTL_S must be at least 1".to_string());
        }
        if self.oauth_refresh_ttl.is_zero() {
            problems.push("OUTER_OAUTH_REFRESH_TTL_D must be at least 1".to_string());
        }
        if self.tool_wait.is_zero() {
            problems.push("OUTER_TOOL_WAIT_S must be at least 1".to_string());
        }
        let rt = &self.runtime;
        if !is_hostname(&rt.apps_domain) {
            problems.push(format!(
                "OUTER_APPS_DOMAIN={:?} is not a hostname",
                rt.apps_domain
            ));
        }
        if rt.fleet_ports.1 - rt.fleet_ports.0 < 1 {
            problems.push("OUTER_FLEET_PORTS must hold at least two ports (one app)".to_string());
        }
        if rt.build_concurrency == 0 || rt.wake_concurrency == 0 {
            problems.push(
                "OUTER_BUILD_CONCURRENCY and OUTER_WAKE_CONCURRENCY must be at least 1".to_string(),
            );
        }
        if rt.fleet_memory_mb < 64 {
            problems.push(format!(
                "OUTER_FLEET_MEMORY_MB={} is below 64",
                rt.fleet_memory_mb
            ));
        }
        if !is_cpu_max(&rt.fleet_cpu_max) {
            problems.push(format!(
                "OUTER_FLEET_CPU_MAX={:?} must be cgroup v2 cpu.max syntax: \"<quota> <period>\" or \"max <period>\"",
                rt.fleet_cpu_max
            ));
        }
        if !is_cpu_max(&rt.build_cpu_max) {
            problems.push(format!(
                "OUTER_BUILD_CPU_MAX={:?} must be cgroup v2 cpu.max syntax: \"<quota> <period>\" or \"max <period>\"",
                rt.build_cpu_max
            ));
        }
        problems
    }

    /// The `localhost` family: dev-only settings are allowed here and nowhere else.
    pub fn is_local(&self) -> bool {
        is_local_domain(&self.domain)
    }

    /// True when the platform oxfmt binary exists and is executable.
    /// Formatting is skipped (commits still work) when this is false.
    pub fn oxfmt_available(&self) -> bool {
        is_executable(&self.oxfmt_bin)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("outer.sqlite")
    }
}

/// The `localhost` family: bare `localhost` plus anything under it.
fn is_local_domain(domain: &str) -> bool {
    domain == "localhost" || domain.ends_with(".localhost")
}

/// How long after a fleet starts it restarts with fresh credentials: the
/// minted TTL minus a day, floored at half the TTL so a short TTL still
/// leaves a sane margin. Production: 604800 s − 86400 s = 518400 s (6 days).
fn credential_refresh_after(ttl: Duration) -> Duration {
    ttl.saturating_sub(Duration::from_secs(86400)).max(ttl / 2)
}

/// `lo-hi`, inclusive, `lo <= hi`. A malformed value is reported and the
/// default used, so every other problem still gets reported in the same run.
fn parse_range<T>(
    raw: Option<&str>,
    name: &str,
    default: (T, T),
    problems: &mut Vec<String>,
) -> (T, T)
where
    T: std::str::FromStr + PartialOrd + Copy + std::fmt::Display,
{
    let Some(raw) = raw else { return default };
    let parsed = raw
        .split_once('-')
        .and_then(|(lo, hi)| Some((lo.trim().parse::<T>().ok()?, hi.trim().parse::<T>().ok()?)))
        .filter(|(lo, hi)| lo <= hi);
    match parsed {
        Some(range) => range,
        None => {
            problems.push(format!(
                "{name}={raw:?} is not an inclusive range lo-hi (default {}-{})",
                default.0, default.1
            ));
            default
        }
    }
}

fn parse_num<T>(raw: Option<&str>, name: &str, default: T, problems: &mut Vec<String>) -> T
where
    T: std::str::FromStr + Copy,
{
    let Some(raw) = raw else { return default };
    match raw.parse() {
        Ok(n) => n,
        Err(_) => {
            problems.push(format!("{name}={raw:?} is not a non-negative integer"));
            default
        }
    }
}

/// The process cwd joined in front of a relative dir, lexically (no
/// filesystem touch: the dir may not exist yet, and symlinks stay as the
/// operator wrote them). Absolute dirs pass through untouched.
fn absolutize(dir: PathBuf) -> PathBuf {
    if dir.is_absolute() {
        return dir;
    }
    std::env::current_dir()
        .unwrap_or(PathBuf::from("."))
        .join(dir)
}

/// Absolute form for containment checks: canonicalized when the path
/// exists (resolving symlinks), otherwise the absolutized lexical form.
/// Best-effort on purpose: a missing operator dir is feature-off, not an
/// error, but it is still checked lexically.
fn canonical_or_absolute(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| absolutize(path.to_path_buf()))
}

fn is_cpu_max(s: &str) -> bool {
    let mut parts = s.split_whitespace();
    let (Some(quota), Some(period), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    (quota == "max" || quota.parse::<u64>().is_ok_and(|q| q > 0))
        && period.parse::<u64>().is_ok_and(|p| p > 0)
}

fn is_hostname(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Resolve `bin` against `path` (the `PATH` search list) at load: bare names
/// become absolute when an executable is found, explicit paths pass through
/// as given, and anything missing keeps its raw name so `check-config` and
/// unit tests never depend on installed tools.
fn resolve_bin(bin: &str, path: &str) -> String {
    if bin.contains('/') {
        return bin.to_string();
    }
    let search = if path.is_empty() {
        "/usr/local/bin:/usr/bin:/bin".to_string()
    } else {
        path.to_string()
    };
    for dir in std::env::split_paths(&search) {
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    bin.to_string()
}

pub(crate) fn is_executable(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn example_env_documents_every_key_config_reads() {
        // `deploy/outer.env.example` is the operator's copy source: every
        // key `from_vars` reads must appear there (as `KEY=` or `#KEY=`),
        // or a new variable ships with no prod value and no documentation.
        // The list is collected from this file's own `get("…")` /
        // `required("…")` calls so it cannot drift; `PATH` (the process
        // search path, not an Outer setting) matches no prefix below and is
        // skipped the same way.
        let source = include_str!("config.rs");
        let mut names = std::collections::BTreeSet::new();
        for needle in ["get(\"", "required(\""] {
            for chunk in source.split(needle).skip(1) {
                let name: String = chunk.chars().take_while(|c| *c != '"').collect();
                if name.starts_with("OUTER_")
                    || name.starts_with("R2_")
                    || name.starts_with("CLOUDFLARE_")
                    || name.starts_with("STRIPE_")
                    || name == "RUST_LOG"
                {
                    names.insert(name);
                }
            }
        }
        assert!(!names.is_empty(), "no env keys collected");
        let example = include_str!("../../../deploy/outer.env.example");
        let lines: Vec<String> = example
            .lines()
            .map(|line| line.trim().trim_start_matches('#').trim_start().to_string())
            .collect();
        let mut missing = Vec::new();
        for name in &names {
            let key = format!("{name}=");
            if !lines.iter().any(|line| line.starts_with(&key)) {
                missing.push(name.clone());
            }
        }
        assert!(
            missing.is_empty(),
            "deploy/outer.env.example lacks: {missing:?}"
        );
    }

    #[test]
    fn hosted_only_requires_the_noite_grant_file() {
        // Default off: today's dogfood/native routing is untouched.
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert!(!cfg.hosted_only);

        // On without the grant file refuses to boot, naming both halves.
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_HOSTED_ONLY", "1"),
        ]))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.contains("OUTER_HOSTED_ONLY") && p.contains("OUTER_NOITE_GRANT_FILE")),
            "{err:?}"
        );

        // On with the grant file parses hosted-only and keeps the client.
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_HOSTED_ONLY", "1"),
            ("OUTER_NOITE_GRANT_FILE", "/tmp/noite-grant"),
        ]))
        .unwrap();
        assert!(cfg.hosted_only);
        assert!(cfg.noite.is_some());

        // A typo is refused at boot, never silently read as off.
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_HOSTED_ONLY", "yes"),
            ("OUTER_NOITE_GRANT_FILE", "/tmp/noite-grant"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_HOSTED_ONLY=\"yes\"")),
            "{err:?}"
        );
    }

    #[test]
    fn edge_auth_socket_and_secret_are_a_protected_pair() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("edge.sock");
        let socket = socket.to_str().unwrap();
        let secret = "0123456789abcdef0123456789abcdef";

        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_EDGE_AUTH_SOCKET", socket),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_EDGE_AUTH_SECRET")),
            "{err:?}"
        );

        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_EDGE_AUTH_SECRET", secret),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_EDGE_AUTH_SOCKET")),
            "{err:?}"
        );

        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_EDGE_AUTH_SOCKET", socket),
            ("OUTER_EDGE_AUTH_SECRET", secret),
        ]))
        .unwrap();
        assert_eq!(cfg.edge_auth.unwrap().socket, dir.path().join("edge.sock"));

        // A group/other-accessible parent can be traversed and replaced by a
        // tenant uid: refuse it.
        let open = dir.path().join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bad = open.join("edge.sock");
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_EDGE_AUTH_SOCKET", bad.to_str().unwrap()),
            ("OUTER_EDGE_AUTH_SECRET", secret),
        ]))
        .unwrap_err();
        assert!(err.iter().any(|p| p.contains("group/other")), "{err:?}");

        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_EDGE_AUTH_SOCKET", socket),
            ("OUTER_EDGE_AUTH_SECRET", "short"),
        ]))
        .unwrap_err();
        assert!(err.iter().any(|p| p.contains("32-512")), "{err:?}");
    }

    #[test]
    fn publish_gate_listen_and_secret_are_a_loopback_pair() {
        let secret = "0123456789abcdef0123456789abcdef";

        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_PUBLISH_GATE_LISTEN", "127.0.0.1:8788"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_PUBLISH_GATE_SECRET")),
            "{err:?}"
        );

        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_PUBLISH_GATE_SECRET", secret),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_PUBLISH_GATE_LISTEN")),
            "{err:?}"
        );

        // Only a loopback address with an explicit port may carry the hook.
        for listen in [
            "0.0.0.0:8788",
            "10.0.0.1:8788",
            "127.0.0.1",
            "127.0.0.1:0",
            "http://127.0.0.1:8788",
        ] {
            let err = Config::from_vars(&vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_PUBLISH_GATE_LISTEN", listen),
                ("OUTER_PUBLISH_GATE_SECRET", secret),
            ]))
            .unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("OUTER_PUBLISH_GATE_LISTEN")),
                "{listen}: {err:?}"
            );
        }

        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_PUBLISH_GATE_LISTEN", "127.0.0.1:8788"),
            ("OUTER_PUBLISH_GATE_SECRET", secret),
        ]))
        .unwrap();
        let gate = cfg.publish_gate.unwrap();
        assert_eq!(gate.listen.to_string(), "127.0.0.1:8788");
        assert_eq!(gate.secret, secret);

        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_PUBLISH_GATE_LISTEN", "127.0.0.1:8788"),
            ("OUTER_PUBLISH_GATE_SECRET", "short"),
        ]))
        .unwrap_err();
        assert!(err.iter().any(|p| p.contains("32-512")), "{err:?}");
    }

    #[test]
    fn noite_edge_forward_origin_must_be_loopback_with_a_port() {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let base = |edge: &str| {
            vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_NOITE_GRANT_FILE", "/tmp/noite-grant"),
                ("OUTER_NOITE_EDGE", edge),
                ("OUTER_NOITE_EDGE_TRUSTED_UID", &euid.to_string()),
            ])
        };
        for edge in [
            "http://example.com:8081",
            "http://127.0.0.1",
            "https://127.0.0.1:8081",
            "http://127.0.0.1:8081/other",
        ] {
            let err = Config::from_vars(&base(edge)).unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("OUTER_NOITE_EDGE")),
                "{edge}: {err:?}"
            );
        }
        let cfg = Config::from_vars(&base("http://127.0.0.1:8081/")).unwrap();
        assert_eq!(
            cfg.noite.unwrap().edge_base.as_deref(),
            Some("http://127.0.0.1:8081")
        );

        // The forwarder uid is a guard, not an advisory: missing, foreign or
        // tenant-range uids refuse the boot.
        let mut missing = base("http://127.0.0.1:8081");
        missing.remove("OUTER_NOITE_EDGE_TRUSTED_UID");
        let err = Config::from_vars(&missing).unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.contains("OUTER_NOITE_EDGE_TRUSTED_UID")),
            "{err:?}"
        );
        let mut foreign = base("http://127.0.0.1:8081");
        foreign.insert(
            "OUTER_NOITE_EDGE_TRUSTED_UID".to_string(),
            (euid + 1).to_string(),
        );
        let err = Config::from_vars(&foreign).unwrap_err();
        assert!(err.iter().any(|p| p.contains("must equal")), "{err:?}");
        let mut tenant = base("http://127.0.0.1:8081");
        tenant.insert("OUTER_APP_UID_RANGE".to_string(), format!("{euid}-{euid}"));
        let err = Config::from_vars(&tenant).unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("inside OUTER_APP_UID_RANGE")),
            "{err:?}"
        );

        // Root is refused even when it is the process euid: Noite's
        // allowlist refuses root and a root forwarder can impersonate any
        // tenant.
        let mut root = base("http://127.0.0.1:8081");
        root.insert("OUTER_NOITE_EDGE_TRUSTED_UID".to_string(), "0".to_string());
        let err = Config::from_vars(&root).unwrap_err();
        assert!(err.iter().any(|p| p.contains("non-root")), "{err:?}");
        assert_eq!(
            edge_trusted_uid_problem(0, 0, (200000, 200999), false).as_deref(),
            Some("OUTER_NOITE_EDGE_TRUSTED_UID must be a non-root uid: Noite's external-ingress owner allowlist refuses root, and a root forwarder could impersonate any tenant")
        );
        assert!(edge_trusted_uid_problem(1000, 1000, (200000, 200999), false).is_none());
        // The Unix connector mode is dialed by the dedicated uid, not Outer
        // root: that is the one allowed difference from the TCP rule.
        assert!(edge_trusted_uid_problem(1001, 0, (200000, 200999), true).is_none());
        assert!(edge_trusted_uid_problem(1001, 0, (200000, 200999), false).is_some());

        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_NOITE_EDGE", "http://127.0.0.1:8081"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_NOITE_GRANT_FILE")),
            "{err:?}"
        );
    }

    #[test]
    fn noite_edge_socket_is_an_absolute_connector_uid_transport() {
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        let connector_uid = if euid == u32::MAX { 1 } else { euid + 1 };
        let base = |socket: Option<&str>, edge: &str, uid: Option<u32>| {
            let mut vars = vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_NOITE_GRANT_FILE", "/tmp/noite-grant"),
                ("OUTER_NOITE_EDGE", edge),
            ]);
            if let Some(uid) = uid {
                vars.insert("OUTER_NOITE_EDGE_TRUSTED_UID".to_string(), uid.to_string());
            }
            if let Some(socket) = socket {
                vars.insert("OUTER_NOITE_EDGE_SOCKET".to_string(), socket.to_string());
            }
            vars
        };
        let cfg = Config::from_vars(&base(
            Some("/run/outer-edge/edge.sock"),
            "http://localhost:8081",
            Some(connector_uid),
        ))
        .expect("connector socket config");
        let noite = cfg.noite.unwrap();
        assert_eq!(
            noite.edge_socket.as_deref(),
            Some(std::path::Path::new("/run/outer-edge/edge.sock"))
        );
        assert_eq!(noite.edge_base.as_deref(), Some("http://127.0.0.1:8081"));
        assert_eq!(noite.edge_trusted_uid, Some(connector_uid));

        let err = Config::from_vars(&base(
            Some("relative/edge.sock"),
            "http://127.0.0.1:8081",
            Some(connector_uid),
        ))
        .unwrap_err();
        assert!(err.iter().any(|p| p.contains("absolute path")), "{err:?}");
        let err = Config::from_vars(&base(
            Some("/run/outer-edge/edge.sock"),
            "http://127.0.0.1:8081",
            None,
        ))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.contains("OUTER_NOITE_EDGE_TRUSTED_UID")),
            "{err:?}"
        );
        let mut no_edge = base(
            Some("/run/outer-edge/edge.sock"),
            "http://127.0.0.1:8081",
            Some(connector_uid),
        );
        no_edge.remove("OUTER_NOITE_EDGE");
        no_edge.remove("OUTER_NOITE_EDGE_TRUSTED_UID");
        let err = Config::from_vars(&no_edge).unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.contains("OUTER_NOITE_EDGE_SOCKET requires")),
            "{err:?}"
        );
    }

    #[test]
    fn site_dir_defaults_to_web_dist_and_overrides() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.site_dir, PathBuf::from("./web/dist"));
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_SITE_DIR", "/usr/share/outer/site"),
        ]))
        .unwrap();
        assert_eq!(cfg.site_dir, PathBuf::from("/usr/share/outer/site"));
    }

    #[test]
    fn legal_dir_optional_on_localhost_and_required_off_it() {
        // Unset on localhost: dev keeps working, the routes serve a
        // placeholder.
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.legal_dir, None);
        // Off localhost unset is a problem naming the variable.
        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_STORE", "memory"),
        ]))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.starts_with("OUTER_LEGAL_DIR is required")),
            "{err:?}"
        );
        // Set but missing: the dir itself is reported.
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_LEGAL_DIR", "/nonexistent-legal-dir"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("is not a directory")),
            "{err:?}"
        );
        // A dir missing one file names the file and its route.
        let dir = tempfile::tempdir().unwrap();
        for name in ["terms.html", "privacy.html", "terms.pl.html"] {
            std::fs::write(dir.path().join(name), "<html></html>").unwrap();
        }
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_LEGAL_DIR", dir.path().to_str().unwrap()),
        ]))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.contains("privacy.pl.html") && p.contains("/pl/privacy")),
            "{err:?}"
        );
        // All four files present and no notice: localhost dev still passes
        // (checkouts send no custom_text without the file).
        std::fs::write(dir.path().join("privacy.pl.html"), "<html></html>").unwrap();
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_LEGAL_DIR", dir.path().to_str().unwrap()),
        ]))
        .unwrap();
        assert_eq!(cfg.legal_dir, Some(dir.path().to_path_buf()));
    }

    #[test]
    fn checkout_notice_required_off_localhost_and_capped() {
        let pages = [
            "terms.html",
            "privacy.html",
            "terms.pl.html",
            "privacy.pl.html",
        ];
        let dir = tempfile::tempdir().unwrap();
        for name in pages {
            std::fs::write(dir.path().join(name), "<html></html>").unwrap();
        }
        let legal = dir.path().to_str().unwrap();
        // Off localhost the four pages alone are not enough: the missing
        // seller notice is reported in the same problem-list style.
        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_STORE", "memory"),
            ("OUTER_LEGAL_DIR", legal),
        ]))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.contains("checkout-notice.txt")
                    && p.contains("custom_text[submit][message]")),
            "{err:?}"
        );
        // An empty notice is as useless as a missing one off localhost.
        std::fs::write(dir.path().join("checkout-notice.txt"), "  \n").unwrap();
        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_STORE", "memory"),
            ("OUTER_LEGAL_DIR", legal),
        ]))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.contains("checkout-notice.txt") && p.contains("empty")),
            "{err:?}"
        );
        // Over Stripe's 1200-char custom_text limit: refused off localhost
        // and on localhost alike, so a bad host edit fails at boot.
        std::fs::write(
            dir.path().join("checkout-notice.txt"),
            "x".repeat(crate::http::legal::MAX_CHECKOUT_NOTICE_CHARS + 1),
        )
        .unwrap();
        for case in [
            vec![
                ("OUTER_DOMAIN", "outer.now"),
                ("OUTER_STORE", "memory"),
                ("OUTER_LEGAL_DIR", legal),
            ],
            vec![("OUTER_STORE", "memory"), ("OUTER_LEGAL_DIR", legal)],
        ] {
            let err = Config::from_vars(&vars(&case)).unwrap_err();
            assert!(
                err.iter()
                    .any(|p| p.contains("checkout-notice.txt") && p.contains("1200")),
                "{err:?}"
            );
        }
        // A trimmed notice within the limit: no legal problems either way.
        std::fs::write(
            dir.path().join("checkout-notice.txt"),
            "  Seller: Example Sp. z o.o.\n",
        )
        .unwrap();
        for domain in ["outer.now", "outer.localhost"] {
            match Config::from_vars(&vars(&[
                ("OUTER_DOMAIN", domain),
                ("OUTER_STORE", "memory"),
                ("OUTER_LEGAL_DIR", legal),
            ])) {
                Ok(cfg) => assert_eq!(cfg.legal_dir, Some(dir.path().to_path_buf())),
                // Off localhost other (non-legal) vars still refuse; what
                // matters is the notice adds no problem of its own.
                Err(problems) => assert!(
                    !problems.iter().any(|p| p.contains("checkout-notice.txt")
                        || p.contains("OUTER_LEGAL_DIR")),
                    "{domain}: {problems:?}"
                ),
            }
        }
    }

    #[test]
    fn ai_gateway_defaults_to_outer_and_overrides() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.ai_gateway, "outer");
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_AI_GATEWAY", "staging"),
        ]))
        .unwrap();
        assert_eq!(cfg.ai_gateway, "staging");
    }
    #[test]
    fn webmcp_origin_trial_must_parse_as_a_header_value() {
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_WEBMCP_ORIGIN_TRIAL", "token-abc"),
        ]))
        .unwrap();
        assert_eq!(cfg.webmcp_origin_trial.as_deref(), Some("token-abc"));
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_WEBMCP_ORIGIN_TRIAL", "abc\ndef"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_WEBMCP_ORIGIN_TRIAL")),
            "{err:?}"
        );
    }

    #[test]
    fn well_known_dir_defaults_under_data_dir() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.well_known_dir, cfg.data_dir.join("well-known"));
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_WELL_KNOWN_DIR", "/srv/well-known"),
        ]))
        .unwrap();
        assert_eq!(cfg.well_known_dir, PathBuf::from("/srv/well-known"));
        // The pre-cutover challenge var is ignored, never fatal: old
        // outer.env files keep booting after the release.
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_OPENAI_APPS_CHALLENGE", "abc123-def"),
        ]))
        .unwrap();
        assert_eq!(cfg.well_known_dir, cfg.data_dir.join("well-known"));
    }

    #[test]
    fn well_known_dir_must_not_overlap_the_data_dir() {
        let base = tempfile::tempdir().unwrap();
        let data = base.path().join("data");
        let vars_with = |data: &std::path::Path, wk: &std::path::Path| {
            vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_DATA", data.to_str().unwrap()),
                ("OUTER_WELL_KNOWN_DIR", wk.to_str().unwrap()),
            ])
        };
        // The default and a fully outside dir are accepted.
        let cfg = Config::from_vars(&vars_with(&data, &data.join("well-known"))).unwrap();
        assert_eq!(cfg.well_known_dir, data.join("well-known"));
        let outside = tempfile::tempdir().unwrap();
        let cfg = Config::from_vars(&vars_with(&data, outside.path())).unwrap();
        assert_eq!(cfg.well_known_dir, outside.path());
        // The data dir itself, an ancestor of it, and anything else
        // inside it (siblings of the database included) are refused.
        for bad in [
            data.clone(),
            data.parent().unwrap().to_path_buf(),
            data.join("git"),
            data.join("work").join("slug"),
            data.join("cache"),
            data.join("fleets"),
            data.join(".git"),
        ] {
            let err = Config::from_vars(&vars_with(&data, &bad)).unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("OUTER_WELL_KNOWN_DIR")),
                "{bad:?}: {err:?}"
            );
        }
        // A symlinked data dir cannot make a rule silently pass: with
        // `OUTER_DATA` a symlink, the default still resolves to the
        // canonical default (accepted), while the link itself — equal to
        // the data dir through the symlink — is refused.
        let real = base.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_DATA", link.to_str().unwrap()),
        ]))
        .unwrap();
        // The stored dir stays lexical; the default is accepted because
        // nothing overlaps (it resolves to the canonical default).
        assert_eq!(cfg.well_known_dir, link.join("well-known"));
        // The link itself — equal to the data dir through the symlink —
        // is refused, and so is the link target named directly: only the
        // canonical comparison catches the latter (lexically it looks
        // disjoint from `OUTER_DATA`).
        for bad in [link.clone(), real.clone()] {
            let err = Config::from_vars(&vars_with(&link, &bad)).unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("OUTER_WELL_KNOWN_DIR")),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn google_connected_apps_tokens_parse_in_order_with_trimming() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert!(cfg.google_connected_apps_tokens.is_empty());
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_GOOGLE_CONNECTED_APPS_TOKENS", "b,a , c"),
        ]))
        .unwrap();
        assert_eq!(cfg.google_connected_apps_tokens, vec!["b", "a", "c"]);
    }

    #[test]
    fn google_connected_apps_tokens_reject_bad_entries() {
        let long = "a".repeat(513);
        let eleven = (0..11)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        for bad in [
            "a,,b",
            "a, ,b",
            "abc def",
            "abc\ndef",
            long.as_str(),
            eleven.as_str(),
        ] {
            let err = Config::from_vars(&vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_GOOGLE_CONNECTED_APPS_TOKENS", bad),
            ]))
            .unwrap_err();
            assert!(
                err.iter()
                    .any(|p| p.contains("OUTER_GOOGLE_CONNECTED_APPS_TOKENS")),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn local_dev_runs_on_the_memory_store_with_defaults() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.domain, "outer.localhost");
        assert_eq!(cfg.store, StoreKind::Memory);
        assert_eq!(cfg.listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(
            cfg.db_path(),
            std::env::current_dir().unwrap().join("data/outer.sqlite")
        );
    }
    #[test]
    fn production_refuses_the_memory_store() {
        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_STORE", "memory"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_STORE=memory")),
            "{err:?}"
        );
    }

    #[test]
    fn r2_reports_every_missing_variable_at_once() {
        let err = Config::from_vars(&vars(&[("OUTER_DOMAIN", "outer.now")])).unwrap_err();
        for name in [
            "OUTER_R2_ENDPOINT",
            "OUTER_R2_BUCKET",
            "R2_ACCESS_KEY_ID",
            "R2_SECRET_ACCESS_KEY",
            "CLOUDFLARE_ACCOUNT_ID",
            "CLOUDFLARE_API_TOKEN",
        ] {
            assert!(
                err.iter().any(|p| p.starts_with(name)),
                "missing {name} in {err:?}"
            );
        }
    }

    #[test]
    fn r2_config_parses_and_never_prints_the_secret() {
        let legal = tempfile::tempdir().unwrap();
        for name in [
            "terms.html",
            "privacy.html",
            "terms.pl.html",
            "privacy.pl.html",
        ] {
            std::fs::write(legal.path().join(name), "<html></html>").unwrap();
        }
        std::fs::write(
            legal.path().join("checkout-notice.txt"),
            "Seller: Example Sp. z o.o.",
        )
        .unwrap();
        let legal = legal.path().to_str().unwrap().to_string();
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_LISTEN", "127.0.0.1:8443"),
            (
                "OUTER_R2_ENDPOINT",
                "https://acct.eu.r2.cloudflarestorage.com",
            ),
            ("OUTER_R2_BUCKET", "outer"),
            ("R2_ACCESS_KEY_ID", "key"),
            ("R2_SECRET_ACCESS_KEY", "s3cret"),
            ("CLOUDFLARE_ACCOUNT_ID", "acct"),
            ("CLOUDFLARE_API_TOKEN", "cf-token"),
            ("OUTER_TERMS_VERSION", "2026-10-23"),
            (
                "OUTER_ADMIN_EMAILS",
                " Owner@Example.com , boss@Example.COM.",
            ),
            ("OUTER_LEGAL_DIR", legal.as_str()),
            ("OUTER_SIGNUP", "closed"),
            ("OUTER_SECRET", "test-outer-secret"),
            ("STRIPE_SECRET_KEY", "sk_test_1"),
            ("STRIPE_WEBHOOK_SECRET", "whsec_test"),
            ("STRIPE_PRICE_PRO", "price_pro"),
            ("STRIPE_LAUNCH_COUPON", "coupon_test"),
        ]))
        .unwrap();
        let StoreKind::R2(r2) = &cfg.store else {
            panic!("expected r2")
        };
        assert_eq!(r2.bucket, "outer");
        let cf = cfg.cloudflare.as_ref().expect("cloudflare pair set");
        assert_eq!(cf.account_id, "acct");
        assert_eq!(cf.credential_ttl, Duration::from_secs(604_800));
        assert_eq!(cf.credential_refresh_after, Duration::from_secs(518_400));
        assert_eq!(
            cfg.admin_emails,
            vec!["owner@example.com", "boss@example.com"]
        );
        assert!(!cfg.signup_open);
        assert_eq!(cfg.terms_version, "2026-10-23");
        assert_eq!(cfg.oauth_access_ttl, Duration::from_secs(3600));
        assert_eq!(cfg.oauth_refresh_ttl, Duration::from_secs(90 * 86400));
        let shown = format!("{cfg:?}");
        assert!(cfg.stripe.enabled());
        assert!(!shown.contains("s3cret"), "{shown}");
        assert!(!shown.contains("cf-token"), "{shown}");
        assert!(!shown.contains("sk_test_1"), "{shown}");
        assert!(!shown.contains("whsec_test"), "{shown}");
        assert!(!shown.contains("coupon_test"), "{shown}");
        assert!(!shown.contains("test-outer-secret"), "{shown}");
    }

    #[test]
    fn auth_vars_default_for_localhost_and_validate_off_it() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert!(!cfg.signup_open, "closed beta is the default");
        assert!(cfg.admin_emails.is_empty());
        assert_eq!(cfg.terms_version, "dev");
        assert_eq!(cfg.email_from, "Outer <hello@outer.now>");

        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_STORE", "memory"),
            ("OUTER_SIGNUP", "sometimes"),
            ("OUTER_OAUTH_ACCESS_TTL_S", "0"),
            ("OUTER_OAUTH_REFRESH_TTL_D", "0"),
        ]))
        .unwrap_err();
        for name in [
            "OUTER_SIGNUP",
            "OUTER_TERMS_VERSION",
            "OUTER_SECRET",
            "OUTER_OAUTH_ACCESS_TTL_S",
            "OUTER_OAUTH_REFRESH_TTL_D",
        ] {
            assert!(
                err.iter().any(|p| p.contains(name)),
                "missing {name} in {err:?}"
            );
        }

        let cfg = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_STORE", "memory"),
            ("OUTER_TERMS_VERSION", "2026-10-23"),
            ("OUTER_SIGNUP", "open"),
            ("OUTER_OAUTH_ACCESS_TTL_S", "600"),
            ("OUTER_OAUTH_REFRESH_TTL_D", "30"),
        ]));
        // Memory store still refuses off localhost; the auth vars must not add
        // problems of their own.
        let err = cfg.unwrap_err();
        assert!(
            !err.iter()
                .any(|p| p.contains("SIGNUP") || p.contains("TERMS") || p.contains("OAUTH")),
            "valid auth vars must not add problems: {err:?}"
        );
    }

    #[test]
    fn r2_localhost_without_cloudflare_uses_the_parent_keys() {
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_R2_ENDPOINT", "http://127.0.0.1:19000"),
            ("OUTER_R2_BUCKET", "outer-dev"),
            ("R2_ACCESS_KEY_ID", "key"),
            ("R2_SECRET_ACCESS_KEY", "secret"),
        ]))
        .unwrap();
        assert_eq!(cfg.domain, "outer.localhost");
        assert!(cfg.cloudflare.is_none());
    }

    #[test]
    fn r2_off_localhost_without_cloudflare_refuses_to_boot() {
        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            (
                "OUTER_R2_ENDPOINT",
                "https://acct.eu.r2.cloudflarestorage.com",
            ),
            ("OUTER_R2_BUCKET", "outer"),
            ("R2_ACCESS_KEY_ID", "key"),
            ("R2_SECRET_ACCESS_KEY", "secret"),
        ]))
        .unwrap_err();
        for name in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_API_TOKEN"] {
            assert!(err.iter().any(|p| p.starts_with(name)), "{err:?}");
        }
    }

    #[test]
    fn cloudflare_half_pair_is_rejected() {
        for present in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_API_TOKEN"] {
            let pairs = vec![
                ("OUTER_R2_ENDPOINT", "http://127.0.0.1:19000"),
                ("OUTER_R2_BUCKET", "outer-dev"),
                ("R2_ACCESS_KEY_ID", "key"),
                ("R2_SECRET_ACCESS_KEY", "secret"),
                (present, "something"),
            ];
            let err = Config::from_vars(&vars(&pairs)).unwrap_err();
            assert!(
                err.iter()
                    .any(|p| p.contains("both be set or both be empty")),
                "half pair with {present} set must be refused: {err:?}"
            );
        }
    }

    #[test]
    fn credential_ttl_defaults_and_derives_refresh() {
        fn ttl_vars(ttl: Option<&str>) -> BTreeMap<String, String> {
            let mut pairs = vec![
                (
                    "OUTER_R2_ENDPOINT".to_string(),
                    "http://127.0.0.1:19000".to_string(),
                ),
                ("OUTER_R2_BUCKET".to_string(), "outer-dev".to_string()),
                ("R2_ACCESS_KEY_ID".to_string(), "key".to_string()),
                ("R2_SECRET_ACCESS_KEY".to_string(), "secret".to_string()),
                ("CLOUDFLARE_ACCOUNT_ID".to_string(), "acct".to_string()),
                ("CLOUDFLARE_API_TOKEN".to_string(), "token".to_string()),
            ];
            if let Some(ttl) = ttl {
                pairs.push(("OUTER_R2_CREDENTIAL_TTL_S".to_string(), ttl.to_string()));
            }
            pairs.into_iter().collect()
        }
        // Default 7 days, refresh 6 days.
        let cf = Config::from_vars(&ttl_vars(None))
            .unwrap()
            .cloudflare
            .unwrap();
        assert_eq!(cf.credential_ttl, Duration::from_secs(604_800));
        assert_eq!(cf.credential_refresh_after, Duration::from_secs(518_400));
        // Minimum TTL: a day no longer fits, so refresh floors at half.
        let cf = Config::from_vars(&ttl_vars(Some("3600")))
            .unwrap()
            .cloudflare
            .unwrap();
        assert_eq!(cf.credential_refresh_after, Duration::from_secs(1800));
        // A 1-day TTL refreshes at half a day; a 2-day TTL at a day.
        let cf = Config::from_vars(&ttl_vars(Some("86400")))
            .unwrap()
            .cloudflare
            .unwrap();
        assert_eq!(cf.credential_refresh_after, Duration::from_secs(43_200));
        let cf = Config::from_vars(&ttl_vars(Some("172800")))
            .unwrap()
            .cloudflare
            .unwrap();
        assert_eq!(cf.credential_refresh_after, Duration::from_secs(86_400));
        // Out of range (and garbage) refuse to boot.
        for bad in ["0", "3599", "604801", "9999999", "an-hour"] {
            let err = Config::from_vars(&ttl_vars(Some(bad))).unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("OUTER_R2_CREDENTIAL_TTL_S")),
                "TTL {bad:?} must be refused: {err:?}"
            );
        }
    }

    #[test]
    fn rejects_bad_listen_address_and_bad_domain_together() {
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_DOMAIN", "Not A Host"),
            ("OUTER_LISTEN", "eighty"),
        ]))
        .unwrap_err();
        assert!(err.iter().any(|p| p.starts_with("OUTER_LISTEN")), "{err:?}");
        assert!(err.iter().any(|p| p.starts_with("OUTER_DOMAIN")), "{err:?}");
    }

    #[test]
    fn data_dir_is_absolute_from_here() {
        // Steps run with a different cwd (worktree, sandbox root), so a
        // relative dir would resolve against the wrong place mid-deploy.
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert!(cfg.data_dir.is_absolute(), "default ./data absolutized");
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_DATA", "rel/dir"),
        ]))
        .unwrap();
        assert!(cfg.data_dir.is_absolute());
        assert!(
            cfg.data_dir.ends_with("rel/dir"),
            "{}",
            cfg.data_dir.display()
        );
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_DATA", "/abs/dir"),
        ]))
        .unwrap();
        assert_eq!(cfg.data_dir, std::path::PathBuf::from("/abs/dir"));
    }

    #[test]
    fn runtime_defaults_match_the_image_and_ranges_parse() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.runtime.apps_domain, "outer.localhost");
        assert_eq!(
            cfg.runtime.app_uid_range,
            (200_000, 201_023),
            "keep in step with docker/Dockerfile"
        );
        assert_eq!(cfg.runtime.fleet_ports, (20000, 29999));

        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_FLEET_PORTS", "30000-30009"),
            ("OUTER_APPS_DOMAIN", "apps.localhost"),
        ]))
        .unwrap();
        assert_eq!(cfg.runtime.fleet_ports, (30000, 30009));
        assert_eq!(cfg.runtime.apps_domain, "apps.localhost");
    }

    #[test]
    fn runtime_reports_bad_ranges_numbers_and_cpu_max_together() {
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_FLEET_PORTS", "30010-30000"),
            ("OUTER_APP_UID_RANGE", "lots"),
            ("OUTER_SLEEP_AFTER_S", "-5"),
            ("OUTER_FLEET_CPU_MAX", "half"),
            ("OUTER_BUILD_CPU_MAX", "twice"),
            ("OUTER_WAKE_CONCURRENCY", "0"),
        ]))
        .unwrap_err();
        for name in [
            "OUTER_FLEET_PORTS",
            "OUTER_APP_UID_RANGE",
            "OUTER_SLEEP_AFTER_S",
            "OUTER_FLEET_CPU_MAX",
            "OUTER_BUILD_CPU_MAX",
            "OUTER_BUILD_CONCURRENCY and OUTER_WAKE_CONCURRENCY",
        ] {
            assert!(
                err.iter().any(|p| p.starts_with(name)),
                "missing {name} in {err:?}"
            );
        }
    }

    #[test]
    fn egress_firewall_defaults_to_required_and_off_is_local_only() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.runtime.egress_firewall, EgressMode::Required);
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_EGRESS_FIREWALL", "off"),
        ]))
        .unwrap();
        assert_eq!(cfg.runtime.egress_firewall, EgressMode::Off);
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_EGRESS_FIREWALL", "sometimes"),
        ]))
        .unwrap_err();
        assert!(err.iter().any(|p| p.starts_with("OUTER_EGRESS_FIREWALL")));
        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_EGRESS_FIREWALL", "off"),
            (
                "OUTER_R2_ENDPOINT",
                "https://acct.eu.r2.cloudflarestorage.com",
            ),
            ("OUTER_R2_BUCKET", "outer"),
            ("R2_ACCESS_KEY_ID", "key"),
            ("R2_SECRET_ACCESS_KEY", "s3cret"),
            ("CLOUDFLARE_ACCOUNT_ID", "acct"),
            ("CLOUDFLARE_API_TOKEN", "cf-token"),
            ("OUTER_TERMS_VERSION", "2026-10-23"),
            ("OUTER_SECRET", "test-outer-secret"),
            ("STRIPE_SECRET_KEY", "sk_test_1"),
            ("STRIPE_WEBHOOK_SECRET", "whsec_test"),
            ("STRIPE_PRICE_PRO", "price_pro"),
        ]))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.starts_with("OUTER_EGRESS_FIREWALL=off")),
            "off is refused for non-localhost domains: {err:?}"
        );
    }

    #[test]
    fn tool_bins_resolve_against_path_but_never_fail() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("bun");
        // Atomic install (write tmp, chmod, rename): an exec racing a direct
        // write fails ETXTBSY under the parallel suite.
        let tmp = fake.with_extension("tmp");
        std::fs::write(&tmp, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&tmp).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&tmp, perms).unwrap();
        }
        std::fs::rename(&tmp, &fake).unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("PATH", path.as_str()),
            ("OUTER_ESBUILD_BIN", "/opt/esbuild"),
        ]))
        .unwrap();
        assert_eq!(cfg.runtime.bun_bin, fake.to_string_lossy().into_owned());
        // Missing tools and explicit paths keep their raw names: config load
        // (and check-config) never depends on installed tools.
        assert_eq!(cfg.runtime.cello_bin, "cello");
        assert_eq!(cfg.runtime.esbuild_bin.as_deref(), Some("/opt/esbuild"));
    }

    #[test]
    fn stale_tenant_names_are_ignored_after_the_wipe() {
        // No rename shims: a carried-over `CELLD_*` or `OUTER_CELLD_BIN`
        // is dead config, not a refusal. (The runtime still refuses to
        // start a fleet with `CELLD_*` set; that reservation lives in
        // `fleet::sandbox`, not here.)
        // Compare against the same config without the stale names: an
        // installed /usr/local/bin/cello resolves either way.
        let base = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("CELLD_OPERATOR_TOKEN", "stale"),
            ("OUTER_CELLD_BIN", "celld"),
        ]))
        .unwrap();
        assert_eq!(cfg.runtime.cello_bin, base.runtime.cello_bin);
    }

    #[test]
    fn cello_bin_defaults_to_cello() {
        // An empty PATH: without one, resolve_bin falls back to the system
        // PATH and finds an installed /usr/local/bin/cello.
        let empty = tempfile::tempdir().unwrap();
        let path = empty.path().to_string_lossy().into_owned();
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory"), ("PATH", path.as_str())]))
            .unwrap();
        assert_eq!(cfg.runtime.cello_bin, "cello");
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_CELLO_BIN", "/opt/cello"),
        ]))
        .unwrap();
        assert_eq!(cfg.runtime.cello_bin, "/opt/cello");
    }

    #[test]
    fn non_localhost_domain_requires_exactly_the_tunnel_listen() {
        for listen in [
            "[::]:443",
            "0.0.0.0:8443",
            "203.0.113.7:8443",
            "127.0.0.2:8443",
            "[::1]:8443",
            "127.0.0.1:8080",
        ] {
            let err = Config::from_vars(&vars(&[
                ("OUTER_DOMAIN", "outer.now"),
                ("OUTER_STORE", "memory"),
                ("OUTER_LISTEN", listen),
            ]))
            .unwrap_err();
            assert!(
                err.iter()
                    .any(|p| p.contains("OUTER_LISTEN") && p.contains("127.0.0.1:8443")),
                "non-tunnel listener {listen} must be refused: {err:?}"
            );
        }
        // The pinned listener adds no problem of its own (the memory store
        // still refuses off localhost for its own reason).
        let err = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "outer.now"),
            ("OUTER_STORE", "memory"),
            ("OUTER_LISTEN", "127.0.0.1:8443"),
        ]))
        .unwrap_err();
        assert!(
            !err.iter().any(|p| p.contains("OUTER_LISTEN")),
            "pinned listener must not raise listen problems: {err:?}"
        );
    }

    #[test]
    fn localhost_listen_stays_unrestricted() {
        for listen in ["127.0.0.1:8080", "[::]:8080", "0.0.0.0:8080"] {
            let cfg = Config::from_vars(&vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_LISTEN", listen),
            ]))
            .unwrap();
            assert_eq!(cfg.listen.to_string(), listen);
        }
    }

    #[test]
    fn oxfmt_bin_defaults_to_image_path_and_passes_through() {
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "apps.localhost"),
            ("OUTER_STORE", "memory"),
        ]))
        .unwrap();
        assert_eq!(cfg.oxfmt_bin, PathBuf::from("/usr/local/bin/oxfmt"));
        assert!(!cfg.oxfmt_bin_explicit, "default path: localhost case");
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_DOMAIN", "apps.localhost"),
            ("OUTER_STORE", "memory"),
            ("OUTER_OXFMT_BIN", "/opt/oxfmt/oxfmt"),
        ]))
        .unwrap();
        assert_eq!(cfg.oxfmt_bin, PathBuf::from("/opt/oxfmt/oxfmt"));
        assert!(
            cfg.oxfmt_bin_explicit,
            "explicit path: missing means misconfig"
        );
    }

    #[test]
    fn inactivity_windows_default_to_90_and_7_and_reject_zero() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert_eq!(cfg.runtime.inactive_days, 90);
        assert_eq!(cfg.runtime.inactive_grace_days, 7);
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_INACTIVE_DAYS", "30"),
            ("OUTER_INACTIVE_GRACE_DAYS", "3"),
        ]))
        .unwrap();
        assert_eq!(cfg.runtime.inactive_days, 30);
        assert_eq!(cfg.runtime.inactive_grace_days, 3);
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_INACTIVE_DAYS", "0"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_INACTIVE_DAYS")),
            "{err:?}"
        );
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_INACTIVE_GRACE_DAYS", "0"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_INACTIVE_GRACE_DAYS")),
            "{err:?}"
        );
    }

    /// Valid Argon2id PHC strings (default params); the hash bytes are fixed
    /// filler because parsing and the algorithm are what config checks.
    const PHC_A: &str =
        "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const PHC_B: &str =
        "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQy$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    /// Writes `contents` to a review-logins file inside `dir` and returns its
    /// path for `OUTER_REVIEW_LOGINS_FILE`.
    fn review_logins_file(dir: &tempfile::TempDir, contents: &str) -> String {
        let path = dir.path().join("review-logins");
        std::fs::write(&path, contents).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn review_logins_parse_normalized_and_never_print_the_hash() {
        let dir = tempfile::tempdir().unwrap();
        let raw = format!(
            "# reviewer accounts\n\n Review@Example.com:{PHC_A} \nsecond@example.com:{PHC_B}\n"
        );
        let path = review_logins_file(&dir, &raw);
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_REVIEW_LOGINS_FILE", path.as_str()),
        ]))
        .unwrap();
        assert_eq!(cfg.review_logins.len(), 2);
        assert_eq!(cfg.review_logins[0].email, "review@example.com");
        assert_eq!(cfg.review_logins[0].password_hash, PHC_A);
        assert_eq!(cfg.review_logins[1].email, "second@example.com");
        let shown = format!("{cfg:?}");
        assert!(shown.contains("review@example.com"), "{shown}");
        assert!(!shown.contains("$argon2"), "the hash never prints: {shown}");
        assert!(!shown.contains(PHC_A), "{shown}");
    }

    #[test]
    fn review_logins_unset_means_no_password_sign_in() {
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert!(cfg.review_logins.is_empty());
    }

    #[test]
    fn review_logins_unreadable_file_names_the_variable_and_kind() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            (
                "OUTER_REVIEW_LOGINS_FILE",
                missing.to_string_lossy().as_ref(),
            ),
        ]))
        .unwrap_err();
        assert!(
            err.iter()
                .any(|p| p.starts_with("OUTER_REVIEW_LOGINS_FILE: cannot read")
                    && p.contains("not found")),
            "{err:?}"
        );
    }

    #[test]
    fn review_logins_refuse_malformed_entries_without_echoing_values() {
        // (label, file contents, needle, expected line number)
        let cases = [
            (
                "missing separator",
                "review@example.com".to_string(),
                "expected email:phc",
                1,
            ),
            (
                "garbage hash",
                "review@example.com:not-a-phc".to_string(),
                "not a PHC string",
                1,
            ),
            (
                "wrong algorithm",
                format!(
                    "review@example.com:{}",
                    PHC_A.replace("argon2id", "argon2i")
                ),
                "argon2id",
                1,
            ),
            (
                "duplicate email after comments",
                format!("# first\n\nReview@Example.com:{PHC_A}\nreview@example.com:{PHC_B}\n"),
                "an earlier entry already lists this email",
                4,
            ),
            (
                "cheaper cost",
                format!("review@example.com:{}", PHC_A.replace("m=19456", "m=65536")),
                "outer hash-password",
                1,
            ),
            (
                "unparsable param",
                format!("review@example.com:{}", PHC_A.replace("t=2", "t=nope")),
                "outer hash-password",
                1,
            ),
            (
                "non-ascii email",
                format!("réview@example.com:{PHC_A}"),
                "not an ASCII email",
                1,
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        for (label, raw, needle, line) in cases {
            let path = review_logins_file(&dir, &raw);
            let err = Config::from_vars(&vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_REVIEW_LOGINS_FILE", path.as_str()),
            ]))
            .unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("OUTER_REVIEW_LOGINS_FILE")
                    && p.contains(needle)
                    && p.contains(&format!("line {line}"))),
                "{label}: {err:?}"
            );
            for problem in &err {
                assert!(
                    !problem.contains("$argon2"),
                    "{label} echoed a hash: {problem}"
                );
            }
        }
    }
    /// Minimal production vars: everything `validate` requires off localhost.
    /// Every secret carries `NEVER-LEAK` so tests can assert errors name the
    /// variable without echoing its value.
    fn prod_vars(extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut base = vec![
            ("OUTER_DOMAIN", "prod.example"),
            ("OUTER_STORE", "r2"),
            (
                "OUTER_R2_ENDPOINT",
                "https://acct.eu.r2.cloudflarestorage.com",
            ),
            ("OUTER_R2_BUCKET", "outer"),
            ("R2_ACCESS_KEY_ID", "r2-key-NEVER-LEAK-1"),
            ("R2_SECRET_ACCESS_KEY", "r2-secret-NEVER-LEAK-2"),
            ("CLOUDFLARE_ACCOUNT_ID", "cf-acct"),
            ("CLOUDFLARE_API_TOKEN", "cf-token-NEVER-LEAK-3"),
            ("STRIPE_SECRET_KEY", "sk-live-NEVER-LEAK-4"),
            ("STRIPE_WEBHOOK_SECRET", "whsec-NEVER-LEAK-5"),
            ("STRIPE_PRICE_PRO", "price-NEVER-LEAK-6"),
            ("OUTER_TERMS_VERSION", "2026-11-14"),
            ("OUTER_LISTEN", "127.0.0.1:8443"),
            ("OUTER_SECRET", "outer-secret-NEVER-LEAK-7"),
        ];
        base.extend_from_slice(extra);
        vars(&base)
    }

    fn assert_no_secrets(problems: &[String]) {
        let shown = problems.join("\n");
        assert!(
            !shown.contains("NEVER-LEAK"),
            "a secret value leaked: {shown}"
        );
        assert!(!shown.contains("$argon2"), "a hash leaked: {shown}");
    }

    #[test]
    fn removed_tls_vars_are_refused_without_echoing_values() {
        for name in ["OUTER_TLS_CERT", "OUTER_TLS_KEY", "OUTER_ORIGIN_PULL_CA"] {
            let err = Config::from_vars(&prod_vars(&[(name, "/tls/stale.pem")])).unwrap_err();
            assert!(
                err.iter()
                    .any(|p| p.contains(name) && p.contains("was removed")),
                "{name} must be refused as removed: {err:?}"
            );
            assert_no_secrets(&err);
        }
        let err = Config::from_vars(&prod_vars(&[
            ("OUTER_TLS_CERT", "/tls/origin.pem"),
            ("OUTER_TLS_KEY", "/tls/origin.key"),
            ("OUTER_ORIGIN_PULL_CA", "/tls/origin-pull-ca.pem"),
        ]))
        .unwrap_err();
        assert_eq!(
            err.iter().filter(|p| p.contains("was removed")).count(),
            3,
            "each removed var gets its own problem: {err:?}"
        );
    }

    #[test]
    fn config_errors_never_echo_secret_values() {
        // Missing Stripe off localhost plus a malformed review-logins entry:
        // every problem must name its variable while echoing no value.
        let dir = tempfile::tempdir().unwrap();
        let logins = dir.path().join("review-logins");
        std::fs::write(&logins, "review@example.com:not-a-phc-NEVER-LEAK-8\n").unwrap();
        let mut map = prod_vars(&[(
            "OUTER_REVIEW_LOGINS_FILE",
            logins.to_string_lossy().as_ref(),
        )]);
        map.remove("STRIPE_SECRET_KEY");
        let err = Config::from_vars(&map).unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("STRIPE_SECRET_KEY")),
            "{err:?}"
        );
        assert!(
            err.iter().any(|p| p.contains("OUTER_REVIEW_LOGINS_FILE")),
            "{err:?}"
        );
        assert_no_secrets(&err);
    }

    /// L-26: open signup on a non-localhost domain refuses test Stripe
    /// keys, with a message saying open signup needs live keys. Closed
    /// signup keeps test keys for staging.
    #[test]
    fn open_signup_refuses_test_stripe_keys_off_localhost() {
        let legal = tempfile::tempdir().unwrap();
        for name in [
            "terms.html",
            "privacy.html",
            "terms.pl.html",
            "privacy.pl.html",
            "checkout-notice.txt",
        ] {
            std::fs::write(legal.path().join(name), "Seller: Example Sp. z o.o.").unwrap();
        }
        let legal = legal.path().to_string_lossy().to_string();
        let case = |signup: &str, key: &str| {
            prod_vars(&[
                ("OUTER_LEGAL_DIR", legal.as_str()),
                ("OUTER_SIGNUP", signup),
                ("STRIPE_SECRET_KEY", key),
            ])
        };
        for key in ["sk_test_NEVER-LEAK-a", "rk_test_NEVER-LEAK-b"] {
            let err = Config::from_vars(&case("open", key)).unwrap_err();
            assert!(
                err.iter()
                    .any(|p| p.contains("open signup needs live Stripe keys")),
                "{key} with open signup must be refused: {err:?}"
            );
            assert_no_secrets(&err);
        }
        // Closed signup keeps test keys for staging.
        let cfg = Config::from_vars(&case("closed", "sk_test_staging")).unwrap();
        assert!(!cfg.signup_open);
        // Open signup passes on a live key.
        let cfg = Config::from_vars(&case("open", "sk_live_prod")).unwrap();
        assert!(cfg.signup_open);
        // Localhost dev never hits the rule, even open with test keys.
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_SIGNUP", "open"),
            ("STRIPE_SECRET_KEY", "sk_test_1"),
            ("STRIPE_WEBHOOK_SECRET", "whsec_test"),
            ("STRIPE_PRICE_PRO", "price_pro"),
        ]))
        .unwrap();
        assert!(cfg.signup_open);
    }

    #[test]
    fn noite_client_is_opt_in_by_grant_file() {
        // No keys: native-only, no problems, nothing dials Noite.
        let cfg = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert!(cfg.noite.is_none());
        // A dogfood list or API base without the grant file refuses
        // loudly: slice 1 never silently falls back to native.
        for pairs in [
            vec![("OUTER_STORE", "memory"), ("OUTER_NOITE_DOGFOOD", "acct-1")],
            vec![
                ("OUTER_STORE", "memory"),
                ("OUTER_NOITE_API", "http://127.0.0.1:8080"),
            ],
            vec![
                ("OUTER_STORE", "memory"),
                ("OUTER_NOITE_CNAME_TARGET", "domains.noite.now"),
            ],
        ] {
            let err = Config::from_vars(&vars(&pairs)).unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("OUTER_NOITE_GRANT_FILE")),
                "{err:?}"
            );
            assert_no_secrets(&err);
        }
        // A non-URL API base refuses even with the file.
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_NOITE_GRANT_FILE", "/srv/outer/noite-grant"),
            ("OUTER_NOITE_API", "127.0.0.1:8080"),
        ]))
        .unwrap_err();
        assert!(err.iter().any(|p| p.contains("OUTER_NOITE_API")), "{err:?}");
        // Grant file alone: default loopback base, empty dogfood set.
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_NOITE_GRANT_FILE", "/srv/outer/noite-grant"),
        ]))
        .unwrap();
        let noite = cfg.noite.expect("grant file configures the client");
        assert_eq!(noite.api_base, "http://127.0.0.1:8080");
        assert_eq!(noite.cname_target, None, "optional domain target");
        // A configured target is normalized; a URL is refused by name.
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_NOITE_GRANT_FILE", "/srv/outer/noite-grant"),
            ("OUTER_NOITE_CNAME_TARGET", "Domains.Example.com."),
        ]))
        .unwrap();
        assert_eq!(
            cfg.noite.expect("client").cname_target.as_deref(),
            Some("domains.example.com")
        );
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_NOITE_GRANT_FILE", "/srv/outer/noite-grant"),
            ("OUTER_NOITE_CNAME_TARGET", "https://domains.example.com"),
        ]))
        .unwrap_err();
        assert!(
            err.iter().any(|p| p.contains("OUTER_NOITE_CNAME_TARGET")),
            "{err:?}"
        );
        // A remote API base refuses even with the file: the service grant
        // only ever travels to loopback. Each loopback spelling passes.
        for base in [
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            let cfg = Config::from_vars(&vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_NOITE_GRANT_FILE", "/srv/outer/noite-grant"),
                ("OUTER_NOITE_API", base),
            ]))
            .unwrap();
            assert_eq!(cfg.noite.expect("client").api_base, base);
        }
        for base in [
            "https://noite.example.com",
            "http://10.0.0.5:8080",
            "http://0.0.0.0:8080",
            "http://example.com.",
        ] {
            let err = Config::from_vars(&vars(&[
                ("OUTER_STORE", "memory"),
                ("OUTER_NOITE_GRANT_FILE", "/srv/outer/noite-grant"),
                ("OUTER_NOITE_API", base),
            ]))
            .unwrap_err();
            assert!(
                err.iter().any(|p| p.contains("loopback")),
                "{base}: {err:?}"
            );
            assert_no_secrets(&err);
        }
        // Dogfood parses comma-separated, trims, drops empties.
        let cfg = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_NOITE_GRANT_FILE", "/srv/outer/noite-grant"),
            ("OUTER_NOITE_DOGFOOD", " acct-1,,acct-2 "),
        ]))
        .unwrap();
        assert_eq!(
            cfg.noite.expect("client").dogfood_accounts,
            vec!["acct-1".to_string(), "acct-2".to_string()]
        );
    }
}
