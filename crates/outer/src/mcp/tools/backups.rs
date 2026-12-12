//! D1 backup tools (wave 3, feature #4): `list_backups`, `backup_database`
//! and `restore_backup`. All three are owner-only: backups hold the app's
//! full database contents.

use serde_json::json;

use super::{owner_app, Ctx};
use crate::http::console_data::d1::{spawn_owned, D1Ctx, D1Error, OwnedD1Failure};
use crate::mcp::error::ToolError;

/// `list_backups` arguments: the app, and optionally its D1 binding.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ListBackupsInput {
    /// The app slug.
    pub app: String,
    /// The D1 binding. Omit to list the app's dumps (one database per app).
    #[serde(default)]
    pub binding: Option<String>,
}

/// `backup_database` arguments: the app, and optionally its D1 binding
/// (defaults to the app's only declared binding).
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct BackupDatabaseInput {
    /// The app slug.
    pub app: String,
    /// The D1 binding. Omit to use the app's only declared binding.
    #[serde(default)]
    pub binding: Option<String>,
}

/// `restore_backup` arguments: the app, the backup, and a confirmation.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RestoreBackupInput {
    /// The app slug.
    pub app: String,
    /// The D1 binding. Omit to use the app's only declared binding.
    #[serde(default)]
    pub binding: Option<String>,
    /// The backup id to restore, from `list_backups`.
    pub backup_id: String,
    /// Must equal `backup_id`: restoring overwrites the live database (a
    /// fresh backup is taken first, so a bad restore is itself restorable).
    pub confirm: String,
}

fn backup_json(row: &crate::d1_backup::BackupRow) -> serde_json::Value {
    json!({
        "id": row.id,
        "binding": row.binding,
        "created_at": row.created_at,
        "size_bytes": row.size_bytes,
    })
}

fn snapshot_json(row: &crate::platform::data::Snapshot) -> serde_json::Value {
    json!({
        "id": row.id,
        "binding": row.database,
        "created_at": row.created_at,
        "size_bytes": row.size_bytes,
    })
}

/// The hosted binding `input` names, or the app's first declared binding
/// (native's `.next()` behaviour). Unknown names are `not_found`, like the
/// local `resolve_binding`; zero declared databases is the never-deployed
/// message.
async fn resolve_noite_binding(
    noite: &crate::platform::NoitePlatform,
    project: &crate::platform::ProjectRef,
    input: Option<&str>,
    label: &str,
) -> Result<String, ToolError> {
    let list = crate::platform::data::d1_databases(noite, project, label)
        .await
        .map_err(crate::platform::data::tool_err)?;
    match (input, list.as_slice()) {
        (Some(want), list) if list.iter().any(|b| b == want) => Ok(want.to_string()),
        (Some(want), _) => Err(ToolError::not_found(format!(
            "unknown database {want:?}"
        ))),
        (None, [only]) => Ok(only.clone()),
        (None, []) => Err(ToolError::not_found(
            "this app has no deployed database config yet; add a d1_databases binding and deploy first",
        )),
        (None, list) => Ok(list[0].clone()),
    }
}

fn tool_error(err: D1Error) -> ToolError {
    match err {
        D1Error::UnknownDatabase(binding) => {
            ToolError::not_found(format!("unknown database {binding:?}"))
        }
        D1Error::NoConfig => ToolError::not_found(
            "this app has no deployed database config yet; add a d1_databases binding and deploy first",
        ),
        D1Error::UnknownBackup(id) => ToolError::not_found(format!("unknown backup {id:?}")),
        D1Error::UnknownTable(table) => ToolError::not_found(format!("unknown table {table:?}")),
        D1Error::BadQuery(message) => ToolError::invalid_argument(message),
        D1Error::AppStarting => {
            ToolError::internal("the app is still starting; retry in a few seconds")
        }
        D1Error::Cello(detail) => ToolError::internal(format!("cello d1 failed: {detail}")),
        D1Error::Timeout => ToolError::internal("cello d1 timed out"),
        D1Error::TooLarge(detail) => ToolError::internal(format!("backup too large: {detail}")),
        D1Error::Unavailable(_) | D1Error::NotStarted(_) => {
            ToolError::internal("couldn't reach the database right now; try again in a minute")
        }
        D1Error::Migrating { .. } => ToolError::new(
            "conflict",
            "this app is being moved; database mutations are refused until the operation ends",
        )
        .with_user("This app is being moved. Database changes are paused until the move finishes."),
        D1Error::UnknownApp(app_id) => ToolError::not_found(format!("app {app_id:?} does not exist")),
    }
}

fn backup_ctx(ctx: &Ctx<'_>) -> D1Ctx {
    D1Ctx {
        cello_bin: ctx.state.fleets.cello_bin(),
        storage: ctx.state.fleets.storage().clone(),
        pool: ctx.state.pool.clone(),
        store: ctx.state.store.clone(),
        secrets_key: ctx.state.secrets_key.clone(),
        wake: Some(ctx.state.fleets.clone()),
    }
}

/// The one binding `input` names, or the app's only declared binding when
/// omitted (deploys refuse a second database, so there is never a choice
/// to list). Zero bindings is `not_found` (never deployed with one).
async fn resolve_binding(
    ctx: &Ctx<'_>,
    slug: &str,
    input: Option<&str>,
) -> Result<String, ToolError> {
    if let Some(binding) = input {
        if binding.len() > 128 {
            return Err(ToolError::not_found(format!(
                "unknown database {binding:?}"
            )));
        }
        return Ok(binding.to_string());
    }
    let bindings = crate::http::console_data::d1::database_bindings(&ctx.state.store, slug)
        .await
        .map_err(super::internal)?;
    bindings.into_iter().next().ok_or_else(|| {
        ToolError::not_found(
            "this app has no deployed database config yet; add a d1_databases binding and deploy first",
        )
    })
}

pub async fn list_backups(
    input: ListBackupsInput,
    ctx: &Ctx<'_>,
) -> Result<serde_json::Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    if let Some((noite, project)) =
        crate::platform::data::backend(ctx.state, &app).map_err(crate::platform::data::tool_err)?
    {
        let databases = crate::platform::data::d1_databases(
            &noite,
            &project,
            crate::platform::data::LBL_MCP_BACKUP,
        )
        .await
        .map_err(crate::platform::data::tool_err)?;
        // No snapshots API exists without a database; zero declared databases
        // means zero dumps, matching native's empty list (never an error).
        let binding = match input.binding.as_deref() {
            Some(want) if databases.iter().any(|b| b == want) => Some(want.to_string()),
            Some(want) => {
                return Err(ToolError::not_found(format!("unknown database {want:?}")));
            }
            None => databases.first().cloned(),
        };
        let rows = match binding {
            Some(binding) => crate::platform::data::snapshot_list(
                &noite,
                &project,
                &binding,
                crate::platform::data::LBL_MCP_BACKUP,
            )
            .await
            .map_err(crate::platform::data::tool_err)?,
            None => Vec::new(),
        };
        return Ok(super::ok(
            format!("{} D1 backup(s) for {:?}", rows.len(), app.slug),
            json!({"backups": rows.iter().map(snapshot_json).collect::<Vec<_>>()}),
        ));
    }
    let mut rows = crate::d1_backup::backups_for(&ctx.state.pool, &app.id)
        .await
        .map_err(super::internal)?;
    if let Some(binding) = &input.binding {
        rows.retain(|row| &row.binding == binding);
    }
    Ok(super::ok(
        format!("{} D1 backup(s) for {:?}", rows.len(), app.slug),
        json!({"backups": rows.iter().map(backup_json).collect::<Vec<_>>()}),
    ))
}

pub async fn backup_database(
    input: BackupDatabaseInput,
    ctx: &Ctx<'_>,
) -> Result<serde_json::Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    if let Some((noite, project)) =
        crate::platform::data::backend(ctx.state, &app).map_err(crate::platform::data::tool_err)?
    {
        // A snapshot is a read of the live database (the escape hatch for a
        // frozen app), so no storage-writable guard here — same as native.
        let binding = resolve_noite_binding(
            &noite,
            &project,
            input.binding.as_deref(),
            crate::platform::data::LBL_MCP_BACKUP,
        )
        .await?;
        let snap = crate::platform::data::snapshot_create(
            &noite,
            &project,
            &binding,
            None,
            crate::platform::data::LBL_MCP_BACKUP,
        )
        .await
        .map_err(crate::platform::data::tool_err_mutation)?;
        return Ok(super::ok(
            format!("backed up {:?} ({} bytes)", app.slug, snap.size_bytes),
            json!({"backup": snapshot_json(&snap)}),
        ));
    }
    let binding = resolve_binding(ctx, &app.slug, input.binding.as_deref()).await?;
    let d1 = backup_ctx(ctx);
    let row = crate::d1_backup::backup_binding(
        &ctx.state.pool,
        &ctx.state.store,
        &d1,
        &app,
        &binding,
        crate::apps::now_ms(),
    )
    .await
    .map_err(tool_error)?;
    Ok(super::ok(
        format!("backed up {:?} ({} bytes)", app.slug, row.size_bytes,),
        json!({"backup": backup_json(&row)}),
    ))
}

pub async fn restore_backup(
    input: RestoreBackupInput,
    ctx: &Ctx<'_>,
) -> Result<serde_json::Value, ToolError> {
    if input.confirm != input.backup_id {
        return Err(ToolError::invalid_argument(
            "confirm must equal backup_id: restoring overwrites the live database",
        ));
    }
    let app = owner_app(ctx, &input.app).await?;
    // A restore rewrites live tables: the frozen-storage plan guard applies
    // on both backends (parity with the console restore).
    super::check_storage_writable(&ctx.state.pool, &ctx.state.plans_url(), &app).await?;
    if let Some((noite, project)) =
        crate::platform::data::backend(ctx.state, &app).map_err(crate::platform::data::tool_err)?
    {
        // The hosted restore takes the same migration write lease the
        // native path admits before its fresh backup: a fenced app
        // refuses with the typed conflict, never a half-resolved binding.
        let admitted = match ctx
            .state
            .sync
            .admit(&ctx.state.pool, &app.id, "restore-backup")
            .await
        {
            Ok(admitted) => admitted,
            Err(crate::apps::migration::WriteDenied::Migrating { .. }) => {
                return Err(ToolError::new(
                    "conflict",
                    "this app is being moved; database mutations are refused until the operation ends",
                )
                .with_user(
                    "This app is being moved. Database changes are paused until the move finishes.",
                ));
            }
            Err(denied) => return Err(super::source_refusal(denied)),
        };
        let _admitted = admitted;
        let binding = resolve_noite_binding(
            &noite,
            &project,
            input.binding.as_deref(),
            crate::platform::data::LBL_MCP_RESTORE,
        )
        .await?;
        let out = crate::platform::data::snapshot_restore(
            &noite,
            &project,
            &binding,
            &input.backup_id,
            crate::platform::data::LBL_MCP_RESTORE,
        )
        .await
        .map_err(crate::platform::data::tool_err_mutation)?;
        let fresh = out.pre_restore;
        let restored = out.restored;
        return Ok(super::ok(
            format!(
                "restored {:?} from backup {} (fresh backup {} taken first)",
                app.slug, input.backup_id, fresh.id,
            ),
            json!({
                "backup": snapshot_json(&fresh),
                "restore": {
                    // Noite restores server-side and reports no counts; the
                    // safety-net snapshot and restored dump are the evidence.
                    "tables_dropped": 0,
                    "statements_applied": 0,
                    "bytes_applied": restored.size_bytes,
                },
            }),
        ));
    }
    let binding = resolve_binding(ctx, &app.slug, input.binding.as_deref()).await?;
    let slug = app.slug.clone();
    let backup_id = input.backup_id.clone();
    let message_backup_id = backup_id.clone();
    let d1 = backup_ctx(ctx);
    // The detached task owns the durable intent, the child and the settlement,
    // so an MCP client disconnect cannot abandon an admitted restore.
    let (fresh, report) = spawn_owned(async move {
        crate::d1_backup::restore_binding(
            &d1.pool,
            &d1.store,
            &d1,
            &app,
            &binding,
            &backup_id,
            crate::apps::now_ms(),
        )
        .await
        .map_err(OwnedD1Failure::D1)
    })
    .await
    .map_err(|failure| match failure {
        OwnedD1Failure::D1(error) => tool_error(error),
        // This path writes no console audit row, so it cannot produce the
        // response variant; answer an internal failure if it ever does.
        OwnedD1Failure::Response(_) => {
            ToolError::internal("the restore finished but its audit could not be written")
        }
    })?;
    Ok(super::ok(
        format!(
            "restored {:?} from backup {} (fresh backup {} taken first, {} tables dropped, {} statements applied)",
            slug,
            message_backup_id,
            fresh.id,
            report.tables_dropped,
            report.statements_applied,
        ),
        json!({
            "backup": backup_json(&fresh),
            "restore": {
                "tables_dropped": report.tables_dropped,
                "statements_applied": report.statements_applied,
                "bytes_applied": report.bytes_applied,
            },
        }),
    ))
}
