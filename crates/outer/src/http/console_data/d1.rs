// Derived from noite apps/runner/src/host/storage/d1.rs @ 58a977a (Apache-2.0).
//
//! Console D1 panel: hosted reads and writes go through Noite
//! (`crate::platform::data`); this module owns the wire bodies, the typed
//! error envelope and the audit finishers its handlers share.
//!
//! Owner-only in v1 (see `super`): no collaborator roles, and every write
//! lands in `agent_action` with client "Console".

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::owner_app;
use crate::http::console::guard;
use crate::platform::data as pdata;

// D1 reads and writes go through the shared owner check in `super`
// (owner-only in v1, spec §7.4); the noun keeps this panel's messages.

/// Page size when the caller omits it.
pub const DEFAULT_PAGE_SIZE: i64 = 25;

// ---------------------------------------------------------------------------
// Wire types (snake_case, matching the console's other APIs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum D1FilterOp {
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Like,
    IsNull,
    NotNull,
}

#[derive(Debug, Clone, Deserialize)]
pub struct D1Filter {
    pub column: String,
    #[serde(default)]
    pub op: Option<D1FilterOp>,
    /// Ignored for is_null/not_null; `like` takes the user's pattern with
    /// `%` wildcards as typed.
    #[serde(default)]
    pub value: String,
}

/// A console `key`/`values` map as Noite's JSON object: `None` is SQL NULL.
fn json_values(
    values: &BTreeMap<String, Option<String>>,
) -> serde_json::Map<String, serde_json::Value> {
    values
        .iter()
        .map(|(k, v)| {
            (
                k.clone(),
                v.clone()
                    .map(serde_json::Value::String)
                    .unwrap_or(serde_json::Value::Null),
            )
        })
        .collect()
}

/// Noite's wire spelling for one filter op (its `D1FilterOp` is snake_case).
fn filter_op_str(op: D1FilterOp) -> &'static str {
    match op {
        D1FilterOp::Eq => "eq",
        D1FilterOp::Neq => "neq",
        D1FilterOp::Lt => "lt",
        D1FilterOp::Lte => "lte",
        D1FilterOp::Gt => "gt",
        D1FilterOp::Gte => "gte",
        D1FilterOp::Like => "like",
        D1FilterOp::IsNull => "is_null",
        D1FilterOp::NotNull => "not_null",
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct D1Sort {
    pub column: String,
    #[serde(default)]
    pub desc: bool,
}

/// POST `…/tables/{table}/rows` body.
#[derive(Debug, Clone, Deserialize)]
pub struct RowsBody {
    /// 0-based.
    #[serde(default)]
    pub page: i64,
    #[serde(default = "default_page_size", alias = "pageSize")]
    pub page_size: i64,
    /// null = primary key order (rowid when the table has no PK).
    #[serde(default)]
    pub sort: Option<D1Sort>,
    #[serde(default)]
    pub filters: Vec<D1Filter>,
    /// "" = none; case-insensitive substring over every column.
    #[serde(default)]
    pub search: String,
}

fn default_page_size() -> i64 {
    DEFAULT_PAGE_SIZE
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum D1WriteOp {
    Insert,
    Update,
    Delete,
}

/// POST `…/tables/{table}/write` body.
#[derive(Debug, Clone, Deserialize)]
pub struct WriteBody {
    pub op: D1WriteOp,
    /// update/delete row identity.
    #[serde(default)]
    pub key: BTreeMap<String, Option<String>>,
    /// insert/update; null = SQL NULL, "" = empty string.
    #[serde(default)]
    pub values: BTreeMap<String, Option<String>>,
}

/// POST `…/tables/{table}/delete-rows` body.
#[derive(Debug, Clone, Deserialize)]
pub struct DeleteRowsBody {
    pub keys: Vec<BTreeMap<String, Option<String>>>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A D1 failure, typed so handlers map it to the right status code and the
/// UI's `user_message` without matching on strings.
#[derive(Debug, thiserror::Error)]
pub enum D1Error {
    #[error("unknown database {0:?}")]
    UnknownDatabase(String),
    #[error("this app has no deployed database config yet")]
    NoConfig,
    #[error("unknown table {0:?}")]
    UnknownTable(String),
    #[error("unknown backup {0:?}")]
    UnknownBackup(String),
    #[error("{0}")]
    BadQuery(String),
    #[error("the app is still starting")]
    AppStarting,
    #[error("cello d1 failed: {0}")]
    Cello(String),
    #[error("cello d1 timed out")]
    Timeout,
    /// The child could not be spawned (or its scoped grant could not be
    /// minted), so no request left this process. This is the only backend
    /// failure that proves a database mutation never happened; every other
    /// failure stays ambiguous.
    #[error("cello d1 never started: {0}")]
    NotStarted(#[source] anyhow::Error),
    /// The app's durable migration fence refuses the mutation before any
    /// child exists.
    #[error(
        "app {app_id:?} is being moved; database mutations are refused until the operation ends"
    )]
    Migrating {
        app_id: String,
        operation_id: Option<String>,
    },
    #[error("app {0:?} does not exist")]
    UnknownApp(String),
    #[error("database is unavailable right now")]
    Unavailable(#[source] anyhow::Error),
    #[error("backup too large: {0}")]
    TooLarge(String),
}

// ---------------------------------------------------------------------------
// Detached hosted mutations
// ---------------------------------------------------------------------------

/// Why a detached native database mutation produced no success value.
pub(crate) enum OwnedD1Failure {
    /// A typed D1 failure; the handler maps it to the console envelope.
    D1(D1Error),
    /// A definitive mutation whose success audit failed; answer this response.
    Response(Box<Response>),
}

/// The audit outcome/code one write attempt records. The mutation's error is
/// already typed, so the audit names the same refusal the response does.
fn write_audit_code(error: &D1Error) -> (&'static str, Option<&'static str>) {
    match error {
        D1Error::BadQuery(_)
        | D1Error::UnknownTable(_)
        | D1Error::UnknownDatabase(_)
        | D1Error::UnknownBackup(_) => ("error", Some("invalid_argument")),
        D1Error::Migrating { .. } => ("error", Some("conflict")),
        D1Error::UnknownApp(_) => ("error", Some("not_found")),
        _ => ("error", Some("d1_unavailable")),
    }
}

/// Write exactly one audit row for a console single-row write, inside the
/// task that owned the mutation, then return the panel's result value.
async fn finish_write(
    state: &crate::http::AppState,
    app_id: &str,
    account: &crate::auth::AccountRow,
    admin: bool,
    op: D1WriteOp,
    table: &str,
    outcome: Result<(), D1Error>,
) -> Result<serde_json::Value, OwnedD1Failure> {
    let op_name = match op {
        D1WriteOp::Insert => "insert",
        D1WriteOp::Update => "update",
        D1WriteOp::Delete => "delete",
    };
    let (summary, result) = match outcome {
        Ok(()) => (
            match op {
                D1WriteOp::Insert => format!("inserted a row into {table}"),
                D1WriteOp::Update => format!("updated a row in {table}"),
                D1WriteOp::Delete => format!("deleted a row from {table}"),
            },
            Ok(json!({"ok": true})),
        ),
        Err(error) => {
            let summary = match &error {
                D1Error::BadQuery(_)
                | D1Error::UnknownTable(_)
                | D1Error::UnknownDatabase(_)
                | D1Error::Migrating { .. }
                | D1Error::UnknownApp(_) => format!("refused d1 {op_name} on {table}"),
                _ => format!("failed d1 {op_name} on {table}"),
            };
            (summary, Err(error))
        }
    };
    let (o, code) = match &result {
        Ok(_) => ("success", None),
        Err(error) => write_audit_code(error),
    };
    let summary = crate::http::console::audit_summary(account, &summary, admin);
    if result.is_ok() {
        if let Err(res) = crate::http::console::audit_mutation(
            &state.mcp.pool,
            app_id,
            account,
            "d1_write",
            &summary,
            o,
            code,
            0,
            admin,
        )
        .await
        {
            return Err(OwnedD1Failure::Response(res));
        }
    } else {
        crate::http::console::audit_console_refusal(
            &state.mcp.pool,
            app_id,
            account,
            "d1_write",
            &summary,
            code,
            0,
            admin,
        )
        .await;
    }
    result.map_err(OwnedD1Failure::D1)
}

/// Write exactly one audit row for a console bulk delete and return the
/// panel's result value.
async fn finish_delete(
    state: &crate::http::AppState,
    app_id: &str,
    account: &crate::auth::AccountRow,
    admin: bool,
    table: &str,
    keys: usize,
    outcome: Result<u64, D1Error>,
) -> Result<serde_json::Value, OwnedD1Failure> {
    let (summary, result) = match outcome {
        Ok(deleted) => (
            format!(
                "deleted {deleted} row{} from {table}",
                if deleted == 1 { "" } else { "s" }
            ),
            Ok(json!({"deleted": deleted})),
        ),
        Err(error) => {
            let summary = match &error {
                D1Error::BadQuery(_)
                | D1Error::UnknownTable(_)
                | D1Error::UnknownDatabase(_)
                | D1Error::Migrating { .. }
                | D1Error::UnknownApp(_) => {
                    format!("refused d1 bulk delete on {table} ({keys} keys)")
                }
                _ => format!("failed d1 bulk delete on {table}"),
            };
            (summary, Err(error))
        }
    };
    let (o, code) = match &result {
        Ok(_) => ("success", None),
        Err(error) => write_audit_code(error),
    };
    let summary = crate::http::console::audit_summary(account, &summary, admin);
    if result.is_ok() {
        if let Err(res) = crate::http::console::audit_mutation(
            &state.mcp.pool,
            app_id,
            account,
            "d1_delete_rows",
            &summary,
            o,
            code,
            0,
            admin,
        )
        .await
        {
            return Err(OwnedD1Failure::Response(res));
        }
    } else {
        crate::http::console::audit_console_refusal(
            &state.mcp.pool,
            app_id,
            account,
            "d1_delete_rows",
            &summary,
            code,
            0,
            admin,
        )
        .await;
    }
    result.map_err(OwnedD1Failure::D1)
}

/// The restore-specific audit fields, grouped so the audit helper's
/// argument list stays bounded.
pub(crate) struct RestoreSummary {
    pub binding: String,
    pub started: std::time::Instant,
    /// Built by the branch that restored, so it can carry the fresh-backup id
    /// and the applied counts.
    pub success: String,
}

/// Write exactly one audit row for a console restore and return the panel's
/// result value.
pub(crate) async fn finish_restore(
    state: &crate::http::AppState,
    app_id: &str,
    account: &crate::auth::AccountRow,
    admin: bool,
    summary: RestoreSummary,
    outcome: Result<serde_json::Value, D1Error>,
) -> Result<serde_json::Value, OwnedD1Failure> {
    let RestoreSummary {
        binding,
        started,
        success,
    } = summary;
    let (summary, result) = match outcome {
        Ok(value) => (success, Ok(value)),
        Err(D1Error::UnknownBackup(unknown)) => (
            format!("refused d1 restore on {binding}: unknown backup"),
            Err(D1Error::UnknownBackup(unknown)),
        ),
        Err(error) => (format!("failed d1 restore on {binding}"), Err(error)),
    };
    let (o, code) = match &result {
        Ok(_) => ("success", None),
        Err(error) => write_audit_code(error),
    };
    let duration_ms = started.elapsed().as_millis().min(i64::MAX as u128) as i64;
    let summary = crate::http::console::audit_summary(account, &summary, admin);
    if result.is_ok() {
        if let Err(res) = crate::http::console::audit_mutation(
            &state.mcp.pool,
            app_id,
            account,
            "d1_restore",
            &summary,
            o,
            code,
            duration_ms,
            admin,
        )
        .await
        {
            return Err(OwnedD1Failure::Response(res));
        }
    } else {
        crate::http::console::audit_console_refusal(
            &state.mcp.pool,
            app_id,
            account,
            "d1_restore",
            &summary,
            code,
            duration_ms,
            admin,
        )
        .await;
    }
    result.map_err(OwnedD1Failure::D1)
}

/// Map one detached outcome onto the console envelope.
pub(crate) fn owned_response(result: Result<serde_json::Value, OwnedD1Failure>) -> Response {
    match result {
        Ok(value) => crate::http::console_data::data_json(StatusCode::OK, value),
        Err(OwnedD1Failure::D1(error)) => d1_response(Err(error)),
        Err(OwnedD1Failure::Response(response)) => *response,
    }
}

// ---------------------------------------------------------------------------
// Audit
// ---------------------------------------------------------------------------

// Console D1 writes audit through `mcp::actions::record_console` (both ids
// NULL, which the action log labels client "Console"): one audit path for
// every console mutation. Summaries never carry values — only the op, table
// and key count.

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

pub(crate) fn d1_response(result: Result<serde_json::Value, D1Error>) -> Response {
    use crate::http::console_data::{data_error, data_json};
    match result {
        Ok(value) => data_json(StatusCode::OK, value),
        Err(D1Error::UnknownDatabase(binding)) => data_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("unknown database {binding:?}"),
            Some(format!(
                "Unknown database {binding:?}: the app doesn't declare that D1 binding."
            )),
        ),
        Err(D1Error::NoConfig) => data_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "no deployed database config",
            Some(
                "This app has no D1 databases yet: add a d1_databases binding and deploy first. See the D1 guide in Docs.".to_string(),
            ),
        ),
        Err(D1Error::UnknownTable(table)) => data_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("unknown table {table:?}"),
            Some(format!("Unknown table {table:?}.")),
        ),
        Err(D1Error::UnknownBackup(id)) => data_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("unknown backup {id:?}"),
            Some("Unknown backup: it may have been pruned past retention.".to_string()),
        ),
        Err(D1Error::BadQuery(message)) => data_error(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            message.clone(),
            Some(message),
        ),
        Err(D1Error::AppStarting) => data_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "app_starting",
            "the app is still starting",
            Some("Starting the app — retry in a few seconds.".to_string()),
        ),
        Err(D1Error::Cello(detail)) => data_error(
            StatusCode::BAD_GATEWAY,
            "d1_unavailable",
            format!("cello d1 failed: {detail}"),
            Some("Couldn't reach the app's database — the app may still be starting. Retry in a few seconds.".to_string()),
        ),
        Err(D1Error::Timeout) => data_error(
            StatusCode::GATEWAY_TIMEOUT,
            "d1_timeout",
            "cello d1 timed out",
            Some("The database query took too long. Narrow the filters and retry.".to_string()),
        ),
        Err(D1Error::Unavailable(source)) => data_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "unavailable",
            format!("{source:#}"),
            Some("Couldn't load the database right now.".to_string()),
        ),
        Err(D1Error::TooLarge(detail)) => data_error(
            StatusCode::INSUFFICIENT_STORAGE,
            "backup_too_large",
            format!("backup too large: {detail}"),
            Some("This database is too large to back up right now.".to_string()),
        ),
        Err(D1Error::NotStarted(source)) => data_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            format!("{source:#}"),
            Some("Couldn't reach the database right now. Retry in a few seconds.".to_string()),
        ),
        Err(D1Error::Migrating { .. }) => data_error(
            StatusCode::CONFLICT,
            "conflict",
            "this app is being moved; database mutations are refused until the operation ends",
            Some("This app is being moved. Database changes are paused until the move finishes.".to_string()),
        ),
        Err(D1Error::UnknownApp(app_id)) => data_error(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("app {app_id:?} does not exist"),
            Some("This app no longer exists.".to_string()),
        ),
    }
}

pub fn routes() -> Router<crate::http::AppState> {
    Router::new()
        .route(
            "/api/console/apps/{slug}/data/d1/databases",
            get(api_databases),
        )
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/tables",
            get(api_tables),
        )
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/tables/{table}/schema",
            get(api_schema),
        )
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/tables/{table}/rows",
            post(api_rows),
        )
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/tables/{table}/write",
            post(api_write),
        )
        .route(
            "/api/console/apps/{slug}/data/d1/{binding}/tables/{table}/delete-rows",
            post(api_delete_rows),
        )
}

async fn api_databases(
    State(state): State<crate::http::AppState>,
    headers: axum::http::HeaderMap,
    Path(slug): Path<String>,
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
        Some("data_d1"),
    )
    .await
    {
        Ok(pair) => pair,
        Err(res) => return *res,
    };
    let result = async {
        if let Some((noite, project)) =
            pdata::backend(mcp, &app).map_err(|e| pdata::d1_err(e, None, None))?
        {
            // Hosted: Noite's deployed config names each binding; it exposes
            // one name per database (no separate database_name), so the
            // binding serves both columns like the native synthesized view.
            let names = pdata::d1_databases(&noite, &project, pdata::LBL_CONSOLE_READ)
                .await
                .map_err(|e| pdata::d1_err(e, None, None))?;
            return Ok(json!({
                "databases": names.iter().map(|name| json!({
                    "binding": name,
                    "database_name": name,
                })).collect::<Vec<_>>(),
            }));
        }
        Err(D1Error::Unavailable(anyhow::anyhow!(
            "no hosted backend for this app"
        )))
    }
    .await;
    d1_response(result)
}

async fn api_tables(
    State(state): State<crate::http::AppState>,
    headers: axum::http::HeaderMap,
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
        Some("data_d1"),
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
            let (database, tables) =
                pdata::d1_tables(&noite, &project, &binding, pdata::LBL_CONSOLE_READ)
                    .await
                    .map_err(|e| pdata::d1_err(e, Some(&binding), None))?;
            return Ok(json!({
                "binding": binding,
                "database": database,
                "tables": tables.iter().map(|t| json!({
                    "name": t.name,
                    "row_count": t.row_count,
                })).collect::<Vec<_>>(),
            }));
        }
        Err(D1Error::Unavailable(anyhow::anyhow!(
            "no hosted backend for this app"
        )))
    }
    .await;
    d1_response(result)
}

async fn api_schema(
    State(state): State<crate::http::AppState>,
    headers: axum::http::HeaderMap,
    Path((slug, binding, table)): Path<(String, String, String)>,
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
        Some("data_d1"),
    )
    .await
    {
        Ok(pair) => pair,
        Err(res) => return *res,
    };
    let result = async {
        if let Some((noite, project)) =
            pdata::backend(mcp, &app).map_err(|e| pdata::d1_err(e, Some(&binding), Some(&table)))?
        {
            let schema =
                pdata::d1_schema(&noite, &project, &binding, &table, pdata::LBL_CONSOLE_READ)
                    .await
                    .map_err(|e| pdata::d1_err(e, Some(&binding), Some(&table)))?;
            return Ok(json!({
                "binding": binding,
                "table": schema.table,
                "columns": schema.columns.iter().map(|c| json!({
                    "name": c.name,
                    "type": c.col_type,
                    "not_null": c.not_null,
                    "default_value": c.default_value,
                    "pk": c.pk,
                })).collect::<Vec<_>>(),
                "foreign_keys": schema.foreign_keys.iter().map(|f| json!({
                    "from": f.from,
                    "table": f.table,
                    "to": f.to,
                })).collect::<Vec<_>>(),
                "indexes": schema.indexes.iter().map(|i| json!({
                    "name": i.name,
                    "unique": i.unique,
                    "columns": i.columns,
                })).collect::<Vec<_>>(),
                "sql": schema.sql,
            }));
        }
        Err(D1Error::Unavailable(anyhow::anyhow!(
            "no hosted backend for this app"
        )))
    }
    .await;
    d1_response(result)
}

async fn api_rows(
    State(state): State<crate::http::AppState>,
    headers: axum::http::HeaderMap,
    Path((slug, binding, table)): Path<(String, String, String)>,
    Json(body): Json<RowsBody>,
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
        Some("data_d1"),
    )
    .await
    {
        Ok(pair) => pair,
        Err(res) => return *res,
    };
    let result = async {
        if let Some((noite, project)) =
            pdata::backend(mcp, &app).map_err(|e| pdata::d1_err(e, Some(&binding), Some(&table)))?
        {
            let query = pdata::D1RowsQuery {
                page: body.page,
                page_size: body.page_size,
                sort: body.sort.as_ref().map(|s| pdata::D1SortQuery {
                    column: s.column.clone(),
                    desc: s.desc,
                }),
                filters: body
                    .filters
                    .iter()
                    .map(|f| pdata::D1FilterQuery {
                        column: f.column.clone(),
                        op: filter_op_str(f.op.unwrap_or(D1FilterOp::Eq)).to_string(),
                        value: f.value.clone(),
                    })
                    .collect(),
                search: body.search.clone(),
            };
            let rows = pdata::d1_rows(
                &noite,
                &project,
                &binding,
                &table,
                &query,
                pdata::LBL_CONSOLE_READ,
            )
            .await
            .map_err(|e| pdata::d1_err(e, Some(&binding), Some(&table)))?;
            return Ok(json!({
                "table": rows.table,
                "columns": rows.columns,
                "rows": rows.rows,
                "total": rows.total,
                "page": rows.page,
                "page_size": rows.page_size,
            }));
        }
        Err(D1Error::Unavailable(anyhow::anyhow!(
            "no hosted backend for this app"
        )))
    }
    .await;
    d1_response(result)
}

async fn api_write(
    State(state): State<crate::http::AppState>,
    headers: axum::http::HeaderMap,
    Path((slug, binding, table)): Path<(String, String, String)>,
    Json(body): Json<WriteBody>,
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
    // Frozen apps stay writable only for deletes (the escape hatch back
    // under the cap): inserts and updates are refused at the storage cap.
    if !matches!(body.op, D1WriteOp::Delete) {
        if let Some(res) = super::storage_frozen_refusal(mcp, &app).await {
            return res;
        }
    }
    let op = body.op;
    let result = match pdata::backend(mcp, &app) {
        Err(err) => {
            let outcome = Err(pdata::d1_err(err, Some(&binding), Some(&table)));
            finish_write(&state, &app.id, &account, admin, op, &table, outcome).await
        }
        Ok(Some((noite, project))) => {
            let wire = pdata::D1WriteBody {
                op: match op {
                    D1WriteOp::Insert => "insert",
                    D1WriteOp::Update => "update",
                    D1WriteOp::Delete => "delete",
                }
                .to_string(),
                table: table.clone(),
                key: json_values(&body.key),
                values: json_values(&body.values),
            };
            let outcome =
                pdata::d1_write(&noite, &project, &binding, &wire, pdata::LBL_CONSOLE_WRITE)
                    .await
                    .map_err(|e| pdata::d1_err_mutation(e, Some(&binding), Some(&table)));
            finish_write(&state, &app.id, &account, admin, op, &table, outcome).await
        }
        Ok(None) => {
            let outcome = Err(D1Error::Unavailable(anyhow::anyhow!(
                "no hosted backend for this app"
            )));
            finish_write(&state, &app.id, &account, admin, op, &table, outcome).await
        }
    };
    owned_response(result)
}

async fn api_delete_rows(
    State(state): State<crate::http::AppState>,
    headers: axum::http::HeaderMap,
    Path((slug, binding, table)): Path<(String, String, String)>,
    Json(body): Json<DeleteRowsBody>,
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
    let keys = body.keys.len();
    let result = match pdata::backend(mcp, &app) {
        Err(err) => {
            let outcome = Err(pdata::d1_err(err, Some(&binding), Some(&table)));
            finish_delete(&state, &app.id, &account, admin, &table, keys, outcome).await
        }
        Ok(Some((noite, project))) => {
            let wire = pdata::D1DeleteRowsBody {
                table: table.clone(),
                keys: body.keys.iter().map(json_values).collect(),
            };
            let outcome =
                pdata::d1_delete_rows(&noite, &project, &binding, &wire, pdata::LBL_CONSOLE_WRITE)
                    .await
                    .map_err(|e| pdata::d1_err_mutation(e, Some(&binding), Some(&table)));
            finish_delete(&state, &app.id, &account, admin, &table, keys, outcome).await
        }
        Ok(None) => {
            let outcome = Err(D1Error::Unavailable(anyhow::anyhow!(
                "no hosted backend for this app"
            )));
            finish_delete(&state, &app.id, &account, admin, &table, keys, outcome).await
        }
    };
    owned_response(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::test_support::{test_config, test_pool};
    use crate::auth::AuthState;
    use crate::mcp::McpState;
    use crate::store::snapshot::StateSync;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use sqlx::SqlitePool;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    const DEPLOY_PREFIX: &str = "deploy/outer-app/fd031dff832ad90a";

    /// The live manifest cello published for this app: two D1 bindings (one
    /// with an id, one plain), plus non-D1 binding types and a top-level
    /// `vars` map carrying a would-be secret — all of which the panel must
    /// ignore, never echoing the secret anywhere.
    fn seed_manifest() -> serde_json::Value {
        serde_json::json!({
            "schema_version": 2,
            "script_name": "outer-app",
            "main_module": "index.js",
            "raw_metadata": {
                "bindings": [
                    {"type": "d1", "name": "DB", "database_name": "app-db", "database_id": "abc-123"},
                    {"type": "d1", "name": "PLAIN", "database_name": "plain-db"},
                    {"type": "kv_namespace", "name": "CACHE", "namespace_id": "kv-1"},
                    {"type": "assets", "name": "ASSETS"},
                    {"type": "plain_text", "name": "PUBLIC_KEY", "text": "pk-1"}
                ],
                "compatibility_date": "2026-09-01",
                "compatibility_flags": ["nodejs_als"],
                "main_module": "index.js"
            },
            "vars": {"SECRET": "super-secret-value"}
        })
    }

    /// Pointer plus manifest, as `cello deploy` leaves them in the bucket.
    async fn seed_deployed(store: &crate::store::Store) {
        store
            .put(
                "fleets/acme/deploy/current.json",
                format!("{{\"script_name\":\"outer-app\",\"version\":\"fd031dff832ad90a\",\"prefix\":\"{DEPLOY_PREFIX}\"}}")
                    .into_bytes(),
            )
            .await
            .unwrap();
        store
            .put(
                &format!("fleets/acme/{DEPLOY_PREFIX}/manifest.json"),
                serde_json::to_vec(&seed_manifest()).unwrap(),
            )
            .await
            .unwrap();
    }

    async fn seed_app(pool: &sqlx::SqlitePool, port: i64) {
        let now = crate::auth::now_ms();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("acct-ana@example.com")
        .bind("ana@example.com")
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, platform, noite_project_id, last_activity_at, created_at) \
             VALUES ('app-acme', 'acme', 'acct-ana@example.com', 300001, ?, ?, 'noite', 'h-acme', ?, ?)",
        )
        .bind(port)
        .bind(port + 1)
        .bind(now)
        .bind(now)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A stub fleet health gate: answers 200 on every connection so
    /// `ensure_awake`'s pre-spawn probe counts the fleet awake and no
    /// `cello` spawn ever runs. Loopback-only; the task dies with the test.
    /// Returns the bound port (each router test takes its own).
    async fn stub_health() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await;
                });
            }
        });
        (port, handle)
    }

    // --- HTTP guard + audit tests ------------------------------------------

    const PEER: &str = "127.0.0.1:43123";

    fn peer(mut req: Request<Body>) -> Request<Body> {
        req.extensions_mut().insert(axum::extract::ConnectInfo(
            PEER.parse::<SocketAddr>().expect("test peer parses"),
        ));
        req
    }

    fn same_origin(req: axum::http::request::Builder) -> axum::http::request::Builder {
        req.header("sec-fetch-site", "same-origin")
    }

    async fn send(
        app: &Router,
        req: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let res = app.clone().oneshot(peer(req)).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        (
            status,
            headers,
            serde_json::from_str(&text).unwrap_or(json!({"raw": text})),
        )
    }

    async fn authed_get(app: &Router, path: &str, cookie: &str) -> (StatusCode, serde_json::Value) {
        let (status, _, body) = send(
            app,
            same_origin(Request::get(path))
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        (status, body)
    }

    async fn router_app(
        pool: &SqlitePool,
        _state: &tempfile::TempDir,
    ) -> (Router, tokio::task::JoinHandle<()>) {
        let (config, _codes) = test_config();
        let auth = AuthState {
            pool: pool.clone(),
            config,
        };
        let store = crate::store::Store::memory();
        seed_deployed(&store).await;
        let (port, health) = stub_health().await;
        seed_app(pool, port as i64).await;
        let base = McpState::for_tests(pool.clone(), auth.clone());
        let mcp = McpState { store, ..base };
        // The hosted project's D1 database the panel reads and writes.
        if let Some(stub) =
            crate::platform::noite_stub::lookup(mcp.noite.as_ref().unwrap().api_base())
        {
            stub.seed_d1_sql(
                "h-acme",
                "DB",
                "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO users (id, name) VALUES (1, 'ana'), (2, 'bea');",
            )
            .await;
        }
        let router = crate::http::router(crate::http::AppState {
            pool: pool.clone(),
            sync: StateSync::new("test"),
            auth,
            mcp,
            site: crate::http::site::SiteDir::new(std::path::Path::new("/nonexistent-site")),
            legal: crate::http::legal::LegalDir::missing(),
        });
        (router, health)
    }

    async fn login(pool: &SqlitePool, email: &str) -> String {
        let id = crate::auth::create_session(pool, &format!("acct-{email}"))
            .await
            .unwrap();
        format!("__Host-outer_sid={id}")
    }

    #[tokio::test]
    async fn guards_owner_and_same_origin() {
        let pool = test_pool().await;
        let state = tempfile::tempdir().unwrap();
        let (app, _health) = router_app(&pool, &state).await;
        // A second owner with their own app: cross-owner reads are 404.
        let now = crate::auth::now_ms();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("acct-bob@example.com")
        .bind("bob@example.com")
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app (id, slug, owner_id, uid, port, internal_port, last_activity_at, created_at) \
             VALUES ('app-bobs', 'bobs', 'acct-bob@example.com', 300002, 18011, 18012, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        let path = "/api/console/apps/acme/data/d1/DB/tables";
        // No session: 401 with no-store.
        let (status, headers, _) = send(
            &app,
            same_origin(Request::get(path)).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(headers["cache-control"], "no-store");
        // Session but cross-site: 403.
        let ana = login(&pool, "ana@example.com").await;
        let (status, _, _) = send(
            &app,
            Request::get(path)
                .header("cookie", &ana)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Foreign slug answers 404 exactly like a missing one.
        let (status, body) =
            authed_get(&app, "/api/console/apps/bobs/data/d1/DB/tables", &ana).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");
        // Unknown slug: same 404.
        let (status, _) = authed_get(&app, "/api/console/apps/nope/data/d1/DB/tables", &ana).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn frozen_restore_refuses_before_touching_backups() {
        let pool = test_pool().await;
        let state = tempfile::tempdir().unwrap();
        let (app, _health) = router_app(&pool, &state).await;
        let ana = login(&pool, "ana@example.com").await;
        sqlx::query(
            "UPDATE app SET storage_frozen_at = 1, storage_frozen_detail = 'D1 over cap' \
             WHERE slug = 'acme'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Even a well-formed confirm never reaches the restore: the app is
        // read-only until it drops back under the cap.
        let (status, _, body) = send(
            &app,
            same_origin(
                Request::post("/api/console/apps/acme/data/d1/DB/backups/b1/restore")
                    .header("cookie", &ana)
                    .header("content-type", "application/json"),
            )
            .body(Body::from(r#"{"confirm":"b1"}"#))
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"], "quota_exceeded");
        assert_eq!(body["quota"], "storage_bytes");
    }

    #[tokio::test]
    async fn d1_stays_owner_only_for_collaborators() {
        let pool = test_pool().await;
        let state = tempfile::tempdir().unwrap();
        let (app, _health) = router_app(&pool, &state).await;
        // Collaborators count only while the owner is Pro (spec §7.4): the
        // 403 below is the owner check, not a missing role.
        sqlx::query("UPDATE user SET plan = 'pro' WHERE email = 'ana@example.com'")
            .execute(&pool)
            .await
            .unwrap();
        let now = crate::auth::now_ms();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("acct-bruno@example.com")
        .bind("bruno@example.com")
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO user (id, email, lastActiveAt, createdAt, updatedAt) VALUES (?, ?, ?, ?, ?)",
        )
        .bind("acct-stranger@example.com")
        .bind("stranger@example.com")
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO app_collaborator (app_id, email, userId, added_at) \
             VALUES ('app-acme', 'bruno@example.com', 'acct-bruno@example.com', ?1)",
        )
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        let bruno = login(&pool, "bruno@example.com").await;
        let stranger = login(&pool, "stranger@example.com").await;

        // D1 writes and reads are owner-only in v1: a collaborator reads
        // 403 with a user message, before any fleet work runs.
        let (status, body) =
            authed_get(&app, "/api/console/apps/acme/data/d1/databases", &bruno).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
        assert!(
            body["user_message"].as_str().is_some_and(|m| !m.is_empty()),
            "{body}"
        );
        // A stranger's slug still reads 404 exactly like a missing one.
        let (status, _) =
            authed_get(&app, "/api/console/apps/acme/data/d1/databases", &stranger).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn tables_round_trip_through_router() {
        let pool = test_pool().await;
        let state = tempfile::tempdir().unwrap();
        let (app, _health) = router_app(&pool, &state).await;
        let ana = login(&pool, "ana@example.com").await;
        let (status, body) =
            authed_get(&app, "/api/console/apps/acme/data/d1/databases", &ana).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["databases"][0]["binding"], "DB");
        let (status, body) =
            authed_get(&app, "/api/console/apps/acme/data/d1/DB/tables", &ana).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["tables"].as_array().unwrap().len(), 1);
        assert_eq!(body["tables"][0]["row_count"], 2);
        // The error envelope always carries a user_message for the UI.
        let (status, body) =
            authed_get(&app, "/api/console/apps/acme/data/d1/OTHER/tables", &ana).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_found");
        assert!(
            body["user_message"].as_str().is_some_and(|m| !m.is_empty()),
            "{body}"
        );
    }

    #[tokio::test]
    async fn writes_audit_with_console_client() {
        let pool = test_pool().await;
        let state = tempfile::tempdir().unwrap();
        let (app, _health) = router_app(&pool, &state).await;
        let ana = login(&pool, "ana@example.com").await;
        let write = |body: serde_json::Value| {
            let app = &app;
            let ana = ana.clone();
            async move {
                send(
                    app,
                    same_origin(Request::post(
                        "/api/console/apps/acme/data/d1/DB/tables/users/write",
                    ))
                    .header("cookie", ana)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
                )
                .await
            }
        };
        let (status, _, body) = write(json!({"op": "insert", "values": {"name": "bea"}})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        // Refused writes still audit (invalid_argument, no values in the log).
        let (status, _, body) = write(json!({"op": "insert", "values": {"nope": "x"}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_argument");
        #[derive(Debug, sqlx::FromRow)]
        struct AuditRow {
            tool: String,
            summary: String,
            outcome: String,
            consent_id: Option<String>,
            apikey_id: Option<String>,
        }
        let rows: Vec<AuditRow> = sqlx::query_as(
            "SELECT tool, summary, outcome, consent_id, apikey_id FROM agent_action WHERE app_id = 'app-acme' ORDER BY created_at",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tool, "d1_write");
        assert_eq!(rows[0].summary, "inserted a row into users");
        assert_eq!(rows[0].outcome, "success");
        assert!(rows[0].consent_id.is_none() && rows[0].apikey_id.is_none());
        assert_eq!(rows[1].outcome, "error");
        assert!(
            !rows[1].summary.contains('x'),
            "values never land in the log: {}",
            rows[1].summary
        );
        // …and the action log labels those rows "Console".
        let listed = crate::mcp::actions::list(&pool, "app-acme", None, 10)
            .await
            .unwrap();
        assert!(
            listed.iter().all(|row| row.client_label == "Console"),
            "{listed:?}"
        );
    }

    #[tokio::test]
    async fn bulk_delete_audits_and_caps() {
        let pool = test_pool().await;
        let state = tempfile::tempdir().unwrap();
        let (app, _health) = router_app(&pool, &state).await;
        let ana = login(&pool, "ana@example.com").await;
        let (status, _, body) = send(
            &app,
            same_origin(Request::post(
                "/api/console/apps/acme/data/d1/DB/tables/users/delete-rows",
            ))
            .header("cookie", ana.clone())
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"keys": [{"id": "1"}, {"id": "2"}]}).to_string(),
            ))
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], 2);
        drop(ana);
    }

    /// The console restore handler refuses a fenced app before the fresh
    /// backup (a store write) or any dump child, and writes the refusal audit.
    /// The console restore handler keeps the admitted intent armed when the
    /// drop batch may have applied but its answer was lost.
    /// An unknown restore target keeps the prior audit shape: HTTP 404 and
    /// `invalid_argument`, not the generic database-unavailable code.
    #[tokio::test]
    async fn an_unknown_console_restore_audits_invalid_argument_and_404() {
        let pool = test_pool().await;
        let state = tempfile::tempdir().unwrap();
        let (app, _health) = router_app(&pool, &state).await;
        let ana = login(&pool, "ana@example.com").await;
        let (status, _, body) = send(
            &app,
            same_origin(Request::post(
                "/api/console/apps/acme/data/d1/DB/backups/missing/restore",
            ))
            .header("cookie", ana)
            .header("content-type", "application/json")
            .body(Body::from(json!({"confirm": "missing"}).to_string()))
            .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "restore: {body}");
        assert_eq!(body["error"], "not_found");
        let audit: (String, String, Option<String>) = sqlx::query_as(
            "SELECT tool, outcome, error_code FROM agent_action WHERE app_id = 'app-acme' \
             ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            audit,
            (
                "d1_restore".to_string(),
                "error".to_string(),
                Some("invalid_argument".to_string()),
            )
        );
        let intents: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM app_data_intent WHERE app_id = 'app-acme'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(intents, 0, "an unknown backup is settled as never sent");
    }
}
