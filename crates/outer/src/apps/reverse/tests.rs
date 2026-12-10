use std::collections::BTreeMap;
use std::path::PathBuf;

use super::noite::{
    classify_export_refusal, export_path, fence_verdict, quiesce_path, resume_path, ExportReplay,
    ExportRequest, FenceReceipt, FenceVerdict,
};
use super::*;
use crate::apps::export::artifact::{
    d1_cell_scope, CellView, Counts, D1View, DestinationView, EnvRecord, ExportReceipt, GitView,
    LimitDefaults, LimitsView, Manifest, ObjectEntry, ProjectDoc, ProjectHead, SecretsView,
    SnapshotView, SourceView, WakeView, EXCLUDED, MANIFEST_FORMAT, PROJECT_FORMAT, SNAPSHOT_DETAIL,
};
use crate::apps::export::store::{sha256_hex, Keys, StoreLocator, TransferError, TransferStore};

const PREFIX: &str = "exports/acme";
const FLEET: &str = "fleets/acme/";
const TS: &str = "2026-12-10T00:00:00.000Z";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OPERATION: &str = "op-reverse-1";
const FENCE: &str = "fence-reverse-1";
const NOITE_PROJECT: &str = "proj-noite-acme";
const CELL: &str = "c1";
const OWNER_EPOCH: u64 = 7;

fn locator() -> StoreLocator {
    StoreLocator {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "artifacts".to_string(),
        region: "auto".to_string(),
    }
}

fn authority() -> ArtifactAuthority {
    ArtifactAuthority::new(
        "http://127.0.0.1:9000",
        "artifacts",
        Some(PREFIX),
        "auto",
        Keys::new("key", "secret", None),
    )
    .unwrap()
}

fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

struct ModelObject {
    kind: &'static str,
    source_key: Option<String>,
    relative: String,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
}

struct Model {
    project: ProjectHead,
    objects: Vec<ModelObject>,
    cells: Vec<CellView>,
    d1: Vec<D1View>,
    secrets: SecretsView,
}

fn project_head() -> ProjectHead {
    ProjectHead {
        id: NOITE_PROJECT.to_string(),
        slug: "acme".to_string(),
        name: "Acme".to_string(),
        subdomain: "acme".to_string(),
        state: QUIESCED_STATE.to_string(),
        last_deploy_sha: Some("abcdef0".to_string()),
        updated_at: TS.to_string(),
    }
}

fn secrets() -> SecretsView {
    SecretsView {
        exported: false,
        reset_required: true,
        names: vec!["API_KEY".to_string()],
    }
}

fn limits() -> LimitsView {
    LimitsView {
        client_rpm: None,
        app_rpm: None,
        memory_mb: None,
        cpu_max_percent: None,
        pids_max: None,
        sleep_after_s: None,
        index_policy: "index".to_string(),
        monthly_cap: None,
        log_retention_days: None,
        backups_keep: None,
        per_client: false,
        defaults: LimitDefaults {
            client_rpm: 0,
            app_rpm: 0,
            memory_mb: 512,
            memory_max_mb: None,
            cpu_max_percent: None,
            cpu_max_percent_max: 6400,
            pids_max: 512,
            pids_max_max: 512,
            default_sleep_after_s: 300,
        },
    }
}

fn project_doc_bytes(project: &ProjectHead, secrets: &SecretsView) -> Vec<u8> {
    let doc = ProjectDoc {
        format: PROJECT_FORMAT.to_string(),
        exported_at: TS.to_string(),
        project: project.clone(),
        limits: limits(),
        env: vec![
            EnvRecord {
                name: "LOG_LEVEL".to_string(),
                value: "info".to_string(),
                updated_at: TS.to_string(),
                source: String::new(),
            },
            EnvRecord {
                name: "VOID_TOKEN".to_string(),
                value: String::new(),
                updated_at: TS.to_string(),
                source: "void-proxy-token".to_string(),
            },
        ],
        secrets: secrets.clone(),
    };
    serde_json::to_vec_pretty(&doc).unwrap()
}

fn base_model() -> Model {
    let json = headers(&[("content-type", "application/json")]);
    let cell = headers(&[
        ("content-type", "application/octet-stream"),
        ("x-amz-meta-cello-kind", "ltx"),
    ]);
    let owner_body = serde_json::to_vec(&serde_json::json!({
        "node": "",
        "epoch": OWNER_EPOCH,
    }))
    .unwrap();
    let identity = "db-id-1";
    let project = project_head();
    let secrets = secrets();
    let objects = vec![
        ModelObject {
            kind: "cell",
            source_key: Some("fleets/acme/cells/c1/ltx/0001".to_string()),
            relative: "fleets/acme/cells/c1/ltx/0001".to_string(),
            body: b"ltx-replica-bytes".to_vec(),
            headers: cell,
        },
        ModelObject {
            kind: "owner",
            source_key: Some("fleets/acme/cells/c1/own.json".to_string()),
            relative: "fleets/acme/cells/c1/own.json".to_string(),
            body: owner_body,
            headers: json.clone(),
        },
        ModelObject {
            kind: "r2",
            source_key: Some("fleets/acme/r2/default/hello.txt".to_string()),
            relative: "fleets/acme/r2/default/hello.txt".to_string(),
            body: b"hello".to_vec(),
            headers: headers(&[("content-type", "text/plain")]),
        },
        ModelObject {
            kind: "kv-blob",
            source_key: Some("fleets/acme/kv/blobs/abc".to_string()),
            relative: "fleets/acme/kv/blobs/abc".to_string(),
            body: b"legacy-blob".to_vec(),
            headers: headers(&[("content-type", "application/octet-stream")]),
        },
        ModelObject {
            kind: "kv-blob-v2",
            source_key: Some("fleets/acme/kv/blobs-v2/e7/def".to_string()),
            relative: "fleets/acme/kv/blobs-v2/e7/def".to_string(),
            body: b"epoch-blob".to_vec(),
            headers: headers(&[("content-type", "application/octet-stream")]),
        },
        ModelObject {
            kind: "git",
            source_key: None,
            relative: "git/acme.bundle".to_string(),
            body: b"git-bundle-bytes".to_vec(),
            headers: headers(&[("content-type", "application/x-git-bundle")]),
        },
        ModelObject {
            kind: "project",
            source_key: None,
            relative: "project.json".to_string(),
            body: project_doc_bytes(&project, &secrets),
            headers: headers(&[
                ("content-type", "application/json"),
                ("x-amz-meta-noite-kind", "project"),
            ]),
        },
    ];
    Model {
        project,
        objects,
        cells: vec![CellView {
            cell: CELL.to_string(),
            node: "node-a".to_string(),
            epoch: OWNER_EPOCH,
        }],
        d1: vec![D1View {
            binding: Some("DB".to_string()),
            database: "acme-db".to_string(),
            identity: identity.to_string(),
            cell: d1_cell_scope(identity),
            key_prefix: format!("{PREFIX}/{FLEET}cells/{}", d1_cell_scope(identity)),
            verification: "required_at_import".to_string(),
        }],
        secrets,
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    store: TransferStore,
    authority: ArtifactAuthority,
    expected: ExpectedSource,
    spool_base: PathBuf,
    model: Model,
    receipt: Option<ExportReceipt>,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&dir.path().join("outer.sqlite"))
            .await
            .unwrap();
        let owner = crate::apps::ensure_account(&pool, "ana@example.com")
            .await
            .unwrap();
        let app = crate::apps::create(
            &pool,
            &owner,
            "acme",
            None,
            &crate::apps::Allocation {
                uid_range: (210_000, 210_009),
                port_range: (18_000, 18_099),
            },
            crate::limits::app_limit(""),
        )
        .await
        .unwrap();
        let spool_base = dir.path().join("spool");
        std::fs::create_dir_all(&spool_base).unwrap();
        let mut fixture = Self {
            pool,
            store: TransferStore::memory(locator()),
            authority: authority(),
            expected: ExpectedSource {
                noite_project_id: NOITE_PROJECT.to_string(),
                slug: app.slug.clone(),
                target_app_id: app.id,
                operation_key: OPERATION.to_string(),
                fence_id: FENCE.to_string(),
            },
            spool_base,
            model: base_model(),
            receipt: None,
            _dir: dir,
        };
        fixture.seal().await;
        fixture
    }

    fn receipt(&self) -> &ExportReceipt {
        self.receipt.as_ref().expect("sealed artifact")
    }

    /// Rewrite every object, the manifest and the receipt from the current
    /// model. This is the exporter's shape: manifest and receipt always agree
    /// with the bodies actually stored.
    async fn seal(&mut self) {
        let git_body = self
            .model
            .objects
            .iter()
            .find(|object| object.kind == "git")
            .map(|object| object.body.clone());
        let git_sha = git_body.as_deref().map(sha256_hex);
        let git = match (&git_body, &git_sha) {
            (Some(body), Some(sha)) => GitView {
                state: "exported".to_string(),
                key: Some(format!("{PREFIX}/git/acme.bundle")),
                head: Some(HEAD.to_string()),
                refs: BTreeMap::from([("refs/heads/main".to_string(), HEAD.to_string())]),
                size: Some(body.len() as u64),
                sha256: Some(sha.clone()),
            },
            _ => GitView {
                state: "empty".to_string(),
                key: None,
                head: None,
                refs: BTreeMap::new(),
                size: None,
                sha256: None,
            },
        };

        let mut entries = Vec::new();
        for object in &self.model.objects {
            let key = format!("{PREFIX}/{}", object.relative);
            let mut object_headers = object.headers.clone();
            if object.kind == "git" {
                let sha = git_sha.clone().expect("git body");
                object_headers.push((
                    "x-amz-meta-noite-kind".to_string(),
                    "git-bundle".to_string(),
                ));
                object_headers.push(("x-amz-meta-noite-sha256".to_string(), sha));
                object_headers.push(("x-amz-meta-noite-head".to_string(), HEAD.to_string()));
            }
            let fetched = self
                .store
                .put_bytes(&key, &object.body, &object_headers)
                .await
                .unwrap();
            entries.push(ObjectEntry {
                kind: object.kind.to_string(),
                source_key: object.source_key.clone(),
                key: key.clone(),
                size: fetched.size,
                sha256: fetched.sha256.clone(),
                headers: fetched.header_map(),
            });
        }
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        let bytes: u64 = entries.iter().map(|entry| entry.size).sum();

        let manifest = Manifest {
            format: MANIFEST_FORMAT.to_string(),
            operation_key: OPERATION.to_string(),
            fence_id: FENCE.to_string(),
            created_at: TS.to_string(),
            source: SourceView {
                endpoint: "http://10.0.0.5:9000".to_string(),
                bucket: "noite".to_string(),
                fleet_prefix: FLEET.to_string(),
            },
            destination: self.authority.view(),
            project: self.model.project.clone(),
            objects: entries,
            cells: self.model.cells.clone(),
            d1: self.model.d1.clone(),
            git,
            wake: WakeView { exported: false },
            snapshot: SnapshotView {
                atomic: false,
                detail: SNAPSHOT_DETAIL.to_string(),
            },
            secrets: self.model.secrets.clone(),
            counts: Counts {
                objects: self.model.objects.len() as u64,
                bytes,
            },
            excluded: EXCLUDED.iter().map(|caveat| caveat.to_string()).collect(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let manifest_key = format!("{PREFIX}/manifest.json");
        let manifest_headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("x-amz-meta-noite-kind".to_string(), "manifest".to_string()),
        ];
        let fetched = self
            .store
            .put_bytes(&manifest_key, &manifest_bytes, &manifest_headers)
            .await
            .unwrap();
        let receipt = ExportReceipt {
            operation_key: OPERATION.to_string(),
            project_id: NOITE_PROJECT.to_string(),
            fence_id: FENCE.to_string(),
            destination: self.authority.view(),
            manifest_key,
            manifest_sha256: fetched.sha256,
            manifest_size: fetched.size,
            objects: manifest.counts.objects,
            bytes: manifest.counts.bytes,
            cells: manifest.cells.clone(),
            d1: manifest.d1.clone(),
            git: manifest.git.clone(),
            secrets: manifest.secrets.clone(),
        };
        self.receipt = Some(receipt);
    }

    fn set_body(&mut self, relative: &str, body: &[u8]) {
        let object = self
            .model
            .objects
            .iter_mut()
            .find(|object| object.relative == relative)
            .expect("model object");
        object.body = body.to_vec();
    }

    async fn corrupt_object(&self, relative: &str, body: &[u8]) {
        let key = format!("{PREFIX}/{relative}");
        let fetch = self.store.fetch_bounded(&key, 1024).await;
        let (_, fetched) = fetch.unwrap();
        self.store
            .put_bytes(&key, body, &fetched.headers)
            .await
            .unwrap();
    }

    /// Rewrite the manifest JSON in place and re-bind the receipt to the new
    /// bytes, so a parse-level refusal (unknown fields) is reached.
    async fn rewrite_manifest(&mut self, mutate: impl FnOnce(&mut serde_json::Value)) {
        let key = format!("{PREFIX}/manifest.json");
        let (bytes, fetched) = self
            .store
            .fetch_bounded(&key, super::MAX_MANIFEST_BYTES)
            .await
            .unwrap();
        assert_eq!(fetched.sha256, self.receipt().manifest_sha256);
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        mutate(&mut value);
        let rewritten = serde_json::to_vec(&value).unwrap();
        let fetched = self
            .store
            .put_bytes(
                &key,
                &rewritten,
                &[
                    ("content-type".to_string(), "application/json".to_string()),
                    ("x-amz-meta-noite-kind".to_string(), "manifest".to_string()),
                ],
            )
            .await
            .unwrap();
        let receipt = self.receipt.as_mut().unwrap();
        receipt.manifest_sha256 = fetched.sha256;
        receipt.manifest_size = fetched.size;
    }

    async fn corrupt_manifest(&self, body: &[u8]) {
        self.store
            .put_bytes(
                &format!("{PREFIX}/manifest.json"),
                body,
                &[
                    ("content-type".to_string(), "application/json".to_string()),
                    ("x-amz-meta-noite-kind".to_string(), "manifest".to_string()),
                ],
            )
            .await
            .unwrap();
    }
}

fn context<'a>(fixture: &'a Fixture, authority: &'a ArtifactAuthority) -> IntakeContext<'a> {
    IntakeContext {
        store: &fixture.store,
        authority,
        pool: &fixture.pool,
        spool_base: Some(&fixture.spool_base),
        limits: IntakeLimits::default(),
    }
}

async fn run(fixture: &Fixture) -> Result<IntakePlan, IntakeError> {
    intake(
        context(fixture, &fixture.authority),
        &fixture.expected,
        fixture.receipt(),
    )
    .await
}

async fn run_with(
    fixture: &Fixture,
    authority: &ArtifactAuthority,
) -> Result<IntakePlan, IntakeError> {
    intake(
        context(fixture, authority),
        &fixture.expected,
        fixture.receipt(),
    )
    .await
}

#[tokio::test]
async fn plans_a_noite_shaped_artifact_without_writing_anything() {
    let mut fixture = Fixture::new().await;
    fixture.seal().await;
    let writes = fixture.store.put_count();

    let plan = run(&fixture).await.unwrap();
    assert_eq!(fixture.store.put_count(), writes, "intake must not write");

    assert_eq!(plan.artifact, fixture.authority.view());
    assert_eq!(plan.project.state, QUIESCED_STATE);
    assert_eq!(plan.identity.operation_key, OPERATION);
    assert_eq!(plan.identity.fence_id, FENCE);
    assert_eq!(plan.identity.target_app_id, fixture.expected.target_app_id);
    assert_eq!(plan.target.app_id, fixture.expected.target_app_id);
    assert_eq!(plan.target.slug, "acme");
    assert_eq!(plan.target.platform, "native");
    assert_eq!(plan.project_file.relative, "project.json");
    assert_eq!(
        plan.project_file.artifact_key,
        format!("{PREFIX}/project.json")
    );

    assert_eq!(
        plan.objects.len(),
        5,
        "cell, owner, r2, legacy kv-blob and epoch kv-blob-v2"
    );
    for object in &plan.objects {
        assert!(
            object.staging_key.starts_with(&format!(
                "imports/{}/op-reverse-1/",
                fixture.expected.target_app_id
            )),
            "{}",
            object.staging_key
        );
        assert!(
            !object.staging_key.starts_with(FLEET),
            "staging must stay outside the live tenant prefix"
        );
        assert!(
            object.install_key.starts_with(FLEET),
            "{}",
            object.install_key
        );
        assert_eq!(object.relative, object.install_key);
        assert!(object.headers.contains_key("content-type"));
    }
    assert!(plan
        .objects
        .iter()
        .any(|object| object.kind == "owner" && object.install_key.ends_with("own.json")));

    assert_eq!(plan.cells.len(), 1);
    assert_eq!(plan.cells[0].cell, CELL);
    assert_eq!(plan.cells[0].epoch, OWNER_EPOCH);
    assert_eq!(plan.cells[0].source_node, "node-a");

    assert_eq!(plan.d1.len(), 1);
    assert_eq!(plan.d1[0].cell, d1_cell_scope("db-id-1"));
    assert!(
        !plan.d1[0].materialized,
        "declared-but-absent D1 is accepted"
    );
    assert_eq!(plan.d1[0].verification, "required_at_import");
    assert!(plan
        .warnings
        .iter()
        .any(|warning| warning.contains("cello d1 export")));
    assert!(plan
        .warnings
        .iter()
        .any(|warning| warning.contains("does not contact Noite")));
    assert!(plan
        .warnings
        .iter()
        .any(|warning| warning.contains("declared but has no cell objects")));

    assert_eq!(plan.git.head.as_deref(), Some(HEAD));
    assert_eq!(
        plan.git.refs.get("refs/heads/main").map(String::as_str),
        Some(HEAD)
    );
    assert_eq!(
        plan.git.staging_key.as_deref(),
        Some(
            format!(
                "imports/{}/op-reverse-1/git/acme.bundle",
                fixture.expected.target_app_id
            )
            .as_str()
        )
    );

    assert_eq!(plan.env.len(), 2);
    assert!(plan
        .env
        .iter()
        .any(|env| env.name == "VOID_TOKEN" && env.provisioned));
    assert!(plan
        .env
        .iter()
        .any(|env| env.name == "LOG_LEVEL" && !env.provisioned));
    assert_eq!(plan.secrets, vec!["API_KEY".to_string()]);

    // An identical replay yields the identical identity digest; the plan has
    // no second state machine to resume.
    let replay = run(&fixture).await.unwrap();
    assert_eq!(plan.identity_digest, replay.identity_digest);
    assert_eq!(plan, replay);
}

#[tokio::test]
async fn refuses_a_receipt_bound_to_another_fence_key_or_project() {
    let mut fixture = Fixture::new().await;

    fixture.expected.fence_id = "fence-other".to_string();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Receipt(_))));

    fixture.expected.fence_id = FENCE.to_string();
    fixture.expected.operation_key = "op-other".to_string();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Receipt(_))));

    fixture.expected.operation_key = OPERATION.to_string();
    fixture.expected.noite_project_id = "proj-other".to_string();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Receipt(_))));

    fixture.expected.noite_project_id = NOITE_PROJECT.to_string();
    fixture.expected.slug = "other".to_string();
    // The row is the only authority for the target slug; it still says acme.
    assert!(matches!(run(&fixture).await, Err(IntakeError::Source(_))));
}

#[tokio::test]
async fn refuses_an_artifact_from_another_store_or_prefix() {
    let fixture = Fixture::new().await;

    // A store that really is the other bucket: the authority and store agree,
    // but the receipt still names the reviewed artifact store.
    let other = ArtifactAuthority::new(
        "http://127.0.0.1:9000",
        "other-bucket",
        Some(PREFIX),
        "auto",
        Keys::new("key", "secret", None),
    )
    .unwrap();
    let other_store = TransferStore::memory(StoreLocator {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "other-bucket".to_string(),
        region: "auto".to_string(),
    });
    let ctx = IntakeContext {
        store: &other_store,
        authority: &other,
        pool: &fixture.pool,
        spool_base: Some(&fixture.spool_base),
        limits: IntakeLimits::default(),
    };
    assert!(matches!(
        intake(ctx, &fixture.expected, fixture.receipt()).await,
        Err(IntakeError::Receipt(_))
    ));

    // Same bucket, a different root: the receipt prefix still points at the
    // reviewed artifact.
    let other = ArtifactAuthority::new(
        "http://127.0.0.1:9000",
        "artifacts",
        Some("exports/other"),
        "auto",
        Keys::new("key", "secret", None),
    )
    .unwrap();
    assert!(matches!(
        run_with(&fixture, &other).await,
        Err(IntakeError::Receipt(_))
    ));
}

#[tokio::test]
async fn refuses_a_manifest_that_no_longer_matches_the_receipt() {
    let fixture = Fixture::new().await;
    fixture.corrupt_manifest(b"{}").await;
    assert!(matches!(run(&fixture).await, Err(IntakeError::Receipt(_))));
}

#[tokio::test]
async fn refuses_a_dirty_object_digest_or_header_set() {
    let fixture = Fixture::new().await;
    fixture
        .corrupt_object("fleets/acme/cells/c1/ltx/0001", b"tampered")
        .await;
    match run(&fixture).await {
        Err(IntakeError::Object { key, .. }) => {
            assert_eq!(key, format!("{PREFIX}/fleets/acme/cells/c1/ltx/0001"))
        }
        other => panic!("expected an object mismatch, got {other:?}"),
    }

    // Same body, an extra preserved header the manifest never recorded.
    let fixture = Fixture::new().await;
    let key = format!("{PREFIX}/fleets/acme/r2/default/hello.txt");
    fixture
        .store
        .put_bytes(
            &key,
            b"hello",
            &[
                ("content-type".to_string(), "text/plain".to_string()),
                ("x-amz-meta-drift".to_string(), "surprise".to_string()),
            ],
        )
        .await
        .unwrap();
    assert!(matches!(
        run(&fixture).await,
        Err(IntakeError::Object { .. })
    ));
    assert!(
        std::fs::read_dir(&fixture.spool_base)
            .unwrap()
            .next()
            .is_none(),
        "a body-level refusal removes the private spool"
    );
}

#[tokio::test]
async fn refuses_an_owner_record_that_names_a_node_or_wrong_epoch() {
    let mut fixture = Fixture::new().await;
    fixture.set_body(
        "fleets/acme/cells/c1/own.json",
        &serde_json::to_vec(&serde_json::json!({"node": "node-a", "epoch": OWNER_EPOCH})).unwrap(),
    );
    fixture.seal().await;
    assert!(matches!(
        run(&fixture).await,
        Err(IntakeError::Owner { cell, .. }) if cell == CELL
    ));

    let mut fixture = Fixture::new().await;
    fixture.set_body(
        "fleets/acme/cells/c1/own.json",
        &serde_json::to_vec(&serde_json::json!({"node": "", "epoch": OWNER_EPOCH + 1})).unwrap(),
    );
    fixture.seal().await;
    assert!(matches!(
        run(&fixture).await,
        Err(IntakeError::Owner { cell, .. }) if cell == CELL
    ));
}

#[tokio::test]
async fn refuses_a_project_state_that_is_not_the_fence_hold() {
    let mut fixture = Fixture::new().await;
    fixture.model.project.state = "active".to_string();
    fixture.seal().await;
    assert!(matches!(run(&fixture).await, Err(IntakeError::Manifest(_))));
}

#[tokio::test]
async fn refuses_a_receipt_whose_identity_lists_differ_from_the_manifest() {
    let mut fixture = Fixture::new().await;
    fixture.receipt.as_mut().unwrap().cells[0].epoch += 1;
    assert!(matches!(run(&fixture).await, Err(IntakeError::Manifest(_))));

    let mut fixture = Fixture::new().await;
    fixture.receipt.as_mut().unwrap().objects += 1;
    // Layout accepts the count; the manifest comparison refuses it.
    assert!(matches!(run(&fixture).await, Err(IntakeError::Receipt(_))));
}

#[tokio::test]
async fn refuses_a_d1_cell_that_does_not_derive_from_its_identity() {
    let mut fixture = Fixture::new().await;
    fixture.model.d1[0].cell = format!("__D1Database:{}", "0".repeat(64));
    fixture.seal().await;
    assert!(matches!(run(&fixture).await, Err(IntakeError::Manifest(_))));
}

#[tokio::test]
async fn refuses_an_owner_record_for_a_cell_the_manifest_never_declared() {
    let mut fixture = Fixture::new().await;
    let owner = serde_json::to_vec(&serde_json::json!({"node": "", "epoch": 1})).unwrap();
    fixture.model.objects.push(ModelObject {
        kind: "owner",
        source_key: Some("fleets/acme/cells/c2/own.json".to_string()),
        relative: "fleets/acme/cells/c2/own.json".to_string(),
        body: owner,
        headers: headers(&[("content-type", "application/json")]),
    });
    fixture.seal().await;
    assert!(matches!(run(&fixture).await, Err(IntakeError::Manifest(_))));
}

#[tokio::test]
async fn refuses_an_unlisted_object_in_the_artifact_prefix() {
    let fixture = Fixture::new().await;
    fixture
        .store
        .put_bytes(
            &format!("{PREFIX}/stray.bin"),
            b"x",
            &[(
                "content-type".to_string(),
                "application/octet-stream".to_string(),
            )],
        )
        .await
        .unwrap();
    match run(&fixture).await {
        Err(IntakeError::ExtraObject { key }) => {
            assert_eq!(key, format!("{PREFIX}/stray.bin"))
        }
        other => panic!("expected an extra-object refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_missing_declared_object_is_a_store_error() {
    let fixture = Fixture::new().await;
    fixture
        .store
        .memory_state()
        .lock()
        .unwrap()
        .objects
        .remove(&format!("{PREFIX}/fleets/acme/r2/default/hello.txt"));
    assert!(matches!(
        run(&fixture).await,
        Err(IntakeError::Store(TransferError::MissingSource { .. }))
    ));
}

#[tokio::test]
async fn a_store_that_is_not_the_authority_is_refused() {
    let fixture = Fixture::new().await;
    let elsewhere = TransferStore::memory(StoreLocator {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "elsewhere".to_string(),
        region: "auto".to_string(),
    });
    let ctx = IntakeContext {
        store: &elsewhere,
        authority: &fixture.authority,
        pool: &fixture.pool,
        spool_base: Some(&fixture.spool_base),
        limits: IntakeLimits::default(),
    };
    assert!(matches!(
        intake(ctx, &fixture.expected, fixture.receipt()).await,
        Err(IntakeError::Source(_))
    ));
}

#[tokio::test]
async fn intake_uses_a_private_spool_and_removes_it() {
    let fixture = Fixture::new().await;
    run(&fixture).await.unwrap();
    assert!(
        std::fs::read_dir(&fixture.spool_base)
            .unwrap()
            .next()
            .is_none(),
        "a successful intake leaves no tenant bytes in the spool root"
    );

    // A refused intake (here the fence is wrong) never creates or leaves a
    // spool subdirectory behind.
    let mut refused = Fixture::new().await;
    refused.expected.fence_id = "fence-other".to_string();
    assert!(run(&refused).await.is_err());
    assert!(std::fs::read_dir(&refused.spool_base)
        .unwrap()
        .next()
        .is_none());
}

#[tokio::test]
async fn the_fixture_is_the_exact_exporter_shape() {
    let mut fixture = Fixture::new().await;
    let first = fixture.receipt().clone();
    fixture.seal().await;
    assert_eq!(
        first.manifest_sha256,
        fixture.receipt().manifest_sha256,
        "the exporter fixture is deterministic"
    );

    let (bytes, fetched) = fixture
        .store
        .fetch_bounded(
            &format!("{PREFIX}/manifest.json"),
            super::MAX_MANIFEST_BYTES,
        )
        .await
        .unwrap();
    assert_eq!(fetched.sha256, fixture.receipt().manifest_sha256);
    let manifest: Manifest = serde_json::from_slice(&bytes).unwrap();
    let keys: Vec<&str> = manifest
        .objects
        .iter()
        .map(|object| {
            object
                .key
                .strip_prefix(&format!("{PREFIX}/"))
                .expect("artifact-relative key")
        })
        .collect();
    assert_eq!(
        keys,
        vec![
            "fleets/acme/cells/c1/ltx/0001",
            "fleets/acme/cells/c1/own.json",
            "fleets/acme/kv/blobs-v2/e7/def",
            "fleets/acme/kv/blobs/abc",
            "fleets/acme/r2/default/hello.txt",
            "git/acme.bundle",
            "project.json",
        ]
    );
    let owner = manifest
        .objects
        .iter()
        .find(|object| object.kind == "owner")
        .unwrap();
    assert_eq!(
        owner.headers,
        BTreeMap::from([("content-type".to_string(), "application/json".to_string())])
    );
    let project = manifest
        .objects
        .iter()
        .find(|object| object.kind == "project")
        .unwrap();
    assert_eq!(
        project.headers,
        BTreeMap::from([
            ("content-type".to_string(), "application/json".to_string()),
            ("x-amz-meta-noite-kind".to_string(), "project".to_string()),
        ])
    );
    let git = manifest
        .objects
        .iter()
        .find(|object| object.kind == "git")
        .unwrap();
    assert_eq!(
        git.headers.get("x-amz-meta-noite-sha256"),
        manifest.git.sha256.as_ref()
    );
    assert_eq!(
        git.headers.get("x-amz-meta-noite-head").map(String::as_str),
        Some(HEAD)
    );
    assert_eq!(manifest.counts.objects, 7);

    let (project_bytes, _) = fixture
        .store
        .fetch_bounded(&format!("{PREFIX}/project.json"), 4096)
        .await
        .unwrap();
    let project_doc: ProjectDoc = serde_json::from_slice(&project_bytes).unwrap();
    assert_eq!(project_doc.format, PROJECT_FORMAT);
    assert_eq!(project_doc.project, manifest.project);
}

#[tokio::test]
async fn refuses_a_target_that_is_not_a_matching_native_unfenced_app() {
    // Unknown id: the receipt/manifest cannot name the Outer row.
    let mut fixture = Fixture::new().await;
    fixture.expected.target_app_id = "app-missing".to_string();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Source(_))));

    // The row's slug is the only authority; the expectation cannot rename it.
    let mut fixture = Fixture::new().await;
    fixture.expected.slug = "other".to_string();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Source(_))));

    // A hosted (Noite) app is not a native install target.
    let fixture = Fixture::new().await;
    sqlx::query("UPDATE app SET platform = 'noite', noite_project_id = 'proj' WHERE id = ?1")
        .bind(&fixture.expected.target_app_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Source(_))));

    // A live durable fence blocks a second install.
    let fixture = Fixture::new().await;
    sqlx::query("UPDATE app SET migration_state = 'migrating' WHERE id = ?1")
        .bind(&fixture.expected.target_app_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Source(_))));

    // A recorded operation id blocks it even while `migration_state` says
    // `none` (a crashed mover can leave that shape).
    let fixture = Fixture::new().await;
    sqlx::query("UPDATE app SET migration_operation_id = 'op-stale' WHERE id = ?1")
        .bind(&fixture.expected.target_app_id)
        .execute(&fixture.pool)
        .await
        .unwrap();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Source(_))));

    // A nonterminal journal operation blocks it even with `migration_state`
    // still `none` (a crashed mover can leave that shape).
    let fixture = Fixture::new().await;
    sqlx::query(
        "INSERT INTO app_migration \
         (operation_id, app_id, slug, destination, phase, actor_uid, actor_host, created_at, updated_at) \
         VALUES ('active-op', ?1, 'acme', 'artifact', 'started', 0, 'test', 0, 0)",
    )
    .bind(&fixture.expected.target_app_id)
    .execute(&fixture.pool)
    .await
    .unwrap();
    assert!(matches!(run(&fixture).await, Err(IntakeError::Source(_))));
}

#[tokio::test]
async fn refuses_a_duplicate_object_key() {
    let mut fixture = Fixture::new().await;
    fixture.model.objects.push(ModelObject {
        kind: "r2",
        source_key: Some("fleets/acme/r2/default/hello.txt".to_string()),
        relative: "fleets/acme/r2/default/hello.txt".to_string(),
        body: b"hello".to_vec(),
        headers: headers(&[("content-type", "text/plain")]),
    });
    fixture.seal().await;
    match run(&fixture).await {
        Err(IntakeError::Object { key, .. }) => {
            assert_eq!(key, format!("{PREFIX}/fleets/acme/r2/default/hello.txt"))
        }
        other => panic!("expected a duplicate-object refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn refuses_a_materialized_d1_cell_with_no_declaration() {
    let mut fixture = Fixture::new().await;
    let cell = d1_cell_scope("ghost-db");
    let owner = serde_json::to_vec(&serde_json::json!({"node": "", "epoch": 1})).unwrap();
    fixture.model.objects.push(ModelObject {
        kind: "owner",
        source_key: Some(format!("{FLEET}cells/{cell}/own.json")),
        relative: format!("{FLEET}cells/{cell}/own.json"),
        body: owner,
        headers: headers(&[("content-type", "application/json")]),
    });
    fixture.model.objects.push(ModelObject {
        kind: "cell",
        source_key: Some(format!("{FLEET}cells/{cell}/ltx/0001")),
        relative: format!("{FLEET}cells/{cell}/ltx/0001"),
        body: b"ghost-d1".to_vec(),
        headers: headers(&[("content-type", "application/octet-stream")]),
    });
    fixture.model.cells.push(CellView {
        cell: cell.clone(),
        node: "node-b".to_string(),
        epoch: 1,
    });
    fixture.seal().await;
    assert!(matches!(run(&fixture).await, Err(IntakeError::Manifest(_))));
}

#[tokio::test]
async fn refuses_an_unknown_manifest_field() {
    let mut fixture = Fixture::new().await;
    fixture
        .rewrite_manifest(|value| {
            value["unexpected"] = serde_json::json!(true);
        })
        .await;
    assert!(matches!(run(&fixture).await, Err(IntakeError::Manifest(_))));
}

#[tokio::test]
async fn refuses_a_prefix_past_the_bounded_inventory() {
    let fixture = Fixture::new().await;
    for index in 0..4 {
        fixture
            .store
            .put_bytes(
                &format!("{PREFIX}/extra-{index}"),
                b"x",
                &[("content-type".to_string(), "text/plain".to_string())],
            )
            .await
            .unwrap();
    }
    fixture.store.memory_state().lock().unwrap().page_size = Some(3);
    let ctx = IntakeContext {
        store: &fixture.store,
        authority: &fixture.authority,
        pool: &fixture.pool,
        spool_base: Some(&fixture.spool_base),
        limits: IntakeLimits {
            max_objects: 8,
            max_bytes: super::HARD_MAX_BYTES,
        },
    };
    assert!(matches!(
        intake(ctx, &fixture.expected, fixture.receipt()).await,
        Err(IntakeError::Limit(_))
    ));
    // The cap is max_objects + 2 = 10; the paging reader stops at 11 keys.
    // A reader that materialized the whole prefix would have scanned 12 and
    // the old list-everything path fails this assertion.
    let memory = fixture.store.memory_state();
    let state = memory.lock().unwrap();
    assert!(
        state.keys_scanned <= 11,
        "scanned {} keys",
        state.keys_scanned
    );
    assert!(state.list_requests >= 1);
}

const NOITE_ARTIFACT: &str = include_str!("fixtures/noite-exporter-947e42aa.json");

fn hex_decode(text: &str) -> Vec<u8> {
    assert!(text.len() % 2 == 0);
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
        .collect()
}

/// End-to-end intake of an artifact actually produced by Noite's exporter at
/// `947e42aa` (`apps/runner/src/service/transfer.rs`): the fixture is the
/// exporter's destination objects plus its returned receipt, not a manifest
/// Outer's own test fixture wrote.
#[tokio::test]
async fn accepts_a_real_noite_exporter_artifact_end_to_end() {
    let dump: serde_json::Value = serde_json::from_str(NOITE_ARTIFACT).unwrap();
    assert_eq!(dump["exporter"]["repository"], "ryuzcorp/noite");
    assert_eq!(dump["exporter"]["revision"], "947e42aa");
    assert_eq!(
        dump["exporter"]["file"],
        "apps/runner/src/service/transfer.rs"
    );

    let receipt: ExportReceipt = serde_json::from_value(dump["receipt"].clone()).unwrap();
    let objects = dump["objects"].as_array().unwrap();
    let manifest_entry = objects
        .iter()
        .find(|object| object["key"] == receipt.manifest_key)
        .expect("manifest object in the exporter artifact");
    let manifest_bytes = hex_decode(manifest_entry["bodyHex"].as_str().unwrap());
    assert_eq!(manifest_bytes.len() as u64, receipt.manifest_size);
    assert_eq!(sha256_hex(&manifest_bytes), receipt.manifest_sha256);
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes).unwrap();
    assert_eq!(manifest.format, MANIFEST_FORMAT);
    assert_eq!(manifest.project.state, "held");
    assert_eq!(manifest.project.slug, "golden");

    // Seed Outer's artifact plane with the exact exporter bytes and the exact
    // header sets from the exporter's own manifest.
    let store = TransferStore::memory(StoreLocator {
        endpoint: receipt.destination.endpoint.clone(),
        bucket: receipt.destination.bucket.clone(),
        region: "us-east-1".to_string(),
    });
    for object in objects {
        let key = object["key"].as_str().unwrap();
        let body = hex_decode(object["bodyHex"].as_str().unwrap());
        let headers: Vec<(String, String)> = if key == receipt.manifest_key {
            vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("x-amz-meta-noite-kind".to_string(), "manifest".to_string()),
            ]
        } else {
            manifest
                .objects
                .iter()
                .find(|entry| entry.key == key)
                .unwrap_or_else(|| panic!("artifact object {key} is not in its manifest"))
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        };
        store.put_bytes(key, &body, &headers).await.unwrap();
    }

    let authority = ArtifactAuthority::new(
        &receipt.destination.endpoint,
        &receipt.destination.bucket,
        Some(&receipt.destination.prefix),
        "us-east-1",
        Keys::new("key", "secret", None),
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let pool = crate::db::open(&dir.path().join("outer.sqlite"))
        .await
        .unwrap();
    let owner = crate::apps::ensure_account(&pool, "golden@example.com")
        .await
        .unwrap();
    let app = crate::apps::create(
        &pool,
        &owner,
        "golden",
        None,
        &crate::apps::Allocation {
            uid_range: (211_000, 211_009),
            port_range: (19_000, 19_099),
        },
        crate::limits::app_limit(""),
    )
    .await
    .unwrap();
    let expected = ExpectedSource {
        noite_project_id: receipt.project_id.clone(),
        slug: "golden".to_string(),
        target_app_id: app.id.clone(),
        operation_key: receipt.operation_key.clone(),
        fence_id: receipt.fence_id.clone(),
    };
    let spool_base = dir.path().join("spool");
    std::fs::create_dir_all(&spool_base).unwrap();
    let plan = intake(
        IntakeContext {
            store: &store,
            authority: &authority,
            pool: &pool,
            spool_base: Some(&spool_base),
            limits: IntakeLimits::default(),
        },
        &expected,
        &receipt,
    )
    .await
    .unwrap();

    assert_eq!(plan.project.id, receipt.project_id);
    assert_eq!(plan.project.state, "held");
    assert_eq!(plan.target.app_id, app.id);
    assert_eq!(plan.target.slug, "golden");
    assert_eq!(plan.cells.len(), 2);
    assert_eq!(plan.d1.len(), 1);
    assert!(!plan.d1[0].materialized);
    assert_eq!(plan.git.state, "exported");
    assert_eq!(plan.git.head, manifest.git.head);
    assert!(!plan.git.refs.is_empty());
    assert_eq!(plan.objects.len(), 7);
    assert!(plan.secrets.contains(&"API_KEY".to_string()));
    assert!(plan
        .env
        .iter()
        .any(|env| env.name == "PUBLIC_URL" && !env.provisioned));
    assert!(plan
        .env
        .iter()
        .any(|env| env.name == "__VOID_PROXY_TOKEN" && env.provisioned));
    for object in &plan.objects {
        assert!(object
            .staging_key
            .starts_with(&format!("imports/{}/", app.id)));
    }
    assert!(std::fs::read_dir(&spool_base).unwrap().next().is_none());
}

#[test]
fn noite_refusals_have_exactly_one_safe_retry_policy() {
    assert_eq!(
        classify_export_refusal("transfer_in_progress"),
        ExportReplay::InProgress
    );
    assert_eq!(
        classify_export_refusal("idempotency_key_mismatch"),
        ExportReplay::IdempotencyMismatch
    );
    assert_eq!(
        classify_export_refusal("transfer_failed"),
        ExportReplay::Failed
    );
    for code in [
        "transfer_fence_missing",
        "transfer_fence_mismatch",
        "transfer_fence_not_quiesced",
    ] {
        assert_eq!(
            classify_export_refusal(code),
            ExportReplay::FenceNotCertified
        );
    }
    assert_eq!(
        classify_export_refusal("transfer_destination_not_empty"),
        ExportReplay::DestinationNotEmpty
    );
    assert_eq!(
        classify_export_refusal("transfer_receipt_unbound"),
        ExportReplay::ReceiptUnbound
    );
    assert_eq!(
        classify_export_refusal("anything_else"),
        ExportReplay::Refused
    );
    assert!(super::noite::is_replayable_export_refusal(
        ExportReplay::InProgress
    ));
    assert!(!super::noite::is_replayable_export_refusal(
        ExportReplay::Failed
    ));
}

fn fence() -> FenceReceipt {
    FenceReceipt {
        project_id: NOITE_PROJECT.to_string(),
        fence_id: FENCE.to_string(),
        state: "quiesced".to_string(),
        prior_state: "active".to_string(),
        prior_desired: "running".to_string(),
        hold_state: "held".to_string(),
        started_at: TS.to_string(),
        updated_at: TS.to_string(),
        quiesced_at: Some(TS.to_string()),
        resumed_at: None,
        process: "exited".to_string(),
        durability: "certified".to_string(),
        code: None,
        retryable: false,
        detail: "stop certified".to_string(),
        principal_id: "operator".to_string(),
    }
}

#[test]
fn only_a_certified_quiesced_fence_permits_an_export() {
    let mut receipt = fence();
    assert_eq!(fence_verdict(&receipt), FenceVerdict::Quiesced);

    receipt.durability = "unverified".to_string();
    assert_eq!(fence_verdict(&receipt), FenceVerdict::Incomplete);

    let mut receipt = fence();
    receipt.state = "quiescing".to_string();
    assert_eq!(fence_verdict(&receipt), FenceVerdict::Pending);

    let mut receipt = fence();
    receipt.state = "resumed".to_string();
    assert_eq!(fence_verdict(&receipt), FenceVerdict::Released);

    let mut receipt = fence();
    receipt.code = Some("fence_pending".to_string());
    assert_eq!(fence_verdict(&receipt), FenceVerdict::Incomplete);
}

#[test]
fn export_requests_and_paths_are_bounded() {
    let destination = DestinationView {
        endpoint: "http://127.0.0.1:9000".to_string(),
        bucket: "artifacts".to_string(),
        prefix: PREFIX.to_string(),
    };
    let request = ExportRequest::new(OPERATION, FENCE, destination).unwrap();
    assert_eq!(request.destination.prefix, PREFIX);
    assert!(ExportRequest::new(
        "",
        FENCE,
        DestinationView {
            endpoint: "http://127.0.0.1:9000".to_string(),
            bucket: "artifacts".to_string(),
            prefix: PREFIX.to_string(),
        },
    )
    .is_err());
    assert!(ExportRequest::new(
        OPERATION,
        "",
        DestinationView {
            endpoint: "http://127.0.0.1:9000".to_string(),
            bucket: "artifacts".to_string(),
            prefix: PREFIX.to_string(),
        },
    )
    .is_err());

    assert_eq!(quiesce_path("p1").unwrap(), "/v2/projects/p1/quiesce");
    assert_eq!(
        export_path("p1").unwrap(),
        "/v2/projects/p1/transfer/export"
    );
    assert_eq!(resume_path("p1").unwrap(), "/v2/projects/p1/resume");
    assert!(quiesce_path("p/1").is_err());
    assert_eq!(super::noite::transfer_scopes().len(), 3);
}
