//! D1 backup console API (wave 3, feature #4): list dumps, back up now,
//! download one dump as `.sql`, and restore one dump into the same database.
//!
//! Same guard as the other data panels: session + same-origin + the
//! owner-scoped 404, owner-only in v1. Mutations audit through
//! [`crate::mcp::actions::record_console`] with the summaries carrying only
//! the binding and the byte counts — never row values.

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use crate::http::console::guard;
use crate::http::console_data::d1::{
    d1_response, finish_restore, owned_response, spawn_owned, D1Ctx, D1Error, RestoreSummary,
};
use crate::http::console_data::owner_app;
use crate::platform::data as pdata;

/// POST `…/backups/{id}/restore` body: the backup id again, proving the
/// click-through was deliberate (the console modal makes the user confirm).
#[derive(Debug, serde::Deserialize)]
pub struct RestoreBody {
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

fn snapshot_json(row: &pdata::Snapshot) -> serde_json::Value {
    json!({
        "id": row.id,
        "binding": row.database,
        "created_at": row.created_at,
        "size_bytes": row.size_bytes,
    })
}

/// The `{error, message, user_message}` outcome pair for the audit row,
/// mirroring the D1 panel's convention.
fn audit_outcome(
    outcome: &Result<serde_json::Value, D1Error>,
) -> (&'static str, Option<&'static str>) {
    match outcome {
        Ok(_) => ("success", None),
        Err(
            D1Error::BadQuery(_)
            | D1Error::UnknownTable(_)
            | D1Error::UnknownDatabase(_)
            | D1Error::UnknownBackup(_),
        ) => ("error", Some("invalid_argument")),
        Err(_) => ("error", Some("d1_unavailable")),
    }
}

pub fn routes() -> Router<crate::http::AppState> {
    Router::new()
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/backups",
            get(api_list).post(api_backup_now),
        )
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/backups/{id}/download",
            get(api_download),
        )
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/backups/{id}/restore",
            post(api_restore),
        )
}

async fn api_list(
    State(state): State<crate::http::AppState>,
    headers: HeaderMap,
    Path((slug, binding)): Path<(String, String)>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let (app, _) = match owner_app(
        mcp,
        &headers,
        &account,
        &slug,
        "this database",
        Some("data_backups"),
    )
    .await
    {
        Ok(pair) => pair,
        Err(res) => return *res,
    };
    if binding.len() > 128 {
        return d1_response(Err(D1Error::UnknownDatabase(binding)));
    }
    let result = async {
        if let Some((noite, project)) =
            pdata::backend(mcp, &app).map_err(|e| pdata::d1_err(e, Some(&binding), None))?
        {
            let rows = pdata::snapshot_list(&noite, &project, &binding, pdata::LBL_CONSOLE_READ)
                .await
                .map_err(|e| pdata::d1_err(e, Some(&binding), None))?;
            return Ok(json!({
                "binding": binding,
                "backups": rows.iter().map(snapshot_json).collect::<Vec<_>>(),
            }));
        }
        let rows = crate::d1_backup::backups_for(&state.mcp.pool, &app.id)
            .await
            .map_err(D1Error::Unavailable)?;
        Ok(json!({
            "binding": binding,
            "backups": rows
                .iter()
                .filter(|row| row.binding == binding)
                .map(backup_json)
                .collect::<Vec<_>>(),
        }))
    }
    .await;
    d1_response(result)
}

async fn api_backup_now(
    State(state): State<crate::http::AppState>,
    headers: HeaderMap,
    Path((slug, binding)): Path<(String, String)>,
) -> Response {
    // Deliberately NOT storage-gated: a backup never changes live data — it
    // is the escape hatch that lets an owner read a frozen database out.
    // Its bytes feed the next sweep sizing, so a frozen app stays frozen
    // until the owner frees space elsewhere.
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let (app, admin) = match owner_app(mcp, &headers, &account, &slug, "this database", None).await
    {
        Ok(pair) => pair,
        Err(res) => return *res,
    };
    if binding.len() > 128 {
        return d1_response(Err(D1Error::UnknownDatabase(binding)));
    }
    let started = std::time::Instant::now();
    let (summary, result) = match pdata::backend(mcp, &app) {
        Err(err) => (
            format!("failed d1 backup on {binding}"),
            Err(pdata::d1_err(err, Some(&binding), None)),
        ),
        Ok(Some((noite, project))) => {
            match pdata::snapshot_create(&noite, &project, &binding, None, pdata::LBL_CONSOLE_WRITE)
                .await
            {
                Ok(snap) => (
                    format!("d1 backup now {binding} ({} bytes)", snap.size_bytes),
                    Ok(json!({"backup": snapshot_json(&snap)})),
                ),
                Err(err) => (
                    format!("failed d1 backup on {binding}"),
                    Err(pdata::d1_err_mutation(err, Some(&binding), None)),
                ),
            }
        }
        Ok(None) => {
            let ctx = D1Ctx::from_state(&state);
            let outcome = crate::d1_backup::backup_binding(
                &ctx.pool,
                &ctx.store,
                &ctx,
                &app,
                &binding,
                crate::apps::now_ms(),
            )
            .await;
            match outcome {
                Ok(row) => (
                    format!("d1 backup now {binding} ({} bytes)", row.size_bytes),
                    Ok(json!({"backup": backup_json(&row)})),
                ),
                Err(D1Error::UnknownDatabase(_)) => (
                    format!("refused d1 backup on unknown database {binding:?}"),
                    Err(D1Error::UnknownDatabase(binding.clone())),
                ),
                Err(D1Error::NoConfig) => (
                    format!("refused d1 backup on {binding}: never deployed"),
                    Err(D1Error::NoConfig),
                ),
                Err(err) => (format!("failed d1 backup on {binding}"), Err(err)),
            }
        }
    };
    let (o, code) = audit_outcome(&result);
    let duration_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let summary = crate::http::console::audit_summary(&account, &summary, admin);
    if result.is_ok() {
        if let Err(res) = crate::http::console::audit_mutation(
            &state.mcp.pool,
            &app.id,
            &account,
            "d1_backup",
            &summary,
            o,
            code,
            duration_ms,
            admin,
        )
        .await
        {
            return *res;
        }
    } else {
        crate::http::console::audit_console_refusal(
            &state.mcp.pool,
            &app.id,
            &account,
            "d1_backup",
            &summary,
            code,
            duration_ms,
            admin,
        )
        .await;
    }
    d1_response(result)
}

async fn api_download(
    State(state): State<crate::http::AppState>,
    headers: HeaderMap,
    Path((slug, binding, id)): Path<(String, String, String)>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let (app, _) = match owner_app(
        mcp,
        &headers,
        &account,
        &slug,
        "this database",
        Some("data_backups"),
    )
    .await
    {
        Ok(pair) => pair,
        Err(res) => return *res,
    };
    let hosted = match pdata::backend(mcp, &app) {
        Ok(pair) => pair,
        Err(err) => return d1_response(Err(pdata::d1_err(err, Some(&binding), None))),
    };
    if let Some((noite, project)) = hosted {
        // The dump is a one-hour presigned URL on Noite's side: fetch it and
        // re-serve the bytes through the console's own attachment headers.
        let download = match pdata::snapshot_download(
            &noite,
            &project,
            &binding,
            &id,
            pdata::LBL_CONSOLE_READ,
        )
        .await
        {
            Ok(download) => download,
            Err(err) => return d1_response(Err(pdata::d1_err(err, Some(&binding), None))),
        };
        let bytes = match pdata::snapshot_bytes(&noite, &download).await {
            Ok(bytes) => bytes,
            Err(err) => return d1_response(Err(pdata::d1_err(err, Some(&binding), None))),
        };
        let created = download.snapshot.created_at.replace(':', "_");
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/sql")
            .header(
                "content-disposition",
                format!(
                    "attachment; filename=\"outer-{}-{}-{}.sql\"",
                    slug.replace('"', "_"),
                    binding.replace('"', "_"),
                    created,
                ),
            )
            .header("x-content-type-options", "nosniff")
            .header("cache-control", "no-store")
            .body(Body::from(bytes))
            .unwrap_or_else(|_| {
                d1_response(Err(D1Error::Unavailable(anyhow::anyhow!(
                    "download failed"
                ))))
            });
    }
    let outcome = async {
        let row = crate::d1_backup::backup_by_id(&state.mcp.pool, &app.id, &id)
            .await
            .map_err(D1Error::Unavailable)?
            .filter(|row| row.binding == binding)
            .ok_or_else(|| D1Error::UnknownBackup(id.clone()))?;
        state
            .mcp
            .store
            .get(&row.store_key)
            .await
            .map_err(D1Error::Unavailable)?
            .ok_or_else(|| D1Error::Unavailable(anyhow::anyhow!("backup bytes are gone")))
            .map(|bytes| (row, bytes))
    }
    .await;
    let (row, bytes) = match outcome {
        Ok(pair) => pair,
        Err(err) => return d1_response(Err(err)),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/sql")
        .header(
            "content-disposition",
            format!(
                "attachment; filename=\"outer-{}-{}-{}.sql\"",
                slug.replace('"', "_"),
                row.binding.replace('"', "_"),
                row.created_at,
            ),
        )
        .header("x-content-type-options", "nosniff")
        .header("cache-control", "no-store")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| {
            d1_response(Err(D1Error::Unavailable(anyhow::anyhow!(
                "download failed"
            ))))
        })
}

async fn api_restore(
    State(state): State<crate::http::AppState>,
    headers: HeaderMap,
    Path((slug, binding, id)): Path<(String, String, String)>,
    Json(body): Json<RestoreBody>,
) -> Response {
    let mcp = &state.mcp;
    let account = match guard(&mcp.auth, &headers).await {
        Ok(account) => account,
        Err(res) => return *res,
    };
    let (app, admin) = match owner_app(mcp, &headers, &account, &slug, "this database", None).await
    {
        Ok(pair) => pair,
        Err(res) => return *res,
    };
    // A restore rewrites live tables, so a frozen app refuses it like any
    // other write (deletes stay the escape hatch back under the cap).
    if let Some(res) = super::storage_frozen_refusal(mcp, &app).await {
        return res;
    }
    if binding.len() > 128 || body.confirm != id {
        return d1_response(Err(D1Error::BadQuery(
            "confirm must equal the backup id".to_string(),
        )));
    }
    let started = std::time::Instant::now();
    let result = match pdata::backend(mcp, &app) {
        Err(err) => {
            let outcome = Err(pdata::d1_err(err, Some(&binding), None));
            finish_restore(
                &state,
                &app.id,
                &account,
                admin,
                RestoreSummary {
                    binding: binding.clone(),
                    started,
                    success: format!("failed d1 restore on {binding}"),
                },
                outcome,
            )
            .await
        }
        Ok(Some((noite, project))) => {
            let (summary, outcome) = match pdata::snapshot_restore(
                &noite,
                &project,
                &binding,
                &id,
                pdata::LBL_CONSOLE_WRITE,
            )
            .await
            {
                Ok(out) => (
                    format!(
                        "d1 restore {binding} from backup {id} (fresh backup {})",
                        out.pre_restore.id,
                    ),
                    Ok(json!({
                        "backup": snapshot_json(&out.pre_restore),
                        "restore": {
                            // Noite restores server-side and reports no
                            // counts; the restored dump carries its size.
                            "tables_dropped": 0,
                            "statements_applied": 0,
                            "bytes_applied": out.restored.size_bytes,
                        },
                    })),
                ),
                Err(err) => (
                    format!("failed d1 restore on {binding}"),
                    Err(pdata::d1_err_mutation(err, Some(&binding), Some(&id))),
                ),
            };
            finish_restore(
                &state,
                &app.id,
                &account,
                admin,
                RestoreSummary {
                    binding: binding.clone(),
                    started,
                    success: summary,
                },
                outcome,
            )
            .await
        }
        Ok(None) => {
            // The task owns the durable intent, the child and the audit, so a
            // client disconnect cannot abandon an armed restore or lose the
            // result after the drop batch started.
            let task_state = state.clone();
            let app_id = app.id.clone();
            let account = account.clone();
            let task_binding = binding.clone();
            let task_id = id.clone();
            spawn_owned(async move {
                let ctx = D1Ctx::from_state(&task_state);
                let outcome = crate::d1_backup::restore_binding(
                    &ctx.pool,
                    &ctx.store,
                    &ctx,
                    &app,
                    &task_binding,
                    &task_id,
                    crate::apps::now_ms(),
                )
                .await;
                let (summary, outcome) = match outcome {
                    Ok((fresh, report)) => (
                        format!(
                            "d1 restore {task_binding} from backup {} (fresh backup {}, {} tables, {} statements)",
                            task_id, fresh.id, report.tables_dropped, report.statements_applied,
                        ),
                        Ok(json!({
                            "backup": backup_json(&fresh),
                            "restore": {
                                "tables_dropped": report.tables_dropped,
                                "statements_applied": report.statements_applied,
                                "bytes_applied": report.bytes_applied,
                            },
                        })),
                    ),
                    Err(error) => (
                        format!("failed d1 restore on {task_binding}"),
                        Err(error),
                    ),
                };
                finish_restore(
                    &task_state,
                    &app_id,
                    &account,
                    admin,
                    RestoreSummary {
                        binding: task_binding,
                        started,
                        success: summary,
                    },
                    outcome,
                )
                .await
            })
            .await
        }
    };
    owned_response(result)
}
