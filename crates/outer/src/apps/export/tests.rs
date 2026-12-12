use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use super::artifact::*;
use super::source::RuntimeLimits;
use super::store::{Keys, StoreLocator};
use super::*;

struct Fixture {
    _dir: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    deploy: crate::store::Store,
    source: TransferStore,
    dest: TransferStore,
    git: crate::platform::git::GitConfig,
    app: crate::apps::App,
    cfg: DestinationConfig,
    spool_dir: std::path::PathBuf,
}

fn locator(bucket: &str) -> StoreLocator {
    StoreLocator {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: bucket.to_string(),
        region: "auto".to_string(),
    }
}

fn dest_config(prefix: &str) -> DestinationConfig {
    DestinationConfig {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "artifacts".to_string(),
        prefix: prefix.to_string(),
        region: "auto".to_string(),
        keys: Keys::new("key", "secret", None),
    }
}

async fn fixture() -> Fixture {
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
    let deploy = crate::store::Store::memory();
    deploy
        .put(
            "fleets/groceries/deploy/current.json",
            br#"{"prefix":"deploy/outer-app/v1"}"#.to_vec(),
        )
        .await
        .unwrap();
    deploy
        .put(
            "fleets/groceries/deploy/outer-app/v1/manifest.json",
            br#"{"main_module":"index.js","raw_metadata":{"bindings":[{"type":"d1","name":"DB","database_name":"groceries-db","database_id":"db-id-1"}]}}"#.to_vec(),
        )
        .await
        .unwrap();
    let source = TransferStore::memory(locator("outer"));
    let dest = TransferStore::memory(locator("artifacts"));
    let git = crate::platform::git::GitConfig::new(dir.path().join("git"), None);
    let spool_dir = dir.path().join("spool");
    std::fs::create_dir_all(&spool_dir).unwrap();
    Fixture {
        _dir: dir,
        pool,
        deploy,
        source,
        dest,
        git,
        app,
        cfg: dest_config("exports/groceries"),
        spool_dir,
    }
}

async fn seed_source(fx: &Fixture) {
    let json = vec![("content-type".to_string(), "application/json".to_string())];
    fx.source
        .put_bytes(
            "fleets/groceries/cells/c1/own.json",
            br#"{"node":"node-a","epoch":3}"#,
            &json,
        )
        .await
        .unwrap();
    let cell = vec![
        (
            "content-type".to_string(),
            "application/octet-stream".to_string(),
        ),
        ("x-amz-meta-cello-kind".to_string(), "ltx".to_string()),
    ];
    fx.source
        .put_bytes("fleets/groceries/cells/c1/ltx/0001", b"cell-bytes", &cell)
        .await
        .unwrap();
    let text = vec![("content-type".to_string(), "text/plain".to_string())];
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
}

fn ctx<'a>(fx: &'a Fixture, limits: &'a RuntimeLimits<'a>) -> ExportContext<'a> {
    ExportContext {
        pool: &fx.pool,
        deploy_store: &fx.deploy,
        source_store: &fx.source,
        dest_store: &fx.dest,
        git: &fx.git,
        limits: *limits,
        spool_dir: &fx.spool_dir,
    }
}

async fn complete_stop(pool: &sqlx::SqlitePool, app_id: &str, code: Option<i32>) {
    for _ in 0..600 {
        let row: Option<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT operation_id, stop_requested_at, stop_completed_at FROM app_migration \
             WHERE app_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
        )
        .bind(app_id)
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some((id, Some(_), None)) = row {
            crate::apps::migration::complete_stop(pool, &id, code, "test stop")
                .await
                .unwrap();
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("export never requested a stop");
}

async fn export_with_certified_stop(
    fx: &Fixture,
    operation: Option<&str>,
) -> Result<Exported, ArtifactError> {
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let future = export_native_app(ctx(fx, &limits), &fx.app, &fx.cfg, operation);
    let (result, ()) = tokio::join!(future, complete_stop(&fx.pool, &fx.app.id, Some(0)));
    result
}

/// A minimal verifier for the rules Noite #452 enforces: key derivation,
/// owner-per-cell, D1 cell identity, counts, exclusions and receipts.
async fn assert_artifact_valid(fx: &Fixture, plan_prefix: &str, receipt: &ExportReceipt) {
    assert_eq!(receipt.destination.prefix, plan_prefix);
    let manifest_key = format!("{plan_prefix}/manifest.json");
    assert_eq!(receipt.manifest_key, manifest_key);
    let manifest: Manifest = {
        let bytes = fx
            .dest
            .memory_state()
            .lock()
            .unwrap()
            .objects
            .get(&manifest_key)
            .expect("manifest written")
            .0
            .clone();
        serde_json::from_slice(&bytes).unwrap()
    };
    assert_eq!(manifest.format, MANIFEST_FORMAT);
    assert_eq!(manifest.fence_id, receipt.fence_id);
    assert_eq!(manifest.operation_key, receipt.operation_key);
    assert_eq!(manifest.destination, receipt.destination);
    assert_eq!(manifest.source.fleet_prefix, "fleets/groceries/");
    assert_eq!(manifest.counts.objects, receipt.objects);
    assert_eq!(manifest.counts.bytes, receipt.bytes);
    assert_eq!(manifest.objects.len() as u64, receipt.objects);
    let sum: u64 = manifest.objects.iter().map(|o| o.size).sum();
    assert_eq!(sum, receipt.bytes);
    assert!(!manifest.wake.exported);
    assert_eq!(manifest.snapshot.detail, SNAPSHOT_DETAIL);
    assert_eq!(manifest.excluded.len(), EXCLUDED.len());
    assert_eq!(receipt.cells, manifest.cells);
    assert_eq!(receipt.d1, manifest.d1);
    assert_eq!(receipt.git, manifest.git);
    assert_eq!(receipt.secrets, manifest.secrets);

    let mut keys = BTreeSet::new();
    for object in &manifest.objects {
        assert!(keys.insert(object.key.clone()), "duplicate {}", object.key);
        assert!(object.headers.contains_key("content-type"));
        match object.kind.as_str() {
            "cell" | "r2" | "kv-blob" | "kv-blob-v2" => {
                let source = object.source_key.as_deref().expect("source key");
                assert_eq!(object.key, format!("{plan_prefix}/{source}"));
            }
            // The verifier compares these generated objects' header sets for
            // equality, not a subset: one extra or missing name is refused.
            "owner" => {
                assert!(object.key.ends_with("/own.json"));
                assert_eq!(
                    object.headers,
                    BTreeMap::from([("content-type".to_string(), "application/json".to_string())]),
                    "{}",
                    object.key
                );
            }
            "project" => {
                assert_eq!(object.key, format!("{plan_prefix}/project.json"));
                assert_eq!(
                    object.headers,
                    BTreeMap::from([
                        ("content-type".to_string(), "application/json".to_string()),
                        ("x-amz-meta-noite-kind".to_string(), "project".to_string()),
                    ])
                );
            }
            "git" => {
                assert_eq!(object.key, format!("{plan_prefix}/git/groceries.bundle"));
                assert_eq!(
                    object.headers.get("content-type").map(String::as_str),
                    Some("application/x-git-bundle")
                );
                assert_eq!(
                    object
                        .headers
                        .get("x-amz-meta-noite-kind")
                        .map(String::as_str),
                    Some("git-bundle")
                );
                assert_eq!(
                    object.headers.get("x-amz-meta-noite-sha256"),
                    manifest.git.sha256.as_ref()
                );
                assert_eq!(
                    object.headers.get("x-amz-meta-noite-head"),
                    manifest.git.head.as_ref().filter(|head| {
                        !head.is_empty()
                            && head.len() <= 1024
                            && head.bytes().all(|b| (0x20..=0x7e).contains(&b))
                    })
                );
            }
            other => panic!("unexpected kind {other}"),
        }
        let (bytes, _) = fx
            .dest
            .fetch_bounded(&object.key, MAX_MANIFEST_BYTES)
            .await
            .unwrap();
        assert_eq!(bytes.len() as u64, object.size);
        assert_eq!(super::store::sha256_hex(&bytes), object.sha256);
    }
    for cell in &manifest.cells {
        assert!(manifest.objects.iter().any(|o| o.kind == "owner"
            && o.key
                == format!(
                    "{plan_prefix}/fleets/groceries/cells/{}/own.json",
                    cell.cell
                )));
    }
    for d1 in &manifest.d1 {
        assert_eq!(d1.cell, d1_cell_scope(&d1.identity));
        assert_eq!(
            d1.key_prefix,
            format!("{plan_prefix}/fleets/groceries/cells/{}", d1.cell)
        );
        assert_eq!(d1.verification, "required_at_import");
    }
    assert!(!manifest.secrets.exported);
    assert!(manifest.secrets.reset_required);
}

#[tokio::test]
async fn exports_a_certified_native_artifact_and_replays_without_writes() {
    let fx = fixture().await;
    seed_source(&fx).await;
    let exported = export_with_certified_stop(&fx, None).await.unwrap();
    assert!(!exported.replay);
    assert_artifact_valid(&fx, "exports/groceries", &exported.receipt).await;
    assert_eq!(exported.receipt.cells.len(), 1);
    assert_eq!(exported.receipt.cells[0].epoch, 3);
    assert_eq!(exported.receipt.cells[0].node, "node-a");
    assert_eq!(exported.receipt.d1.len(), 1);
    assert_eq!(exported.receipt.d1[0].binding.as_deref(), Some("DB"));
    assert_eq!(exported.receipt.git.state, "empty");

    // Replay: the same operation returns the stored receipt with no PUTs.
    let puts = fx.dest.put_count();
    let replay = export_native_app(
        ctx(
            &fx,
            &RuntimeLimits {
                memory_mb: 1024,
                cpu_max: "50000 100000",
                sleep_after_secs: 900,
            },
        ),
        &fx.app,
        &fx.cfg,
        Some(&exported.operation_id),
    )
    .await
    .unwrap();
    assert!(replay.replay);
    assert_eq!(replay.receipt, exported.receipt);
    assert_eq!(fx.dest.put_count(), puts, "a replay copied again");

    let state: String = sqlx::query_scalar("SELECT migration_state FROM app WHERE id = ?1")
        .bind(&fx.app.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(state, "migrating", "the source stays fenced through export");
}

/// The released Cello 0.3.9 goldens Noite's resolver pins. A drifted
/// derivation addresses an unrelated cell, and the importer finds no D1 bytes
/// there, so the pin is the only thing standing between a refactor and a
/// silently empty database at cutover.
#[test]
fn d1_cell_scope_matches_released_cello_goldens() {
    assert_eq!(
        d1_cell_scope("orders"),
        "__D1Database:90ab46bbcb2db415216c967331ab44bcdd0dfe8677acbc3f41578110dce4f484"
    );
    assert_eq!(
        d1_cell_scope("shop-db"),
        "__D1Database:546ab179d0766231cddbdca6df511fc22f607070999fc659b5dec6f228c69fcf"
    );
    assert_eq!(
        d1_cell_scope("8f1c2d4a-9b3e-4f5a-9c7d-1e2f3a4b5c6d"),
        "__D1Database:d3c41d5b5d8aa5115c9fbe0cd8e5e5ef3dde4e925c0bf38587ea68e6523235e5"
    );
    // The binding name never changes the address.
    assert_ne!(d1_cell_scope("orders"), d1_cell_scope("ORDERS"));
}

#[tokio::test]
async fn a_dirty_destination_refuses_before_the_source_is_fenced() {
    let fx = fixture().await;
    seed_source(&fx).await;
    fx.dest
        .put_bytes(
            "exports/groceries/foreign.txt",
            b"x",
            &[("content-type".to_string(), "text/plain".to_string())],
        )
        .await
        .unwrap();
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let err = export_native_app(ctx(&fx, &limits), &fx.app, &fx.cfg, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ArtifactError::DestinationNotEmpty), "{err}");
    let state: String = sqlx::query_scalar("SELECT migration_state FROM app WHERE id = ?1")
        .bind(&fx.app.id)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    assert_eq!(
        state, "none",
        "a dirty destination must not fence the source"
    );
}

#[tokio::test]
async fn an_in_flight_deploy_refuses_before_the_fence() {
    let fx = fixture().await;
    seed_source(&fx).await;
    sqlx::query(
        "INSERT INTO deploy (id, app_id, sha, status, created_at) \
         VALUES ('dep-1', ?1, 'abcdef0', 'building', 1)",
    )
    .bind(&fx.app.id)
    .execute(&fx.pool)
    .await
    .unwrap();
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let err = export_native_app(ctx(&fx, &limits), &fx.app, &fx.cfg, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ArtifactError::DeployInFlight { .. }), "{err}");
    let (fence, state): (Option<i64>, String) = sqlx::query_as(
        "SELECT fence_epoch, migration_state FROM app_migration \
                        m JOIN app a ON a.id = m.app_id WHERE m.app_id = ?1",
    )
    .bind(&fx.app.id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(fence, None);
    assert_eq!(state, "none");
}

#[tokio::test]
async fn an_unsettled_console_d1_mutation_refuses_before_the_first_put() {
    let fx = fixture().await;
    seed_source(&fx).await;
    // An admitted console D1 mutation whose outcome is unknown: the
    // durable intent is armed and never cleared. The fence is set by the
    // export itself; because `arm_d1` admits only a `none` marker, this row
    // can only have been armed before the fence.
    let intent = crate::apps::data_intent::arm_d1(
        &fx.pool,
        &fx.app.id,
        crate::apps::data_intent::Operation::Put,
    )
    .await
    .unwrap();

    let err = export_with_certified_stop(&fx, None).await.unwrap_err();
    assert!(
        matches!(err, ArtifactError::DataIntentUnsettled { count: 1, .. }),
        "{err}"
    );
    // Fail-before: nothing reached the artifact destination.
    assert!(
        fx.dest.memory_state().lock().unwrap().objects.is_empty(),
        "certification refused before the first destination PUT"
    );
    // The failed operation keeps the fence and the armed intent.
    let (phase, state): (String, String) = sqlx::query_as(
        "SELECT m.phase, a.migration_state FROM app_migration m \
         JOIN app a ON a.id = m.app_id WHERE m.app_id = ?1",
    )
    .bind(&fx.app.id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(phase, "failed");
    assert_eq!(state, "failed");
    assert_eq!(
        crate::apps::data_intent::unsettled(&fx.pool, &fx.app.id)
            .await
            .unwrap(),
        1
    );

    // A definitive backend success is the only thing that releases it, after
    // which a fresh export is no longer blocked by this gate.
    crate::apps::data_intent::clear(&fx.pool, &intent)
        .await
        .unwrap();
    assert_eq!(
        crate::apps::data_intent::unsettled(&fx.pool, &fx.app.id)
            .await
            .unwrap(),
        0
    );
    // The failed operation stays terminal; the helper itself is what a resumed
    // non-terminal operation consults.
    assert!(super::certify_data_intents(&fx.pool, &fx.app).await.is_ok());
}

#[tokio::test]
async fn an_unsettled_git_publication_refuses_before_the_first_put() {
    let fx = fixture().await;
    seed_source(&fx).await;
    // A native manifest PUT whose acknowledgement was lost: the durable Git
    // intent is armed and never cleared. It was armed before the export's
    // fence, which is the only ordering the arm transaction admits.
    let intent = crate::apps::data_intent::arm_git(
        &fx.pool,
        &fx.app.id,
        crate::apps::data_intent::GitOperation::PublishMain,
        &fx.app.slug,
    )
    .await
    .unwrap();

    let err = export_with_certified_stop(&fx, None).await.unwrap_err();
    assert!(
        matches!(err, ArtifactError::DataIntentUnsettled { count: 1, .. }),
        "{err}"
    );
    assert!(
        fx.dest.memory_state().lock().unwrap().objects.is_empty(),
        "certification refused before the first destination PUT"
    );
    assert_eq!(
        crate::apps::data_intent::unsettled_git(&fx.pool, &fx.app.id)
            .await
            .unwrap(),
        1
    );
    // Only a direct PUT success or a proven no-effect outcome may clear it.
    crate::apps::data_intent::clear_git(&fx.pool, &intent)
        .await
        .unwrap();
    assert!(super::certify_data_intents(&fx.pool, &fx.app).await.is_ok());
}

#[tokio::test]
async fn an_unsettled_native_d1_mutation_refuses_before_the_first_put() {
    let fx = fixture().await;
    seed_source(&fx).await;
    // An admitted native D1 write whose `cello d1 execute` outcome is
    // unknown: the durable intent is armed before the export's fence, which
    // is the only ordering `arm_d1` admits. It must block certification
    // exactly like an R2 intent, before any destination PUT, through the
    // same single aggregate the exporter reads.
    let intent = crate::apps::data_intent::arm_d1(
        &fx.pool,
        &fx.app.id,
        crate::apps::data_intent::Operation::Put,
    )
    .await
    .unwrap();

    let err = export_with_certified_stop(&fx, None).await.unwrap_err();
    assert!(
        matches!(err, ArtifactError::DataIntentUnsettled { count: 1, .. }),
        "{err}"
    );
    assert!(
        fx.dest.memory_state().lock().unwrap().objects.is_empty(),
        "certification refused before the first destination PUT"
    );
    assert_eq!(
        crate::apps::data_intent::unsettled(&fx.pool, &fx.app.id)
            .await
            .unwrap(),
        1
    );
    crate::apps::data_intent::clear(&fx.pool, &intent)
        .await
        .unwrap();
    assert!(super::certify_data_intents(&fx.pool, &fx.app).await.is_ok());
}

#[tokio::test]
async fn an_unsettled_domain_change_refuses_before_the_first_put() {
    let fx = fixture().await;
    seed_source(&fx).await;
    // A native custom-domain add whose Cloudflare create outcome is unknown:
    // the durable intent is armed before the export's fence. It must block
    // certification through the same single aggregate as R2/D1/Git.
    let intent = crate::apps::data_intent::arm_domain(
        &fx.pool,
        &fx.app.id,
        crate::apps::data_intent::DomainOperation::Add,
        "shop.example.com",
        None,
    )
    .await
    .unwrap();

    let err = export_with_certified_stop(&fx, None).await.unwrap_err();
    assert!(
        matches!(err, ArtifactError::DataIntentUnsettled { count: 1, .. }),
        "{err}"
    );
    assert!(
        fx.dest.memory_state().lock().unwrap().objects.is_empty(),
        "certification refused before the first destination PUT"
    );
    assert_eq!(
        crate::apps::data_intent::unsettled(&fx.pool, &fx.app.id)
            .await
            .unwrap(),
        1
    );
    crate::apps::data_intent::clear_domain(&fx.pool, &intent)
        .await
        .unwrap();
    assert!(super::certify_data_intents(&fx.pool, &fx.app).await.is_ok());
}

#[tokio::test]
async fn an_uncertified_stop_fails_the_operation_and_keeps_the_fence() {
    let fx = fixture().await;
    seed_source(&fx).await;
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let future = export_native_app(ctx(&fx, &limits), &fx.app, &fx.cfg, None);
    let (result, ()) = tokio::join!(future, complete_stop(&fx.pool, &fx.app.id, Some(4)));
    let err = result.unwrap_err();
    assert!(
        matches!(err, ArtifactError::StopNotCertified { .. }),
        "{err}"
    );
    let (phase, state): (String, String) = sqlx::query_as(
        "SELECT m.phase, a.migration_state FROM app_migration m \
         JOIN app a ON a.id = m.app_id WHERE m.app_id = ?1",
    )
    .bind(&fx.app.id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    assert_eq!(phase, "failed");
    assert_eq!(state, "failed");
}

#[tokio::test]
async fn a_headerless_ltx_object_is_copied_with_the_default_content_type() {
    let fx = fixture().await;
    seed_source(&fx).await;
    // A real-shaped Cello LTX replica: only `litestream-timestamp` metadata,
    // no content type. The export must synthesize the documented default
    // instead of refusing, and every later step must use that same set.
    let ltx_key = "fleets/groceries/cells/c1/ltx/0002";
    let body = b"LTX header and wal pages".to_vec();
    fx.source.memory_state().lock().unwrap().objects.insert(
        ltx_key.to_string(),
        (
            body.clone(),
            BTreeMap::from([(
                "x-amz-meta-litestream-timestamp".to_string(),
                "0000000000000001".to_string(),
            )]),
        ),
    );

    let exported = export_with_certified_stop(&fx, None).await.unwrap();
    assert_artifact_valid(&fx, "exports/groceries", &exported.receipt).await;

    let (manifest_bytes, _) = fx
        .dest
        .fetch_bounded(&exported.receipt.manifest_key, MAX_MANIFEST_BYTES)
        .await
        .unwrap();
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes).unwrap();
    let entry = manifest
        .objects
        .iter()
        .find(|object| object.source_key.as_deref() == Some(ltx_key))
        .expect("the LTX object is in the manifest");
    assert_eq!(
        entry.headers.get("content-type").map(String::as_str),
        Some(super::source::DEFAULT_CONTENT_TYPE)
    );
    assert_eq!(
        entry
            .headers
            .get("x-amz-meta-litestream-timestamp")
            .map(String::as_str),
        Some("0000000000000001")
    );
    assert_eq!(
        entry.headers.len(),
        2,
        "no other header may be synthesized: {:?}",
        entry.headers
    );
    assert_eq!(entry.size, body.len() as u64);
    assert_eq!(entry.sha256, super::store::sha256_hex(&body));

    // The copied object is byte-identical and carries the recorded header set.
    let dest_key = format!("exports/groceries/{ltx_key}");
    assert_eq!(entry.key, dest_key);
    let (copied, copied_headers) = {
        let state = fx.dest.memory_state();
        let state = state.lock().unwrap();
        let (bytes, headers) = state
            .objects
            .get(&dest_key)
            .expect("the LTX object was copied")
            .clone();
        (bytes, headers)
    };
    assert_eq!(copied, body);
    assert_eq!(copied_headers, entry.headers);

    // A replay returns the same receipt without writing anything.
    let puts = fx.dest.put_count();
    let replay = export_native_app(
        ctx(
            &fx,
            &RuntimeLimits {
                memory_mb: 1024,
                cpu_max: "50000 100000",
                sleep_after_secs: 900,
            },
        ),
        &fx.app,
        &fx.cfg,
        Some(&exported.operation_id),
    )
    .await
    .unwrap();
    assert!(replay.replay);
    assert_eq!(replay.receipt, exported.receipt);
    assert_eq!(fx.dest.put_count(), puts, "a replay copied again");
}

#[tokio::test]
async fn a_recorded_manifest_that_no_longer_matches_refuses_the_replay() {
    let fx = fixture().await;
    seed_source(&fx).await;
    let exported = export_with_certified_stop(&fx, None).await.unwrap();
    let key = exported.receipt.manifest_key.clone();
    fx.dest
        .memory_state()
        .lock()
        .unwrap()
        .objects
        .get_mut(&key)
        .unwrap()
        .0 = b"tampered".to_vec();
    let puts = fx.dest.put_count();
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let err = export_native_app(
        ctx(&fx, &limits),
        &fx.app,
        &fx.cfg,
        Some(&exported.operation_id),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ArtifactError::Journal { .. }), "{err}");
    assert_eq!(fx.dest.put_count(), puts);
}

#[tokio::test]
async fn a_different_destination_cannot_resume_the_operation() {
    let fx = fixture().await;
    seed_source(&fx).await;
    let exported = export_with_certified_stop(&fx, None).await.unwrap();
    let other = dest_config("exports/other");
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let err = export_native_app(
        ctx(&fx, &limits),
        &fx.app,
        &other,
        Some(&exported.operation_id),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{err}").contains("different artifact destination"),
        "{err}"
    );
}

#[tokio::test]
async fn a_crashed_copy_resumes_without_recopying_finished_objects() {
    let fx = fixture().await;
    seed_source(&fx).await;
    // A headerless LTX replica sorts before the failing object, so the resume
    // must verify it against the same synthesized header set it recorded.
    let ltx_key = "fleets/groceries/cells/c1/ltx/0002";
    fx.source.memory_state().lock().unwrap().objects.insert(
        ltx_key.to_string(),
        (
            b"LTX header and wal pages".to_vec(),
            BTreeMap::from([(
                "x-amz-meta-litestream-timestamp".to_string(),
                "0000000000000001".to_string(),
            )]),
        ),
    );
    let labels = serde_json::json!({
        "endpoint": fx.cfg.endpoint,
        "bucket": fx.cfg.bucket,
        "prefix": fx.cfg.prefix,
    });
    let spec = crate::apps::migration::NewOperation {
        app_id: &fx.app.id,
        destination: "artifact",
        dest_project_id: None,
        dest_labels: &labels,
        actor_uid: 1000,
        actor_host: "test",
    };
    let op = crate::apps::migration::create(&fx.pool, &spec, None)
        .await
        .unwrap();
    let claim = crate::apps::migration::claim(
        &fx.pool,
        &op.operation_id,
        "test-crash",
        Duration::from_secs(600),
    )
    .await
    .unwrap();
    crate::apps::migration::set_fence(&fx.pool, &op.operation_id, &claim)
        .await
        .unwrap();
    crate::apps::migration::request_stop(&fx.pool, &op.operation_id, &claim)
        .await
        .unwrap();
    crate::apps::migration::complete_stop(&fx.pool, &op.operation_id, Some(0), "test")
        .await
        .unwrap();
    crate::apps::migration::transition(
        &fx.pool,
        &op.operation_id,
        &claim,
        crate::apps::migration::Phase::Stopped,
        Some("test"),
    )
    .await
    .unwrap();

    // Fail one planned data object's PUT after earlier objects succeeded.
    let failed_key = "exports/groceries/fleets/groceries/r2/default/hello.txt";
    fx.dest
        .memory_state()
        .lock()
        .unwrap()
        .fail_puts
        .insert(failed_key.to_string());
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let err = copy_artifact(
        &ctx(&fx, &limits),
        &fx.app,
        &fx.cfg,
        &fx.dest,
        &fx.source,
        &op.operation_id,
        &claim,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ArtifactError::Transfer(_)), "{err}");
    // The source never stopped serving; the journal row is still stopped and
    // its effects record what completed.
    let partial_puts = fx.dest.put_count();
    assert!(
        partial_puts > 0 && partial_puts < 7,
        "partial copy: {partial_puts}"
    );

    // Simulate the crashed process: its lease expires, and the operator runs
    // the command again with the same operation id.
    sqlx::query("UPDATE app_migration SET owner_expires_at = 0 WHERE operation_id = ?1")
        .bind(&op.operation_id)
        .execute(&fx.pool)
        .await
        .unwrap();
    let resumed = export_native_app(ctx(&fx, &limits), &fx.app, &fx.cfg, Some(&op.operation_id))
        .await
        .unwrap();
    assert!(!resumed.replay);
    assert_artifact_valid(&fx, "exports/groceries", &resumed.receipt).await;
    let (manifest_bytes, _) = fx
        .dest
        .fetch_bounded(&resumed.receipt.manifest_key, MAX_MANIFEST_BYTES)
        .await
        .unwrap();
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes).unwrap();
    let entry = manifest
        .objects
        .iter()
        .find(|object| object.source_key.as_deref() == Some(ltx_key))
        .expect("the resumed manifest keeps the headerless object");
    assert_eq!(
        entry.headers.get("content-type").map(String::as_str),
        Some(super::source::DEFAULT_CONTENT_TYPE)
    );
    let total_puts = fx.dest.put_count();
    assert!(
        total_puts - partial_puts < 7,
        "resume re-copied every object: {} then {}",
        partial_puts,
        total_puts
    );
}

#[tokio::test]
async fn a_cell_with_data_but_no_owner_refuses_before_any_put() {
    let fx = fixture().await;
    seed_source(&fx).await;
    // A second cell with data and no blank/source owner record.
    fx.source
        .put_bytes(
            "fleets/groceries/cells/c2/ltx/0001",
            b"orphan",
            &[(
                "content-type".to_string(),
                "application/octet-stream".to_string(),
            )],
        )
        .await
        .unwrap();
    let limits = RuntimeLimits {
        memory_mb: 1024,
        cpu_max: "50000 100000",
        sleep_after_secs: 900,
    };
    let future = export_native_app(ctx(&fx, &limits), &fx.app, &fx.cfg, None);
    let (result, ()) = tokio::join!(future, complete_stop(&fx.pool, &fx.app.id, Some(0)));
    let err = result.unwrap_err();
    assert!(matches!(err, ArtifactError::OwnerMissing { .. }), "{err}");
    assert_eq!(fx.dest.put_count(), 0, "nothing may be written");
}

#[tokio::test]
async fn a_git_mirror_exports_a_verifiable_bundle() {
    let fx = fixture().await;
    seed_source(&fx).await;
    make_git_commit(&fx.git, "groceries");
    let exported = export_with_certified_stop(&fx, None).await.unwrap();
    assert_eq!(exported.receipt.git.state, "exported");
    let refs = &exported.receipt.git.refs;
    assert!(refs.contains_key("refs/heads/main"), "{refs:?}");
    let sha = exported.receipt.git.sha256.clone().unwrap();
    let key = exported.receipt.git.key.clone().unwrap();
    let (bytes, _) = fx.dest.fetch_bounded(&key, 64 * 1024 * 1024).await.unwrap();
    assert!(!bytes.is_empty());
    assert_eq!(super::store::sha256_hex(&bytes), sha);
    assert_artifact_valid(&fx, "exports/groceries", &exported.receipt).await;
}

fn make_git_commit(git: &crate::platform::git::GitConfig, slug: &str) {
    let bare = git.repos_dir.join(format!("{slug}.git"));
    std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
    let run = |args: &[&str], stdin: Option<&[u8]>| {
        use std::io::Write as _;
        let mut cmd = std::process::Command::new("git");
        cmd.args(args)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com");
        cmd.stdin(if stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        });
        let mut child = cmd
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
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
    };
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
}
