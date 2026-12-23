//! `outer`: the Outer platform binary.
//!
//! `serve` boots config → store → snapshot restore (only when the local DB is
//! missing) → DB → bind → bucket claim → snapshot sync → HTTP, and on
//! shutdown drains HTTP and writes a final snapshot.
//! The `app` and `templates` commands run app operations against the same
//! database and bucket; `serve` picks their results up (it reads app rows per
//! request).
//!
use std::future::Future;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use outer::apps::{self};
use outer::config::{Config, StoreKind};
use outer::ops::{self, Platform};
use outer::store::{S3Config, Store};
use outer::{db, http, store, templates};
use tracing_subscriber::EnvFilter;

const USAGE: &str = "usage:
  outer serve
  outer check-config
  outer templates sync [--sha SHA] [--url URL]
  outer app create SLUG --owner EMAIL [--name NAME] [--description TEXT] [--template app|website]
  outer app deploy SLUG
  outer app delete SLUG
  outer app list
  outer oauth-client add --name NAME --redirect-uri URI [--redirect-uri URI…] [--auth client_secret_basic|client_secret_post]
  outer seed demo --owner EMAIL [--url URL]
  outer account pro EMAIL
  outer state adopt-lineage --expect-instance ID
  outer state release-backup --sha SHA
  outer state list
  outer state restore --force [--key KEY] [--no-verify]
  outer hash-password
  outer edge-connector
  outer docs tools
  outer version";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && args[0] == "edge-connector" {
        return run_edge_connector();
    }
    async_main(args)
}

/// The connector only relays Unix-socket pairs to one loopback edge. Two
/// workers keep its accept loop from stalling behind a blocking copy without
/// paying for a full `num_cpus` runtime that mostly idles.
fn run_edge_connector() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("outer: building the edge-connector runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async { report(edge_connector().await) })
}

#[tokio::main]
async fn async_main(args: Vec<String>) -> ExitCode {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["serve"] => {
            let Some(config) = load_config() else {
                return ExitCode::from(2);
            };
            init_tracing(&config.log_filter);
            report(serve(config).await)
        }
        ["check-config"] => match load_config() {
            Some(_) => {
                println!("configuration ok");
                ExitCode::SUCCESS
            }
            None => ExitCode::from(2),
        },
        ["templates", "sync", rest @ ..] => {
            run(|config| templates_sync(config, rest.to_vec())).await
        }
        ["state", "adopt-lineage", rest @ ..] => {
            let rest = rest.to_vec();
            run(move |config| state_adopt_lineage(config, rest)).await
        }
        ["state", "release-backup", rest @ ..] => {
            let rest = rest.to_vec();
            run(move |config| state_release_backup(config, rest)).await
        }
        ["state", "list"] => run(state_list).await,
        ["state", "restore", rest @ ..] => {
            let rest = rest.to_vec();
            run(move |config| state_restore(config, rest)).await
        }
        ["app", "create", slug, rest @ ..] => {
            let (slug, rest) = (slug.to_string(), rest.to_vec());
            run(move |config| app_create(config, slug, rest)).await
        }
        ["app", "deploy", slug] => {
            let slug = slug.to_string();
            run(move |config| app_deploy(config, slug)).await
        }
        ["app", "delete", slug] => {
            let slug = slug.to_string();
            run(move |config| app_delete(config, slug)).await
        }
        ["app", "list"] => run(app_list).await,
        ["oauth-client", "add", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|word| word.to_string()).collect();
            run(move |config| oauth_client_add(config, rest)).await
        }
        ["seed", "demo", rest @ ..] => {
            let rest = rest.iter().map(|word| word.to_string()).collect::<Vec<_>>();
            run(move |config| seed_demo(config, rest)).await
        }
        ["account", "pro", email] => {
            let email = email.to_string();
            run(move |config| account_pro(config, email)).await
        }
        ["hash-password"] => hash_password().await,
        ["version"] => {
            println!("{}", version_string());
            ExitCode::SUCCESS
        }
        ["docs", "tools"] => {
            // Generated site content: the registry rendered as Markdown.
            print!(
                "{}",
                outer::mcp::tools_page::render(&outer::mcp::registry::registry())
            );
            ExitCode::SUCCESS
        }
        ["help" | "--help" | "-h"] => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("unknown command {:?}\n{USAGE}", args.join(" "));
            ExitCode::from(2)
        }
    }
}

/// Load config, set up logging, run one command, map its result to an exit code.
async fn run<F, Fut>(command: F) -> ExitCode
where
    F: FnOnce(Config) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let Some(config) = load_config() else {
        return ExitCode::from(2);
    };
    init_tracing(&config.log_filter);
    report(command(config).await)
}

fn report(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("outer: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn init_tracing(filter: &str) {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .init();
}

/// Read and validate the config, printing every problem when it's invalid.
fn load_config() -> Option<Config> {
    match Config::from_env() {
        Ok(config) => Some(config),
        Err(problems) => {
            eprintln!("outer: invalid configuration:");
            for problem in problems {
                eprintln!("  - {problem}");
            }
            None
        }
    }
}

fn build_store(config: &Config) -> anyhow::Result<Store> {
    match &config.store {
        StoreKind::Memory => {
            tracing::warn!(
                "OUTER_STORE=memory: snapshots vanish on restart; only the SQLite file in OUTER_DATA persists (local development only)"
            );
            Ok(Store::memory())
        }
        StoreKind::R2(r2) => Store::s3(S3Config {
            endpoint: r2.endpoint.clone(),
            region: r2.region.clone(),
            bucket: r2.bucket.clone(),
            access_key_id: r2.access_key_id.clone(),
            secret_access_key: r2.secret_access_key.clone(),
            session_token: None,
        }),
    }
}

/// Only local development can run without the moderation client.
fn jev_client(config: &Config) -> anyhow::Result<Option<outer::moderation::JevClient>> {
    let Some(cf) = &config.cloudflare else {
        anyhow::ensure!(
            config.is_local(),
            "hosted moderation requires Cloudflare AI Gateway credentials"
        );
        return Ok(None);
    };
    Ok(Some(outer::moderation::JevClient::new(
        outer::moderation::JevConfig::new(
            cf.account_id.clone(),
            cf.api_token.clone(),
            config.ai_gateway.clone(),
        ),
    )?))
}

/// What `look_at_app` renders through: the account plus the API token
/// (needs `Browser Rendering Write`). `None` skips the tool at debug
/// (localhost dev without the Cloudflare pair).
fn browser_render(config: &Config) -> Option<outer::browser::BrowserRender> {
    config
        .cloudflare
        .as_ref()
        .map(|cf| outer::browser::BrowserRender::new(cf.account_id.clone(), cf.api_token.clone()))
}

async fn platform(config: &Config) -> anyhow::Result<Platform> {
    std::fs::create_dir_all(&config.data_dir)?;
    let store = build_store(config)?;
    let pool = db::open(&config.db_path()).await?;
    Ok(Platform {
        pool,
        store,
        domain: config.domain.clone(),
        noite: build_noite(config)?,
        data_dir: config.data_dir.clone(),
        jev: jev_client(config)?,
        tool_wait: config.tool_wait,
        plans_url: format!("{}/account/plans", platform_url(config)),
    })
}

/// The hosted Noite client when `OUTER_NOITE_GRANT_FILE` is set, else
/// `None` for commands that don't need project access. Read once at boot,
/// and never appears in logs or errors (see `platform::noite`).
fn build_noite(config: &Config) -> anyhow::Result<Option<outer::platform::NoitePlatform>> {
    config
        .noite
        .as_ref()
        .map(outer::platform::NoitePlatform::new)
        .transpose()
}

/// `--flag value` pairs from the words after a subcommand.
fn flags<'a>(rest: &[&'a str], allowed: &[&str]) -> anyhow::Result<Vec<(&'a str, &'a str)>> {
    let mut out = Vec::new();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        anyhow::ensure!(allowed.contains(word), "unknown option {word:?}\n{USAGE}");
        let Some(value) = words.next() else {
            anyhow::bail!("{word} needs a value");
        };
        out.push((*word, *value));
    }
    Ok(out)
}

fn flag<'a>(flags: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
    flags.iter().find(|(k, _)| *k == name).map(|(_, v)| *v)
}

async fn templates_sync(config: Config, rest: Vec<&str>) -> anyhow::Result<()> {
    let flags = flags(&rest, &["--sha", "--url"])?;
    let store = build_store(&config)?;
    let url = flag(&flags, "--url").unwrap_or(templates::TEMPLATES_URL);
    let sha = flag(&flags, "--sha").unwrap_or(templates::TEMPLATES_SHA);
    let synced = templates::sync(&store, url, sha).await?;
    println!("{}", serde_json::to_string_pretty(&synced)?);
    Ok(())
}

/// File the pre-release copy of the platform snapshot
/// (`history/release-<UTC timestamp>-<SHA>`), which `deploy/release.sh`
/// runs before the handoff so a bad migration can be restored. Skips
/// (exit 0) when the bucket holds no snapshot yet.
async fn state_release_backup(config: Config, rest: Vec<&str>) -> anyhow::Result<()> {
    let flags = flags(&rest, &["--sha"])?;
    let Some(sha) = flag(&flags, "--sha") else {
        anyhow::bail!("state release-backup needs --sha SHA");
    };
    let store = build_store(&config)?;
    let snapshot_cfg = store::snapshot::SnapshotConfig {
        db_path: config.db_path(),
        key_prefix: "outer/state".to_string(),
        host_id: config.host_id.clone(),
    };
    match store::snapshot::release_copy(&store, &snapshot_cfg, sha, chrono::Utc::now()).await? {
        Some(key) => println!("{{\"release_backup\": {key:?}}}"),
        None => {
            println!("{{\"release_backup\": null, \"note\": \"no snapshot in bucket; skipping\"}}");
        }
    }
    Ok(())
}

/// Adopt the bucket snapshot lineage into the local sidecar (`<db>.snapshot-sha`),
/// proving the bucket lineage against an explicitly expected author instance.
/// A manual operator command: releases need it no more, since the upload gate
/// adopts a pre-lineage meta written by this host's id on its own. Exit 0 with
/// the outcome as JSON when the sidecar is written or already present; any
/// other refusal exits non-zero naming it.
async fn state_adopt_lineage(config: Config, rest: Vec<&str>) -> anyhow::Result<()> {
    let flags = flags(&rest, &["--expect-instance"])?;
    let Some(expect) = flag(&flags, "--expect-instance") else {
        anyhow::bail!("state adopt-lineage needs --expect-instance ID");
    };
    let store = build_store(&config)?;
    let snapshot_cfg = store::snapshot::SnapshotConfig {
        db_path: config.db_path(),
        key_prefix: "outer/state".to_string(),
        host_id: config.host_id.clone(),
    };
    match store::snapshot::adopt_lineage(&store, &snapshot_cfg, expect).await? {
        store::snapshot::AdoptOutcome::Adopted => println!("{{\"adopted\": true}}"),
        store::snapshot::AdoptOutcome::AlreadyAdopted => {
            println!(
                "{{\"adopted\": false, \"note\": \"sidecar already present; nothing to do\"}}"
            );
        }
    }
    Ok(())
}

/// List every restorable snapshot key with its timestamp: the live snapshot
/// plus the `history/` copies. Read-only against the bucket (one line per
/// key, like `app list`).
async fn state_list(config: Config) -> anyhow::Result<()> {
    let store = build_store(&config)?;
    let snapshot_cfg = store::snapshot::SnapshotConfig {
        db_path: config.db_path(),
        key_prefix: "outer/state".to_string(),
        host_id: config.host_id.clone(),
    };
    for entry in store::snapshot::list_snapshots(&store, &snapshot_cfg).await? {
        println!(
            "{}\t{}",
            entry.key,
            entry.written_at.as_deref().unwrap_or("unknown")
        );
    }
    Ok(())
}

/// Restore the platform SQLite from the bucket snapshot even when a local
/// database exists. `--force` is required (without it the command only
/// explains); `--key` picks a history copy from `outer state list`
/// (default: the live snapshot); `--no-verify` blesses a snapshot whose
/// metadata records no checksum — a recorded checksum that mismatches
/// always refuses. The existing database moves aside to
/// `outer.sqlite.pre-restore-<UTC timestamp>-<pid>`, and the command refuses
/// while a server runs against the same data dir (stop it first).
async fn state_restore(config: Config, rest: Vec<&str>) -> anyhow::Result<()> {
    let mut force = false;
    let mut no_verify = false;
    let mut key: Option<String> = None;
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        match *word {
            "--force" => force = true,
            "--no-verify" => no_verify = true,
            "--key" => {
                let Some(value) = words.next() else {
                    anyhow::bail!("--key needs a value");
                };
                key = Some(value.to_string());
            }
            other => anyhow::bail!("unknown option {other:?}\n{USAGE}"),
        }
    }
    if !force {
        anyhow::bail!(
            "refusing to overwrite the local database without --force (the current file moves aside, nothing is deleted)"
        );
    }
    let store = build_store(&config)?;
    let snapshot_cfg = store::snapshot::SnapshotConfig {
        db_path: config.db_path(),
        key_prefix: "outer/state".to_string(),
        host_id: config.host_id.clone(),
    };
    let report = store::snapshot::force_restore(
        &store,
        &snapshot_cfg,
        &store::snapshot::RestoreOpts { key, no_verify },
    )
    .await?;
    println!(
        "{}",
        serde_json::json!({
            "restored": report.key,
            "backup": report.backup.as_ref().map(|p| p.display().to_string()),
            "bytes": report.bytes,
            "raw_bytes": report.raw_bytes,
            "sha256": report.sha256,
        })
    );
    Ok(())
}

async fn app_create(config: Config, slug: String, rest: Vec<&str>) -> anyhow::Result<()> {
    let flags = flags(&rest, &["--owner", "--name", "--description", "--template"])?;
    let Some(owner) = flag(&flags, "--owner") else {
        anyhow::bail!("app create needs --owner EMAIL");
    };
    let template = match flag(&flags, "--template") {
        None => templates::Template::App,
        Some(id) => templates::Template::from_id(id).ok_or_else(|| {
            anyhow::anyhow!("unknown template {id:?}: want \"app\" or \"website\"")
        })?,
    };
    let p = platform(&config).await?;
    let (app, outcome) = ops::create_app(
        &p,
        owner,
        &slug,
        flag(&flags, "--name"),
        flag(&flags, "--description"),
        template,
    )
    .await?;
    print_outcome(&config, &app, &outcome, outcome.reloaded)?;
    end_outcome(&outcome)?;
    Ok(())
}

async fn app_deploy(config: Config, slug: String) -> anyhow::Result<()> {
    let p = platform(&config).await?;
    let outcome = ops::deploy_app(&p, &slug).await?;
    let app = apps::get_by_slug(&p.pool, &slug)
        .await?
        .expect("deployed app exists");
    print_outcome(&config, &app, &outcome, outcome.reloaded)?;
    end_outcome(&outcome)?;
    Ok(())
}

/// Delete an app: the same core the MCP tool runs (the slug itself is the
/// confirmation). Prints the outcome as JSON.
async fn app_delete(config: Config, slug: String) -> anyhow::Result<()> {
    let p = platform(&config).await?;
    let app = apps::get_by_slug(&p.pool, &slug)
        .await?
        .with_context(|| format!("no app {slug:?}"))?;
    let app_locks = outer::mcp::AppLocks::default();
    let deploy = app_locks.app_lock(&app.id).lock_owned().await;
    let locks = outer::apps::delete::DeleteLocks {
        deploy: &deploy,
        rollback: None,
        wake: None,
    };
    let cfg = outer::apps::delete::DeleteConfig {
        data_dir: config.data_dir.clone(),
        apps_domain: config.runtime.apps_domain.clone(),
    };
    let out = ops::delete_app(&p, &cfg, &slug, &slug, locks).await?;
    println!(
        "{}",
        serde_json::json!({
            "deleted": true,
            "slug": out.slug,
        })
    );
    Ok(())
}

/// The CLI prints the whole outcome as JSON first; the exit status then
/// distinguishes a gate block (nothing reached the fleet) from a failure.
fn end_outcome(outcome: &outer::ops::DeployOutcome) -> anyhow::Result<()> {
    match outcome.status {
        "success" => Ok(()),
        "blocked" => anyhow::bail!("deploy blocked"),
        _ => anyhow::bail!("deploy failed"),
    }
}

fn app_url(config: &Config, slug: &str) -> String {
    format!(
        "{}://{}.{}{}",
        scheme(config),
        slug,
        config.runtime.apps_domain,
        port_suffix(config)
    )
}

fn print_outcome(
    config: &Config,
    app: &apps::App,
    outcome: &outer::ops::DeployOutcome,
    reloaded: bool,
) -> anyhow::Result<()> {
    let url = app_url(config, &app.slug);
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "app": app.slug,
            "url": url,
            "reloaded": reloaded,
            "deploy": outcome,
        }))?
    );
    Ok(())
}

/// `outer seed demo --owner EMAIL [--url URL]`: Pro, terms-accepted review
/// account plus its two demo apps, created through the running server over
/// MCP. Prints each app URL; a rerun skips an app that is live and complete.
async fn seed_demo(config: Config, rest: Vec<String>) -> anyhow::Result<()> {
    let words = rest.iter().map(String::as_str).collect::<Vec<_>>();
    let flags = flags(&words, &["--owner", "--url"])?;
    let Some(owner) = flag(&flags, "--owner") else {
        anyhow::bail!("seed demo needs --owner EMAIL");
    };
    // The server owns the fleet manager: a first deploy with D1 migrations
    // only works through `/mcp`, so the default target is the platform URL.
    let url = flag(&flags, "--url")
        .map(str::to_string)
        .unwrap_or_else(|| platform_url(&config));
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = db::open(&config.db_path()).await?;
    let seeded = outer::seed::seed_demo(
        &pool,
        &config.terms_version,
        owner,
        &config.review_logins,
        &url,
    )
    .await;
    pool.close().await;
    for app in seeded? {
        println!("{}", app.url);
    }
    Ok(())
}

/// `outer account pro EMAIL`: comp Pro for one operator-owned account. The
/// email must be listed in `OUTER_REVIEW_LOGINS_FILE`; the command ensures
/// the account and sets active Pro, a verified email and the current terms.
/// Prints what changed; idempotent (a rerun sets the same values).
async fn account_pro(config: Config, email: String) -> anyhow::Result<()> {
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = db::open(&config.db_path()).await?;
    let prepared = outer::seed::prepare_pro_account(
        &pool,
        &config.terms_version,
        &email,
        &config.review_logins,
    )
    .await;
    pool.close().await;
    let prepared = prepared?;
    println!(
        "{}: plan=pro planStatus=active emailVerified=1 termsVersion={} ({})",
        prepared.email,
        prepared.terms_version,
        if prepared.created {
            "created"
        } else {
            "updated"
        }
    );
    Ok(())
}

/// `outer hash-password`: read the password from stdin (never argv) and
/// print its Argon2id PHC for `OUTER_REVIEW_LOGINS_FILE`.
async fn hash_password() -> ExitCode {
    use tokio::io::AsyncReadExt as _;
    let mut input = String::new();
    if let Err(err) = tokio::io::stdin().read_to_string(&mut input).await {
        eprintln!("outer: reading the password from stdin: {err}");
        return ExitCode::FAILURE;
    }
    let password = input.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        eprintln!(
            "outer: empty password on stdin; pipe it in, e.g. printf %s \"$pw\" | outer hash-password"
        );
        return ExitCode::FAILURE;
    }
    match outer::access::hash_secret(password).await {
        Ok(phc) => {
            println!("{phc}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("outer: hashing the password: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// `outer edge-connector`: the opt-in unprivileged bridge between root Outer
/// and Noite's non-root loopback edge. It reads only the three edge settings,
/// never the rest of Outer's config, and refuses to run as any uid but the
/// configured connector uid (never root).
async fn edge_connector() -> anyhow::Result<()> {
    use anyhow::Context as _;
    let raw = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let edge = raw("OUTER_NOITE_EDGE")
        .context("edge-connector requires OUTER_NOITE_EDGE (the exact loopback edge origin)")?;
    let origin = outer::platform::edge_client::parse_edge_origin(&edge)
        .map_err(anyhow::Error::msg)
        .context("OUTER_NOITE_EDGE")?;
    let socket = raw("OUTER_NOITE_EDGE_SOCKET")
        .context("edge-connector requires OUTER_NOITE_EDGE_SOCKET (the Unix listener path)")?;
    let socket = std::path::PathBuf::from(socket);
    outer::platform::edge_client::validate_socket_path(&socket)
        .map_err(anyhow::Error::msg)
        .context("OUTER_NOITE_EDGE_SOCKET")?;
    let trusted: u32 = raw("OUTER_NOITE_EDGE_TRUSTED_UID")
        .context("edge-connector requires OUTER_NOITE_EDGE_TRUSTED_UID (its own uid)")?
        .parse()
        .context("OUTER_NOITE_EDGE_TRUSTED_UID must be a numeric uid")?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        trusted != 0,
        "OUTER_NOITE_EDGE_TRUSTED_UID must be the connector's non-root uid"
    );
    anyhow::ensure!(
        euid == trusted,
        "edge-connector runs as uid {euid}, not OUTER_NOITE_EDGE_TRUSTED_UID {trusted}"
    );
    let config = outer::platform::edge_connector::ConnectorConfig {
        socket,
        upstream: origin.addr,
        // Root Outer is the only peer the connector admits.
        allowed_peer_uid: 0,
        max_connections: outer::platform::edge_connector::MAX_CONNECTIONS,
    };
    println!(
        "outer edge-connector: uid {euid} -> {} on {}",
        origin.authority,
        config.socket.display()
    );
    tokio::select! {
        result = outer::platform::edge_connector::serve(config) => {
            result.context("edge-connector listener")
        }
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

/// Build the auth module's state from config: issuer from scheme + domain +
/// port, instance mail through the hosted Noite when its client is
/// configured, log-only codes on localhost without it.
fn auth_state(
    config: &Config,
    pool: &sqlx::SqlitePool,
    noite: Option<outer::platform::NoitePlatform>,
) -> anyhow::Result<outer::auth::AuthState> {
    let issuer = platform_url(config);
    let email = match noite {
        Some(platform) => outer::auth::EmailSender::noite(
            platform,
            outer::auth::EmailFrom::parse(&config.email_from),
        ),
        // Codes in the log are a localhost convenience only: off localhost
        // a missing sender must stop the boot, never leak live codes.
        None if config.is_local() => outer::auth::EmailSender::Log,
        None => anyhow::bail!(
            "no email sender: set OUTER_NOITE_API and OUTER_NOITE_GRANT_FILE (hosted Noite instance mail)"
        ),
    };
    Ok(outer::auth::AuthState {
        pool: pool.clone(),
        config: outer::auth::AuthConfig {
            issuer: issuer.clone(),
            resource: format!("{issuer}/mcp"),
            studio_resource: config.studio_resource.clone(),
            admin_emails: config.admin_emails.clone(),
            review_logins: config.review_logins.clone(),
            password_permits: Arc::new(tokio::sync::Semaphore::new(outer::auth::VERIFY_PERMITS)),
            signup_open: config.signup_open,
            disposable_allowlist: config.disposable_allowlist.clone(),
            terms_version: config.terms_version.clone(),
            well_known_dir: config.well_known_dir.clone(),
            google_connected_apps_tokens: config.google_connected_apps_tokens.clone(),
            access_ttl: config.oauth_access_ttl,
            refresh_ttl: config.oauth_refresh_ttl,
            email,
            notify_from: config.notify_from.clone(),
            is_local: config.is_local(),
            allow_loopback_fetch: false,
            cimd_clients: Default::default(),
            behind_tunnel: !config.is_local(),
        },
    })
}

/// The platform origin: `https://{domain}` in production (served through
/// the Cloudflare Tunnel), `http://{domain}{port}` on localhost dev. The
/// auth issuer, the MCP endpoint clients see, and the seed command's
/// default URL.
fn platform_url(config: &Config) -> String {
    format!(
        "{}://{}{}",
        scheme(config),
        config.domain,
        port_suffix(config)
    )
}

/// `:port` on localhost dev (`:8080` by default); empty in production, where
/// the public URL is always the default HTTPS port via Cloudflare.
fn port_suffix(config: &Config) -> String {
    if !config.is_local() {
        return String::new();
    }
    match config.listen.port() {
        80 => String::new(),
        port => format!(":{port}"),
    }
}

/// `https` off localhost (Cloudflare terminates TLS in front of the tunnel),
/// else `http`.
fn scheme(config: &Config) -> &'static str {
    if config.is_local() {
        "http"
    } else {
        "https"
    }
}

/// `oauth-client add`: register a confidential client for a directory that
/// takes the client ID and secret out of band. Prints each once.
async fn oauth_client_add(config: Config, rest: Vec<String>) -> anyhow::Result<()> {
    let rest = rest.iter().map(String::as_str).collect::<Vec<_>>();
    let parsed = flags(&rest, &["--name", "--redirect-uri", "--auth"])?;
    let Some(name) = flag(&parsed, "--name") else {
        anyhow::bail!("oauth-client add needs --name NAME");
    };
    let redirect_uris = parsed
        .iter()
        .filter(|(key, _)| *key == "--redirect-uri")
        .map(|(_, value)| value.to_string())
        .collect::<Vec<_>>();
    let auth = flag(&parsed, "--auth").unwrap_or("client_secret_basic");
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = db::open(&config.db_path()).await?;
    let (client_id, secret) =
        outer::auth::oauth::add_operator_client(&pool, name, &redirect_uris, auth).await?;
    println!("client_id\t{client_id}");
    println!("client_secret\t{secret}");
    Ok(())
}

async fn app_list(config: Config) -> anyhow::Result<()> {
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = db::open(&config.db_path()).await?;
    for app in apps::list(&pool).await? {
        let state = if app.asleep_since.is_some() {
            "asleep"
        } else {
            "awake-or-unknown"
        };
        println!(
            "{}\t{}\tport {}\t{}",
            app.slug,
            app.last_deploy_sha.as_deref().unwrap_or("-"),
            app.port
                .map(|port| port.to_string())
                .unwrap_or_else(|| "hosted".to_string()),
            state
        );
    }
    Ok(())
}

async fn serve(config: Config) -> anyhow::Result<()> {
    std::fs::create_dir_all(&config.data_dir)?;
    let snapshot_cfg = store::snapshot::SnapshotConfig {
        db_path: config.db_path(),
        key_prefix: "outer/state".to_string(),
        host_id: config.host_id.clone(),
    };
    // The database lock, shared: held for the life of the process, so
    // `state restore --force` refuses while any server runs against this
    // data dir. Shared holders coexist, so the release handoff (two
    // processes on one SQLite file) boots fine; a second server outside a
    // handoff refuses here instead of splitting the bucket lineage.
    let _db_lock = store::snapshot::DbLock::shared(&snapshot_cfg)?;
    let store = build_store(&config)?;

    if store::snapshot::restore_if_missing(&store, &snapshot_cfg).await? {
        tracing::info!("restored platform state from the bucket snapshot");
    }
    let pool = db::open(&config.db_path()).await?;
    // A release handoff shares this SQLite file with the still-serving old
    // process: background writers wait below until it clears, so the two
    // processes never act twice.
    if outer::handoff::is_active(&config.data_dir) {
        tracing::warn!(
            "handoff flag is active: refusing new deploys and delaying background writers until it clears"
        );
    }
    // Bind before claiming the bucket: a second instance that can't listen
    // must not take ownership away from the one that's serving. The bind is
    // SO_REUSEPORT, so during a release handoff the newcomer shares the
    // loopback port with the old container and the kernel splits new
    // connections; the claim
    // below then moves the snapshot-owner fence to the newcomer, and the old
    // process stands down on its next tick.
    let listener = outer::handoff::bind_reuseport(config.listen)?;
    let sync = store::snapshot::StateSync::new(config.host_id.clone());
    sync.claim(&store, &snapshot_cfg).await?;
    store::snapshot::spawn_sync_task(
        sync.clone(),
        pool.clone(),
        store.clone(),
        snapshot_cfg.clone(),
    );

    let rt = &config.runtime;
    let secrets_key = outer::secrets::SecretsKey::derive(&config.outer_secret);
    let locks = outer::mcp::AppLocks::default();
    // A previous process may have died between a rename's commit and its
    // post-commit deletes: drain pending prefix cleanups before serving, so
    // no old slug stays blocked (and no leftover prefix stays adoptable)
    // across a restart.
    if let Err(err) = outer::apps::rename::drain_prefix_cleanup(&pool, &store, &locks).await {
        tracing::warn!(error = %format!("{err:#}"), "startup prefix cleanup drain failed");
    }
    // One client for the slug/name check: it fails closed when it is `None`
    // on localhost dev, and passes with a warning there.
    let jev = jev_client(&config)?;
    // The hosted Noite client doubles as the email transport: sign-in codes
    // and app notify mail go through its instance-mail route. Built before
    // auth so the sender holds it; a second handle is built below for the
    // crawl and hosted-app paths.
    let email_noite = build_noite(&config)?;
    let mut auth = auth_state(&config, &pool, email_noite)?;
    // Operator alerting (L-24): every Noite send records into the
    // `ops_email` heartbeat, so the sweep below sees provider failures
    // (429 included). The sender is cloned everywhere from here, so one
    // hook covers every mail path.
    auth.config.email = auth.config.email.with_ops_hook(pool.clone());
    // Monthly send budget (L-22): every Noite send counts against this
    // UTC month's 3,000 cap, and the sender refuses past it with a
    // retry-next-month message (sign-in codes flow until the hard cap).
    auth.config.email = auth.config.email.with_budget(pool.clone());
    // Hosted ingress attestation (stack spec §4.1/§4.5): with the phase-3
    // edge origin configured, no hosted route is forwarded and no hosted
    // decision is allowed until Noite's live `/ready` proof matches the
    // configured bind, uid and netns. The boot probe never fails the native
    // process: an unproven edge serves 503 for noite apps while native apps
    // and the console stay up, and the background prober keeps retiring and
    // re-establishing the proof. Built before the crawl wiring so the crawl
    // holds the same handle by identity.
    let edge_socket = config
        .noite
        .as_ref()
        .and_then(|noite| noite.edge_socket_target());
    let edge_client = match config.noite.as_ref() {
        None => None,
        Some(noite) => match noite.edge_base.as_deref() {
            None => None,
            Some(base) => match noite.edge_socket.clone() {
                Some(_) => {
                    let socket = noite.edge_socket_target().ok_or_else(|| {
                        anyhow::anyhow!(
                            "OUTER_NOITE_EDGE_SOCKET is set but no socket target could be built"
                        )
                    })?;
                    Some(
                        outer::platform::edge_client::EdgeHttpClient::with_socket(base, socket)
                            .map_err(anyhow::Error::msg)?,
                    )
                }
                None => Some(
                    outer::platform::edge_client::EdgeHttpClient::new(base)
                        .map_err(anyhow::Error::msg)?,
                ),
            },
        },
    };
    let edge_spec = config.noite.as_ref().and_then(|noite| {
        let edge = noite.edge_base.clone()?;
        Some((
            noite.api_base.clone(),
            edge,
            noite.edge_trusted_uid.unwrap_or(0),
        ))
    });
    let edge_ready = match edge_spec {
        Some((api_base, edge_base, trusted_uid)) => {
            let ingress_cfg = outer::platform::ingress::EdgeIngressConfig::from_noite(
                &api_base,
                &edge_base,
                trusted_uid,
                edge_socket.clone(),
            )
            .map_err(anyhow::Error::msg)?;
            let ingress = outer::platform::ingress::EdgeIngress::new(ingress_cfg);
            match ingress.probe().await {
                Ok(proof) => tracing::info!(
                    bind = %proof.bind(),
                    uid = proof.trusted_uid(),
                    "hosted ingress attested from Noite /ready"
                ),
                Err(reason) => tracing::error!(
                    reason = %reason,
                    "hosted ingress not proven at boot; noite apps stay 503 until it is"
                ),
            }
            Some(ingress)
        }
        None => None,
    };
    let noite_client = build_noite(&config)?;
    // Hosted apps join the crawl only by explicit opt-in, and only through
    // the configured loopback Noite edge. The shared proof handle is the
    // gate: a missing, unproven or stale attestation refuses each hosted
    // fetch, and a hosted app never falls back to a native loopback port.
    let hosted_crawl = if config.crawl.hosted {
        match config.noite.as_ref().and_then(|n| n.edge_base.clone()) {
            Some(_) => Some(outer::moderation::crawl::HostedCrawl {
                edge_client: edge_client.clone(),
                apps_domain: rt.apps_domain.clone(),
                edge_ready: edge_ready.clone(),
                noite: noite_client.clone(),
            }),
            None => {
                tracing::warn!(
                    "OUTER_CRAWL_HOSTED is set but OUTER_NOITE_EDGE is not: hosted apps stay out of the crawl"
                );
                None
            }
        }
    } else {
        None
    };
    let mcp = outer::mcp::McpState {
        pool: pool.clone(),
        auth: auth.clone(),
        store: store.clone(),
        locks: locks.clone(),
        draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        domain: config.domain.clone(),
        apps_domain: rt.apps_domain.clone(),
        app_scheme: scheme(&config).to_string(),
        app_port_suffix: port_suffix(&config),
        tool_wait: config.tool_wait,
        inactivity: outer::inactivity::Windows::new(rt.inactive_days, rt.inactive_grace_days),
        jev,
        rollback_locks: outer::mcp::RollbackLocks::default(),
        studio: outer::mcp::StudioExec::new(config.studio_exec.clone()),
        crawl: config.crawl.clone(),
        hosted_crawl: hosted_crawl.clone(),
        browser: browser_render(&config),
        delete_cfg: outer::apps::delete::DeleteConfig {
            data_dir: config.data_dir.clone(),
            apps_domain: rt.apps_domain.clone(),
        },
        noite: noite_client,
        secrets_key: secrets_key.clone(),
        unsub_key: config.outer_secret.as_bytes().to_vec(),
        billing: outer::billing::BillingState::from_config(
            &config.stripe,
            platform_url(&config),
            config.outer_secret.as_bytes().to_vec(),
        )?,
    };
    // After-live moderation (spec §15.2): the proxy's report path and the
    // periodic sweep share the Jev client, the crawl config and the effect
    // deps (mailbox and app domain). The sweep itself starts in the waiter
    // below; the hooks serve requests from boot.
    let crawl_effects = outer::moderation::crawl::EffectDeps {
        pool: pool.clone(),
        sender: mcp.auth.config.email.clone(),
        issuer: mcp.auth.config.issuer.clone(),
        key: mcp.unsub_key.clone(),
        apps_domain: rt.apps_domain.clone(),
    };
    let crawl_hooks = http::proxy::CrawlHooks {
        jev: mcp.jev.clone(),
        cfg: config.crawl.clone(),
        effects: crawl_effects.clone(),
        hosted: hosted_crawl.clone(),
    };
    // Background writers wait out a release handoff: while the flag file is
    // fresh the old process still runs its own sweeps, so the newcomer must
    // not mail, prune or apply policy twice. Request serving, metrics and
    // the snapshot sync run from boot; this waiter only delays the writers.
    // Returns at once when no handoff is open.
    {
        let data_dir = config.data_dir.clone();
        let sweep_data_dir = data_dir.clone();
        let sweep_pool = pool.clone();
        let sweep_store = store.clone();
        let sweep_app_locks = mcp.locks.clone();
        let sweep_billing = mcp.billing.clone();
        let sweep_email = mcp.auth.config.email.clone();
        let sweep_issuer = mcp.auth.config.issuer.clone();
        let sweep_unsub = mcp.unsub_key.clone();
        let sweep_rollback_locks = mcp.rollback_locks.clone();
        let sweep_delete = mcp.delete_cfg.clone();
        let sweep_noite = mcp.noite.clone();
        let sweep_jev = mcp.jev.clone();
        let sweep_crawl = config.crawl.clone();
        let sweep_effects = crawl_effects.clone();
        let sweep_hosted = hosted_crawl.clone();
        // Operator alerting (L-24): the sweep mails OUTER_ADMIN_EMAILS when
        // the platform itself needs attention. Inside the handoff-delayed
        // writers block, so a release never double-pages.
        let sweep_ops_sync = sync.clone();
        let sweep_ops_admins = config.admin_emails.clone();
        let sweep_ops_cfg = config.ops.clone();
        let sweep_windows =
            outer::inactivity::Windows::new(rt.inactive_days, rt.inactive_grace_days);
        tokio::spawn(async move {
            match outer::handoff::wait_until_clear(&data_dir).await {
                outer::handoff::HandoffEnd::Cleared => {}
                outer::handoff::HandoffEnd::Stale => {
                    tracing::warn!(
                        "handoff flag went stale (crashed release?): sweeps start, \
                         but check for a stray old container before releasing again"
                    );
                }
            }
            // Past-due grace (spec §14.2): day-5 reminders and the downgrade
            // at day 7, plus the downgrade-retention pass (day-23 warnings,
            // day-30 purges). A missed tick only delays mail and the
            // downgrade; the next tick catches up.
            let retention = outer::billing::RetentionDeps {
                store: sweep_store.clone(),
                locks: sweep_app_locks.clone(),
                rollback_locks: sweep_rollback_locks.clone(),
                delete_cfg: sweep_delete.clone(),
                noite: sweep_noite.clone(),
                issuer: sweep_issuer.clone(),
                unsub_key: sweep_unsub.clone(),
            };
            outer::billing::spawn_grace_sweep(
                sweep_billing.clone(),
                sweep_pool.clone(),
                sweep_email.clone(),
                retention.clone(),
                sweep_issuer.clone(),
                sweep_unsub.clone(),
            );
            // Inactivity sweep (spec §7.8): reminders, expiry, restores and
            // purges, at most once a day. Idempotent, so a missed day only
            // delays mail and the deadline actions; the next tick catches up.
            {
                let inactive_pool = sweep_pool.clone();
                let inactive = outer::inactivity::SweepDeps {
                    sender: sweep_email.clone(),
                    issuer: sweep_issuer.clone(),
                    unsub_key: sweep_unsub.clone(),
                    retention: retention.clone(),
                    windows: sweep_windows,
                };
                tokio::spawn(async move {
                    let mut timer = tokio::time::interval(Duration::from_secs(86_400));
                    loop {
                        timer.tick().await;
                        match outer::inactivity::run_sweep(
                            &inactive_pool,
                            &inactive,
                            outer::apps::now_ms(),
                        )
                        .await
                        {
                            Ok(counts) => {
                                if counts != outer::inactivity::Counts::default() {
                                    tracing::info!(
                                        reminded = counts.reminded,
                                        expired = counts.expired,
                                        restored = counts.restored,
                                        purged = counts.purged,
                                        "inactivity sweep",
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::warn!(error = %format!("{err:#}"), "inactivity sweep failed")
                            }
                        }
                    }
                });
            }
            // Plan limits (spec §3, owner-set 2026-10-26): hourly request
            // rollup + soft-cap email and storage freeze. A missed tick only
            // delays mail and flags; the rollup watermark never double-counts.
            outer::limits::spawn_limits_sweep(outer::limits::LimitsSweep {
                pool: sweep_pool.clone(),
                store: sweep_store.clone(),
                sender: sweep_email.clone(),
                issuer: sweep_issuer.clone(),
                unsub_key: sweep_unsub.clone(),
                billing: sweep_billing.clone(),
                noite: sweep_noite.clone(),
            });
            // Only the active writer may send owner alerts during handoff.
            outer::alerts::spawn_sweep(
                sweep_pool.clone(),
                sweep_email.clone(),
                sweep_issuer.clone(),
                sweep_unsub.clone(),
                sweep_noite.clone(),
                std::time::Duration::from_secs(300),
            );
            // Hosted lifecycle policy (stack spec §4.5): one owner applies
            // pending plan/moderation/expiry/transfer/domain intents to
            // Noite. Inside the handoff-delayed writers so a release never
            // double-applies.
            outer::platform::policy::spawn(sweep_pool.clone(), sweep_noite.clone());
            outer::moderation::crawl::spawn_sweep(outer::moderation::crawl::SweepDeps {
                pool: sweep_pool.clone(),
                cfg: sweep_crawl.clone(),
                jev: sweep_jev.clone(),
                effects: sweep_effects,
                hosted: sweep_hosted,
            });
            // Operator alerts (L-24): snapshot failures, low disk, email
            // outages (429 included), Jev outages, suspensions and deep
            // deploy queues, mailed to OUTER_ADMIN_EMAILS at most once per
            // alert key per 24 hours. Five minutes, like the owner sweep.
            outer::ops_alerts::spawn_ops_sweep(outer::ops_alerts::OpsSweep {
                pool: sweep_pool.clone(),
                sync: sweep_ops_sync,
                sender: sweep_email.clone(),
                admins: sweep_ops_admins,
                cfg: sweep_ops_cfg,
                data_dir: sweep_data_dir.clone(),
                issuer: sweep_issuer.clone(),
                key: sweep_unsub.clone(),
                every: std::time::Duration::from_secs(300),
            });
        });
    }
    // The drain flag refuses new deploys from here on: the shutdown path
    // sets it on the first signal and waits out the in-flight ones before
    // exiting, so a release handoff never kills an agent deploy mid-flight.
    let drain = Some(mcp.drain_handle());
    let access_key = outer::access::AccessKey::derive(&config.outer_secret);
    let age_key = outer::age::AgeKey::derive(&config.outer_secret);
    // Refresh the proof every few seconds; a failed refresh clears it at
    // once, so a hosted route never outlives the guard it trusts.
    let ingress_task = edge_ready.as_ref().map(|ingress| ingress.spawn());
    let verify_permits = auth.config.password_permits.clone();
    let edge_task = match &config.edge_auth {
        Some(edge) => Some(
            outer::platform::edge::spawn(
                edge,
                pool.clone(),
                rt.apps_domain.clone(),
                config.domain.clone(),
                Some(access_key.clone()),
                Some(age_key.clone()),
                edge_ready.clone(),
                Some(crawl_hooks.clone()),
                verify_permits.clone(),
            )
            .await?,
        ),
        None => None,
    };
    // Publish-gate hook (stack spec §4.6): Noite's synchronous post-build
    // moderation callback. Unconfigured means no listener and no change to
    // any deploy; a bind failure refuses boot instead of failing every
    // hosted deploy closed later.
    let publish_gate_task = match &config.publish_gate {
        Some(gate) => {
            Some(outer::platform::publish_gate::spawn(gate, pool.clone(), mcp.jev.clone()).await?)
        }
        None => None,
    };
    let app = http::app(
        http::AppState {
            pool: pool.clone(),
            sync: sync.clone(),
            auth,
            mcp,
            site: match &config.webmcp_origin_trial {
                Some(token) => {
                    http::site::SiteDir::new(&config.site_dir).with_origin_trial(token.clone())
                }
                None => http::site::SiteDir::new(&config.site_dir),
            },
            legal: http::legal::LegalDir::new(config.legal_dir.as_deref()),
        },
        http::proxy::ProxyState::new(pool.clone(), rt.apps_domain.clone(), !config.is_local())
            .with_verify_permits(verify_permits)
            .with_crawl_hooks(crawl_hooks)
            .with_access_key(access_key)
            .with_age_key(age_key)
            .with_platform_domain(config.domain.clone())
            .with_edge_policy(config.edge_auth.is_some())
            .with_noite_edge(config.noite.as_ref().and_then(|n| n.edge_base.clone()))
            .with_edge_ready(edge_ready.clone())
            .with_edge_client(edge_client),
        config.domain.clone(),
    );
    tracing::info!(
        "outer {} listening on {} (platform {}, apps *.{})",
        env!("CARGO_PKG_VERSION"),
        config.listen,
        config.domain,
        rt.apps_domain
    );
    // Plain HTTP on the loopback listener: TLS terminates at Cloudflare and
    // cloudflared on the host forwards to us.
    let served = axum::serve(
        tokio::net::TcpListener::from_std(listener)?,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(drain_and_wait(drain))
    .await;
    if let Some(task) = edge_task {
        task.abort();
    }
    if let Some(task) = ingress_task {
        task.abort();
    }
    if let Some(task) = publish_gate_task {
        task.abort();
    }
    served?;

    tracing::info!("shutting down: writing the final state snapshot");
    store::snapshot::final_snapshot(&sync, &pool, &store, &snapshot_cfg).await;
    pool.close().await;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::warn!("cannot listen for SIGTERM: {err}");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

/// First shutdown signal (Ctrl-C/SIGTERM): the lib gate refuses new deploys
/// and the server shuts down cleanly — final snapshot included — so a
/// release handoff never stalls past `docker stop`'s `-t` timeout into a
/// snapshot-skipping SIGKILL. Deploy execution lives in Noite, so no
/// in-flight deploy dies with the process.
async fn drain_and_wait(drain: Option<Arc<std::sync::atomic::AtomicBool>>) {
    shutdown_signal().await;
    outer::handoff::drain_and_wait(drain).await;
}

/// `outer version`: the release line and the build commit, so an operator
/// can tell which code a binary (or a host serving it) runs. The sha comes
/// from `OUTER_GIT_SHA` at build time (`crates/outer/build.rs` reads git
/// locally; the release image passes it as a build arg because the Docker
/// stage has no `.git`); anything else reports `unknown`.
fn version_string() -> String {
    format!(
        "outer {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("OUTER_GIT_SHA")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn config_gate_passes_localhost_and_refuses_stale_tls_vars() {
        // `load_config` (shared by `serve` and `check-config`) passes on
        // localhost defaults and fails loud on the removed TLS triple, so a
        // stale outer.env never boots.
        let ok = Config::from_vars(&vars(&[("OUTER_STORE", "memory")])).unwrap();
        assert!(ok.is_local());
        let err = Config::from_vars(&vars(&[
            ("OUTER_STORE", "memory"),
            ("OUTER_TLS_CERT", "/tls/origin.pem"),
            ("OUTER_TLS_KEY", "/tls/origin.key"),
            ("OUTER_ORIGIN_PULL_CA", "/tls/origin-pull-ca.pem"),
        ]))
        .unwrap_err();
        assert!(err.iter().any(|p| p.contains("OUTER_TLS_CERT")), "{err:?}");
    }

    #[test]
    fn version_names_the_release_and_the_build_commit() {
        // The sha the binary embeds (git locally, build arg in the release
        // image, `unknown` otherwise) always rides along, never blank.
        let version = version_string();
        let expected = format!("outer {} (", env!("CARGO_PKG_VERSION"));
        assert!(version.starts_with(&expected), "{version}");
        assert!(version.ends_with(')'), "{version}");
        let sha = version[expected.len()..version.len() - 1].to_string();
        assert!(!sha.is_empty(), "{version}");
    }
}
