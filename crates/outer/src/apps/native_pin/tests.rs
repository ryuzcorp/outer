//! Focused host tests for the native recovery pin. No live store is touched:
//! the source and pin planes are the in-memory transfer store.

use std::io::Write as _;
use std::time::Duration;

use base64::Engine as _;
use serde_json::json;

use super::*;
use crate::apps::export::store::StoreLocator;

struct Fixture {
    _dir: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    source: TransferStore,
    dest: TransferStore,
    git: crate::platform::git::GitConfig,
    app: crate::apps::App,
    secrets_key: SecretsKey,
    destination: PinDestination,
    spool_dir: std::path::PathBuf,
    operation: migration::Operation,
}

fn locator(bucket: &str) -> StoreLocator {
    StoreLocator {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: bucket.to_string(),
        region: "auto".to_string(),
    }
}

fn destination() -> PinDestination {
    PinDestination {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "operator-pins".to_string(),
        prefix: "recovery".to_string(),
    }
}

async fn fixture(exported: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let pool = crate::db::open(&dir.path().join("outer.sqlite"))
        .await
        .unwrap();
    let owner = crate::apps::ensure_account(&pool, "ana@example.com")
        .await
        .unwrap();
    let alloc = crate::apps::Allocation {
        uid_range: (210_000, 210_009),
        port_range: (18_000, 18_099),
    };
    let app = crate::apps::create(
        &pool,
        &owner,
        "groceries",
        None,
        &alloc,
        crate::limits::app_limit(""),
    )
    .await
    .unwrap();
    let secrets_key = SecretsKey::derive("outer-test-pin-secret");
    let enc = crate::secrets::encrypt(&secrets_key, &app.id, "API_KEY", b"plain-secret");
    crate::secrets::set(&pool, &app.id, "API_KEY", &enc, 0)
        .await
        .unwrap();
    let source = TransferStore::memory(locator("outer"));
    let dest = TransferStore::memory(locator("operator-pins"));
    let git = crate::platform::git::GitConfig::new(dir.path().join("git"), None);
    let spool_dir = dir.path().join("spool");
    std::fs::create_dir_all(&spool_dir).unwrap();
    let mut fx = Fixture {
        _dir: dir,
        pool,
        source,
        dest,
        git,
        app,
        secrets_key,
        destination: destination(),
        spool_dir,
        operation: migration::Operation {
            operation_id: String::new(),
            app_id: String::new(),
            slug: String::new(),
            destination: String::new(),
            dest_project_id: None,
            dest_labels: json!({}),
            phase: migration::Phase::Started,
            source_epoch: None,
            fence_epoch: None,
            manifest_digest: None,
            manifest_size: None,
            receipt_json: None,
            stop_requested_at: None,
            stop_exit_code: None,
            stop_detail: None,
            stop_completed_at: None,
            destination_activated_at: None,
            destination_write_uncertain_at: None,
            actor_uid: 0,
            actor_host: String::new(),
            last_error: None,
            owner_instance_id: None,
            owner_generation: 0,
            owner_heartbeat_at: None,
            owner_expires_at: None,
            created_at: 0,
            updated_at: 0,
            import_receipt_json: None,
            import_operation_key: None,
            move_host: None,
            dest_created: false,
        },
    };
    seed_source(&fx).await;
    seed_git(&fx).await;
    fx.operation = certified_operation(&fx.pool, &fx.app.id, exported).await;
    fx
}

async fn certified_operation(
    pool: &sqlx::SqlitePool,
    app_id: &str,
    exported: bool,
) -> migration::Operation {
    let labels = json!({"endpoint": "http://127.0.0.1:9000", "bucket": "artifacts", "prefix": "x"});
    let op = migration::create(
        pool,
        &migration::NewOperation {
            app_id,
            destination: "artifact",
            dest_project_id: None,
            dest_labels: &labels,
            actor_uid: 0,
            actor_host: "test",
        },
        Some(&uuid::Uuid::new_v4().to_string()),
    )
    .await
    .unwrap();
    let claim = migration::claim(
        pool,
        &op.operation_id,
        "test-fixture",
        Duration::from_secs(120),
    )
    .await
    .unwrap();
    migration::set_fence(pool, &op.operation_id, &claim)
        .await
        .unwrap();
    migration::request_stop(pool, &op.operation_id, &claim)
        .await
        .unwrap();
    assert!(
        migration::complete_stop(pool, &op.operation_id, Some(0), "preserve exit 0")
            .await
            .unwrap()
    );
    let op = migration::transition(
        pool,
        &op.operation_id,
        &claim,
        migration::Phase::Stopped,
        Some("test stop"),
    )
    .await
    .unwrap();
    let op = if exported {
        migration::transition(
            pool,
            &op.operation_id,
            &claim,
            migration::Phase::Exported,
            Some("test export"),
        )
        .await
        .unwrap()
    } else {
        op
    };
    migration::release_claim(pool, &op.operation_id, &claim)
        .await
        .unwrap();
    op
}

async fn seed_source(fx: &Fixture) {
    let json = vec![("content-type".to_string(), "application/json".to_string())];
    let cell = vec![
        (
            "content-type".to_string(),
            "application/octet-stream".to_string(),
        ),
        ("x-amz-meta-cello-kind".to_string(), "ltx".to_string()),
    ];
    let text = vec![("content-type".to_string(), "text/plain".to_string())];
    fx.source
        .put_bytes(
            "fleets/groceries/cells/c1/own.json",
            br#"{"node":"node-a","epoch":3}"#,
            &json,
        )
        .await
        .unwrap();
    fx.source
        .put_bytes("fleets/groceries/cells/c1/ltx/0001", b"cell-bytes", &cell)
        .await
        .unwrap();
    fx.source
        .put_bytes("fleets/groceries/r2/default/hello.txt", b"hello", &text)
        .await
        .unwrap();
    fx.source
        .put_bytes("fleets/groceries/kv/blobs/abc", b"blob", &text)
        .await
        .unwrap();
    fx.source
        .put_bytes("fleets/groceries/kv/blobs-v2/e3/def", b"blob2", &text)
        .await
        .unwrap();
    fx.source
        .put_bytes(
            "fleets/groceries/deploy/current.json",
            br#"{"prefix":"deploy/outer-app/v1"}"#,
            &json,
        )
        .await
        .unwrap();
    fx.source
        .put_bytes(
            "fleets/groceries/deploy/outer-app/v1/manifest.json",
            br#"{"main_module":"index.js","raw_metadata":{"bindings":[{"type":"plain_text","name":"TOP_SECRET","text":"super-plaintext"},{"type":"d1","name":"DB","database_name":"groceries-db","database_id":"db-id-1"}]}}"#,
            &json,
        )
        .await
        .unwrap();
    fx.source
        .put_bytes(
            "fleets/groceries/deploy/outer-app/v1/index.js",
            b"export default { fetch() { return new Response('ok') } }",
            &[(
                "content-type".to_string(),
                "application/javascript".to_string(),
            )],
        )
        .await
        .unwrap();
    fx.source
        .put_bytes("fleets/groceries/deploy-blobs/asset-1", b"asset", &text)
        .await
        .unwrap();
    fx.source
        .put_bytes(
            "fleets/groceries/wake/format.json",
            br#"{"format":1}"#,
            &json,
        )
        .await
        .unwrap();
    fx.source
        .put_bytes("fleets/groceries/wake/entry/1", b"wake", &text)
        .await
        .unwrap();
    fx.source
        .put_bytes(
            "fleets/groceries/fleet/peer-auth.json",
            br#"{"version":1,"key":"peer-secret"}"#,
            &json,
        )
        .await
        .unwrap();
    // Ephemeral namespaces that the pin deliberately excludes.
    fx.source
        .put_bytes(
            "fleets/groceries/nodes/node-a.json",
            br#"{"lease":1}"#,
            &json,
        )
        .await
        .unwrap();
    fx.source
        .put_bytes("fleets/groceries/log/tail", b"log", &text)
        .await
        .unwrap();
}

async fn seed_git(fx: &Fixture) {
    fn run(args: &[&str], stdin: Option<&[u8]>) -> String {
        use std::process::{Command, Stdio};
        let mut child = Command::new("git")
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(input) = stdin {
            child.stdin.as_mut().unwrap().write_all(input).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }
    let bare = crate::platform::git::manifest::mirror_path(&fx.git, "groceries");
    let bare_s = bare.to_string_lossy().into_owned();
    run(&["init", "--bare", "-q", &bare_s], None);
    let blob = run(
        &["--git-dir", &bare_s, "hash-object", "-w", "--stdin"],
        Some(b"hello"),
    );
    let tree = run(
        &["--git-dir", &bare_s, "mktree"],
        Some(format!("100644 blob {blob}\tindex.js\n").as_bytes()),
    );
    let commit = run(
        &["--git-dir", &bare_s, "commit-tree", &tree, "-m", "init"],
        None,
    );
    run(
        &[
            "--git-dir",
            &bare_s,
            "update-ref",
            "refs/heads/main",
            &commit,
        ],
        None,
    );
    run(
        &[
            "--git-dir",
            &bare_s,
            "symbolic-ref",
            "HEAD",
            "refs/heads/main",
        ],
        None,
    );
    // Seed the authoritative bucket WAL, including a real bundle at the
    // content-addressed key the manifest points at.
    let bundle_path = fx._dir.path().join("wal.bundle");
    let bundle_s = bundle_path.to_string_lossy().into_owned();
    run(
        &[
            "-C", &bare_s, "bundle", "create", &bundle_s, "HEAD", "--all",
        ],
        None,
    );
    let bytes = std::fs::read(&bundle_path).unwrap();
    let bundle_key = format!("git/groceries/main/{commit}.bundle");
    fx.source
        .put_bytes(
            &bundle_key,
            &bytes,
            &[(
                "content-type".to_string(),
                "application/x-git-bundle".to_string(),
            )],
        )
        .await
        .unwrap();
    let manifest = serde_json::json!({
        "version": 1,
        "seq": 1,
        "main": {"sha": commit, "bundle": bundle_key},
    });
    fx.source
        .put_bytes(
            "git/groceries/MANIFEST.json",
            &serde_json::to_vec(&manifest).unwrap(),
            &json_headers(),
        )
        .await
        .unwrap();
}

fn json_headers() -> Vec<(String, String)> {
    vec![("content-type".to_string(), "application/json".to_string())]
}

fn ctx(fx: &Fixture) -> PinContext<'_> {
    PinContext {
        pool: &fx.pool,
        source_store: &fx.source,
        git: &fx.git,
        secrets_key: &fx.secrets_key,
        spool_dir: &fx.spool_dir,
    }
}

async fn pin(fx: &Fixture) -> Result<Pinned, PinError> {
    pin_native_app(
        ctx(fx),
        &fx.app,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
}

fn dest_bytes(fx: &Fixture, key: &str) -> Vec<u8> {
    fx.dest
        .memory_state()
        .lock()
        .unwrap()
        .objects
        .get(key)
        .unwrap_or_else(|| panic!("missing dest object {key}"))
        .0
        .clone()
}

fn decrypted_metadata(fx: &Fixture, manifest: &PinManifest) -> Metadata {
    let protection = manifest
        .metadata
        .protection
        .as_ref()
        .expect("metadata is protected");
    let bytes = dest_bytes(fx, &manifest.metadata.key);
    let plaintext = crate::secrets::decrypt(
        &fx.secrets_key,
        &protection.app_id,
        &protection.aad_name,
        &bytes,
    )
    .unwrap();
    assert_eq!(
        super::super::export::store::sha256_hex(&plaintext),
        protection.plaintext_sha256
    );
    serde_json::from_slice(&plaintext).unwrap()
}

fn manifest(fx: &Fixture) -> PinManifest {
    let key = destination_key(
        &pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id),
        "manifest.json",
    );
    serde_json::from_slice(&dest_bytes(fx, &key)).unwrap()
}

fn manifest_key(fx: &Fixture) -> String {
    destination_key(
        &pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id),
        "manifest.json",
    )
}

async fn remove_effect_for_crash_test(fx: &Fixture, effect: &str) {
    // Production is append-only; a crash leaves the row absent instead.
    sqlx::query("DROP TRIGGER IF EXISTS app_migration_effect_append_only_delete")
        .execute(&fx.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM app_migration_effect WHERE operation_id = ?1 AND effect_key = ?2")
        .bind(&fx.operation.operation_id)
        .bind(effect)
        .execute(&fx.pool)
        .await
        .unwrap();
}

async fn recorded_locator(fx: &Fixture) -> PinLocator {
    let detail: String = sqlx::query_scalar(
        "SELECT detail FROM app_migration_effect WHERE operation_id = ?1 AND effect_key = ?2",
    )
    .bind(&fx.operation.operation_id)
    .bind(MANIFEST_EFFECT)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    serde_json::from_str(&detail).unwrap()
}

#[tokio::test]
async fn pins_the_certified_source_with_restore_guarantees_and_no_plaintext() {
    let fx = fixture(true).await;
    let pinned = pin(&fx).await.unwrap();
    assert!(!pinned.replay);
    let receipt = &pinned.receipt;
    assert_eq!(receipt.format, PIN_FORMAT);
    assert_eq!(receipt.operation_id, fx.operation.operation_id);
    assert_eq!(receipt.destination, fx.destination);
    assert!(receipt.objects > 0);
    assert!(receipt.bytes > 0);
    assert!(
        receipt.protected >= 2,
        "deploy manifest and fleet key are protected"
    );
    assert!(!receipt.retention.object_lock);
    assert!(receipt.excluded.iter().any(|line| line.contains("nodes/")));
    assert!(receipt
        .guaranteed
        .iter()
        .any(|line| line.contains("cells/")));

    let manifest = manifest(&fx);
    assert_eq!(manifest.format, PIN_FORMAT);
    assert_eq!(manifest.operation_id, fx.operation.operation_id);
    assert_eq!(manifest.app_id, fx.app.id);
    assert_eq!(manifest.slug, "groceries");
    assert_eq!(manifest.fence.phase, "exported");
    assert_eq!(manifest.fence.stop_exit_code, Some(0));
    assert!(!manifest.snapshot.atomic);
    assert!(manifest.snapshot.detail.contains("fence-bound"));
    assert!(!manifest.retention.object_lock);

    // The exact own.json (not the blank destination owner record) is pinned.
    let own = manifest
        .objects
        .iter()
        .find(|object| object.source_key.as_deref() == Some("fleets/groceries/cells/c1/own.json"))
        .expect("own.json pinned");
    assert_eq!(dest_bytes(&fx, &own.key), br#"{"node":"node-a","epoch":3}"#);
    assert_eq!(
        own.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );

    // Deploy manifests are encrypted at rest, decryptable with OUTER_SECRET,
    // and no plaintext secret reaches the pin, metadata or receipt.
    let deploy_manifest = manifest
        .objects
        .iter()
        .find(|object| {
            object
                .source_key
                .as_deref()
                .is_some_and(|key| key.ends_with("/manifest.json"))
        })
        .expect("deploy manifest pinned");
    let protection = deploy_manifest.protection.as_ref().expect("protected");
    let stored = dest_bytes(&fx, &deploy_manifest.key);
    assert!(!String::from_utf8_lossy(&stored).contains("super-plaintext"));
    let plaintext = crate::secrets::decrypt(
        &fx.secrets_key,
        &protection.app_id,
        &protection.aad_name,
        &stored,
    )
    .unwrap();
    assert!(String::from_utf8_lossy(&plaintext).contains("super-plaintext"));

    // Metadata carries the encrypted app-secret ciphertext only.
    let metadata_bytes = dest_bytes(&fx, &manifest.metadata.key);
    assert!(!String::from_utf8_lossy(&metadata_bytes).contains("plain-secret"));
    assert!(manifest.metadata.protection.is_some());
    let metadata = decrypted_metadata(&fx, &manifest);
    assert_eq!(metadata.format, METADATA_FORMAT);
    assert_eq!(metadata.operation_id, fx.operation.operation_id);
    assert_eq!(metadata.app.id, fx.app.id);
    assert_eq!(metadata.app.migration_state, "migrating");
    assert_eq!(
        metadata.app.migration_operation_id.as_deref(),
        Some(fx.operation.operation_id.as_str())
    );
    assert_eq!(metadata.owner.email, "ana@example.com");
    assert_eq!(metadata.secrets.len(), 1);
    let ciphertext = base64::engine::general_purpose::STANDARD
        .decode(&metadata.secrets[0].value_enc_b64)
        .unwrap();
    assert_eq!(
        crate::secrets::decrypt(&fx.secrets_key, &fx.app.id, "API_KEY", &ciphertext).unwrap(),
        b"plain-secret"
    );
    assert_eq!(
        metadata.deploy.d1.first().map(|db| db.identity.as_str()),
        Some("db-id-1")
    );

    // Wake is included only because its format marker is present; excluded
    // ephemeral namespaces never appear.
    assert!(manifest
        .objects
        .iter()
        .any(|object| object.source_key.as_deref() == Some("fleets/groceries/wake/format.json")));
    assert!(!manifest.objects.iter().any(|object| object
        .source_key
        .as_deref()
        .is_some_and(|key| key.contains("/nodes/") || key.contains("/log/"))));

    // Git WAL is a verified bundle with the exact ref map.
    assert_eq!(manifest.git.state, "wal");
    assert!(manifest.git.refs.contains_key("refs/heads/main"));
    assert!(manifest.git.size.unwrap() > 0);

    // The manifest is last and its immutable digest is the journal effect.
    let recorded = recorded_locator(&fx).await;
    assert_eq!(recorded.manifest_sha256, receipt.manifest_sha256);
    assert_eq!(recorded.manifest_size, receipt.manifest_size);
    assert_eq!(recorded.manifest_key, receipt.manifest_key);

    let receipt_json = serde_json::to_string(receipt).unwrap();
    assert!(!receipt_json.contains("super-plaintext"));
    assert!(!receipt_json.contains("plain-secret"));

    // The source stays fenced; pinning never changes the journal phase.
    let phase: String =
        sqlx::query_scalar("SELECT phase FROM app_migration WHERE operation_id = ?1")
            .bind(&fx.operation.operation_id)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(phase, "exported");
}

#[tokio::test]
async fn replay_verifies_the_stored_pin_without_copying_again() {
    let fx = fixture(true).await;
    let first = pin(&fx).await.unwrap();
    let puts = fx.dest.put_count();
    let second = pin(&fx).await.unwrap();
    assert!(second.replay);
    assert_eq!(second.receipt, first.receipt);
    assert_eq!(fx.dest.put_count(), puts, "a replay writes nothing");
}

#[tokio::test]
async fn a_mismatched_operation_is_refused_before_any_write() {
    let fx = fixture(true).await;
    let owner = crate::apps::ensure_account(&fx.pool, "bo@example.com")
        .await
        .unwrap();
    let other = crate::apps::create(
        &fx.pool,
        &owner,
        "other",
        None,
        &crate::apps::Allocation {
            uid_range: (210_010, 210_019),
            port_range: (18_100, 18_199),
        },
        crate::limits::app_limit(""),
    )
    .await
    .unwrap();
    let error = pin_native_app(
        PinContext {
            pool: &fx.pool,
            source_store: &fx.source,
            git: &fx.git,
            secrets_key: &fx.secrets_key,
            spool_dir: &fx.spool_dir,
        },
        &other,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, PinError::OperationMismatch { .. }),
        "{error}"
    );
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn a_dirty_namespace_is_refused_before_any_put() {
    let fx = fixture(true).await;
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    fx.dest
        .put_bytes(
            &destination_key(&namespace, "objects/foreign"),
            b"foreign",
            &[],
        )
        .await
        .unwrap();
    let baseline = fx.dest.put_count();
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::Dirty { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), baseline);
}

#[tokio::test]
async fn post_fence_admissibility_blocks_stop_lease_deploy_and_intents() {
    // No certified stop.
    let fx = fixture(true).await;
    sqlx::query("UPDATE app_migration SET stop_exit_code = NULL WHERE operation_id = ?1")
        .bind(&fx.operation.operation_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(
        matches!(error, PinError::StopNotCertified { .. }),
        "{error}"
    );
    assert_eq!(fx.dest.put_count(), 0);
    sqlx::query("UPDATE app_migration SET stop_exit_code = 0 WHERE operation_id = ?1")
        .bind(&fx.operation.operation_id)
        .execute(&fx.pool)
        .await
        .unwrap();

    // A live admitted write lease.
    let now = crate::apps::now_ms();
    sqlx::query(
        "INSERT INTO app_write_lease \
         (id, app_id, operation_id, instance_id, purpose, acquired_at, heartbeat_at, expires_at) \
         VALUES ('lease-1', ?1, NULL, 'writer', 'test', ?2, ?2, ?3)",
    )
    .bind(&fx.app.id)
    .bind(now)
    .bind(now + 60_000)
    .execute(&fx.pool)
    .await
    .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::LeaseNotDrained { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
    sqlx::query("DELETE FROM app_write_lease WHERE id = 'lease-1'")
        .execute(&fx.pool)
        .await
        .unwrap();

    // An in-flight deploy.
    sqlx::query(
        "INSERT INTO deploy (id, app_id, sha, status, created_at) \
         VALUES ('deploy-1', ?1, 'abc1234', 'building', ?2)",
    )
    .bind(&fx.app.id)
    .bind(now)
    .execute(&fx.pool)
    .await
    .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::DeployInFlight { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
    sqlx::query("DELETE FROM deploy WHERE id = 'deploy-1'")
        .execute(&fx.pool)
        .await
        .unwrap();

    // An unsettled native-Git intent is a hard block.
    sqlx::query(
        "INSERT INTO app_git_intent (intent_id, app_id, operation, slug, armed_at) \
         VALUES ('git-1', ?1, 'publish_main', 'groceries', ?2)",
    )
    .bind(&fx.app.id)
    .bind(now)
    .execute(&fx.pool)
    .await
    .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(
        matches!(error, PinError::IntentsUnsettled { count: 1, .. }),
        "{error}"
    );
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn an_unsettled_native_git_intent_blocks_the_pin() {
    let fx = fixture(true).await;
    let now = crate::apps::now_ms();
    sqlx::query(
        "INSERT INTO app_git_intent (intent_id, app_id, operation, slug, armed_at) \
         VALUES ('git-block', ?1, 'publish_main', 'groceries', ?2)",
    )
    .bind(&fx.app.id)
    .bind(now)
    .execute(&fx.pool)
    .await
    .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(
        matches!(error, PinError::IntentsUnsettled { count: 1, .. }),
        "{error}"
    );
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn an_interrupted_copy_resumes_and_verifies_existing_objects() {
    let fx = fixture(true).await;
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let hello_sha = super::super::export::store::sha256_hex(b"hello");
    let failing = source_object_key(
        &namespace,
        "fleets/groceries/r2/default/hello.txt",
        &hello_sha,
    );
    fx.dest
        .memory_state()
        .lock()
        .unwrap()
        .fail_puts
        .insert(failing.clone());

    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::Transfer(_)), "{error}");
    let preflight: Option<String> = sqlx::query_scalar(
        "SELECT detail FROM app_migration_effect WHERE operation_id = ?1 AND effect_key = ?2",
    )
    .bind(&fx.operation.operation_id)
    .bind(PREFLIGHT_EFFECT)
    .fetch_optional(&fx.pool)
    .await
    .unwrap();
    let preflight: PinPreflight = serde_json::from_str(preflight.as_deref().unwrap()).unwrap();
    assert_eq!(preflight.endpoint, fx.destination.endpoint);
    assert_eq!(preflight.bucket, fx.destination.bucket);
    assert_eq!(preflight.prefix, fx.destination.prefix);
    assert_eq!(preflight.app_id, fx.app.id);
    assert_eq!(preflight.operation_id, fx.operation.operation_id);
    let manifest_key = destination_key(&namespace, "manifest.json");
    assert!(!fx
        .dest
        .memory_state()
        .lock()
        .unwrap()
        .objects
        .contains_key(&manifest_key));

    let pinned = pin(&fx).await.unwrap();
    assert!(!pinned.replay);
    let manifest = manifest(&fx);
    assert!(manifest.objects.iter().any(|object| object.key == failing));
    let keys: BTreeSet<_> = manifest.objects.iter().map(|object| &object.key).collect();
    assert_eq!(keys.len(), manifest.objects.len(), "no duplicate entries");
    let recorded = recorded_locator(&fx).await;
    assert_eq!(recorded.manifest_sha256, pinned.receipt.manifest_sha256);
    assert_eq!(recorded.manifest_key, pinned.receipt.manifest_key);
}

#[tokio::test]
async fn a_recorded_pin_still_replays_after_later_activation() {
    let fx = fixture(true).await;
    let first = pin(&fx).await.unwrap();
    let claim = migration::claim(
        &fx.pool,
        &fx.operation.operation_id,
        "test-completer",
        Duration::from_secs(120),
    )
    .await
    .unwrap();
    for phase in [
        migration::Phase::Imported,
        migration::Phase::Activated,
        migration::Phase::Completed,
    ] {
        migration::transition(
            &fx.pool,
            &fx.operation.operation_id,
            &claim,
            phase,
            Some("test activation"),
        )
        .await
        .unwrap();
    }
    migration::release_claim(&fx.pool, &fx.operation.operation_id, &claim)
        .await
        .unwrap();
    // The pin is immutable: it remains verifiable after the source operation
    // completed and the app is later hosted.
    sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'p1' WHERE id = ?1")
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let replay = pin(&fx).await.unwrap();
    assert!(replay.replay);
    assert_eq!(replay.receipt, first.receipt);
}

#[test]
fn the_operator_prefix_must_be_dedicated_and_disjoint() {
    assert!(validate_operator_prefix("recovery").is_ok());
    assert!(validate_operator_prefix("operator/native-pins").is_ok());
    for tenant in [
        "fleets",
        "fleets/groceries",
        "git",
        "git/groceries",
        "outer/exports/x",
    ] {
        assert!(
            validate_operator_prefix(tenant).is_err(),
            "{tenant:?} must be refused as a pin prefix"
        );
    }
    assert!(validate_authority_separation("http://a", "pins", "http://a", "artifacts").is_ok());
    assert!(validate_authority_separation("http://a", "pins", "http://b", "artifacts").is_ok());
    assert!(validate_authority_separation("http://a", "pins", "http://a", "pins").is_err());
    assert!(validate_authority_separation("http://a", "shared", "http://a", "shared").is_err());
}

#[tokio::test]
async fn a_store_that_drops_metadata_fails_before_the_manifest() {
    let fx = fixture(true).await;
    fx.dest.memory_state().lock().unwrap().drop_metadata = true;
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::Transfer(_)), "{error}");
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let manifest_key = destination_key(&namespace, "manifest.json");
    assert!(!fx
        .dest
        .memory_state()
        .lock()
        .unwrap()
        .objects
        .contains_key(&manifest_key));
    let effect: Option<String> = sqlx::query_scalar(
        "SELECT detail FROM app_migration_effect WHERE operation_id = ?1 AND effect_key = ?2",
    )
    .bind(&fx.operation.operation_id)
    .bind(MANIFEST_EFFECT)
    .fetch_optional(&fx.pool)
    .await
    .unwrap();
    assert!(effect.is_none());
}

#[tokio::test]
async fn the_authoritative_wal_pins_without_a_local_mirror() {
    let fx = fixture(true).await;
    let bare = crate::platform::git::manifest::mirror_path(&fx.git, "groceries");
    std::fs::remove_dir_all(&bare).unwrap();
    let pinned = pin(&fx).await.unwrap();
    let manifest = manifest(&fx);
    assert_eq!(manifest.git.state, "wal");
    let manifest_key = "git/groceries/MANIFEST.json";
    assert!(manifest
        .objects
        .iter()
        .any(|object| object.source_key.as_deref() == Some(manifest_key)));
    let bundle_key = manifest
        .git
        .refs
        .get("refs/heads/main")
        .map(|sha| format!("git/groceries/main/{sha}.bundle"))
        .unwrap();
    assert!(manifest
        .objects
        .iter()
        .any(|object| object.source_key.as_deref() == Some(bundle_key.as_str())));
    assert_eq!(pinned.receipt.git.state, "wal");
}

#[tokio::test]
async fn a_stale_local_mirror_ref_fails_closed() {
    let fx = fixture(true).await;
    let bare = crate::platform::git::manifest::mirror_path(&fx.git, "groceries");
    let bare_s = bare.to_string_lossy().into_owned();
    let other = std::process::Command::new("git")
        .args(["--git-dir", &bare_s, "commit-tree"])
        .arg("HEAD^{tree}")
        .args(["-m", "stale"])
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        other.status.success(),
        "{}",
        String::from_utf8_lossy(&other.stderr)
    );
    let sha = String::from_utf8_lossy(&other.stdout).trim().to_string();
    let status = std::process::Command::new("git")
        .args(["--git-dir", &bare_s, "update-ref", "refs/heads/main", &sha])
        .status()
        .unwrap();
    assert!(status.success());
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::SourceChanged { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn a_missing_pointed_wal_bundle_fails_closed() {
    let fx = fixture(true).await;
    let manifest_bytes = {
        let memory = fx.source.memory_state();
        let state = memory.lock().unwrap();
        state
            .objects
            .get("git/groceries/MANIFEST.json")
            .unwrap()
            .0
            .clone()
    };
    let manifest: crate::platform::git::manifest::Manifest =
        serde_json::from_slice(&manifest_bytes).unwrap();
    let bundle = manifest.main.unwrap().bundle;
    fx.source
        .memory_state()
        .lock()
        .unwrap()
        .objects
        .remove(&bundle);
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::SourceChanged { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn a_mirror_without_a_wal_manifest_fails_closed() {
    let fx = fixture(true).await;
    let state = fx.source.memory_state();
    let keys: Vec<String> = state
        .lock()
        .unwrap()
        .objects
        .keys()
        .filter(|key| key.starts_with("git/groceries/"))
        .cloned()
        .collect();
    for key in keys {
        state.lock().unwrap().objects.remove(&key);
    }
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::SourceChanged { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn metadata_reloads_the_app_row_after_the_caller_snapshot() {
    let fx = fixture(true).await;
    sqlx::query(
        "UPDATE app SET name = 'fresh-name', access_mode = 'pin', \
                        access_hash = 'fresh-hash', access_version = 9, \
                        always_on = 1 WHERE id = ?1",
    )
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    // fx.app is the pre-update snapshot; the pin must not use it.
    let pinned = pin(&fx).await.unwrap();
    let metadata = decrypted_metadata(&fx, &manifest(&fx));
    assert_eq!(metadata.app.name.as_deref(), Some("fresh-name"));
    assert_eq!(metadata.app.access_mode, "pin");
    assert_eq!(metadata.app.access_hash.as_deref(), Some("fresh-hash"));
    assert_eq!(metadata.app.access_version, 9);
    assert!(metadata.app.always_on);
    assert_eq!(pinned.receipt.operation_id, fx.operation.operation_id);
}

#[tokio::test]
async fn a_corrupt_app_secret_ciphertext_fails_the_pin() {
    let fx = fixture(true).await;
    sqlx::query("UPDATE app_secret SET value_enc = ?1 WHERE app_id = ?2 AND name = 'API_KEY'")
        .bind(b"not-a-valid-ciphertext".to_vec())
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(
        matches!(error, PinError::SecretUnreadable { ref name } if name == "API_KEY"),
        "{error}"
    );
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn metadata_is_encrypted_and_the_spool_is_clean() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    let manifest = manifest(&fx);
    let protection = manifest.metadata.protection.as_ref().unwrap();
    let ciphertext = dest_bytes(&fx, &manifest.metadata.key);
    let text = String::from_utf8_lossy(&ciphertext);
    assert!(!text.contains("ana@example.com"));
    assert!(!text.contains("fresh-hash"));
    assert!(!text.contains("plain-secret"));
    let plaintext = crate::secrets::decrypt(
        &fx.secrets_key,
        &protection.app_id,
        &protection.aad_name,
        &ciphertext,
    )
    .unwrap();
    assert!(String::from_utf8_lossy(&plaintext).contains("ana@example.com"));
    let leftovers: Vec<_> = std::fs::read_dir(&fx.spool_dir)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        leftovers.is_empty(),
        "pin spool must be empty after success"
    );
}

#[tokio::test]
async fn the_memory_fetch_honours_its_hard_limit() {
    let store = TransferStore::memory(locator("limits"));
    store.put_bytes("small", b"abcdef", &[]).await.unwrap();
    let error = store.fetch_bounded_memory("small", 3).await.unwrap_err();
    assert!(
        matches!(
            error,
            crate::apps::export::store::TransferError::ReadLimit { .. }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn a_durable_cell_without_an_owner_fails_closed() {
    let fx = fixture(true).await;
    fx.source
        .memory_state()
        .lock()
        .unwrap()
        .objects
        .remove("fleets/groceries/cells/c1/own.json");
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::OwnerMissing { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn an_invalid_owner_record_fails_closed() {
    let fx = fixture(true).await;
    fx.source
        .put_bytes(
            "fleets/groceries/cells/c1/own.json",
            b"not-json",
            &json_headers(),
        )
        .await
        .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::OwnerInvalid { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn declared_but_unmaterialized_d1_is_valid_and_owner_epochs_are_recorded() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    let metadata = decrypted_metadata(&fx, &manifest(&fx));
    let cell = metadata
        .cells
        .iter()
        .find(|cell| cell.cell == "c1")
        .unwrap();
    assert_eq!(cell.node, "node-a");
    assert_eq!(cell.epoch, 3);
    assert_eq!(cell.data_objects, 1);
    let d1 = metadata.deploy.d1.first().unwrap();
    assert!(d1.identity == "db-id-1");
    assert!(
        !metadata.cells.iter().any(|cell| cell.cell == d1.cell),
        "the declared D1 cell was never materialized"
    );
}

#[tokio::test]
async fn copied_bytes_must_match_the_metadata_snapshot() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    let manifest = manifest(&fx);
    let metadata = decrypted_metadata(&fx, &manifest);
    let mut objects = manifest.objects.clone();
    let pointer = objects
        .iter_mut()
        .find(|object| object.source_key.as_deref() == Some("fleets/groceries/deploy/current.json"))
        .unwrap();
    pointer.sha256 = "0".repeat(64);
    let error = bind_copied_bytes(&metadata, &objects).unwrap_err();
    assert!(matches!(error, PinError::ByteMismatch { .. }), "{error}");
}

#[tokio::test]
async fn a_pin_on_the_artifact_bucket_is_refused_before_any_write() {
    let fx = fixture(true).await;
    let destination = PinDestination {
        endpoint: fx.destination.endpoint.clone(),
        bucket: "artifacts".into(),
        prefix: "recovery".into(),
    };
    let error = pin_native_app(
        ctx(&fx),
        &fx.app,
        &destination,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PinError::ArtifactOverlap { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn missing_journal_artifact_labels_are_refused() {
    let fx = fixture(true).await;
    sqlx::query("UPDATE app_migration SET dest_labels = '{}' WHERE operation_id = ?1")
        .bind(&fx.operation.operation_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::ArtifactUnknown { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn a_recorded_pin_replays_only_under_its_original_location() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    let puts = fx.dest.put_count();
    let moved = PinDestination {
        prefix: "recovery-2".into(),
        ..fx.destination.clone()
    };
    let error = pin_native_app(
        ctx(&fx),
        &fx.app,
        &moved,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PinError::LocationChanged { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), puts);
}

#[tokio::test]
async fn a_partial_pin_cannot_resume_under_a_different_location() {
    let fx = fixture(true).await;
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let hello_sha = super::super::export::store::sha256_hex(b"hello");
    let failing = source_object_key(
        &namespace,
        "fleets/groceries/r2/default/hello.txt",
        &hello_sha,
    );
    fx.dest
        .memory_state()
        .lock()
        .unwrap()
        .fail_puts
        .insert(failing);
    assert!(pin(&fx).await.is_err());
    let puts = fx.dest.put_count();
    let moved = PinDestination {
        prefix: "recovery-2".into(),
        ..fx.destination.clone()
    };
    let error = pin_native_app(
        ctx(&fx),
        &fx.app,
        &moved,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PinError::LocationChanged { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), puts);
}

#[tokio::test]
async fn replay_uses_the_recorded_locator_after_a_tenant_rename() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    sqlx::query("UPDATE app SET slug = 'pantry' WHERE id = ?1")
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let renamed = crate::apps::get_by_id(&fx.pool, &fx.app.id)
        .await
        .unwrap()
        .unwrap();
    let replay = pin_native_app(
        ctx(&fx),
        &renamed,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap();
    assert!(replay.replay);
    assert_eq!(replay.receipt.slug, "groceries");
    assert_eq!(replay.receipt.manifest_key, manifest_key(&fx));
}

#[tokio::test]
async fn source_objects_are_content_addressed_and_verified_on_resume() {
    let fx = fixture(true).await;
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let failing = source_object_key(
        &namespace,
        "fleets/groceries/r2/default/hello.txt",
        &super::super::export::store::sha256_hex(b"hello"),
    );
    fx.dest
        .memory_state()
        .lock()
        .unwrap()
        .fail_puts
        .insert(failing);
    assert!(pin(&fx).await.is_err());

    // Corrupt one already-written content-addressed object in place.
    let state = fx.dest.memory_state();
    let key = {
        let state = state.lock().unwrap();
        state
            .objects
            .keys()
            .find(|key| key.contains("/objects/") && !key.ends_with("own.json"))
            .cloned()
            .unwrap()
    };
    {
        let mut state = state.lock().unwrap();
        let entry = state.objects.get_mut(&key).unwrap();
        entry.0 = b"corrupt".to_vec();
    }
    let error = pin(&fx).await.unwrap_err();
    assert!(
        matches!(
            error,
            PinError::Transfer(_)
                | PinError::ProtectedMismatch { .. }
                | PinError::SourceChanged { .. }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn a_foreign_object_in_a_partial_namespace_is_refused() {
    let fx = fixture(true).await;
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let failing = source_object_key(
        &namespace,
        "fleets/groceries/r2/default/hello.txt",
        &super::super::export::store::sha256_hex(b"hello"),
    );
    fx.dest
        .memory_state()
        .lock()
        .unwrap()
        .fail_puts
        .insert(failing);
    assert!(pin(&fx).await.is_err());
    let foreign = destination_key(&namespace, "objects/not-in-inventory/abc");
    fx.dest
        .put_bytes(&foreign, b"x", &json_headers())
        .await
        .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::Dirty { .. }), "{error}");
}

#[tokio::test]
async fn a_finished_heartbeat_task_reports_its_failure() {
    let mut task = Some(tokio::spawn(async {
        Err::<(), PinError>(PinError::Config("ownership lost".into()))
    }));
    tokio::task::yield_now().await;
    let error = check_heartbeat(&mut task).await.unwrap_err();
    assert!(matches!(error, PinError::Config(_)), "{error}");
}

#[tokio::test]
async fn lifecycle_policy_and_cron_are_in_the_metadata_snapshot() {
    let fx = fixture(true).await;
    sqlx::query(
        "INSERT INTO app_hosted_policy \
         (app_id, generation, ready_generation, applied_index, demote_domains, updated_at) \
         VALUES (?1, 4, 3, 'noindex', 1, 1700000000000)",
    )
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO app_cron (app_id, expr, next_at) VALUES (?1, '*/5 * * * *', 1700000300000)",
    )
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    pin(&fx).await.unwrap();
    let metadata = decrypted_metadata(&fx, &manifest(&fx));
    let policy = metadata.lifecycle.hosted_policy.unwrap();
    assert_eq!(policy.generation, 4);
    assert_eq!(policy.ready_generation, 3);
    assert_eq!(policy.applied_index.as_deref(), Some("noindex"));
    assert!(policy.demote_domains);
    assert_eq!(metadata.lifecycle.cron.len(), 1);
    assert_eq!(metadata.lifecycle.cron[0].expr, "*/5 * * * *");
    assert_eq!(metadata.lifecycle.cron[0].next_at, 1700000300000);
}

#[tokio::test]
async fn protected_resume_validation_never_touches_the_spool() {
    let fx = fixture(true).await;
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let source_key = "fleets/groceries/fleet/peer-auth.json";
    let (_, fetched) = fx
        .source
        .fetch_bounded_memory(source_key, 1024 * 1024)
        .await
        .unwrap();
    let listed = vec![source_object_key(&namespace, source_key, &fetched.sha256)];
    let inventory = source_inventory(&fx.source, "groceries").await.unwrap();
    let spool = fx.spool_dir.with_extension("not-a-directory");
    std::fs::write(&spool, b"x").unwrap();
    let ctx = PinContext {
        spool_dir: &spool,
        ..ctx(&fx)
    };
    validate_partial_listing(&ctx, &namespace, &listed, &inventory, &fx.app)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_orphan_completed_manifest_is_adopted_after_the_effect_is_lost() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    remove_effect_for_crash_test(&fx, MANIFEST_EFFECT).await;
    remove_effect_for_crash_test(&fx, PREFLIGHT_EFFECT).await;
    let adopted = pin(&fx).await.unwrap();
    assert!(adopted.replay);
    let locator = recorded_locator(&fx).await;
    assert_eq!(locator.manifest_sha256, adopted.receipt.manifest_sha256);
    assert_eq!(locator.manifest_key, adopted.receipt.manifest_key);
}

#[tokio::test]
async fn an_orphan_manifest_that_fails_validation_is_refused() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    remove_effect_for_crash_test(&fx, MANIFEST_EFFECT).await;
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let manifest_key = destination_key(&namespace, "manifest.json");
    let state = fx.dest.memory_state();
    {
        let mut state = state.lock().unwrap();
        let headers = state.objects.get_mut(&manifest_key).unwrap().1.clone();
        state
            .objects
            .insert(manifest_key, (b"not-a-manifest".to_vec(), headers));
    }
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::ManifestDamaged { .. }), "{error}");
}

#[tokio::test]
async fn a_replayed_manifest_must_keep_its_pin_headers() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    let namespace = pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id);
    let manifest_key = destination_key(&namespace, "manifest.json");
    let state = fx.dest.memory_state();
    {
        let mut state = state.lock().unwrap();
        state.objects.get_mut(&manifest_key).unwrap().1.clear();
    }
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::ManifestDamaged { .. }), "{error}");
}

#[tokio::test]
async fn a_source_key_with_s3_punctuation_is_hashed_in_the_pin() {
    let fx = fixture(true).await;
    let source_key = "fleets/groceries/r2/default/a?b#c.txt";
    fx.source
        .put_bytes(source_key, b"punctuated", &json_headers())
        .await
        .unwrap();
    pin(&fx).await.unwrap();
    let manifest = manifest(&fx);
    let object = manifest
        .objects
        .iter()
        .find(|object| object.source_key.as_deref() == Some(source_key))
        .unwrap();
    assert!(!object.key.contains("a?b#c"));
    assert_eq!(
        object.key,
        source_object_key(
            &pin_namespace(&fx.destination, &fx.app.slug, &fx.operation.operation_id),
            source_key,
            &object.sha256
        )
    );
}

#[tokio::test]
async fn a_first_pin_after_a_rename_is_refused_before_any_write() {
    let fx = fixture(true).await;
    sqlx::query("UPDATE app SET slug = 'pantry' WHERE id = ?1")
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let renamed = crate::apps::get_by_id(&fx.pool, &fx.app.id)
        .await
        .unwrap()
        .unwrap();
    let error = pin_native_app(
        ctx(&fx),
        &renamed,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PinError::SourceChanged { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn the_git_bundle_must_equal_the_recorded_bundle_key() {
    let fx = fixture(true).await;
    let source_key = "git/groceries/MANIFEST.json";
    let (bytes, _) = fx
        .source
        .fetch_bounded_memory(source_key, 1024 * 1024)
        .await
        .unwrap();
    let mut manifest: crate::platform::git::manifest::Manifest =
        serde_json::from_slice(&bytes).unwrap();
    let main = manifest.main.as_mut().unwrap();
    let wrong = format!("git/groceries/main/{}.bundle", "0".repeat(40));
    fx.source
        .put_bytes(&wrong, b"not-a-bundle", &json_headers())
        .await
        .unwrap();
    main.bundle = wrong;
    let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    fx.source
        .put_bytes(source_key, &bytes, &json_headers())
        .await
        .unwrap();
    let error = pin(&fx).await.unwrap_err();
    assert!(matches!(error, PinError::SourceChanged { .. }), "{error}");
    assert_eq!(fx.dest.put_count(), 0);
}

#[tokio::test]
async fn replay_works_after_rename_and_activation_together() {
    let fx = fixture(true).await;
    let first = pin(&fx).await.unwrap();
    sqlx::query("UPDATE app SET slug = 'pantry' WHERE id = ?1")
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let claim = migration::claim(
        &fx.pool,
        &fx.operation.operation_id,
        "test-completer",
        Duration::from_secs(120),
    )
    .await
    .unwrap();
    for phase in [
        migration::Phase::Imported,
        migration::Phase::Activated,
        migration::Phase::Completed,
    ] {
        migration::transition(
            &fx.pool,
            &fx.operation.operation_id,
            &claim,
            phase,
            Some("test activation"),
        )
        .await
        .unwrap();
    }
    migration::release_claim(&fx.pool, &fx.operation.operation_id, &claim)
        .await
        .unwrap();
    let renamed = crate::apps::get_by_id(&fx.pool, &fx.app.id)
        .await
        .unwrap()
        .unwrap();
    let replay = pin_native_app(
        ctx(&fx),
        &renamed,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap();
    assert!(replay.replay);
    assert_eq!(replay.receipt, first.receipt);
}

#[test]
fn the_whole_outer_root_is_reserved() {
    for prefix in [
        "outer",
        "outer/exports",
        "outer/backups",
        "outer/state",
        "outer/state/native-pins",
    ] {
        assert!(
            validate_operator_prefix(prefix).is_err(),
            "{prefix:?} must be reserved"
        );
    }
}

#[tokio::test]
async fn an_orphan_is_adopted_after_a_rename() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    remove_effect_for_crash_test(&fx, MANIFEST_EFFECT).await;
    remove_effect_for_crash_test(&fx, PREFLIGHT_EFFECT).await;
    sqlx::query("UPDATE app SET slug = 'pantry' WHERE id = ?1")
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let renamed = crate::apps::get_by_id(&fx.pool, &fx.app.id)
        .await
        .unwrap()
        .unwrap();
    let adopted = pin_native_app(
        ctx(&fx),
        &renamed,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
    )
    .await
    .unwrap();
    assert!(adopted.replay);
    assert_eq!(adopted.receipt.slug, "groceries");
    assert_eq!(adopted.receipt.manifest_key, manifest_key(&fx));
}

#[tokio::test]
async fn an_orphan_is_adopted_after_the_operation_advances() {
    let fx = fixture(true).await;
    pin(&fx).await.unwrap();
    remove_effect_for_crash_test(&fx, MANIFEST_EFFECT).await;
    remove_effect_for_crash_test(&fx, PREFLIGHT_EFFECT).await;
    let claim = migration::claim(
        &fx.pool,
        &fx.operation.operation_id,
        "test-advance",
        Duration::from_secs(120),
    )
    .await
    .unwrap();
    migration::transition(
        &fx.pool,
        &fx.operation.operation_id,
        &claim,
        migration::Phase::Imported,
        Some("advanced before adoption"),
    )
    .await
    .unwrap();
    migration::release_claim(&fx.pool, &fx.operation.operation_id, &claim)
        .await
        .unwrap();

    let imported = pin(&fx).await.unwrap();
    assert!(imported.replay);

    remove_effect_for_crash_test(&fx, MANIFEST_EFFECT).await;
    remove_effect_for_crash_test(&fx, PREFLIGHT_EFFECT).await;
    let claim = migration::claim(
        &fx.pool,
        &fx.operation.operation_id,
        "test-advance",
        Duration::from_secs(120),
    )
    .await
    .unwrap();
    migration::transition(
        &fx.pool,
        &fx.operation.operation_id,
        &claim,
        migration::Phase::Activated,
        Some("advanced before adoption"),
    )
    .await
    .unwrap();
    migration::release_claim(&fx.pool, &fx.operation.operation_id, &claim)
        .await
        .unwrap();
    sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'p1' WHERE id = ?1")
        .bind(&fx.app.id)
        .execute(&fx.pool)
        .await
        .unwrap();

    let activated = pin(&fx).await.unwrap();
    assert!(activated.replay);
    assert_eq!(
        activated.receipt.manifest_sha256,
        imported.receipt.manifest_sha256
    );
}

#[tokio::test]
async fn mid_pin_git_wal_drift_is_source_changed() {
    let fx = fixture(true).await;
    let inventory = source_inventory(&fx.source, "groceries").await.unwrap();
    let before = read_git_wal(&fx.source, &fx.git, "groceries", &inventory)
        .await
        .unwrap()
        .unwrap();
    let manifest_key = "git/groceries/MANIFEST.json";
    let (mut bytes, _) = fx
        .source
        .fetch_bounded_memory(manifest_key, 1024 * 1024)
        .await
        .unwrap();
    bytes.extend_from_slice(b"\n");
    fx.source
        .put_bytes(manifest_key, &bytes, &json_headers())
        .await
        .unwrap();
    let after = read_git_wal(&fx.source, &fx.git, "groceries", &inventory)
        .await
        .unwrap();
    let error = require_stable_git_wal(&before, after.as_ref()).unwrap_err();
    assert!(matches!(error, PinError::SourceChanged { .. }), "{error}");
}

#[tokio::test]
async fn a_supplied_claim_is_borrowed_and_replayed_without_releasing_it() {
    let fx = fixture(true).await;
    let claim = migration::claim(
        &fx.pool,
        &fx.operation.operation_id,
        "move-test",
        Duration::from_secs(120),
    )
    .await
    .unwrap();
    let first = pin_native_app_with_claim(
        ctx(&fx),
        &fx.app,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
        &claim,
    )
    .await
    .unwrap();
    assert!(!first.replay);
    let owned = migration::get(&fx.pool, &fx.operation.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        owned.owner_instance_id.as_deref(),
        Some("move-test"),
        "the pin must not release a caller's claim"
    );
    assert_eq!(owned.owner_generation, claim.generation);

    let replay = pin_native_app_with_claim(
        ctx(&fx),
        &fx.app,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
        &claim,
    )
    .await
    .unwrap();
    assert!(replay.replay);
    assert_eq!(replay.receipt, first.receipt);
    let owned = migration::get(&fx.pool, &fx.operation.operation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        owned.owner_instance_id.as_deref(),
        Some("move-test"),
        "a replay under the supplied claim must not release it either"
    );
}

#[tokio::test]
async fn a_released_claim_cannot_write_the_pin() {
    let fx = fixture(true).await;
    let claim = migration::claim(
        &fx.pool,
        &fx.operation.operation_id,
        "move-test",
        Duration::from_secs(120),
    )
    .await
    .unwrap();
    migration::release_claim(&fx.pool, &fx.operation.operation_id, &claim)
        .await
        .unwrap();
    let error = pin_native_app_with_claim(
        ctx(&fx),
        &fx.app,
        &fx.destination,
        &fx.dest,
        &fx.operation.operation_id,
        &claim,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PinError::Internal(_)), "{error}");
    assert_eq!(fx.dest.put_count(), 0, "a stale claim writes nothing");
    let locator: Option<String> = sqlx::query_scalar(
        "SELECT detail FROM app_migration_effect WHERE operation_id = ?1 AND effect_key = ?2",
    )
    .bind(&fx.operation.operation_id)
    .bind(MANIFEST_EFFECT)
    .fetch_optional(&fx.pool)
    .await
    .unwrap();
    assert!(
        locator.is_none(),
        "no locator may be recorded by a stale claim"
    );
}
