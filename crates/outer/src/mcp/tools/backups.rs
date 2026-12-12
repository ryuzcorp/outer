//! D1 backup tools (wave 3, feature #4): `list_backups`, `backup_database`
//! and `restore_backup`. All three are owner-only: backups hold the app's
//! full database contents.

use serde_json::json;

use super::{owner_app, Ctx};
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

pub async fn list_backups(
    input: ListBackupsInput,
    ctx: &Ctx<'_>,
) -> Result<serde_json::Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    let Some((noite, project)) =
        crate::platform::data::backend(ctx.state, &app).map_err(crate::platform::data::tool_err)?
    else {
        return Err(ToolError::internal("no hosted backend for this app"));
    };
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
    Ok(super::ok(
        format!("{} D1 backup(s) for {:?}", rows.len(), app.slug),
        json!({"backups": rows.iter().map(snapshot_json).collect::<Vec<_>>()}),
    ))
}

pub async fn backup_database(
    input: BackupDatabaseInput,
    ctx: &Ctx<'_>,
) -> Result<serde_json::Value, ToolError> {
    let app = owner_app(ctx, &input.app).await?;
    let Some((noite, project)) =
        crate::platform::data::backend(ctx.state, &app).map_err(crate::platform::data::tool_err)?
    else {
        return Err(ToolError::internal("no hosted backend for this app"));
    };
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
    Ok(super::ok(
        format!("backed up {:?} ({} bytes)", app.slug, snap.size_bytes),
        json!({"backup": snapshot_json(&snap)}),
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
    let Some((noite, project)) =
        crate::platform::data::backend(ctx.state, &app).map_err(crate::platform::data::tool_err)?
    else {
        return Err(ToolError::internal("no hosted backend for this app"));
    };
    // The hosted restore takes the same migration write lease the
    // native path admits before its fresh backup: a fenced app
    // refuses with the typed conflict, never a half-resolved binding.
    let admitted = match crate::apps::migration::WriteLeaseGuard::acquire(
        &ctx.state.pool,
        &app.id,
        &format!("outer-restore-backup-{}", std::process::id()),
        "restore-backup",
        std::time::Duration::from_secs(300),
    )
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
    Ok(super::ok(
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
    ))
}
