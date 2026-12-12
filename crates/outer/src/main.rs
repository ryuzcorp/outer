//! `outer`: the Outer platform binary.
//!
//! `serve` boots config → store → snapshot restore (only when the local DB is
//! missing) → DB → bind → bucket claim → snapshot sync → fleets → HTTP, and on
//! shutdown drains HTTP, stops every fleet and writes a final snapshot.
//! The `app` and `templates` commands run app operations against the same
//! database and bucket; `serve` picks their results up (it reads app rows per
//! request, and fleets adopt new deploys on reload or their own poll).
//!
use std::future::Future;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use outer::apps::{self, Allocation};
use outer::config::{Config, StoreKind};
use outer::deploy::{DeploySettings, Deployer};
use outer::fleet::manager::{FleetManager, FleetStorage, ManagerSettings};
use outer::git::{GitConfig, GitSync};
use outer::ops::{self, Platform};
use outer::store::credentials::{r2_jurisdiction, CredentialSource, R2TempConfig, R2TempMinter};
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
  outer admin app export SLUG [--operation UUID] [--receipt FILE]
  outer admin app pin-native [SLUG] --operation UUID [--receipt FILE]
  outer admin app move SLUG [--operation UUID] [--expect-host HOST] [--resume|--rollback]
  outer admin app unfence --operation UUID
  outer admin app rollback --operation UUID
  outer admin platform SLUG native|noite
  outer state adopt-lineage --expect-instance ID
  outer state release-backup --sha SHA
  outer state list
  outer state restore --force [--key KEY] [--no-verify]
  outer hash-password
  outer edge-connector
  outer docs tools
  outer version";

const PIN_USAGE: &str = "usage:
  outer admin app pin-native [SLUG] --operation UUID [--receipt FILE]

Pin one certified native source into the operator-only recovery namespace
before activation. The operation must be a live journal row at stopped or
exported, owned by the app, with a certified Preserve stop (exit 0), the
admission fence naming that operation, no admitted write leases, no deploy or
prefix cleanup in flight, and zero unsettled console-R2/D1/native-Git intents.
The pin destination must be a distinct authority or bucket from the journal's
artifact reader; a shared prefix never constitutes separation.

  --operation UUID   the live journal operation to pin (required)
  --receipt FILE     also write the pin receipt JSON there, mode 0600

Configuration (read at command start; never printed or journaled):
  OUTER_PIN_ENDPOINT, OUTER_PIN_BUCKET, OUTER_PIN_PREFIX,
  OUTER_PIN_REGION, OUTER_PIN_ACCESS_KEY_ID,
  OUTER_PIN_SECRET_ACCESS_KEY, OUTER_PIN_SESSION_TOKEN
  OUTER_SECRET (existing at-rest AES-256-GCM key for protected deploy/fleet
  values; restore needs the same value)

The pin namespace is operation-bound and operator-managed. This command does
not activate, unfence, roll back, delete or overwrite source data, and it
makes no object-lock claim. A replay reads the locator recorded in the
journal, not the current slug, so it stays verifiable after activation.";

const MOVE_USAGE: &str = "usage:
  outer admin app move SLUG [--operation UUID] [--expect-host HOST] [--resume] [--rollback]

Move one native app through the migration journal to a held Noite project:
certify the source with the export, record the independent native recovery
pin for the same operation, then create/adopt the held destination, import
under a stable key, activate, verify and point Outer's hosted fields at it.

  --operation UUID   resume/target one journal operation
  --expect-host HOST public host the destination must serve; required on a
                     fresh move, read from the journal on a resume
  --resume           resume the app's live operation (a rerun already resumes)
  --rollback         return the source to service only while the journal
                     records no managed destination or import evidence; once
                     one is recorded (even `held`/empty), the source stays
                     fenced pending a verified reverse transfer or a durable
                     interlocked Noite never-writable proof (neither exists
                     today); a completed move is refused

Configuration (read at command start; never printed or journaled):
  OUTER_NOITE_API, OUTER_NOITE_GRANT_FILE, OUTER_NOITE_EDGE
  OUTER_EXPORT_ENDPOINT, OUTER_EXPORT_BUCKET, OUTER_EXPORT_PREFIX,
  OUTER_EXPORT_REGION, OUTER_EXPORT_ACCESS_KEY_ID,
  OUTER_EXPORT_SECRET_ACCESS_KEY, OUTER_EXPORT_SESSION_TOKEN
  OUTER_MOVE_IMPORT_DEADLINE_SECS, OUTER_MOVE_ROUTE_DEADLINE_SECS
  OUTER_PIN_ENDPOINT, OUTER_PIN_BUCKET, OUTER_PIN_PREFIX,
  OUTER_PIN_REGION, OUTER_PIN_ACCESS_KEY_ID,
  OUTER_PIN_SECRET_ACCESS_KEY, OUTER_PIN_SESSION_TOKEN
  OUTER_SECRET (existing at-rest AES-256-GCM key for protected deploy/fleet
  values; the pin and its restore need the same value)

A forward move requires the pin configuration before it will fence the
source; it validates the pin destination against the journal's artifact
reader first, then exports, records and verifies `pin:manifest`, and only
then may create the held project. A resume whose destination is already
recorded keeps the original order.

The source answers 503 from the fence until the move completes or is rolled
back. The import leaves the destination held with no deployment: an external
deploy and re-set of secret values are required before edge verification can
pass; rerun the same operation afterwards.";

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["serve"] => {
            let Some(config) = load_config() else {
                return ExitCode::from(2);
            };
            init_tracing(&config.log_filter);
            if let Err(err) = prepare_host(&config) {
                return report(Err(err));
            }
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
        ["admin", "app", "export", slug, rest @ ..] => {
            let slug = slug.to_string();
            let rest: Vec<String> = rest.iter().map(|word| word.to_string()).collect();
            run(move |config| admin_app_export(config, slug, rest)).await
        }
        ["admin", "app", "pin-native"] => {
            println!("{PIN_USAGE}");
            ExitCode::SUCCESS
        }
        ["admin", "app", "pin-native", "--help" | "-h"] => {
            println!("{PIN_USAGE}");
            ExitCode::SUCCESS
        }
        ["admin", "app", "pin-native", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|word| word.to_string()).collect();
            run(move |config| admin_app_pin_native(config, rest)).await
        }
        ["admin", "app", "move"] => {
            println!("{MOVE_USAGE}");
            ExitCode::SUCCESS
        }
        ["admin", "app", "move", "--help" | "-h"] => {
            println!("{MOVE_USAGE}");
            ExitCode::SUCCESS
        }
        ["admin", "app", "move", slug, rest @ ..] => {
            let slug = slug.to_string();
            let rest: Vec<String> = rest.iter().map(|word| word.to_string()).collect();
            run(move |config| admin_app_move(config, slug, rest)).await
        }
        ["admin", "app", "unfence", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|word| word.to_string()).collect();
            run(move |config| admin_app_unfence(config, rest)).await
        }
        ["admin", "app", "rollback", rest @ ..] => {
            let rest: Vec<String> = rest.iter().map(|word| word.to_string()).collect();
            run(move |config| admin_app_rollback(config, rest)).await
        }
        ["admin", "platform", slug, direction] => {
            let (slug, direction) = (slug.to_string(), direction.to_string());
            run(move |config| admin_platform(config, slug, direction)).await
        }
        ["hash-password"] => hash_password().await,
        ["edge-connector"] => report(edge_connector().await),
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
    if let Err(err) = prepare_host(&config) {
        return report(Err(err));
    }
    report(command(config).await)
}

/// Root-only host preparation shared by serve and every command: the data
/// dir layout app uids may traverse, and a private umask. An unprivileged
/// (dev) outer runs every step as itself, so there is nothing to protect.
fn prepare_host(config: &Config) -> anyhow::Result<()> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    outer::fleet::sandbox::prepare_data_dir(&config.data_dir)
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
                "OUTER_STORE=memory: bucket objects (git bundles, snapshots) vanish on restart; only the SQLite file in OUTER_DATA persists (local development only)"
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

/// What fleets and `cello deploy` use to reach the bucket. cello only speaks
/// S3, so apps can't run on the memory store.
///
/// With the Cloudflare pair set, fleets and deploys mint scoped R2 temporary
/// credentials per spawn/deploy and never hold the parent keys; on localhost
/// dev without the pair they use the parent keys directly.
fn fleet_storage(config: &Config) -> anyhow::Result<FleetStorage> {
    let StoreKind::R2(r2) = &config.store else {
        anyhow::bail!(
            "apps need an S3-compatible bucket (cello has no in-memory store); set OUTER_STORE=r2"
        );
    };
    let credentials = match &config.cloudflare {
        Some(cf) => CredentialSource::R2Temp(Arc::new(R2TempMinter::new(R2TempConfig {
            api_base: "https://api.cloudflare.com/client/v4".to_string(),
            account_id: cf.account_id.clone(),
            api_token: cf.api_token.clone(),
            bucket: r2.bucket.clone(),
            jurisdiction: r2_jurisdiction(&r2.endpoint),
            parent_access_key_id: r2.access_key_id.clone(),
            ttl: cf.credential_ttl,
            refresh_after: cf.credential_refresh_after,
        })?)),
        None => {
            anyhow::ensure!(
                config.is_local(),
                "fleets would hold the root bucket keys; set CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN to mint scoped R2 credentials off localhost"
            );
            CredentialSource::Static {
                access_key_id: r2.access_key_id.clone(),
                secret_access_key: r2.secret_access_key.clone(),
            }
        }
    };
    Ok(FleetStorage {
        endpoint: r2.endpoint.clone(),
        region: r2.region.clone(),
        bucket: r2.bucket.clone(),
        credentials,
    })
}

/// Build the per-app egress handle from config plus the storage endpoint and
/// install `table inet outer` before any fleet or build runs. Fails closed
/// in production (`boot` bails); on a localhost dev domain a failed install
/// logs loudly and stands down.
async fn boot_egress(
    pool: &sqlx::SqlitePool,
    mode: outer::fleet::egress::EgressMode,
    uid_range: (u32, u32),
    storage_endpoint: &str,
    local: bool,
) -> anyhow::Result<outer::fleet::egress::EgressFirewall> {
    let (host, port) = outer::fleet::egress::split_host_port(storage_endpoint);
    let egress = outer::fleet::egress::EgressFirewall::new(mode, uid_range, host, port);
    egress.boot(pool, local).await?;
    Ok(egress)
}

/// Per-fleet cgroups when this process may manage them (root); dev runs
/// without containment.
fn cgroups() -> Option<std::path::PathBuf> {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        tracing::info!(
            "not root: fleets and builds run as this user without cgroup containment (development)"
        );
        return None;
    }
    outer::fleet::cgroups::setup(&outer::fleet::cgroups::CgroupConfig::default())
}

fn git_config(config: &Config) -> GitConfig {
    GitConfig::new(config.data_dir.join("git"), Some(config.oxfmt_bin.clone()))
}

/// The app-operation context for CLI commands: the same DB and bucket
/// `serve` uses. Commands never restore or claim the snapshot; that's
/// `serve`'s job.
/// The pre-live gate classifies through Jev on AI Gateway with the same
/// Cloudflare pair that mints R2 credentials. Without the pair (localhost dev
/// only; config refuses it elsewhere) the gate logs a warning and passes.
fn jev_client(config: &Config) -> anyhow::Result<Option<outer::moderation::JevClient>> {
    let Some(cf) = &config.cloudflare else {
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

/// What deploys, rollbacks and deletes purge from the edge cache: the zone
/// plus the API token. `None` skips the purge at debug (localhost dev
/// without `CLOUDFLARE_ZONE_ID`).
fn cache_purge(config: &Config) -> Option<outer::cloudflare::CachePurge> {
    config.cloudflare.as_ref().and_then(|cf| {
        cf.zone_id
            .clone()
            .map(|zone_id| outer::cloudflare::CachePurge::new(zone_id, cf.api_token.clone()))
    })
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
    let rt = &config.runtime;
    let jev = jev_client(config)?;
    let secrets_key = outer::secrets::SecretsKey::derive(&config.outer_secret);
    let storage = fleet_storage(config)?;
    let storage_endpoint = storage.endpoint.clone();
    let deployer = Deployer::new(
        DeploySettings {
            data_dir: config.data_dir.clone(),
            cello_bin: rt.cello_bin.clone(),
            esbuild_bin: rt.esbuild_bin.clone(),
            bun_bin: rt.bun_bin.clone(),
            storage,
            step_timeout: Duration::from_secs(120),
            cgroups: cgroups(),
            build_cpu_max: rt.build_cpu_max.clone(),
            apps_domain: rt.apps_domain.clone(),
            domain: config.domain.clone(),
            cache_purge: cache_purge(config),
            jev,
            // The operator CLI runs no fleet manager: a migrate step that
            // finds pending files fails loudly when no fleet serves the app —
            // before any upload for an existing app, after the upload for a
            // first deploy (which uploads first).
            wake: None,
            secrets_key: secrets_key.clone(),
            notify_platform_url: Some(format!("{}/v1/notify", platform_url(config))),
        },
        rt.build_concurrency,
    );
    // The CLI also builds as the app uid: install the policy here too and
    // fail closed the same way (the server's sweep tick keeps it fresh while
    // both run; a CLI-only host reinstalls on every invocation).
    let egress = boot_egress(
        &pool,
        rt.egress_firewall,
        rt.app_uid_range,
        &storage_endpoint,
        config.is_local(),
    )
    .await?;
    deployer.set_egress(egress.clone());
    Ok(Platform {
        pool,
        store,
        git: git_config(config),
        sync: GitSync::production(),
        deployer,
        alloc: Allocation {
            uid_range: rt.app_uid_range,
            port_range: rt.fleet_ports,
        },
        data_dir: config.data_dir.clone(),
        cgroups: cgroups(),
        domain: config.domain.clone(),
        egress,
        noite: build_noite(config)?,
        hosted_only: config.hosted_only,
    })
}

/// The hosted Noite client when `OUTER_NOITE_GRANT_FILE` is set, else
/// `None` (native-only). The bearer is read from the file here, at boot,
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
    p.deployer.purges().drain().await;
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
    p.deployer.purges().drain().await;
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
    let deploy = p.deployer.app_lock(&app.id).lock_owned().await;
    let locks = outer::apps::delete::DeleteLocks {
        deploy: &deploy,
        rollback: None,
        wake: None,
    };
    let cfg = outer::apps::delete::DeleteConfig {
        data_dir: config.data_dir.clone(),
        cgroups: cgroups(),
        apps_domain: config.runtime.apps_domain.clone(),
        cache_purge: cache_purge(&config),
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
fn end_outcome(outcome: &outer::deploy::DeployOutcome) -> anyhow::Result<()> {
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
    outcome: &outer::deploy::DeployOutcome,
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

/// `outer admin platform SLUG native|noite`: flip one app between the
/// native backend and the hosted Noite backend (stack spec §7 phase 3).
/// Both directions refuse apps with deploy history: without the phase-4
/// mover the switch would strand fleets, git history and data (see
/// [`outer::platform::refuse_switch`]). The `noite` direction provisions
/// the hosted project with the same idempotent labels as the dogfood
/// create path; the `native` direction deletes the hosted project first
/// so nothing billable lingers. Idempotent (a rerun on the target backend
/// is a no-op) and prints the outcome as JSON.
async fn admin_platform(config: Config, slug: String, direction: String) -> anyhow::Result<()> {
    let target = match direction.as_str() {
        "native" => outer::platform::PlatformKind::Native,
        "noite" => outer::platform::PlatformKind::Noite,
        other => anyhow::bail!("unknown platform {other:?}: want native|noite"),
    };
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = outer::db::open(&config.db_path()).await?;
    let mut app = outer::apps::get_by_slug(&pool, &slug)
        .await?
        .with_context(|| format!("no app {slug:?}"))?;
    if app.platform == target {
        println!(
            "{}",
            serde_json::json!({"slug": app.slug, "platform": target.as_str(), "switched": false})
        );
        return Ok(());
    }
    if outer::platform::has_deploys(&pool, &app.id).await? {
        return Err(outer::platform::refuse_switch(&slug));
    }
    match target {
        outer::platform::PlatformKind::Noite => {
            let Some(cfg) = config.noite.as_ref() else {
                anyhow::bail!(
                    "noite is not configured: set OUTER_NOITE_API and OUTER_NOITE_GRANT_FILE (see deploy/NOITE.md)"
                );
            };
            // A native repo with commits cannot be carried by the flag
            // switch: nothing pushes it to Noite, so the app would come up
            // on an empty hosted repo and silently lose its template.
            let store = build_store(&config)?;
            let git = git_config(&config);
            let sync = outer::git::GitSync::default();
            let bare = outer::git::manifest::ensure_synced(&store, &git, &sync, &slug).await?;
            if outer::git::manifest::head_of(&bare).await?.is_some() {
                anyhow::bail!(
                    "refusing to switch {slug:?} to noite: its native repo has commits that this flag switch would not carry; use a seed-carrying move"
                );
            }
            let platform = outer::platform::NoitePlatform::new(cfg)?;
            let owner_id = app.owner_id.clone();
            if let Err(err) =
                outer::platform::provision_dogfood_project(&pool, &platform, &owner_id, &mut app)
                    .await
            {
                // `provision` records the hosted id on `app` before the calls
                // that can still fail: remove the orphan the same way failed
                // seeds do, then return the error.
                outer::platform::cleanup_hosted_project(Some(&platform), &app).await;
                return Err(err);
            }
            // Recheck after provisioning: a first deploy may have queued
            // while Noite provisioned. On a hit the switch is compensated
            // (the hosted project is deleted again) and refused.
            outer::platform::recheck_switch_admission(&pool, &platform, &mut app).await?;
        }
        outer::platform::PlatformKind::Native => {
            let cfg_noite = build_noite(&config)?;
            outer::platform::switch_to_native(
                &pool,
                cfg_noite.as_ref(),
                &config.data_dir,
                &mut app,
            )
            .await?;
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "slug": app.slug,
            "platform": app.platform.as_str(),
            "noite_project_id": app.noite_project_id,
            "switched": true,
        })
    );
    Ok(())
}

/// `outer admin app export SLUG`: certify one native app's source and copy
/// its portable state into a `noite-transfer-manifest-v1` artifact (stack
/// spec §7 phase 4, native source). Operator-only: no request path or MCP
/// tool reaches it. The command never imports, activates or deletes the
/// source; it prints the `ExportReceipt` the Noite importer consumes.
///
/// Options:
///   --operation UUID   resume/target one journal operation (default: the
///                      app's live operation, else a new one)
///   --receipt FILE     also write the receipt JSON there, mode 0600
async fn admin_app_export(config: Config, slug: String, args: Vec<String>) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut operation: Option<String> = None;
    let mut receipt_path: Option<std::path::PathBuf> = None;
    let mut words = args.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--operation" => {
                operation = Some(words.next().context("--operation needs a UUID")?);
            }
            "--receipt" => {
                receipt_path = Some(words.next().context("--receipt needs a file path")?.into());
            }
            other => anyhow::bail!("unknown flag {other:?} for `admin app export`"),
        }
    }
    let destination = outer::apps::export::DestinationConfig::from_env()?;
    std::fs::create_dir_all(&config.data_dir)?;
    // One spool directory per process; removed on every exit path below.
    let spool_dir = config
        .data_dir
        .join("transfer")
        .join(format!("export-{}", std::process::id()));
    let pool = outer::db::open(&config.db_path()).await?;
    let result = async {
        let app = outer::apps::get_by_slug(&pool, &slug)
            .await?
            .with_context(|| format!("no app {slug:?}"))?;
        let store = build_store(&config)?;
        let git = git_config(&config);
        let source = match &config.store {
            StoreKind::R2(r2) => outer::apps::export::from_bucket(&outer::store::S3Config {
                endpoint: r2.endpoint.clone(),
                region: r2.region.clone(),
                bucket: r2.bucket.clone(),
                access_key_id: r2.access_key_id.clone(),
                secret_access_key: r2.secret_access_key.clone(),
                session_token: None,
            })?,
            StoreKind::Memory => anyhow::bail!(
                "OUTER_STORE=memory has no object metadata; the native export needs OUTER_STORE=r2"
            ),
        };
        let dest_store = destination.store()?;
        std::fs::create_dir_all(&spool_dir)?;
        let exported = outer::apps::export::export_native_app(
            outer::apps::export::ExportContext {
                pool: &pool,
                deploy_store: &store,
                source_store: &source,
                dest_store: &dest_store,
                git: &git,
                limits: outer::apps::export::source::RuntimeLimits {
                    memory_mb: config.runtime.fleet_memory_mb,
                    cpu_max: &config.runtime.fleet_cpu_max,
                    sleep_after_secs: config.runtime.sleep_after_secs,
                },
                spool_dir: &spool_dir,
            },
            &app,
            &destination,
            operation.as_deref(),
        )
        .await?;
        Ok::<_, anyhow::Error>(exported)
    }
    .await;
    pool.close().await;
    // Every exit path drops the spool: a failed copy must not leave object
    // bytes on the data volume.
    let _ = std::fs::remove_dir_all(&spool_dir);
    let exported = result?;
    let receipt = serde_json::to_string_pretty(&exported.receipt)?;
    if let Some(path) = receipt_path {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        file.write_all(receipt.as_bytes())?;
        file.write_all(b"\n")?;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        eprintln!("receipt written to {} (mode 0600)", path.display());
    }
    if exported.replay {
        eprintln!(
            "operation {} already exported; verified the stored manifest and returned its receipt",
            exported.operation_id
        );
    } else {
        eprintln!(
            "operation {} exported {} objects / {} bytes to {}",
            exported.operation_id,
            exported.receipt.objects,
            exported.receipt.bytes,
            exported.receipt.destination.prefix
        );
    }
    eprintln!(
        "warning: the source stays fenced at `exported` and answers 503 until the \
         destination is activated or `outer admin app rollback --operation {}` \
         returns it to service",
        exported.operation_id
    );
    eprintln!(
        "snapshot.atomic=false: fence-bound reads, not a point-in-time snapshot; \
         re-verify the destination before cutover"
    );
    println!("{receipt}");
    Ok(())
}

/// `outer admin app pin-native [SLUG] --operation UUID`: copy one certified
/// native source into the operator-owned recovery namespace before activation
/// (stack spec §7 phase 4, R0). Operator-only: no request path or MCP tool
/// reaches it. The command never activates, unfences, rolls back or deletes;
/// it prints a receipt with no credential and no plaintext secret.
async fn admin_app_pin_native(config: Config, args: Vec<String>) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut operation: Option<String> = None;
    let mut slug: Option<String> = None;
    let mut receipt_path: Option<std::path::PathBuf> = None;
    let mut words = args.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--operation" => {
                operation = Some(words.next().context("--operation needs a UUID")?);
            }
            "--receipt" => {
                receipt_path = Some(words.next().context("--receipt needs a file path")?.into());
            }
            other if !other.starts_with('-') && slug.is_none() => {
                slug = Some(other.to_string());
            }
            other => anyhow::bail!("unknown argument {other:?} for `admin app pin-native`"),
        }
    }
    let operation = operation
        .context("`admin app pin-native` needs --operation UUID from the live journal operation")?;
    let pin = outer::apps::native_pin::PinConfig::from_env()?;
    std::fs::create_dir_all(&config.data_dir)?;
    let spool_dir = config
        .data_dir
        .join("transfer")
        .join(format!("pin-{}", std::process::id()));
    let pool = outer::db::open(&config.db_path()).await?;
    let result = async {
        let op = outer::apps::migration::get(&pool, &operation)
            .await?
            .with_context(|| format!("no journal operation {operation:?}"))?;
        let app = outer::apps::get_by_id(&pool, &op.app_id)
            .await?
            .with_context(|| format!("no app {}", op.app_id))?;
        if let Some(expected) = slug.as_deref() {
            anyhow::ensure!(
                expected == app.slug,
                "operation {operation} belongs to app {:?}, not {expected:?}",
                app.slug
            );
        }
        let source = match &config.store {
            StoreKind::R2(r2) => outer::apps::export::from_bucket(&outer::store::S3Config {
                endpoint: r2.endpoint.clone(),
                region: r2.region.clone(),
                bucket: r2.bucket.clone(),
                access_key_id: r2.access_key_id.clone(),
                secret_access_key: r2.secret_access_key.clone(),
                session_token: None,
            })?,
            StoreKind::Memory => anyhow::bail!(
                "OUTER_STORE=memory has no object metadata; the native pin needs OUTER_STORE=r2"
            ),
        };
        let git = git_config(&config);
        let secrets_key = outer::secrets::SecretsKey::derive(&config.outer_secret);
        std::fs::create_dir_all(&spool_dir)?;
        let pin_store = pin.store()?;
        let destination = pin.view();
        outer::apps::native_pin::pin_native_app(
            outer::apps::native_pin::PinContext {
                pool: &pool,
                source_store: &source,
                git: &git,
                secrets_key: &secrets_key,
                spool_dir: &spool_dir,
            },
            &app,
            &destination,
            &pin_store,
            &operation,
        )
        .await
        .map_err(anyhow::Error::from)
    }
    .await;
    pool.close().await;
    let _ = std::fs::remove_dir_all(&spool_dir);
    let pinned = result?;
    let receipt = serde_json::to_string_pretty(&pinned.receipt)?;
    if let Some(path) = receipt_path {
        use std::io::Write as _;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        file.write_all(receipt.as_bytes())?;
        file.write_all(b"\n")?;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        eprintln!("receipt written to {} (mode 0600)", path.display());
    }
    if pinned.replay {
        eprintln!(
            "operation {} already pinned; verified every stored object and returned its receipt",
            pinned.operation_id
        );
    } else {
        eprintln!(
            "operation {} pinned {} objects / {} bytes ({} protected) at {}",
            pinned.operation_id,
            pinned.receipt.objects,
            pinned.receipt.bytes,
            pinned.receipt.protected,
            pinned.receipt.destination.prefix
        );
    }
    eprintln!(
        "snapshot.atomic=false: fence-bound reads, not a point-in-time snapshot; \
         the source stays fenced and is not activated, unfenced or deleted"
    );
    println!("{receipt}");
    Ok(())
}

/// The independent native recovery pin is required for a forward move but not
/// for a legacy resume whose destination is already recorded. A wholly unset
/// `OUTER_PIN_*` set returns `None` (the move then refuses before it fences a
/// fresh source); a partially configured set is an error here, before any work.
fn move_pin_config() -> anyhow::Result<Option<outer::apps::native_pin::PinConfig>> {
    const NAMES: &[&str] = &[
        "OUTER_PIN_ENDPOINT",
        "OUTER_PIN_BUCKET",
        "OUTER_PIN_PREFIX",
        "OUTER_PIN_REGION",
        "OUTER_PIN_ACCESS_KEY_ID",
        "OUTER_PIN_SECRET_ACCESS_KEY",
        "OUTER_PIN_SESSION_TOKEN",
    ];
    let configured = NAMES.iter().any(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    });
    if !configured {
        return Ok(None);
    }
    Ok(Some(outer::apps::native_pin::PinConfig::from_env()?))
}

/// `outer admin app move SLUG`: drive one native app through the whole move
/// journal: certify the source with the export, record the independent native
/// recovery pin for the same operation, then create/adopt the held Noite
/// destination, import with a stable key, then activate, verify and point
/// Outer at it. Operator-only; the source stays fenced from the export fence
/// until the move completes or is rolled back. The pin configuration is
/// validated before the export can fence a fresh source.
///
/// Options:
///   --operation UUID   resume one journal operation (default: the app's live
///                      operation, else a new one)
///   --expect-host HOST public host the destination must serve (required on a
///                      fresh move; a resume reads the journaled host)
///   --resume           accepted for symmetry; a rerun already resumes
///   --rollback         roll back only if no managed destination or import
///                      evidence is recorded; otherwise the source stays fenced
async fn admin_app_move(config: Config, slug: String, args: Vec<String>) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut operation: Option<String> = None;
    let mut expect_host: Option<String> = None;
    let mut rollback = false;
    let mut words = args.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--operation" => {
                operation = Some(words.next().context("--operation needs a UUID")?);
            }
            "--expect-host" => {
                expect_host = Some(words.next().context("--expect-host needs a host")?);
            }
            "--resume" => {}
            "--rollback" => rollback = true,
            "--help" | "-h" => {
                println!("{MOVE_USAGE}");
                return Ok(());
            }
            other => anyhow::bail!("unknown flag {other:?} for `admin app move`"),
        }
    }
    if rollback && expect_host.is_some() {
        anyhow::bail!("--rollback does not take --expect-host");
    }
    if !rollback {
        eprintln!(
            "warning: the source answers 503 from the fence. A native rollback is \
             only available while no managed destination is recorded; once the \
             destination exists (including held and undeployed) it may have been \
             written, so the source stays fenced pending verified reverse movement \
             or an interlocked Noite never-writable proof (neither exists today). \
             The destination still needs an external deploy and secret re-set \
             before activation can be verified"
        );
    }
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = outer::db::open(&config.db_path()).await?;
    let app = outer::apps::get_by_slug(&pool, &slug)
        .await?
        .with_context(|| format!("no app {slug:?}"))?;

    if rollback {
        let result = outer::apps::cutover::rollback_move(
            outer::apps::cutover::RollbackContext { pool: &pool },
            &app,
            operation.as_deref(),
        )
        .await;
        pool.close().await;
        let report = result?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        eprintln!(
            "rolled back operation {}: the source serves again; its data was never deleted",
            report.operation_id
        );
        return Ok(());
    }

    let noite_cfg = config
        .noite
        .as_ref()
        .context("`admin app move` requires the Noite client (OUTER_NOITE_GRANT_FILE)")?;
    let noite = outer::platform::NoitePlatform::new(noite_cfg)?;
    let destination = outer::apps::export::DestinationConfig::from_env()?;
    let store = build_store(&config)?;
    let git = git_config(&config);
    let source = match &config.store {
        StoreKind::R2(r2) => outer::apps::export::from_bucket(&outer::store::S3Config {
            endpoint: r2.endpoint.clone(),
            region: r2.region.clone(),
            bucket: r2.bucket.clone(),
            access_key_id: r2.access_key_id.clone(),
            secret_access_key: r2.secret_access_key.clone(),
            session_token: None,
        })?,
        StoreKind::Memory => anyhow::bail!(
            "OUTER_STORE=memory has no object metadata; the operator move needs OUTER_STORE=r2"
        ),
    };
    let dest_store = destination.store()?;
    let pin = move_pin_config()?;
    let pin_store = match pin.as_ref() {
        Some(pin) => Some(pin.store()?),
        None => None,
    };
    let secrets_key = outer::secrets::SecretsKey::derive(&config.outer_secret);
    let spool_dir = config
        .data_dir
        .join("transfer")
        .join(format!("move-{}", std::process::id()));
    std::fs::create_dir_all(&spool_dir)?;
    let move_edge_client = match noite_cfg.edge_base.as_deref() {
        None => None,
        Some(base) => match noite_cfg.edge_socket.clone() {
            Some(_) => {
                let socket = noite_cfg.edge_socket_target().ok_or_else(|| {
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
    };
    // A fresh move must state the route it will verify; there is no safe
    // default because the Noite edge may serve the Noite base, the Outer app
    // host, or both. A resume reads the host recorded in the journal.
    let result = async {
        let mut app = app;
        outer::apps::cutover::move_app(
            outer::apps::cutover::MoveContext {
                pool: &pool,
                deploy_store: &store,
                source_store: &source,
                dest_store: &dest_store,
                git: &git,
                limits: outer::apps::export::source::RuntimeLimits {
                    memory_mb: config.runtime.fleet_memory_mb,
                    cpu_max: &config.runtime.fleet_cpu_max,
                    sleep_after_secs: config.runtime.sleep_after_secs,
                },
                spool_dir: &spool_dir,
                noite: &noite,
                destination: &destination,
                settings: outer::apps::cutover::MoveSettings::from_env()?,
                edge_client: move_edge_client,
                pin: pin.as_ref().zip(pin_store.as_ref()).map(|(config, store)| {
                    outer::apps::cutover::PinMoveContext {
                        config,
                        store,
                        secrets_key: &secrets_key,
                    }
                }),
            },
            &mut app,
            &outer::apps::cutover::MoveRequest {
                operation,
                expect_host,
            },
        )
        .await
    }
    .await;
    pool.close().await;
    let _ = std::fs::remove_dir_all(&spool_dir);
    let report = result?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if report.phase == outer::apps::migration::Phase::Completed {
        eprintln!(
            "moved {} to Noite project {}; the source stays fenced and its data is retained",
            report.slug,
            report.destination_project_id.as_deref().unwrap_or("?")
        );
        eprintln!("the 7-day source-retention and deletion window is out of this command's scope");
    } else {
        eprintln!(
            "operation {} is {}; the source answers 503. Once a managed \
             destination or import is recorded this is a fail-closed hold: \
             native rollback and unfence are refused until verified reverse \
             movement or a durable interlocked Noite never-writable proof \
             exists (neither does today)",
            report.operation_id, report.phase
        );
    }
    Ok(())
}

/// `outer admin app unfence --operation UUID`: clear the admission fence left
/// by a terminal (failed/rolled-back) export operation so the source serves
/// again. Operator recovery only: the marker must name that operation, it is
/// terminal, no other operation may hold a live fence, no write lease may be
/// live, and the journal must hold no evidence that the destination could
/// have written (a recorded destination, import request/receipt, activation
/// attempt or marker). There is no network waiver: an empty deployment list
/// does not prove the destination was never written. Never used to clear a
/// live operation (that requires its own claim) and never for a completed
/// move.
async fn admin_app_unfence(config: Config, args: Vec<String>) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut operation: Option<String> = None;
    let mut words = args.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--operation" => operation = Some(words.next().context("--operation needs a UUID")?),
            other => anyhow::bail!("unknown flag {other:?} for `admin app unfence`"),
        }
    }
    let operation = operation.context("`admin app unfence` requires --operation UUID")?;
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = outer::db::open(&config.db_path()).await?;
    let result = outer::apps::migration::unfence_terminal(&pool, &operation).await;
    pool.close().await;
    let op = result?;
    println!(
        "{}",
        serde_json::json!({
            "operation_id": op.operation_id,
            "app_id": op.app_id,
            "slug": op.slug,
            "phase": op.phase.as_str(),
            "fenced": false,
        })
    );
    Ok(())
}

/// `outer admin app rollback --operation UUID`: abort a **pure successful
/// export** (`exported` with no destination, import key or receipt) instead
/// of importing it. Transitions `exported -> rolled_back` through the
/// journal's one-step machine under a claim (taking over an expired owner),
/// then clears the fence with the normal marker CAS so the source serves
/// again. A move-owned row is refused and directed to `admin app move ...
/// --rollback`; `completed` (the source was moved) and any other phase are
/// refused; a live owner is protected (retry after release or expiry).
async fn admin_app_rollback(config: Config, args: Vec<String>) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let mut operation: Option<String> = None;
    let mut words = args.into_iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--operation" => operation = Some(words.next().context("--operation needs a UUID")?),
            other => anyhow::bail!("unknown flag {other:?} for `admin app rollback`"),
        }
    }
    let operation = operation.context("`admin app rollback` requires --operation UUID")?;
    std::fs::create_dir_all(&config.data_dir)?;
    let pool = outer::db::open(&config.db_path()).await?;
    let instance = format!("rollback-{}", std::process::id());
    let result = outer::apps::migration::rollback_exported(&pool, &operation, &instance).await;
    pool.close().await;
    let op = result?;
    println!(
        "{}",
        serde_json::json!({
            "operation_id": op.operation_id,
            "app_id": op.app_id,
            "slug": op.slug,
            "phase": op.phase.as_str(),
            "fenced": false,
        })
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
/// port, Cloudflare Email Service when the Cloudflare pair is set, log-only
/// codes on localhost without it.
fn auth_state(config: &Config, pool: &sqlx::SqlitePool) -> anyhow::Result<outer::auth::AuthState> {
    let issuer = platform_url(config);
    let email = match &config.cloudflare {
        Some(cf) => outer::auth::EmailSender::cloudflare(
            cf.account_id.clone(),
            cf.api_token.clone(),
            outer::auth::EmailFrom::parse(&config.email_from),
        ),
        // Codes in the log are a localhost convenience only: off localhost
        // a missing sender must stop the boot, never leak live codes.
        None if config.is_local() => outer::auth::EmailSender::Log,
        None => anyhow::bail!(
            "no email sender: set CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN (Cloudflare Email Service)"
        ),
    };
    Ok(outer::auth::AuthState {
        pool: pool.clone(),
        config: outer::auth::AuthConfig {
            issuer: issuer.clone(),
            resource: format!("{issuer}/mcp"),
            admin_emails: config.admin_emails.clone(),
            review_logins: config.review_logins.clone(),
            password_permits: Arc::new(tokio::sync::Semaphore::new(8)),
            signup_open: config.signup_open,
            terms_version: config.terms_version.clone(),
            well_known_dir: config.well_known_dir.clone(),
            google_connected_apps_tokens: config.google_connected_apps_tokens.clone(),
            access_ttl: config.oauth_access_ttl,
            refresh_ttl: config.oauth_refresh_ttl,
            email,
            notify_from: config.notify_from.clone(),
            is_local: config.is_local(),
            allow_loopback_fetch: false,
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
    if !config.oxfmt_available() {
        // An explicitly configured binary that isn't executable is a prod
        // misconfiguration; the default path missing is the localhost case.
        if config.oxfmt_bin_explicit {
            tracing::error!(
                "oxfmt binary {} explicitly set via OUTER_OXFMT_BIN but not executable: commits skip formatting",
                config.oxfmt_bin.display(),
            );
        } else {
            tracing::warn!(
                "oxfmt binary {} missing or not executable: commits skip formatting (localhost/dev case)",
                config.oxfmt_bin.display(),
            );
        }
    }
    let store = build_store(&config)?;

    if store::snapshot::restore_if_missing(&store, &snapshot_cfg).await? {
        tracing::info!("restored platform state from the bucket snapshot");
    }
    let pool = db::open(&config.db_path()).await?;
    // A release handoff shares this SQLite file with the still-serving old
    // process: its in-flight deploy rows are live work, not crash leftovers.
    // Skip the restart bookkeeping (and the secret-injection scrub, which
    // would race the old process's running deploys) until the handoff
    // clears; the next handoff-free boot closes whatever is left behind.
    if outer::handoff::is_active(&config.data_dir) {
        tracing::warn!(
            "handoff flag is active: skipping interrupted-deploy bookkeeping, \
             refusing new deploys and delaying background writers until it clears"
        );
    } else {
        let interrupted = outer::deploy::fail_interrupted(&pool).await?;
        if interrupted > 0 {
            tracing::warn!(
                interrupted,
                "closed deploy rows a restart cut off (marked failed)"
            );
        }
        // A crash mid-upload leaves injected plaintext in the worktree: put the
        // stashed pre-inject bytes back and delete the sidecars (next boot
        // retries whatever still fails the symlink check).
        let scrubbed = outer::deploy::scrub_interrupted_injections(&config.data_dir)?;
        if scrubbed > 0 {
            tracing::warn!(
                scrubbed,
                "restored deploy configs a restart cut off mid secret-injection"
            );
        }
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
    let storage = fleet_storage(&config)?;
    // Per-app egress firewall (`table inet outer`): install before any fleet
    // or build runs. Fails closed in production; the wake and deploy gates
    // below refuse while it is missing.
    let egress = boot_egress(
        &pool,
        rt.egress_firewall,
        rt.app_uid_range,
        &storage.endpoint,
        config.is_local(),
    )
    .await?;
    // Static local credentials never expire, but the sweep still recycles
    // long-lived dev fleets on the same schedule.
    let credential_refresh_after = config
        .cloudflare
        .as_ref()
        .map(|cf| cf.credential_refresh_after)
        .unwrap_or(Duration::from_secs(6 * 86400));
    let secrets_key = outer::secrets::SecretsKey::derive(&config.outer_secret);
    let fleets = FleetManager::new(ManagerSettings {
        data_dir: config.data_dir.clone(),
        cello_bin: rt.cello_bin.clone(),
        storage: storage.clone(),
        cgroups: cgroups(),
        memory_max_bytes: rt.fleet_memory_mb * 1024 * 1024,
        cpu_max: rt.fleet_cpu_max.clone(),
        sleep_after: Duration::from_secs(rt.sleep_after_secs),
        credential_refresh_after,
        wake_timeout: Duration::from_secs(30),
        wake_concurrency: rt.wake_concurrency,
        always_on_max: rt.always_on_max,
        preview_max: rt.preview_max,
        secrets_key: secrets_key.clone(),
    });
    fleets.set_egress(egress.clone());
    // A previous process may have died between a rename's commit and its
    // post-commit deletes: drain pending prefix cleanups before serving, so
    // no old slug stays blocked (and no leftover prefix stays adoptable)
    // across a restart. The sleep sweep retries this every tick.
    if let Err(err) = outer::apps::rename::drain_prefix_cleanup(&pool, &store, Some(&fleets)).await
    {
        tracing::warn!(error = %format!("{err:#}"), "startup prefix cleanup drain failed");
    }
    let git = git_config(&config);
    let git_sync = outer::git::GitSync::production();

    // One client for the pipeline gate and the slug/name check alike: both
    // fail closed when it is `None` on localhost dev, and pass with a
    // warning there.
    let jev = jev_client(&config)?;
    let deployer = outer::deploy::Deployer::new(
        outer::deploy::DeploySettings {
            data_dir: config.data_dir.clone(),
            cello_bin: rt.cello_bin.clone(),
            esbuild_bin: rt.esbuild_bin.clone(),
            bun_bin: rt.bun_bin.clone(),
            storage,
            step_timeout: Duration::from_secs(120),
            cgroups: cgroups(),
            build_cpu_max: rt.build_cpu_max.clone(),
            apps_domain: rt.apps_domain.clone(),
            domain: config.domain.clone(),
            cache_purge: cache_purge(&config),
            jev: jev.clone(),
            // The migrate step wakes a sleeping fleet before applying D1
            // migrations (`cello d1` reaches the database through a node).
            wake: Some(fleets.clone()),
            secrets_key: secrets_key.clone(),
            notify_platform_url: Some(format!("{}/v1/notify", platform_url(&config))),
        },
        rt.build_concurrency,
    );
    deployer.set_egress(egress.clone());
    let purges = deployer.purges();
    let mut auth = auth_state(&config, &pool)?;
    // Operator alerting (L-24): every Cloudflare send records into the
    // `ops_email` heartbeat, so the sweep below sees provider failures
    // (429 included). The sender is cloned everywhere from here, so one
    // hook covers every mail path.
    auth.config.email = auth.config.email.with_ops_hook(pool.clone());
    // Monthly send budget (L-22): every Cloudflare send counts against this
    // UTC month's 3,000 cap, and the sender refuses past it with a
    // retry-next-month message (sign-in codes flow until the hard cap).
    auth.config.email = auth.config.email.with_budget(pool.clone());
    // Console-capture tokens: `look_at_app` mints into this table, the app
    // proxy claims from it. One table shared by both states, never global.
    let look_tokens = outer::look_tokens::LookTokens::new();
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
        git: git.clone(),
        sync: git_sync.clone(),
        deploys: outer::mcp::Deploys::live(deployer),
        fleets: fleets.clone(),
        alloc: outer::apps::Allocation {
            uid_range: rt.app_uid_range,
            port_range: rt.fleet_ports,
        },
        domain: config.domain.clone(),
        apps_domain: rt.apps_domain.clone(),
        app_scheme: scheme(&config).to_string(),
        app_port_suffix: port_suffix(&config),
        tool_wait: config.tool_wait,
        inactivity: outer::inactivity::Windows::new(rt.inactive_days, rt.inactive_grace_days),
        jev,
        rollback_locks: outer::mcp::RollbackLocks::default(),
        crawl: config.crawl.clone(),
        hosted_crawl: hosted_crawl.clone(),
        browser: browser_render(&config),
        look_tokens: look_tokens.clone(),
        delete_cfg: outer::apps::delete::DeleteConfig {
            data_dir: config.data_dir.clone(),
            cgroups: cgroups(),
            apps_domain: rt.apps_domain.clone(),
            cache_purge: cache_purge(&config),
        },
        purges: purges.clone(),
        egress: egress.clone(),
        noite: build_noite(&config)?,
        hosted_only: config.hosted_only,
        secrets_key: secrets_key.clone(),
        unsub_key: config.outer_secret.as_bytes().to_vec(),
        billing: outer::billing::BillingState::from_config(
            &config.stripe,
            // The platform base URL the checkout-starter links and
            // webhook mails point at: the public platform origin.
            platform_url(&config),
            config.outer_secret.as_bytes().to_vec(),
        )?,
    };
    // After-live moderation (spec §15.2): the proxy's report path and the
    // periodic sweep share the Jev client, the crawl config and the effect
    // deps (mailbox, fleet handle, edge purge). The sweep itself starts in
    // the waiter below; the hooks serve requests from boot.
    let crawl_effects = outer::moderation::crawl::EffectDeps {
        sender: mcp.auth.config.email.clone(),
        apps_domain: rt.apps_domain.clone(),
        fleets: fleets.clone(),
        purge: cache_purge(&config),
    };
    let crawl_hooks = http::proxy::CrawlHooks {
        jev: mcp.jev.clone(),
        cfg: config.crawl.clone(),
        effects: crawl_effects.clone(),
        hosted: hosted_crawl.clone(),
    };
    // Background writers wait out a release handoff: while the flag file is
    // fresh the old process still owns its fleets and runs its own sweeps,
    // so the newcomer must not wake, mail, prune or back up twice. Request
    // serving, metrics and the snapshot sync run from boot; this waiter only
    // delays the writers. Returns at once when no handoff is open.
    {
        let data_dir = config.data_dir.clone();
        let sweep_data_dir = data_dir.clone();
        let sweep_pool = pool.clone();
        let sweep_store = store.clone();
        let sweep_fleets = fleets.clone();
        let sweep_secrets = secrets_key.clone();
        let sweep_git = git.clone();
        let sweep_sync = git_sync.clone();
        let sweep_billing = mcp.billing.clone();
        let sweep_email = mcp.auth.config.email.clone();
        let sweep_issuer = mcp.auth.config.issuer.clone();
        let sweep_unsub = mcp.unsub_key.clone();
        let sweep_egress = mcp.egress.clone();
        let sweep_deploys = mcp.deploys.clone();
        let sweep_locks = mcp.rollback_locks.clone();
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
        let sleep_every = Duration::from_secs(60.min(rt.sleep_after_secs.max(1)));
        let sweep_windows =
            outer::inactivity::Windows::new(rt.inactive_days, rt.inactive_grace_days);
        tokio::spawn(async move {
            match outer::handoff::wait_until_clear(&data_dir).await {
                // The old process exited before the flag cleared: any
                // non-terminal deploy row is a kill leftover (the normal
                // SIGTERM drain leaves none), so close it here instead of
                // at boot, when the old process still owned those rows.
                outer::handoff::HandoffEnd::Cleared => {
                    match outer::deploy::fail_interrupted(&sweep_pool).await {
                        Ok(0) => {}
                        Ok(closed) => tracing::warn!(
                            closed,
                            "closed deploy rows the handoff cut off (marked failed)"
                        ),
                        Err(err) => tracing::warn!(
                            error = %format!("{err:#}"),
                            "handoff catch-up bookkeeping failed"
                        ),
                    }
                    if let Err(err) = outer::deploy::scrub_interrupted_injections(&sweep_data_dir) {
                        tracing::warn!(
                            error = %format!("{err:#}"),
                            "handoff catch-up scrub failed"
                        );
                    }
                }
                outer::handoff::HandoffEnd::Stale => {
                    tracing::warn!(
                        "handoff flag went stale (crashed release?): sweeps start, \
                         but check for a stray old container before releasing again"
                    );
                }
            }
            outer::cron::spawn_cron_task(
                sweep_pool.clone(),
                sweep_fleets.clone(),
                outer::cron::TICK_EVERY,
                outer::cron::WAKE_LEAD,
            );
            // Daily D1 backups (wave 3, feature #4): dump each active app's
            // databases to `outer/backups/{slug}/` and prune past retention.
            outer::d1_backup::spawn_backup_task(
                sweep_pool.clone(),
                sweep_store.clone(),
                sweep_fleets.clone(),
                sweep_secrets.clone(),
                outer::d1_backup::TICK_EVERY,
            );
            // Past-due grace (spec §14.2): day-5 reminders and the downgrade
            // at day 7, plus the downgrade-retention pass (day-23 warnings,
            // day-30 purges). A missed tick only delays mail and the
            // downgrade; the next tick catches up.
            let retention = outer::billing::RetentionDeps {
                store: sweep_store.clone(),
                git: sweep_git.clone(),
                sync: sweep_sync.clone(),
                fleets: sweep_fleets.clone(),
                deploys: sweep_deploys.clone(),
                rollback_locks: sweep_locks.clone(),
                delete_cfg: sweep_delete.clone(),
                noite: sweep_noite.clone(),
            };
            outer::billing::spawn_grace_sweep(
                sweep_billing.clone(),
                sweep_pool.clone(),
                sweep_email.clone(),
                sweep_egress.clone(),
                retention.clone(),
            );
            // Sleep, preview-expiry, keep-warm, log flush and prefix-cleanup
            // ticks (every minute) with the daily maintenance block:
            // retention prunes plus the inactivity sweep (spec §7.8:
            // reminders, expiry, restores, purges).
            sweep_fleets.spawn_sleep_sweep(
                sweep_pool.clone(),
                sweep_store.clone(),
                sweep_git.clone(),
                sweep_sync.clone(),
                sleep_every,
                outer::inactivity::SweepDeps {
                    sender: sweep_email.clone(),
                    issuer: sweep_issuer.clone(),
                    unsub_key: sweep_unsub.clone(),
                    retention: retention.clone(),
                    windows: sweep_windows,
                },
            );
            // Email alerts (wave 3, feature #2): error spikes are evaluated
            // from `error_issue` every five minutes; deploy failures and
            // quota thresholds notify inline at their trigger sites.
            outer::alerts::spawn_sweep(
                sweep_pool.clone(),
                sweep_email.clone(),
                sweep_issuer.clone(),
                sweep_unsub.clone(),
                std::time::Duration::from_secs(300),
            );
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
            // Hosted lifecycle policy (stack spec §4.5): one owner applies
            // pending plan/moderation/expiry/transfer/domain intents to
            // Noite. Inside the handoff-delayed writers so a release never
            // double-applies.
            outer::platform::policy::spawn(sweep_pool.clone(), sweep_noite.clone());
            // Migration Preserve stops: the CLI can only request one; this
            // process owns the fleet child and records the exit code that
            // certifies (or refuses) the source stop.
            outer::apps::export::agent::spawn(sweep_pool.clone(), sweep_fleets.clone());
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
            // kind per cooldown. Five minutes, like the owner alert sweep.
            outer::ops_alerts::spawn_ops_sweep(
                sweep_pool.clone(),
                sweep_ops_sync,
                sweep_email.clone(),
                sweep_ops_admins,
                sweep_ops_cfg,
                sweep_data_dir.clone(),
                std::time::Duration::from_secs(300),
            );
        });
    }
    // Request metrics (spec §13): owned by the proxy state, flushed to
    // SQLite every few seconds by the sweep below (and once more on
    // shutdown), pruned per plan by the same sweep. Runs from boot, handoff
    // or not: recording is a local SQLite write, never a double-acting
    // external effect.
    let metrics = outer::observe::metrics::MetricsAgg::new();
    let metrics_sweep = outer::observe::metrics::spawn_sweep(pool.clone(), metrics.clone());
    // The drain flag refuses new deploys from here on: the shutdown path
    // sets it on the first signal and waits out the in-flight ones before
    // stopping fleets, so a release handoff never kills an agent deploy.
    let drain = mcp.deploys.drain_handle();
    let access_key = outer::access::AccessKey::derive(&config.outer_secret);
    let age_key = outer::age::AgeKey::derive(&config.outer_secret);
    // Refresh the proof every few seconds; a failed refresh clears it at
    // once, so a hosted route never outlives the guard it trusts.
    let ingress_task = edge_ready.as_ref().map(|ingress| ingress.spawn());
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
        http::proxy::ProxyState::new(
            pool.clone(),
            fleets.clone(),
            rt.apps_domain.clone(),
            !config.is_local(),
            metrics.clone(),
        )
        .with_look_tokens(look_tokens)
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
    let shutdown_pool = pool.clone();
    let served = axum::serve(
        tokio::net::TcpListener::from_std(listener)?,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(drain_and_wait(shutdown_pool, drain))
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

    tracing::info!("shutting down: stopping fleets, then writing the final state snapshot");
    // The sweep may be mid-flush; aborting it is safe (its transaction
    // rolls back) and the drain below re-ships the same deltas.
    metrics_sweep.abort();
    if let Err(err) = metrics.flush(&pool).await {
        tracing::warn!(error = %err, "final metrics flush failed; counts stay in memory only");
    }
    purges.drain().await;
    // Persist the rings before they die with the fleets: the next boot
    // serves these lines from `app_log`. A failure still stops the fleets.
    if let Err(err) = outer::observe::logs::flush_all(&pool, &fleets).await {
        tracing::warn!(error = %format!("{err:#}"), "final log flush failed; unflushed lines are lost");
    }
    fleets.stop_all().await;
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
/// and waits for in-flight ones to finish, so a release handoff — or any
/// stop — never kills an agent deploy mid-flight. The second signal exits
/// at once; the next boot's `fail_interrupted` closes whatever is left.
async fn drain_and_wait(pool: sqlx::SqlitePool, drain: Option<Arc<std::sync::atomic::AtomicBool>>) {
    shutdown_signal().await;
    outer::handoff::drain_and_wait(&pool, drain, shutdown_signal()).await;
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
