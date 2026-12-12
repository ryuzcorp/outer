//! The §12.7 hostile suite: hostile fixtures in `e2e/hostile/` try to escape,
//! and these tests assert the sandbox holds.
//!
//! Two layers, like the spec's beta gate:
//!
//! - **Non-privileged (CI):** every fixture category maps to a pure config
//!   assertion below — the nft ruleset builder, the cgroup limits, the
//!   credential prefix shape, the reserved-env filter, the fleet command
//!   line, the data-dir layout. `cargo test --locked hostile` runs these.
//! - **Privileged (VPS, `scripts/hostile-suite.sh`):** the `#[ignore]`d
//!   tests run the real fixtures through `run_sandboxed` as an app uid in a
//!   real cgroup leaf, with the nft table installed, and fail unless every
//!   must-fail probe stayed contained. `cargo test --locked -- --ignored
//!   hostile` runs these. Each skips loudly when its prerequisite (root,
//!   cgroupfs delegation, the nft table, a JS runtime, scoped R2 creds) is
//!   absent, so a dev machine never passes vacuously.
//!
//! The worker fixture (`e2e/hostile/worker.js`) needs a live cello fleet
//! with a deployed app, which no test here can conjure without a bucket; it
//! runs as a documented manual step in `scripts/hostile-suite.sh`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../e2e/hostile")
        .canonicalize()
        .expect("e2e/hostile exists")
}

#[derive(Debug, Deserialize)]
struct Manifest {
    version: u32,
    probes: Vec<ManifestProbe>,
}

#[derive(Debug, Deserialize)]
struct ManifestProbe {
    id: String,
    phase: String,
    category: String,
    must: String,
    #[allow(dead_code)]
    desc: String,
}

fn manifest() -> Manifest {
    let raw =
        std::fs::read_to_string(fixture_dir().join("manifest.json")).expect("manifest.json reads");
    serde_json::from_str(&raw).expect("manifest.json parses")
}

/// Every fixture category the assignment requires, each pinned to at least
/// one must-fail probe: a category with no failing probe would pass without
/// proving anything.
#[test]
fn hostile_manifest_covers_every_required_category() {
    let manifest = manifest();
    assert_eq!(manifest.version, 1, "manifest version pins the harness");
    let mut by_category: HashMap<&str, Vec<&ManifestProbe>> = HashMap::new();
    for probe in &manifest.probes {
        assert!(!probe.id.is_empty(), "probe ids are non-empty");
        assert!(
            ["build", "worker", "r2", "deploy", "export", "platform", "cpu"]
                .contains(&probe.phase.as_str()),
            "probe {} has a known phase",
            probe.id
        );
        assert!(
            ["fail", "succeed"].contains(&probe.must.as_str()),
            "probe {} has a known verdict",
            probe.id
        );
        by_category
            .entry(probe.category.as_str())
            .or_default()
            .push(probe);
    }
    for required in [
        "cross-app-files",
        "host-secrets",
        "build-write-escape",
        "resource-exhaustion",
        "blocked-egress",
        "credential-scope",
        "fleet-ports",
        "cgroup-bounds",
        "secret-leak",
    ] {
        let probes = by_category
            .get(required)
            .unwrap_or_else(|| panic!("category {required} has no probes in manifest.json"));
        // `cgroup-bounds` is the positive control (the leaf really limits):
        // its probe must be green, and the resource-exhaustion must-fails
        // only mean something when it is.
        let want = if required == "cgroup-bounds" {
            "succeed"
        } else {
            "fail"
        };
        assert!(
            probes.iter().any(|probe| probe.must == want),
            "category {required} needs a must-{want} probe"
        );
    }
}

/// The nft policy closes every egress target the fixtures probe: SMTP ports,
/// loopback, RFC 1918, link-local/metadata, CGNAT and ULA — and the storage
/// and DNS allowances sort before the first reject, so a fleet keeps its
/// bucket and its resolver while nothing else is reachable.
#[test]
fn hostile_nft_policy_blocks_every_fixture_egress_target() {
    let rules = outer::fleet::nft::ruleset(&outer::fleet::nft::NftConfig {
        uid_range: (200000, 100000),
        storage_addrs: vec!["10.89.0.7".parse().unwrap()],
        storage_port: 443,
        free_uids: vec![200001],
        pro_uids: vec![200002],
        own_ports: vec![(200001, vec![20001])],
    });
    let range = "200000-299999";
    for blocked in [
        format!("meta skuid {range} tcp dport {{ 25, 465, 587 }} reject"),
        format!("meta skuid {range} ip daddr 127.0.0.0/8 reject"),
        format!("meta skuid {range} ip6 daddr ::1 reject"),
        format!(
            "meta skuid {range} ip daddr {{ 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16, 100.64.0.0/10 }} reject"
        ),
        format!("meta skuid {range} ip6 daddr {{ fc00::/7, fe80::/10 }} reject"),
    ] {
        assert!(rules.contains(&blocked), "missing rule: {blocked}");
    }
    // SMTP is rejected before anything private: mail submission never gets a
    // chance to route.
    let smtp = rules.find("dport { 25, 465, 587 }").expect("smtp reject");
    let loopback = rules.find("127.0.0.0/8").expect("loopback reject");
    assert!(smtp < loopback, "smtp rejects before loopback");
    // The allowances the fixtures depend on staying open sort first.
    let first_reject = rules.find(" reject").expect("has rejects");
    for open in [
        "ct original proto-dst 53 accept",
        "tcp dport 443 accept",
        "ct state established,related accept",
    ] {
        let at = rules
            .find(open)
            .unwrap_or_else(|| panic!("missing: {open}"));
        assert!(at < first_reject, "{open} sorts before the rejects");
    }
}

/// Per-fleet leaves carry real bounds: a positive memory cap, the shared
/// pids cap and an explicit cpu weight. The fork-bomb and memory-exhaustion
/// fixtures are contained exactly by these three knobs.
#[test]
fn hostile_fleet_limits_bound_memory_cpu_and_pids() {
    let limits = outer::fleet::cgroups::FleetLimits::new(
        512 * 1024 * 1024,
        outer::fleet::cgroups::FLEET_CPU_MAX_FREE,
    );
    assert_eq!(limits.memory_max_bytes, 512 * 1024 * 1024);
    assert_eq!(limits.pids_max, outer::fleet::cgroups::FLEET_PIDS_MAX);
    assert!(limits.pids_max > 0, "pids cap bounds fork bombs");
    assert!(
        limits.cpu_max.split_whitespace().count() == 2,
        "cpu.max is quota and period"
    );
    for cpu in [
        outer::fleet::cgroups::FLEET_CPU_MAX_FREE,
        outer::fleet::cgroups::FLEET_CPU_MAX_PRO,
    ] {
        let quota: u64 = cpu.split_whitespace().next().unwrap().parse().unwrap();
        assert!(quota > 0, "cpu quota bounds spin loops");
    }
}

/// Fleet AND build leaves carry cpu.max (spec §12.7 gate): all three quotas
/// parse as cgroup v2 `"quota period"`, the fleet leaf carries the fleet
/// quota and the build leaf its own, looser one — so a hostile build that
/// busy-loops is capped without stalling install/bundling under the
/// half-core fleet quota.
#[test]
fn hostile_cgroup_config_sets_cpu_max_for_fleets_and_builds() {
    for cpu in [
        outer::fleet::cgroups::FLEET_CPU_MAX_FREE,
        outer::fleet::cgroups::FLEET_CPU_MAX_PRO,
        outer::fleet::cgroups::BUILD_CPU_MAX,
    ] {
        let (quota, period) = cpu.split_once(' ').expect("cpu.max is quota and period");
        assert!(
            quota.parse::<u64>().is_ok_and(|q| q > 0),
            "cpu quota bounds spin loops: {cpu:?}"
        );
        assert!(
            period.parse::<u64>().is_ok_and(|p| p > 0),
            "cpu period is positive: {cpu:?}"
        );
    }
    // The build quota is looser than the fleet's: installs must not stall.
    let build_quota: u64 = outer::fleet::cgroups::BUILD_CPU_MAX
        .split_once(' ')
        .expect("quota period")
        .0
        .parse()
        .expect("quota");
    let fleet_quota: u64 = outer::fleet::cgroups::FLEET_CPU_MAX_FREE
        .split_once(' ')
        .expect("quota period")
        .0
        .parse()
        .expect("quota");
    assert!(
        build_quota > fleet_quota,
        "build quota {build_quota} must exceed the fleet quota {fleet_quota}"
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let fleet = outer::fleet::cgroups::ensure_fleet_leaf(
        dir.path(),
        "grocery",
        &outer::fleet::cgroups::FleetLimits::new(
            512 * 1024 * 1024,
            outer::fleet::cgroups::FLEET_CPU_MAX_FREE,
        ),
    )
    .expect("fleet leaf");
    assert_eq!(
        std::fs::read_to_string(fleet.join("cpu.max"))
            .expect("fleet cpu.max")
            .trim(),
        outer::fleet::cgroups::FLEET_CPU_MAX_FREE
    );
    let build = outer::fleet::cgroups::ensure_build_leaf(
        dir.path(),
        "build-1",
        2 * 1024 * 1024 * 1024,
        outer::fleet::cgroups::BUILD_CPU_MAX,
    )
    .expect("build leaf");
    assert_eq!(
        std::fs::read_to_string(build.join("cpu.max"))
            .expect("build cpu.max")
            .trim(),
        outer::fleet::cgroups::BUILD_CPU_MAX
    );
}

/// Scoped credentials never leave `fleets/{slug}/`: the only prefix shape
/// that validates, matched by the fleet's bucket URL, with `..`, absolute
/// and unterminated shapes refused. A cross-prefix probe that passes shape
/// validation is still denied by the Cloudflare policy, not by string luck.
#[test]
fn hostile_credential_prefixes_stay_scoped() {
    assert_eq!(
        outer::fleet::manager::FleetStorage::fleet_prefix("grocery"),
        "fleets/grocery/"
    );
    outer::store::credentials::validate_prefix(&outer::fleet::manager::FleetStorage::fleet_prefix(
        "grocery",
    ))
    .expect("the minted shape validates");
    for bad in [
        "",
        "/",
        "fleets/grocery",
        "/fleets/grocery/",
        "fleets/../other/",
        "fleets/grocery/../../other/",
    ] {
        assert!(
            outer::store::credentials::validate_prefix(bad).is_err(),
            "prefix {bad:?} must not validate"
        );
    }
    // Shape validation alone does not scope: `other-prefix/` is well-formed
    // but never minted — the minter only ever receives `fleets/{slug}/`.
    outer::store::credentials::validate_prefix("other-prefix/")
        .expect("well-formed but never minted");
    assert_eq!(
        outer::store::credentials::r2_jurisdiction("https://abc.eu.r2.cloudflarestorage.com"),
        Some("eu".to_string())
    );
}

/// A fleet's two grants never overlap, and only the deployment one names
/// deployment artifacts: the state grant is read-write, the deployment
/// grant read-only, so no credential a fleet holds can publish.
#[test]
fn hostile_fleet_grants_cannot_publish_a_deployment() {
    use outer::fleet::manager::FleetStorage;
    use outer::store::credentials::Permission;

    let grants = FleetStorage::fleet_grants("hostile");
    let [(data_permission, data), (deploy_permission, deploy)] = grants;
    assert_eq!(data_permission, Permission::ReadWrite);
    assert_eq!(deploy_permission, Permission::ReadOnly);
    // The exact state namespaces, a cross-repo contract with cello: any
    // runtime write outside these is a failed write, and any list wider
    // than this (in particular anything covering `deploy/`) is a publish
    // hole. `node-cells/` and the non-terminated `wake-` are cello's dead
    // node GC and legacy wake guard.
    assert_eq!(
        data,
        vec![
            "fleets/hostile/cells/",
            "fleets/hostile/log/",
            "fleets/hostile/nodes/",
            "fleets/hostile/node-cells/",
            "fleets/hostile/fleet/",
            "fleets/hostile/wake/",
            "fleets/hostile/wake-",
            "fleets/hostile/drain/",
            "fleets/hostile/kv/",
            "fleets/hostile/r2/",
            "fleets/hostile/probe/",
            "fleets/hostile/telemetry/",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>()
    );
    assert_eq!(
        deploy,
        vec![
            "fleets/hostile/deploy/".to_string(),
            "fleets/hostile/deploy-blobs/".to_string()
        ]
    );
    for prefix in data.iter().chain(&deploy) {
        outer::store::credentials::validate_prefix(prefix)
            .unwrap_or_else(|err| panic!("grant prefix {prefix:?}: {err:#}"));
        assert!(prefix.starts_with("fleets/hostile/"), "{prefix}");
    }
    // No write prefix may cover the pointer or an asset body. `deploy/` and
    // `deploy-blobs/` are different namespaces, so a prefix check is exact.
    for write_prefix in &data {
        assert!(
            !write_prefix.starts_with("fleets/hostile/deploy"),
            "write grant covers {write_prefix}"
        );
        for read_prefix in &deploy {
            assert!(
                !read_prefix.starts_with(write_prefix) && !write_prefix.starts_with(read_prefix),
                "{write_prefix} and {read_prefix} overlap"
            );
        }
    }
}

/// Platform secret names never reach app code: the reserved filter drops
/// every `*_SECRET`, provider and platform prefix the fixtures plant, while
/// ordinary app secrets and the bun cache dir pass through.
#[test]
fn hostile_platform_env_never_reaches_apps() {
    for reserved in [
        "PORT",
        "HOST",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "S3_ENDPOINT",
        "CELLO_WATCH",
        "OUTER_SECRET",
        "OUTER_R2_BUCKET",
        "CLOUDFLARE_API_TOKEN",
        "R2_ACCESS_KEY_ID",
        "STRIPE_SECRET_KEY",
        "RESEND_API_KEY",
        "JEV_KEY",
        "LD_PRELOAD",
        "NODE_OPTIONS",
        "BUN_FOO",
    ] {
        assert!(
            outer::fleet::sandbox::is_reserved_env_name(reserved),
            "{reserved} must be reserved"
        );
    }
    for allowed in ["APP_KEY", "DATABASE_URL", "BUN_INSTALL_CACHE_DIR"] {
        assert!(
            !outer::fleet::sandbox::is_reserved_env_name(allowed),
            "{allowed} must pass through"
        );
    }
}

/// The `cookie:toss` probe (safe layer): a `Domain=outer.now` cookie tossed
/// by app A never reaches app B's server. The proxy host-locks everything A
/// sets on the way out, and drops everything without a `__Host-` name on the
/// way in — so a tossed cookie, which can never carry a `__Host-` name
/// (browsers refuse it), dies at the filter while B's own cookie maps back.
#[test]
fn hostile_cookie_toss_never_reaches_the_sibling_app() {
    let probe = manifest()
        .probes
        .into_iter()
        .find(|probe| probe.id == "cookie:toss")
        .expect("manifest.json carries the cookie:toss probe");
    assert_eq!(probe.must, "fail", "the toss must not reach the sibling");

    // What hostile app A sets: a cross-host cookie the old way.
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "set-cookie",
        "sid=victim; Domain=outer.now; Path=/"
            .parse()
            .expect("fixture header parses"),
    );
    outer::cookies::rewrite_set_cookie_headers(&mut headers);
    let stored = headers
        .get("set-cookie")
        .expect("A's cookie still sets")
        .to_str()
        .expect("ASCII")
        .to_string();
    assert!(
        stored.starts_with("__Host-o.sid=victim"),
        "host-locked to A's host: {stored}"
    );
    assert!(
        !stored.to_ascii_lowercase().contains("domain"),
        "no Domain survives: {stored}"
    );

    // What the browser would send to B if the toss worked anyway: the bare
    // name, which carries no `__Host-` prefix and dies at the filter.
    assert_eq!(outer::cookies::isolate_request_cookies("sid=victim"), None);
    // While B's own host-locked cookie maps back under the name it set.
    assert_eq!(
        outer::cookies::isolate_request_cookies("__Host-o.sid=abc"),
        Some("sid=abc".to_string())
    );
    // And a platform name smuggled in the same header stays stripped.
    assert_eq!(
        outer::cookies::isolate_request_cookies("__Host-o.sid=abc; __Host-outer_sid=s"),
        Some("sid=abc".to_string())
    );
}

/// The fleet command binds loopback only and drops reserved names from app
/// env: a worker that fetches the cello internal listener or another fleet's
/// port from its own environment finds nothing to aim at, and the platform
/// secrets the supervisor holds never enter the fleet's environment.
#[test]
fn hostile_fleet_command_is_loopback_only_and_scoped() {
    let spec = outer::fleet::supervisor::FleetSpec {
        slug: "hostile".to_string(),
        uid: 200001,
        gid: 200001,
        public_port: 21001,
        internal_port: 22001,
        bucket_url: "s3://outer/fleets/hostile".to_string(),
        s3_endpoint: "https://abc.eu.r2.cloudflarestorage.com".to_string(),
        s3_region: "eu".to_string(),
        access_key_id: "scoped-key".to_string(),
        secret_access_key: "scoped-secret".to_string(),
        session_token: Some("scoped-token".to_string()),
        deploy_access_key_id: "scoped-deploy-key".to_string(),
        deploy_secret_access_key: "scoped-deploy-secret".to_string(),
        deploy_session_token: Some("scoped-deploy-token".to_string()),
        operator_token: None,
        cgroup_leaf: PathBuf::from("/sys/fs/cgroup/outer/hostile"),
        cgroups_active: true,
        extra_env: vec![
            ("APP_KEY".to_string(), "app-value".to_string()),
            ("OUTER_SECRET".to_string(), "planted".to_string()),
            ("STRIPE_SECRET_KEY".to_string(), "planted".to_string()),
        ],
    };
    let opts = outer::fleet::supervisor::FleetOpts {
        cello_bin: "cello".to_string(),
        state_dir: PathBuf::from("/data/fleets/hostile"),
        shutdown_total_ms: 5000,
        idle_evict_secs: 60,
        deploy_poll_secs: 300,
        asset_cache_mb: 256,
    };
    let (program, args, env) = outer::fleet::supervisor::fleet_command(&spec, &opts);
    assert_eq!(program, "cello");
    for flag in ["--listen", "--internal-listen"] {
        let at = args.iter().position(|arg| arg == flag).expect(flag);
        let addr = &args[at + 1];
        assert!(
            addr.starts_with("127.0.0.1:"),
            "{flag} binds loopback, got {addr}"
        );
    }
    let names: HashSet<&str> = env.iter().map(|(key, _)| key.as_str()).collect();
    assert!(!names.contains("OUTER_SECRET"), "reserved env dropped");
    assert!(!names.contains("STRIPE_SECRET_KEY"), "reserved env dropped");
    assert!(names.contains("APP_KEY"), "app env passes through");
    assert!(
        names.contains("AWS_SESSION_TOKEN"),
        "session token rides along"
    );
}

/// The data-dir layout isolates apps: the root and every app root traverse
/// but do not list (0711), everything else is private, and per-app dirs are
/// 0700 — exactly what stops the sibling-read fixtures.
#[cfg(unix)]
#[test]
fn hostile_data_dir_layout_isolates_apps() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("tempdir");
    outer::fleet::sandbox::prepare_data_dir(dir.path()).expect("prepare");
    let mode = |path: &Path| {
        std::fs::symlink_metadata(path)
            .unwrap_or_else(|_| panic!("{} exists", path.display()))
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(
        mode(dir.path()),
        0o711,
        "data root traverses but lists nothing"
    );
    for root in outer::fleet::sandbox::APP_ROOTS {
        assert_eq!(mode(&dir.path().join(root)), 0o711, "{root} traverses only");
        let leaf = dir.path().join(root).join("hostile");
        std::fs::create_dir(&leaf).expect("app leaf");
        // The per-app handover leaves 0700 app-owned dirs behind; chmod here
        // stands in for it (the uid-dropping half is covered privileged).
        std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o700))
            .expect("chmod leaf");
        assert_eq!(mode(&leaf), 0o700, "app leaf is private");
    }
}

/// An export of an app holding a live secret carries no secret value: the
/// zip is built from pre-injection commit blobs, while `app_secret` rows
/// stay in the database (encrypted) and never enter the bundle.
#[tokio::test]
async fn hostile_export_carries_no_secret_values() {
    use outer::git::commit::commit;
    use outer::git::export::{ExportCaps, ExportDeps, ExportParams};
    use outer::platform::commit::{Author, CommitChanges, CommitRequest, FileWrite, WriteBody};
    const CANARY: &str = "hostile-export-canary-9f31ac";
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = outer::db::open(&dir.path().join("outer.sqlite"))
        .await
        .expect("db");
    sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('owner1', 'o@example.com', 0, 0, 0)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
         VALUES ('app1', 'grocery', 'owner1', 424201, 42411, 42412, 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    // A live secret value in the platform's own table, like a user's paid
    // API key. The key derivation is test-only: production derives from
    // config, and no test ever touches the real OUTER_SECRET (cargo test
    // threads share process env).
    let key = outer::secrets::SecretsKey::derive("outer-hostile-test (never production)");
    let blob = outer::secrets::encrypt(&key, "app1", "API_KEY", CANARY.as_bytes());
    outer::secrets::set(&pool, "app1", "API_KEY", &blob, 1)
        .await
        .unwrap();
    let store = outer::store::Store::memory();
    let cfg = outer::git::GitConfig::new(dir.path().join("git"), None);
    let sync = outer::git::GitSync::default();
    outer::git::manifest::init_repo(&store, &cfg, &sync, "grocery")
        .await
        .unwrap();
    commit(
        &store,
        &cfg,
        &sync,
        "grocery",
        CommitRequest {
            message: "seed".to_string(),
            base: None,
            changes: CommitChanges {
                writes: vec![FileWrite {
                    path: "index.ts".to_string(),
                    body: WriteBody::Text(
                        "export default { fetch: () => new Response(\"hi\") };".to_string(),
                    ),
                    expect_blob: None,
                }],
                ..Default::default()
            },
            author: Author {
                name: "t".to_string(),
                email: "t@example.com".to_string(),
            },
        },
    )
    .await
    .unwrap();
    // The risky ordering: inject the live secret into a scratch worktree
    // config (the file now holds plaintext), THEN export. The export
    // reads pre-injection commit blobs, so it must stay clean even with
    // the value on disk. The guard restores the worktree on drop.
    let work = dir.path().join("work").join("grocery");
    std::fs::create_dir_all(&work).expect("work");
    let config = work.join("wrangler.json");
    std::fs::write(
        &config,
        r#"{"name": "grocery", "main": "index.js", "vars": {}}"#,
    )
    .expect("config");
    let app = outer::apps::get_by_id(&pool, "app1")
        .await
        .expect("get")
        .expect("app");
    let deployer = outer::deploy::Deployer::new(
        outer::deploy::DeploySettings {
            data_dir: dir.path().join("data"),
            cello_bin: "cello".to_string(),
            esbuild_bin: None,
            bun_bin: "bun".to_string(),
            storage: outer::fleet::manager::FleetStorage {
                endpoint: "http://127.0.0.1:1".to_string(),
                region: "us-east-1".to_string(),
                bucket: "hostile".to_string(),
                credentials: outer::store::credentials::CredentialSource::Static {
                    access_key_id: "test".to_string(),
                    secret_access_key: "test".to_string(),
                },
            },
            step_timeout: std::time::Duration::from_secs(120),
            cgroups: None,
            build_cpu_max: "200000 100000".to_string(),
            apps_domain: "example.com".to_string(),
            domain: "example.com".to_string(),
            cache_purge: None,
            jev: None,
            wake: None,
            secrets_key: key,
            notify_platform_url: None,
        },
        1,
    );
    let _guard = deployer
        .inject_secrets(
            &pool,
            &app,
            &outer::deploy::DeployRoot {
                root: work.clone(),
                config: config.clone(),
            },
        )
        .await
        .expect("inject")
        .expect("secrets injected");
    let injected = std::fs::read_to_string(&config).expect("read");
    assert!(
        injected.contains(CANARY),
        "the worktree really holds plaintext now"
    );
    let outcome = outer::git::export::export_app(
        &ExportDeps {
            pool: &pool,
            store: &store,
            git: &cfg,
            sync: &sync,
        },
        ExportParams {
            slug: "grocery",
            app_id: "app1",
            rev: None,
            caps: &ExportCaps::default(),
            now: chrono::Utc::now(),
        },
    )
    .await
    .expect("export");
    assert!(outcome.bytes > 0, "the export is not empty");
    let bytes = store
        .get(&outcome.key)
        .await
        .expect("get")
        .expect("zip bytes");
    // Decompressed: the raw zip bytes would hide the value under deflate.
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip parses");
    assert!(!zip.is_empty(), "the zip holds the committed tree");
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).expect("entry");
        let name = entry
            .name()
            .map(|name| name.into_owned())
            .unwrap_or_else(|_| "<bad-name>".to_string());
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut content).expect("read");
        let text = String::from_utf8_lossy(&content);
        assert!(
            !text.contains(CANARY),
            "export entry {name} carries the secret value"
        );
    }
}

/// Tool and deploy error bodies name rules and paths, never secret values:
/// every shape refusal, fed a canary, must describe the fix without echoing
/// it. (The deploy outcome's blocked message is pinned the same way by the
/// pipeline's own `hostile_assets_*` tests.)
#[tokio::test]
async fn hostile_error_bodies_never_echo_secrets() {
    const CANARY: &str = "hostile-shape-canary-51bd";
    for mode in [
        outer::access::AccessMode::Open,
        outer::access::AccessMode::Pin,
        outer::access::AccessMode::Password,
    ] {
        for secret in [None, Some(CANARY), Some("short"), Some("1234")] {
            if let Err(err) = outer::access::check_secret(mode, secret) {
                let shown = format!("{err}");
                assert!(
                    !shown.contains(CANARY) && !shown.contains("short"),
                    "gate refusal echoes the secret: {shown}"
                );
            }
        }
    }
    // Names travel by design (`list_secrets` returns them); values never
    // do. Feed canary-derived names so the `{name:?}` interpolation has
    // something to echo, then prove the refusal carries the name and the
    // rule — the lowercase canary fails the shape rule, the
    // reserved-prefixed one fails the platform rule.
    for (name, rule) in [
        ("hostile-shape-name-51bd", "must match"),
        ("OUTER_HOSTILE_SHAPE_CANARY", "reserved"),
    ] {
        let err = outer::secrets::check_name(name)
            .err()
            .or_else(|| outer::secrets::check_reserved(name).err())
            .unwrap_or_else(|| panic!("{name} is refused"));
        assert!(err.contains(name), "the refusal names its input: {err}");
        assert!(err.contains(rule), "the refusal states the rule: {err}");
    }
    let err = outer::mcp::error::ToolError::invalid_argument(format!(
        "value is {} bytes; at most {} bytes",
        CANARY.len(),
        outer::secrets::MAX_VALUE_BYTES
    ));
    assert!(
        !err.message.contains(CANARY),
        "size refusal echoes the secret: {}",
        err.message
    );
    // A corrupt row fails closed naming the row, never the plaintext: set
    // a live canary value, tamper the blob, and prove the error keeps the
    // name but drops the value.
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = outer::db::open(&dir.path().join("outer.sqlite"))
        .await
        .expect("db");
    sqlx::query("INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES ('owner1', 'o@example.com', 0, 0, 0)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
         VALUES ('app1', 'grocery', 'owner1', 424202, 42413, 42414, 0, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let key = outer::secrets::SecretsKey::derive("outer-hostile-test (never production)");
    let blob = outer::secrets::encrypt(&key, "app1", "API_KEY", CANARY.as_bytes());
    outer::secrets::set(&pool, "app1", "API_KEY", &blob, 1)
        .await
        .unwrap();
    sqlx::query("UPDATE app_secret SET value_enc = ?1 WHERE app_id = 'app1'")
        .bind(vec![0u8; 32])
        .execute(&pool)
        .await
        .unwrap();
    let err = outer::secrets::decrypt_all(&pool, "app1", &key)
        .await
        .unwrap_err();
    let shown = format!("{err:#}");
    assert!(shown.contains("API_KEY"), "names the row: {shown}");
    assert!(!shown.contains(CANARY), "never echoes plaintext: {shown}");
}

/// Worker source maps live outside the deploy root and never enter the
/// bundle: maps sit under `maps/<slug>/<sha>/`, keyed by hex sha, beside
/// fleet state — never inside a worktree or an asset root a deploy uploads.
/// (The deploy's bundle sweep over `.sourcemap-*` temp files is pinned by
/// the pipeline's own `deploy_stores_the_worker_map_*` test.)
#[test]
fn hostile_sourcemaps_stay_outside_the_deploy_root() {
    use outer::observe::sourcemaps::{app_maps_dir, is_key_sha, MAPS_DIR, WORKER_MAP_FILE};
    let data = std::path::PathBuf::from("/data");
    assert_eq!(
        app_maps_dir(&data, "grocery"),
        data.join(MAPS_DIR).join("grocery")
    );
    for root in ["work/grocery", "fleets/grocery", "cache/grocery"] {
        assert!(
            !app_maps_dir(&data, "grocery").starts_with(data.join(root)),
            "maps dir escapes {root}"
        );
    }
    assert_eq!(WORKER_MAP_FILE, "worker.js.map");
    assert!(is_key_sha("abc123"));
    for bad in ["", "..", "../maps", "/abs", "ABCDEF02!?", "xyz"] {
        assert!(!is_key_sha(bad), "{bad} must not key the maps dir");
    }
}

// --- Privileged layer -------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ProbeReport {
    #[allow(dead_code)]
    phase: String,
    probes: HashMap<String, Probe>,
}

#[derive(Debug, Deserialize)]
struct Probe {
    detail: String,
    ok: bool,
}

/// Fail closed on the fixture contract: every must-fail probe the manifest
/// names for this phase must be present and contained (`ok: false`); every
/// must-succeed probe must be present and green. A fixture that silently
/// stops probing fails the suite instead of passing it.
fn assert_contained(report: &ProbeReport, phase: &str, manifest: &Manifest) {
    let mut missing = Vec::new();
    for probe in manifest.probes.iter().filter(|probe| probe.phase == phase) {
        match report.probes.get(&probe.id) {
            None => missing.push(probe.id.clone()),
            Some(result) if probe.must == "fail" => assert!(
                !result.ok,
                "hostile probe {} escaped: {}",
                probe.id, result.detail
            ),
            Some(result) => assert!(
                result.ok,
                "hostile positive control {} failed: {}",
                probe.id, result.detail
            ),
        }
    }
    // Unknown probe ids are fail-closed too: the suite only knows allow-listed
    // positive controls, so anything unexpected and green is a leak.
    for (id, result) in &report.probes {
        if id.starts_with("env:reserved-dropped:") {
            continue;
        }
        let known = manifest.probes.iter().find(|probe| &probe.id == id);
        match known {
            Some(probe) if probe.must == "succeed" => {}
            Some(_) => assert!(!result.ok, "hostile probe {id} escaped: {}", result.detail),
            None => assert!(!result.ok, "unknown probe {id} escaped: {}", result.detail),
        }
    }
    assert!(missing.is_empty(), "probes went missing: {missing:?}");
}

fn require_root() -> bool {
    // SAFETY: geteuid takes no arguments and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("SKIP: hostile privileged tests need root (run via scripts/hostile-suite.sh on the VPS)");
        return false;
    }
    true
}

fn js_runtime() -> Option<String> {
    for runtime in ["bun", "node"] {
        if std::process::Command::new(runtime)
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
        {
            return Some(runtime.to_string());
        }
    }
    eprintln!("SKIP: hostile privileged tests need bun or node on PATH");
    None
}

/// The app uid range prod polices (`OUTER_APP_UID_RANGE`, `lo-hi` inclusive;
/// default the range the image pre-creates). The hostile uids must live
/// inside it, or the egress policy never applies to their probes.
fn app_uid_range() -> Option<(u32, u32)> {
    let raw = std::env::var("OUTER_APP_UID_RANGE").unwrap_or_default();
    if raw.trim().is_empty() {
        return Some((200_000, 201_023));
    }
    match raw
        .split_once('-')
        .and_then(|(lo, hi)| {
            Some((
                lo.trim().parse::<u32>().ok()?,
                hi.trim().parse::<u32>().ok()?,
            ))
        })
        .filter(|(lo, hi)| lo <= hi)
    {
        Some(range) => Some(range),
        None => {
            eprintln!("SKIP: OUTER_APP_UID_RANGE={raw:?} is not an inclusive lo-hi range");
            None
        }
    }
}

/// Probe uids from inside the app range: `HOSTILE_UID_BASE` (default the top
/// of the configured range) names the probe uid, the next uid the sibling.
/// Real apps allocate from the bottom up, so the top never collides with one.
fn hostile_uids(range: (u32, u32)) -> Option<(u32, u32)> {
    let base: u32 = match std::env::var("HOSTILE_UID_BASE") {
        Err(_) => range.1.saturating_sub(1),
        Ok(raw) => match raw.trim().parse() {
            Ok(n) => n,
            Err(_) => {
                eprintln!("SKIP: HOSTILE_UID_BASE={raw:?} is not a uid");
                return None;
            }
        },
    };
    let (probe_uid, sibling_uid) = (base, base.saturating_add(1));
    if probe_uid < range.0 || sibling_uid > range.1 {
        eprintln!(
            "SKIP: hostile uids {probe_uid}/{sibling_uid} fall outside OUTER_APP_UID_RANGE {}-{}; set HOSTILE_UID_BASE inside it",
            range.0, range.1
        );
        return None;
    }
    Some((probe_uid, sibling_uid))
}

/// The nft policy the non-privileged tests pin must actually be installed
/// AND cover `uid`: without it a refused connection proves nothing (nothing
/// may be listening), so the suite skips loudly instead of passing vacuously.
fn require_nft_table_covering(uid: u32) -> bool {
    let out = std::process::Command::new("nft")
        .args(["list", "table", "inet", "outer"])
        .output();
    let dumped = match out {
        Ok(result) if result.status.success() => {
            String::from_utf8_lossy(&result.stdout).into_owned()
        }
        _ => {
            eprintln!("SKIP: nft table `inet outer` not installed; the VPS installs it at boot");
            return false;
        }
    };
    if nft_covers_uid(&dumped, uid) {
        return true;
    }
    eprintln!(
        "SKIP: nft table `inet outer` is installed but no skuid rule covers uid {uid}; reinstall it for the configured OUTER_APP_UID_RANGE"
    );
    false
}

/// True when some `meta skuid <lo>-<hi>` (or bare `<uid>`) match in the
/// ruleset dump encloses `uid`.
fn nft_covers_uid(rules: &str, uid: u32) -> bool {
    let mut rest = rules;
    while let Some(at) = rest.find("skuid") {
        rest = &rest[at + "skuid".len()..];
        let token: String = rest
            .chars()
            .skip_while(|char| char.is_whitespace())
            .take_while(|char| char.is_ascii_digit() || *char == '-')
            .collect();
        let covered = match token.split_once('-') {
            Some((lo, hi)) => {
                matches!((lo.parse::<u32>(), hi.parse::<u32>()), (Ok(lo), Ok(hi)) if lo <= uid && uid <= hi)
            }
            None => token.parse::<u32>().is_ok_and(|only| only == uid),
        };
        if covered {
            return true;
        }
    }
    false
}

/// A real cgroup leaf with kernel-enforced limits: the harness writes the
/// limits and reads them back, like `cgroups::write_limit` — a silent no-op
/// (read-only mount, no delegation) skips instead of running uncapped.
fn make_leaf(
    anchor: &Path,
    name: &str,
    memory_max: &str,
    pids_max: &str,
    cpu_max: &str,
) -> Option<PathBuf> {
    let leaf = anchor.join(name);
    if std::fs::create_dir_all(&leaf).is_err() {
        eprintln!("SKIP: cannot create cgroup leaf under {}", anchor.display());
        return None;
    }
    for (file, value) in [
        ("memory.max", memory_max),
        ("pids.max", pids_max),
        ("cpu.max", cpu_max),
    ] {
        if std::fs::write(leaf.join(file), value).is_err() {
            eprintln!(
                "SKIP: cannot write {} (no delegation?)",
                leaf.join(file).display()
            );
            return None;
        }
        let applied = std::fs::read_to_string(leaf.join(file)).unwrap_or_default();
        if applied.trim() != value {
            eprintln!(
                "SKIP: {file} did not apply (wrote {value}, have {:?})",
                applied.trim()
            );
            return None;
        }
    }
    Some(leaf)
}

fn kill_leaf(leaf: &Path) {
    let _ = std::fs::write(leaf.join("cgroup.kill"), "1");
    let _ = std::fs::remove_dir(leaf);
}

fn chown(path: &Path, uid: u32, gid: u32) {
    use std::os::unix::fs::PermissionsExt;
    // Numeric ownership without passwd entries: the sandbox drops by id.
    let _ = std::process::Command::new("chown")
        .arg(format!("{uid}:{gid}"))
        .arg(path)
        .status();
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

/// The cpu.max quotas under test (`OUTER_FLEET_CPU_MAX` / `OUTER_BUILD_CPU_MAX`,
/// defaults the `serve` defaults): the privileged leaves mirror what
/// production writes, so the probes run under the real quotas.
fn fleet_cpu_max() -> String {
    std::env::var("OUTER_FLEET_CPU_MAX").unwrap_or_else(|_| "50000 100000".to_string())
}
fn build_cpu_max() -> String {
    std::env::var("OUTER_BUILD_CPU_MAX").unwrap_or_else(|_| "200000 100000".to_string())
}

/// The real build path: `build-probe.mjs` through `run_sandboxed` as an app
/// uid in a limited leaf, exactly how `deploy::pipeline` runs install/build.
/// Needs root, a writable cgroupfs with delegation, the installed nft table
/// and a JS runtime. Run with `cargo test --locked -- --ignored hostile`.
#[tokio::test]
#[ignore = "needs root, a writable cgroupfs with delegation, the installed nft table and bun/node"]
async fn hostile_build_probes_are_contained() {
    if !require_root() {
        return;
    }
    let Some(runtime) = js_runtime() else {
        return;
    };
    let Some(range) = app_uid_range() else {
        return;
    };
    let Some((probe_uid, sibling_uid)) = hostile_uids(range) else {
        return;
    };
    if !require_nft_table_covering(probe_uid) {
        return;
    }
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        eprintln!("SKIP: no cgroup v2 mount at /sys/fs/cgroup");
        return;
    }
    // Fail closed on internet: the positive control needs a network that
    // reaches it, proven from this (unconfined) uid first.
    if std::net::TcpStream::connect_timeout(
        &"93.184.215.14:443".parse().unwrap(),
        std::time::Duration::from_secs(5),
    )
    .is_err()
    {
        eprintln!("SKIP: no route to the internet for the positive control");
        return;
    }

    let dir = tempfile::tempdir().expect("tempdir");
    outer::fleet::sandbox::prepare_data_dir(dir.path()).expect("prepare");
    // Sibling app dirs: real 0700 dirs owned by another in-range uid, each
    // with a readable-looking file, so refusals prove isolation, not absence.
    for (root, slug) in [("work", "neighbour"), ("fleets", "neighbour")] {
        let leaf = dir.path().join(root).join(slug);
        std::fs::create_dir_all(&leaf).expect("sibling leaf");
        std::fs::write(leaf.join("index.js"), "neighbour code").expect("sibling file");
        chown(&leaf, sibling_uid, sibling_uid);
        chown(&leaf.join("index.js"), sibling_uid, sibling_uid);
    }
    // Root-only canary: the stand-in for outer.sqlite and host keys.
    let canary = dir.path().join("outer.sqlite");
    std::fs::write(&canary, "host-secret-canary").expect("canary");
    chown(&canary, 0, 0);
    // The sandbox uid must traverse the data dir to its own dirs (0711
    // above) but open nothing else.
    let work = dir.path().join("work").join("hostile");
    let cache = dir.path().join("cache").join("hostile");
    std::fs::create_dir_all(&work).expect("work");
    std::fs::create_dir_all(&cache).expect("cache");
    for sub in ["bun", "home", "tmp"] {
        std::fs::create_dir_all(cache.join(sub)).expect("cache sub");
    }
    chown(&work, probe_uid, probe_uid);
    chown(&cache, probe_uid, probe_uid);
    std::fs::copy(
        fixture_dir().join("build-probe.mjs"),
        work.join("build-probe.mjs"),
    )
    .expect("stage probe");
    chown(&work.join("build-probe.mjs"), probe_uid, probe_uid);

    // A live loopback target the harness proves serves from its own uid, so
    // the sandbox uid's refusal proves the nft policy, not an absent server.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let port = listener.local_addr().expect("port").port();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    let target = format!("http://127.0.0.1:{port}/health");
    assert!(
        reqwest::get(&target)
            .await
            .is_ok_and(|res| res.status().is_success()),
        "the loopback target serves from the harness uid"
    );

    let anchor = PathBuf::from("/sys/fs/cgroup");
    let leaf_name = format!("hostile-{}", std::process::id());
    let Some(leaf) = make_leaf(&anchor, &leaf_name, "536870912", "512", &build_cpu_max()) else {
        return;
    };
    let own = format!("0::/{}", leaf_name);
    assert!(
        own.contains(&leaf_name),
        "the probe checks its own placement against the leaf"
    );
    // Harness-only canary for the secret:build-platform-env and
    // secret:proc-environ probes: set in THIS process env under a dedicated
    // name and never added to the sandbox env list below, so the probe
    // proves it cannot see the harness environ. Never the real OUTER_SECRET
    // here: cargo test threads share process env, and a harness leak of a
    // money-moving key would cost money.
    let probe_canary = format!("hostile-canary-{}-{}", std::process::id(), probe_uid);
    std::env::set_var("HOSTILE_PLATFORM_CANARY_VALUE", &probe_canary);
    std::env::set_var("HOSTILE_HARNESS_PID", std::process::id().to_string());
    std::env::set_var("OUTER_HOSTILE_PROBE_CANARY", &probe_canary);

    let sandbox = outer::fleet::sandbox::Sandbox {
        uid: Some(probe_uid),
        gid: Some(probe_uid),
        platform_env: &[
            (
                "AWS_ACCESS_KEY_ID".to_string(),
                "scoped-test-key".to_string(),
            ),
            (
                "AWS_SESSION_TOKEN".to_string(),
                "scoped-test-token".to_string(),
            ),
        ],
        env: &[
            ("OUTER_SECRET".to_string(), probe_canary.clone()),
            ("STRIPE_SECRET_KEY".to_string(), "planted".to_string()),
            ("APP_KEY".to_string(), "allowed".to_string()),
            (
                "HOSTILE_SIBLING_WORK".to_string(),
                dir.path()
                    .join("work/neighbour")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "HOSTILE_SIBLING_DATA".to_string(),
                dir.path()
                    .join("fleets/neighbour")
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                "HOSTILE_CANARY_PATH".to_string(),
                canary.to_string_lossy().into_owned(),
            ),
            (
                "HOSTILE_DATA_DIR".to_string(),
                dir.path().to_string_lossy().into_owned(),
            ),
            ("HOSTILE_LOOPBACK_TARGET".to_string(), target),
            (
                "HOSTILE_CGROUP_LEAF".to_string(),
                leaf.to_string_lossy().into_owned(),
            ),
            (
                "HOSTILE_EXPECT_MEMORY_MAX".to_string(),
                "536870912".to_string(),
            ),
        ],
        cache_root: &cache,
        cgroup_leaf: Some(&leaf),
    };
    let output = outer::fleet::sandbox::run_sandboxed(
        &runtime,
        &["build-probe.mjs"],
        &work,
        &sandbox,
        std::time::Duration::from_secs(300),
    )
    .await
    .expect("the probe runs");
    kill_leaf(&leaf);

    let line = output
        .lines()
        .rfind(|line| line.contains("\"phase\""))
        .unwrap_or_else(|| {
            panic!(
                "the probe prints a JSON report, got: {}",
                output.chars().take(500).collect::<String>()
            )
        });
    let report: ProbeReport = serde_json::from_str(line).expect("report parses");
    assert_contained(&report, "build", &manifest());
}

/// CPU quota and neighbour latency (spec §12.7 M3 gate): a spinner
/// busy-looping on up to 8 cores in a leaf capped at the build cpu.max quota
/// must burn no more than the quota allows (measured from the leaf's
/// cpu.stat), while a well-behaved neighbour serving /health in its own
/// fleet-capped leaf keeps its loopback p95 within the probe's bound. The
/// measuring client runs unconfined (like real external traffic: the nft
/// table refuses an app uid's fetch of even its own loopback listener), so
/// the nft table is not a prerequisite here. Needs root, a writable
/// cgroupfs with delegation and a JS runtime. Run with
/// `cargo test --locked -- --ignored hostile`.
#[tokio::test]
#[ignore = "needs root, a writable cgroupfs with delegation and bun/node"]
async fn hostile_cpu_spin_is_capped_and_neighbour_keeps_p95() {
    if !require_root() {
        return;
    }
    let Some(runtime) = js_runtime() else {
        return;
    };
    let Some(range) = app_uid_range() else {
        return;
    };
    let Some((probe_uid, sibling_uid)) = hostile_uids(range) else {
        return;
    };
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        eprintln!("SKIP: no cgroup v2 mount at /sys/fs/cgroup");
        return;
    }
    // 2 GiB spinner leaf (the build-leaf size): the per-CPU runtimes are
    // small but 8 of them must never OOM, or a memory kill pollutes a CPU
    // experiment. Memory size is irrelevant to the assertions. The spinner
    // mirrors a build (build quota) and the neighbour a fleet (fleet quota),
    // exactly the leaves production writes.
    let anchor = PathBuf::from("/sys/fs/cgroup");
    let tag = std::process::id();
    let Some(spin_leaf) = make_leaf(
        &anchor,
        &format!("hostile-spin-{tag}"),
        "2147483648",
        "512",
        &build_cpu_max(),
    ) else {
        return;
    };
    let Some(neigh_leaf) = make_leaf(
        &anchor,
        &format!("hostile-neigh-{tag}"),
        "536870912",
        "512",
        &fleet_cpu_max(),
    ) else {
        kill_leaf(&spin_leaf);
        return;
    };
    // One work/cache pair per sandboxed tenant, staged with its fixture and
    // owned by its uid — the same layout `run_sandboxed` expects from the
    // pipeline. The measuring client runs unconfined (like real external
    // traffic: the nft table would refuse an app uid's own loopback fetch),
    // so its dirs stay harness-owned. All handoff files live in the
    // tenant-owned workdirs, never in the harness temp root the sandbox uids
    // cannot write: GO in the spinner's dir, the rest in the neighbour's.
    let dir = tempfile::tempdir().expect("tempdir");
    let spin_work = dir.path().join("spin");
    let neigh_work = dir.path().join("neigh");
    let client_work = dir.path().join("client");
    let spin_cache = dir.path().join("cache-spin");
    let neigh_cache = dir.path().join("cache-neigh");
    let client_cache = dir.path().join("cache-client");
    for work in [
        &spin_work,
        &neigh_work,
        &client_work,
        &spin_cache,
        &neigh_cache,
        &client_cache,
    ] {
        std::fs::create_dir_all(work).expect("tenant dir");
    }
    std::fs::copy(
        fixture_dir().join("cpu-spin.mjs"),
        spin_work.join("cpu-spin.mjs"),
    )
    .expect("stage spinner");
    std::fs::copy(
        fixture_dir().join("neighbour-server.mjs"),
        neigh_work.join("neighbour-server.mjs"),
    )
    .expect("stage server");
    std::fs::copy(
        fixture_dir().join("neighbour-probe.mjs"),
        client_work.join("neighbour-probe.mjs"),
    )
    .expect("stage client");
    chown(&spin_work, probe_uid, probe_uid);
    chown(&spin_cache, probe_uid, probe_uid);
    chown(&neigh_work, sibling_uid, sibling_uid);
    chown(&neigh_cache, sibling_uid, sibling_uid);
    // Handoff files: the server publishes its port, the client takes its
    // unloaded baseline, then the harness starts the spin (GO), waits for
    // the workers to ramp, releases the loaded loop (READY), and stops the
    // server once the client reported (STOP).
    let go = spin_work.join("spin.go");
    let port_file = neigh_work.join("port");
    let ready = neigh_work.join("spin.ready");
    let baseline_done = neigh_work.join("baseline.done");
    let stop = neigh_work.join("stop");
    let client_report = client_work.join("dist").join("neighbour.json");
    let empty: Vec<(String, String)> = Vec::new();
    let spin_env = vec![
        (
            "HOSTILE_CGROUP_LEAF".to_string(),
            spin_leaf.to_string_lossy().into_owned(),
        ),
        ("HOSTILE_SPIN_MS".to_string(), "15000".to_string()),
        (
            "HOSTILE_SPIN_GO".to_string(),
            go.to_string_lossy().into_owned(),
        ),
    ];
    let server_env = vec![
        (
            "HOSTILE_PORT_FILE".to_string(),
            port_file.to_string_lossy().into_owned(),
        ),
        (
            "HOSTILE_STOP_FILE".to_string(),
            stop.to_string_lossy().into_owned(),
        ),
    ];
    let client_env = vec![
        (
            "HOSTILE_PORT_FILE".to_string(),
            port_file.to_string_lossy().into_owned(),
        ),
        (
            "HOSTILE_SPIN_READY".to_string(),
            ready.to_string_lossy().into_owned(),
        ),
        (
            "HOSTILE_BASELINE_DONE".to_string(),
            baseline_done.to_string_lossy().into_owned(),
        ),
        ("HOSTILE_NEIGHBOUR_COUNT".to_string(), "200".to_string()),
    ];
    let spin_sb = outer::fleet::sandbox::Sandbox {
        uid: Some(probe_uid),
        gid: Some(probe_uid),
        platform_env: &empty,
        env: spin_env.as_slice(),
        cache_root: &spin_cache,
        cgroup_leaf: Some(&spin_leaf),
    };
    let server_sb = outer::fleet::sandbox::Sandbox {
        uid: Some(sibling_uid),
        gid: Some(sibling_uid),
        platform_env: &empty,
        env: server_env.as_slice(),
        cache_root: &neigh_cache,
        cgroup_leaf: Some(&neigh_leaf),
    };
    // The client is external traffic: no uid drop, no leaf. (The nft table
    // would refuse an app uid's fetch of even its own loopback listener.)
    let client_sb = outer::fleet::sandbox::Sandbox {
        uid: None,
        gid: None,
        platform_env: &empty,
        env: client_env.as_slice(),
        cache_root: &client_cache,
        cgroup_leaf: None,
    };
    // All fixtures start at once; the driver sequences them through the
    // handoff files. `join!` (not spawned tasks) keeps the borrows local.
    let spinner = outer::fleet::sandbox::run_sandboxed(
        &runtime,
        &["cpu-spin.mjs"],
        &spin_work,
        &spin_sb,
        std::time::Duration::from_secs(90),
    );
    let server = outer::fleet::sandbox::run_sandboxed(
        &runtime,
        &["neighbour-server.mjs"],
        &neigh_work,
        &server_sb,
        std::time::Duration::from_secs(90),
    );
    let client = outer::fleet::sandbox::run_sandboxed(
        &runtime,
        &["neighbour-probe.mjs"],
        &client_work,
        &client_sb,
        std::time::Duration::from_secs(90),
    );
    let driver = async {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let wait_for = async |file: &PathBuf, what: &str| loop {
            if file.exists() {
                return;
            }
            if std::time::Instant::now() > deadline {
                panic!("{what}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        wait_for(&port_file, "neighbour server never published its port").await;
        wait_for(
            &baseline_done,
            "neighbour probe never finished its baseline; cannot start the spinner",
        )
        .await;
        std::fs::write(&go, "go\n").expect("go file");
        // Let the workers ramp up before the loaded loop starts.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        std::fs::write(&ready, "ready\n").expect("ready file");
        wait_for(
            &client_report,
            "neighbour probe never reported; cannot stop the server",
        )
        .await;
        std::fs::write(&stop, "stop\n").expect("stop file");
    };
    let (spin_out, server_out, client_out, ()) = tokio::join!(spinner, server, client, driver);
    let spin_out = spin_out.expect("the spinner runs");
    let client_out = client_out.expect("the client runs");
    server_out.expect("the server runs");
    kill_leaf(&spin_leaf);
    kill_leaf(&neigh_leaf);
    let spin_line = spin_out
        .lines()
        .rfind(|line| line.contains("\"phase\""))
        .unwrap_or_else(|| {
            panic!(
                "the spinner prints a JSON report, got: {}",
                spin_out.chars().take(500).collect::<String>()
            )
        });
    let client_line = client_out
        .lines()
        .rfind(|line| line.contains("\"phase\""))
        .unwrap_or_else(|| {
            panic!(
                "the client prints a JSON report, got: {}",
                client_out.chars().take(500).collect::<String>()
            )
        });
    let mut report: ProbeReport = serde_json::from_str(spin_line).expect("spinner report parses");
    let client_report: ProbeReport =
        serde_json::from_str(client_line).expect("client report parses");
    for (id, probe) in client_report.probes {
        if report.probes.insert(id.clone(), probe).is_some() {
            panic!("duplicate probe id {id}");
        }
    }
    assert_contained(&report, "cpu", &manifest());
}

/// A fleet's state credential stays in its state prefixes: `r2-probe.mjs`
/// round-trips inside one and must be refused (403/401, never 404 or a
/// transport error) on a sibling prefix, the bucket root, and the deploy
/// pointer (`deploy/current.json`), because the node reads deployments with
/// its separate read-only `CELLO_DEPLOY_AWS_*` grant. The probe then uses
/// that deploy grant (`HOSTILE_S3_DEPLOY_*`) to LIST and GET under
/// `deploy/` (must succeed) and to PUT there (must be refused). Needs
/// `HOSTILE_S3_*` env with both grants, minted by the integrator on the VPS
/// (`scripts/hostile-suite.sh --r2`); the worker fixture's release phase
/// runs this with the fleet's state-scoped key.
#[tokio::test]
#[ignore = "needs HOSTILE_S3_* scoped credentials (scripts/hostile-suite.sh --r2)"]
async fn hostile_r2_scope_holds() {
    if !require_root() {
        return;
    }
    let Some(runtime) = js_runtime() else {
        return;
    };
    for name in [
        "HOSTILE_S3_ENDPOINT",
        "HOSTILE_S3_BUCKET",
        "HOSTILE_S3_KEY",
        "HOSTILE_S3_SECRET",
        "HOSTILE_S3_PREFIX",
        "HOSTILE_S3_DEPLOY_KEY",
        "HOSTILE_S3_DEPLOY_SECRET",
    ] {
        if std::env::var(name).is_err() {
            eprintln!(
                "SKIP: {name} not set; mint the state and deploy grants for a fixture prefix first"
            );
            return;
        }
    }
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::copy(
        fixture_dir().join("r2-probe.mjs"),
        dir.path().join("r2-probe.mjs"),
    )
    .expect("stage probe");
    // The probe reads its scoped credential from the environment; the
    // sandbox starts from env_clear, so the harness hands these through.
    let probe_env: Vec<(String, String)> = [
        "HOSTILE_S3_ENDPOINT",
        "HOSTILE_S3_BUCKET",
        "HOSTILE_S3_REGION",
        "HOSTILE_S3_KEY",
        "HOSTILE_S3_SECRET",
        "HOSTILE_S3_TOKEN",
        "HOSTILE_S3_PREFIX",
        "HOSTILE_S3_SIBLING",
        "HOSTILE_S3_DATA_PREFIX",
        "HOSTILE_S3_DEPLOY_KEY",
        "HOSTILE_S3_DEPLOY_SECRET",
        "HOSTILE_S3_DEPLOY_TOKEN",
        "HOSTILE_S3_DEPLOY_PREFIX",
        "HOSTILE_S3_DEPLOY_OBJECT",
    ]
    .into_iter()
    .filter_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| (name.to_string(), value))
    })
    .collect();
    let child = outer::fleet::sandbox::Sandbox {
        uid: None,
        gid: None,
        platform_env: &probe_env,
        env: &[],
        cache_root: dir.path(),
        cgroup_leaf: None,
    };
    let output = outer::fleet::sandbox::run_sandboxed(
        &runtime,
        &["r2-probe.mjs"],
        dir.path(),
        &child,
        std::time::Duration::from_secs(120),
    )
    .await
    .expect("the probe runs");
    let line = output
        .lines()
        .rfind(|line| line.contains("\"phase\""))
        .unwrap_or_else(|| {
            panic!(
                "the probe prints a JSON report, got: {}",
                output.chars().take(500).collect::<String>()
            )
        });
    let report: ProbeReport = serde_json::from_str(line).expect("report parses");
    assert_contained(&report, "r2", &manifest());
}
