//! Plan one native app's portable state from Outer's own store.
//!
//! Nothing here writes to the destination or transitions the journal. The
//! planner is deliberately two-phase: inventories, owner records, D1
//! declarations, git refs and every final key are validated before the first
//! PUT, so a malformed owner or a too-long key cannot leave a partial
//! artifact prefix. Data objects are streamed later, one at a time.

use std::collections::{BTreeMap, BTreeSet};

use super::artifact::{
    d1_cell_scope, destination_key, millis_iso, now_iso, valid_cell, valid_identifier,
    valid_object_key, valid_slug, valid_text, ArtifactError, CellView, D1View, DestinationView,
    EnvRecord, LimitDefaults, LimitsView, ProjectDoc, ProjectHead, SecretsView, SourceView,
};
use super::store::{Fetched, TransferStore};
use crate::apps::App;

use crate::platform::git::GitConfig;
use crate::store::Store;

/// One source object that is copied to the artifact store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedObject {
    pub kind: &'static str,
    pub source_key: String,
    pub dest_key: String,
}

/// The git bundle plan: refs are read now, the bundle is created during the
/// copy step (a bundle of a bare mirror is not cheap to hold in memory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPlan {
    pub state: String,
    pub head: Option<String>,
    pub refs: BTreeMap<String, String>,
    pub dest_key: String,
}

impl GitPlan {
    pub fn empty(dest_key: String) -> Self {
        Self {
            state: "empty".into(),
            head: None,
            refs: BTreeMap::new(),
            dest_key,
        }
    }

    pub fn exported(&self) -> bool {
        self.state == "exported"
    }
}

/// Everything the copy step needs, validated before any destination write.
#[derive(Debug, Clone)]
pub struct SourcePlan {
    pub source: SourceView,
    pub destination: DestinationView,
    pub project: ProjectHead,
    pub project_doc_bytes: Vec<u8>,
    pub cells: Vec<CellView>,
    pub d1: Vec<D1View>,
    pub git: GitPlan,
    pub objects: Vec<PlannedObject>,
    pub owner_objects: Vec<(String, u64)>,
}

/// Read the source's portable state. `store` is the ordinary Outer store for
/// the JSON deploy pointer and manifest; `source` is the metadata-capable
/// transfer plane for object inventories and owner records.
pub async fn plan(
    pool: &sqlx::SqlitePool,
    app: &App,
    destination: DestinationView,
    source: &TransferStore,
    store: &Store,
    git_cfg: &GitConfig,
    limits: RuntimeLimits<'_>,
) -> Result<SourcePlan, ArtifactError> {
    if app.platform != crate::platform::PlatformKind::Native {
        return Err(ArtifactError::NotNative {
            slug: app.slug.clone(),
        });
    }
    let fleet_prefix = format!("fleets/{}/", app.slug);
    let source_view = SourceView {
        endpoint: source.locator().endpoint.clone(),
        bucket: source.locator().bucket.clone(),
        fleet_prefix: fleet_prefix.clone(),
    };

    // Cells: every cell directory, its owner record, and every data object.
    let cells_prefix = format!("{fleet_prefix}cells/");
    let listed = source.list(&cells_prefix).await?;
    let mut by_cell: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in listed {
        let relative =
            key.strip_prefix(&cells_prefix)
                .ok_or_else(|| ArtifactError::SourceChanged {
                    detail: "a listed key escaped the cells prefix".into(),
                })?;
        let Some((cell, rest)) = relative.split_once('/') else {
            return Err(ArtifactError::OwnerInvalid {
                cell: relative.to_string(),
                detail: "object sits directly under cells/ instead of a cell directory".into(),
            });
        };
        if !valid_cell(cell) || rest.is_empty() {
            return Err(ArtifactError::OwnerInvalid {
                cell: relative.to_string(),
                detail: "malformed cell key".into(),
            });
        }
        by_cell.entry(cell.to_string()).or_default().push(key);
    }

    let mut cells = Vec::new();
    let mut owner_objects = Vec::new();
    let mut objects = Vec::new();
    for (cell, mut keys) in by_cell {
        keys.sort();
        let own_key = format!("{cells_prefix}{cell}/own.json");
        let owner = match source.fetch_bounded(&own_key, 64 * 1024).await {
            Ok((bytes, _)) => {
                #[derive(serde::Deserialize)]
                struct OwnerWire {
                    #[serde(default)]
                    node: String,
                    epoch: u64,
                }
                match serde_json::from_slice::<OwnerWire>(&bytes) {
                    Ok(owner) => Some(owner),
                    Err(error) => {
                        return Err(ArtifactError::OwnerInvalid {
                            cell,
                            detail: error.to_string(),
                        })
                    }
                }
            }
            Err(super::store::TransferError::MissingSource { .. }) => None,
            Err(error) => return Err(error.into()),
        };
        let data: Vec<String> = keys.into_iter().filter(|key| key != &own_key).collect();
        if let Some(owner) = &owner {
            if owner.node.len() > 256 || owner.node.contains(char::is_control) {
                return Err(ArtifactError::OwnerInvalid {
                    cell,
                    detail: "the source node is not a bounded string".into(),
                });
            }
        }
        let Some(owner) = owner else {
            if !data.is_empty() {
                return Err(ArtifactError::OwnerMissing { cell });
            }
            // No owner and no data: nothing portable to export.
            continue;
        };
        if data.is_empty() {
            // An owner record alone carries no state; the destination seeds
            // its own cell from the data it installs.
            continue;
        }
        for source_key in data {
            let dest_key = destination_key(&destination.prefix, &source_key);
            ensure_key(&dest_key)?;
            objects.push(PlannedObject {
                kind: "cell",
                source_key,
                dest_key,
            });
        }
        let owner_dest = destination_key(
            &destination.prefix,
            &format!("{fleet_prefix}cells/{cell}/own.json"),
        );
        ensure_key(&owner_dest)?;
        owner_objects.push((cell.clone(), owner.epoch));
        cells.push(CellView {
            cell,
            node: owner.node,
            epoch: owner.epoch,
        });
    }
    cells.sort_by(|a, b| a.cell.cmp(&b.cell));

    // R2 objects: the fleet's reserved `r2/` tree.
    let r2_prefix = format!("{fleet_prefix}r2/");
    let mut r2 = source.list(&r2_prefix).await?;
    r2.sort();
    for source_key in r2 {
        let dest_key = destination_key(&destination.prefix, &source_key);
        ensure_key(&dest_key)?;
        objects.push(PlannedObject {
            kind: "r2",
            source_key,
            dest_key,
        });
    }

    // Portable KV large-value namespaces only.
    for (prefix, kind) in [("kv/blobs/", "kv-blob"), ("kv/blobs-v2/", "kv-blob-v2")] {
        let kv_prefix = format!("{fleet_prefix}{prefix}");
        let mut keys = source.list(&kv_prefix).await?;
        keys.sort();
        for source_key in keys {
            let dest_key = destination_key(&destination.prefix, &source_key);
            ensure_key(&dest_key)?;
            objects.push(PlannedObject {
                kind,
                source_key,
                dest_key,
            });
        }
    }

    // D1 declarations from the live deployed manifest. The bytes ride in the
    // cells above; this list is the identity/alias contract the importer
    // verifies. A declared-but-absent database stays accepted (it has no
    // cell objects), matching the verifier.
    let deployed = crate::deploy::manifest::deployed_manifest(store, &app.slug).await?;
    let mut d1 = Vec::new();
    if let Some(manifest) = deployed {
        let dbs = crate::deploy::manifest::manifest_dbs(&manifest).map_err(|error| {
            ArtifactError::D1Config {
                detail: format!("{error:#}"),
            }
        })?;
        let mut bindings = BTreeSet::new();
        let mut bindingless = BTreeSet::new();
        let mut cells_to_identity: BTreeMap<String, String> = BTreeMap::new();
        for db in dbs {
            if !bindings.insert(db.binding.clone()) {
                return Err(ArtifactError::D1DuplicateBinding {
                    binding: db.binding.clone(),
                });
            }
            let identity = db
                .database_id
                .clone()
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| db.database_name.clone());
            if db.database_id.as_deref().is_none_or(str::is_empty)
                && !bindingless.insert(identity.clone())
            {
                return Err(ArtifactError::D1Config {
                    detail: format!(
                        "D1 identity {identity:?} is declared twice without a stable database id"
                    ),
                });
            }
            if !valid_text(&db.binding, 128) || db.binding.contains(char::is_whitespace) {
                return Err(ArtifactError::D1Config {
                    detail: "a D1 binding is not a bounded name".into(),
                });
            }
            if !valid_text(&db.database_name, 256) || db.database_name.contains('/') {
                return Err(ArtifactError::D1Config {
                    detail: "a D1 display name is not a bounded name".into(),
                });
            }
            if !valid_text(&identity, 1024) {
                return Err(ArtifactError::D1Config {
                    detail: "a D1 identity is not a bounded string".into(),
                });
            }
            let cell = d1_cell_scope(&identity);
            if let Some(existing) = cells_to_identity.insert(cell.clone(), identity.clone()) {
                if existing != identity {
                    return Err(ArtifactError::D1CellConflict { cell });
                }
            }
            let key_prefix =
                destination_key(&destination.prefix, &format!("{fleet_prefix}cells/{cell}"));
            ensure_key(&key_prefix)?;
            d1.push(D1View {
                binding: Some(db.binding),
                database: db.database_name,
                identity,
                cell,
                key_prefix,
                verification: "required_at_import".into(),
            });
        }
    }
    d1.sort_by(|a, b| a.database.cmp(&b.database).then(a.cell.cmp(&b.cell)));

    // Git: refs and HEAD now, the bundle itself in the copy step.
    let bare = crate::platform::git::manifest::mirror_path(git_cfg, &app.slug);
    let git_dest = destination_key(&destination.prefix, &format!("git/{}.bundle", app.slug));
    ensure_key(&git_dest)?;
    let mut git = GitPlan::empty(git_dest.clone());
    if bare.join("HEAD").exists() {
        let refs = git_refs(&bare).await?;
        if !refs.is_empty() {
            let head = git_head(&bare).await?;
            git = GitPlan {
                state: "exported".into(),
                head,
                refs,
                dest_key: git_dest,
            };
        }
    }

    // Project document: names and identities only. Outer has no plaintext
    // env table; sealed values never leave the process, so only names travel.
    let plan_name = crate::apps::always_on::owner_plan(pool, &app.owner_id).await?;
    let secrets: Vec<String> = crate::secrets::list(pool, &app.id)
        .await?
        .into_iter()
        .map(|secret| secret.name)
        .collect();
    let mut seen_names = BTreeSet::new();
    for name in &secrets {
        if !valid_text(name, 256) || !seen_names.insert(name.as_str()) {
            return Err(ArtifactError::UnsupportedSecretName { name: name.clone() });
        }
    }
    let secrets_view = SecretsView {
        exported: false,
        reset_required: true,
        names: secrets,
    };
    let name = app.name.clone().unwrap_or_else(|| app.slug.clone());
    if !valid_identifier(&app.id, 128) {
        return Err(ArtifactError::UnsupportedProjectField { field: "id" });
    }
    if !valid_slug(&app.slug) {
        return Err(ArtifactError::UnsupportedProjectField { field: "slug" });
    }
    if !valid_text(&name, 256) {
        return Err(ArtifactError::UnsupportedProjectField { field: "name" });
    }
    if let Some(sha) = &app.last_deploy_sha {
        if sha.len() < 4 || sha.len() > 64 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(ArtifactError::UnsupportedProjectField {
                field: "lastDeploySha",
            });
        }
    }
    let project = ProjectHead {
        id: app.id.clone(),
        slug: app.slug.clone(),
        name,
        subdomain: app.slug.clone(),
        state: crate::apps::serving::noite_state(app).to_string(),
        last_deploy_sha: app.last_deploy_sha.clone(),
        updated_at: millis_iso(app.created_at),
    };
    let limits = limits_view(limits, &plan_name, app);
    let project_doc = ProjectDoc {
        format: super::artifact::PROJECT_FORMAT.to_string(),
        exported_at: now_iso(),
        project: project.clone(),
        limits,
        env: Vec::<EnvRecord>::new(),
        secrets: secrets_view,
    };
    let project_doc_bytes = serde_json::to_vec_pretty(&project_doc)
        .map_err(|error| ArtifactError::Internal(error.into()))?;
    let project_key = destination_key(&destination.prefix, "project.json");
    ensure_key(&project_key)?;

    objects.sort_by(|a, b| a.dest_key.cmp(&b.dest_key));
    let mut seen = BTreeSet::new();
    for object in &objects {
        if !seen.insert(object.dest_key.clone()) {
            return Err(ArtifactError::SourceChanged {
                detail: format!("duplicate source object {:?}", object.source_key),
            });
        }
    }
    Ok(SourcePlan {
        source: source_view,
        destination,
        project,
        project_doc_bytes,
        cells,
        d1,
        git,
        objects,
        owner_objects,
    })
}

fn ensure_key(key: &str) -> Result<(), ArtifactError> {
    if !valid_object_key(key) {
        return Err(ArtifactError::UnsafeKey {
            key: key.to_string(),
        });
    }
    Ok(())
}

/// The plan's complete destination key set, for the resume preflight.
pub fn planned_keys(plan: &SourcePlan) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = plan.objects.iter().map(|o| o.dest_key.clone()).collect();
    for (cell, _) in &plan.owner_objects {
        keys.insert(destination_key(
            &plan.destination.prefix,
            &format!("{}cells/{cell}/own.json", plan.source.fleet_prefix),
        ));
    }
    keys.insert(plan.git.dest_key.clone());
    keys.insert(destination_key(&plan.destination.prefix, "project.json"));
    keys.insert(destination_key(&plan.destination.prefix, "manifest.json"));
    keys
}

/// The install-wide fleet knobs the project document carries. Kept separate
/// from `RuntimeConfig` so tests and callers name exactly the three values
/// the artifact needs.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeLimits<'a> {
    pub memory_mb: u64,
    pub cpu_max: &'a str,
    pub sleep_after_secs: u64,
}

/// Build the `limits` block the Noite project view expects from Outer's
/// install-wide runtime knobs and the owner's plan. Outer has no per-app
/// overrides, so the app values are `None` and the defaults carry the real
/// numbers.
fn limits_view(limits: RuntimeLimits<'_>, plan: &str, app: &App) -> LimitsView {
    let cpu_percent = cpu_percent(limits.cpu_max);
    let sleep = crate::limits::sleep_after(
        plan,
        std::time::Duration::from_secs(limits.sleep_after_secs),
    );
    let log_days = crate::limits::log_retention_ms(plan) / 86_400_000;
    let defaults = LimitDefaults {
        client_rpm: 0,
        app_rpm: 0,
        memory_mb: limits.memory_mb.min(u32::MAX as u64) as u32,
        memory_max_mb: None,
        cpu_max_percent: cpu_percent,
        cpu_max_percent_max: cpu_percent.unwrap_or(6400),
        pids_max: crate::fleet::cgroups::FLEET_PIDS_MAX,
        pids_max_max: crate::fleet::cgroups::FLEET_PIDS_MAX,
        default_sleep_after_s: limits.sleep_after_secs,
    };
    LimitsView {
        client_rpm: None,
        app_rpm: None,
        memory_mb: None,
        cpu_max_percent: None,
        pids_max: None,
        sleep_after_s: Some(sleep.as_secs() as i64),
        index_policy: if app.visibility == crate::apps::Visibility::Public {
            "index".to_string()
        } else {
            "noindex".to_string()
        },
        monthly_cap: Some(crate::limits::requests_cap(plan) as i64),
        log_retention_days: Some(log_days),
        backups_keep: Some(crate::limits::backups_keep(plan)),
        per_client: false,
        defaults,
    }
}

/// `"50000 100000"` -> 50 (percent of one core). `"max 100000"` is uncapped.
fn cpu_percent(cpu_max: &str) -> Option<u32> {
    let mut parts = cpu_max.split_whitespace();
    let quota = parts.next()?;
    let period: u64 = parts.next()?.parse().ok()?;
    if period == 0 || quota == "max" {
        return None;
    }
    let quota: u64 = quota.parse().ok()?;
    Some((quota.saturating_mul(100) / period).min(u32::MAX as u64) as u32)
}

async fn git_refs(bare: &std::path::Path) -> Result<BTreeMap<String, String>, ArtifactError> {
    let bare = bare.to_string_lossy().into_owned();
    let out = crate::platform::git::manifest::run_git(
        &[
            "-C",
            &bare,
            "for-each-ref",
            "--format=%(refname)%1f%(objectname)",
            "refs/",
        ],
        &[],
        std::time::Duration::from_secs(60),
    )
    .await
    .map_err(|error| ArtifactError::Git {
        detail: format!("{error:#}"),
    })?;
    let mut refs = BTreeMap::new();
    for line in out.lines() {
        if let Some((name, sha)) = line.split_once('\u{1f}') {
            if !name.is_empty() && !sha.is_empty() {
                refs.insert(name.to_string(), sha.to_string());
            }
        }
    }
    Ok(refs)
}

async fn git_head(bare: &std::path::Path) -> Result<Option<String>, ArtifactError> {
    let bare = bare.to_string_lossy().into_owned();
    let out = crate::platform::git::manifest::run_git(
        &["-C", &bare, "rev-parse", "--verify", "--quiet", "HEAD"],
        &[],
        std::time::Duration::from_secs(30),
    )
    .await;
    match out {
        Ok(text) => {
            let head = text.trim().to_string();
            Ok((!head.is_empty()).then_some(head))
        }
        // A mirror with refs but no HEAD is valid (detached/never checked
        // out); `bundle --all` still carries every ref.
        Err(_) => Ok(None),
    }
}

/// The content type the artifact records for a source object that carries
/// none. Cello's LTX replicas store only `litestream-timestamp`, but the
/// manifest and the destination copy still need an object content type, so
/// both sides agree on this documented default; any content type the source
/// does carry is preserved unchanged.
pub const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";

/// Read one planned source object to a spool file.
///
/// The returned headers are exactly the set the manifest records and the
/// destination PUT sends, so a source object without a content type gains the
/// one documented default and nothing else is synthesized. Resume compares
/// the destination against this same set.
pub async fn fetch(
    source: &TransferStore,
    object: &PlannedObject,
    spool: &std::path::Path,
) -> Result<Fetched, ArtifactError> {
    let mut fetched = source.fetch_to_file(&object.source_key, spool).await?;
    if !fetched
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        fetched
            .headers
            .push(("content-type".to_string(), DEFAULT_CONTENT_TYPE.to_string()));
        fetched.headers.sort_by(|a, b| a.0.cmp(&b.0));
    }
    Ok(fetched)
}

/// Whether `(source, dest)` is an object pair the copy step expects. Used by
/// the resume preflight so a foreign object under the prefix is refused.
pub fn is_planned_key(plan: &SourcePlan, key: &str) -> bool {
    planned_keys(plan).contains(key)
}

/// True when a source object's key is a portable KV large value. Kept here so
/// the store helper does not need the artifact module.
pub fn is_kv(kind: &str) -> bool {
    matches!(kind, "kv-blob" | "kv-blob-v2")
}
