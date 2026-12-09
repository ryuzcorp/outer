//! The platform **data** cluster (stack spec §4.7, adapter map §9.5):
//! D1 reads/writes/raw queries, D1 snapshots (list/create/download/restore/
//! delete), R2 browsing/upload/delete, Durable Object inspection, all over
//! Noite's `/v2` project-data routes.
//!
//! The module owns no dispatch: MCP tools and console handlers call it only
//! for apps flagged `noite` (see [`backend`]) and keep their own plan guards
//! (frozen-storage refusal) and audit rows. A native app never reaches these
//! functions, so the local fleet/store is never touched as a hosted fallback.
//!
//! Scopes are minted per call through the shared [`NoitePlatform`] grant
//! cache: `project:data:read` for reads, `project:data:write` for every
//! mutation — including the raw `d1/query`, which Noite gates as a write
//! (Cello has no per-statement deadline, so there is no read-only raw path).
//! Labels name the action in Noite's audit trail (`console:data`, …).

use std::time::Duration;

use anyhow::anyhow;
use serde::{Deserialize, Serialize};

use super::{NoitePlatform, Platform, PlatformError, ProjectRef};

/// The scope every read route takes.
const READ: &[&str] = &["project:data:read"];
/// The scope every mutation takes (including raw queries; see module docs).
const WRITE: &[&str] = &["project:data:write"];

/// Audit labels (Noite's trace names the Outer surface that acted).
pub const LBL_CONSOLE_READ: &str = "console:data";
pub const LBL_CONSOLE_WRITE: &str = "console:data:write";
pub const LBL_MCP_QUERY: &str = "mcp:db_query";
pub const LBL_MCP_BACKUP: &str = "mcp:backup";
pub const LBL_MCP_RESTORE: &str = "mcp:restore";

/// One hosted backend for an app: the shared client and the project it
/// addresses. `None` (native app) means the caller keeps today's path.
pub type NoiteBackend = (NoitePlatform, ProjectRef);

/// The hosted backend for `app`, or `None` for a native app. A `noite` row
/// without a configured client is an internal error, never a native read.
pub fn backend(
    state: &crate::mcp::McpState,
    app: &crate::apps::App,
) -> Result<Option<NoiteBackend>, PlatformError> {
    let Some(project) = super::project_ref(app)? else {
        return Ok(None);
    };
    match &state.noite {
        Some(noite) => Ok(Some((noite.clone(), project))),
        None => Err(PlatformError::Internal(anyhow!(
            "app {} is flagged noite without a configured Noite client",
            app.slug
        ))),
    }
}

fn hosted_id(project: &ProjectRef) -> Result<&str, PlatformError> {
    project.noite_project_id.as_deref().ok_or_else(|| {
        PlatformError::Internal(anyhow!("native project {} has no hosted id", project.slug))
    })
}

fn encode(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn trim_transport(err: &reqwest::Error) -> String {
    err.to_string()
        .lines()
        .next()
        .unwrap_or("request failed")
        .to_string()
}

fn build_url(base: &str, path: &str, query: &[(&str, String)]) -> String {
    let mut url = format!("{base}{path}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(
            &query
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&"),
        );
    }
    url
}

async fn get(
    noite: &NoitePlatform,
    project: &ProjectRef,
    path: &str,
    query: &[(&str, String)],
    scopes: &[&str],
    label: &str,
) -> Result<reqwest::Response, PlatformError> {
    let grant = noite.mint_grant(project, scopes, label).await?;
    let url = build_url(noite.api_base(), path, query);
    let res = noite
        .http()
        .get(&url)
        .bearer_auth(&grant.bearer)
        .send()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    super::noite::check_ok(res).await
}

/// One action-specific `Idempotency-Key` for a mutating call (§4.2). Noite's
/// data routes do not persist dedupe receipts, so this is a trace/replay tag,
/// not a retry guarantee: callers must not re-send an unconfirmed mutation
/// expecting the server to collapse it.
fn idempotency_key(label: &str) -> String {
    let key = format!("{label}:{}", uuid::Uuid::new_v4());
    key.chars().take(128).collect()
}

async fn post_json<B: Serialize>(
    noite: &NoitePlatform,
    project: &ProjectRef,
    path: &str,
    body: &B,
    scopes: &[&str],
    label: &str,
) -> Result<reqwest::Response, PlatformError> {
    let grant = noite.mint_grant(project, scopes, label).await?;
    let url = build_url(noite.api_base(), path, &[]);
    let mut req = noite
        .http()
        .post(&url)
        .bearer_auth(&grant.bearer)
        .json(body);
    if scopes.contains(&"project:data:write") {
        req = req.header("idempotency-key", idempotency_key(label));
    }
    let res = req
        .send()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    super::noite::check_ok(res).await
}

async fn post_empty(
    noite: &NoitePlatform,
    project: &ProjectRef,
    path: &str,
    scopes: &[&str],
    label: &str,
) -> Result<reqwest::Response, PlatformError> {
    let grant = noite.mint_grant(project, scopes, label).await?;
    let url = build_url(noite.api_base(), path, &[]);
    let mut req = noite.http().post(&url).bearer_auth(&grant.bearer);
    if scopes.contains(&"project:data:write") {
        req = req.header("idempotency-key", idempotency_key(label));
    }
    let res = req
        .send()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    super::noite::check_ok(res).await
}

#[allow(clippy::too_many_arguments)]
async fn put_bytes(
    noite: &NoitePlatform,
    project: &ProjectRef,
    path: &str,
    query: &[(&str, String)],
    bytes: Vec<u8>,
    content_type: Option<&str>,
    scopes: &[&str],
    label: &str,
) -> Result<reqwest::Response, PlatformError> {
    let grant = noite.mint_grant(project, scopes, label).await?;
    let url = build_url(noite.api_base(), path, query);
    let mut req = noite
        .http()
        .put(&url)
        .bearer_auth(&grant.bearer)
        // Uploads stream up to Noite's 100 MiB cap on a 160 s budget; the
        // shared client's 30 s would cut a legitimate transfer.
        .timeout(Duration::from_secs(180))
        .body(bytes);
    if scopes.contains(&"project:data:write") {
        req = req.header("idempotency-key", idempotency_key(label));
    }
    if let Some(ct) = content_type {
        req = req.header(reqwest::header::CONTENT_TYPE, ct);
    }
    let res = req
        .send()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    super::noite::check_ok(res).await
}

async fn get_bytes(
    noite: &NoitePlatform,
    project: &ProjectRef,
    path: &str,
    query: &[(&str, String)],
    scopes: &[&str],
    label: &str,
) -> Result<(Option<String>, Vec<u8>), PlatformError> {
    let grant = noite.mint_grant(project, scopes, label).await?;
    let url = build_url(noite.api_base(), path, query);
    let res = noite
        .http()
        .get(&url)
        .bearer_auth(&grant.bearer)
        // Downloads stream up to Noite's 64 MiB+ budget; see put_bytes.
        .timeout(Duration::from_secs(180))
        .send()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    let res = super::noite::check_ok(res).await?;
    let content_type = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = res
        .bytes()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?
        .to_vec();
    Ok((content_type, bytes))
}

async fn decode<T: serde::de::DeserializeOwned>(
    res: reqwest::Response,
) -> Result<T, PlatformError> {
    let bytes = res
        .bytes()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    serde_json::from_slice(&bytes)
        .map_err(|err| PlatformError::Transport(format!("decoding noite response: {err}")))
}

// ---------------------------------------------------------------------------
// Neutral shapes (console and MCP map these; the module never depends on
// the HTTP layer)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D1Table {
    pub name: String,
    pub row_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D1Column {
    pub name: String,
    pub col_type: String,
    pub not_null: bool,
    pub default_value: Option<String>,
    pub pk: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D1ForeignKey {
    pub from: String,
    pub table: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D1Index {
    pub name: String,
    pub unique: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D1TableSchema {
    pub table: String,
    pub columns: Vec<D1Column>,
    pub foreign_keys: Vec<D1ForeignKey>,
    pub indexes: Vec<D1Index>,
    pub sql: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct D1Page {
    pub table: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
}

/// One raw statement's capped page: columns in first-seen order, rows in
/// that order, `truncated` when a row/byte cap cut the tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPage {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
}

/// One stored D1 dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub id: String,
    pub database: String,
    pub note: String,
    pub created_at: String,
    pub size_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotDownload {
    pub snapshot: Snapshot,
    pub download_url: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub restored: Snapshot,
    pub pre_restore: Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2Bucket {
    pub binding: String,
    pub bucket: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2Folder {
    pub name: String,
    pub prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2Object {
    pub key: String,
    pub name: String,
    pub size: i64,
    pub last_modified: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2Listing {
    pub bucket: String,
    pub prefix: String,
    pub folders: Vec<R2Folder>,
    pub objects: Vec<R2Object>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct R2File {
    pub key: String,
    pub size: i64,
    pub truncated: bool,
    pub content_type: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoInstance {
    pub id: String,
    pub scope: String,
    pub preview: Option<String>,
}

// ---------------------------------------------------------------------------
// Wire shapes (noite `v2.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1Databases {
    databases: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1Tables {
    database_id: String,
    tables: Vec<D1TableWire>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1TableWire {
    name: String,
    row_count: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1SchemaWire {
    table: String,
    columns: Vec<D1ColumnWire>,
    foreign_keys: Vec<D1ForeignKeyWire>,
    indexes: Vec<D1IndexWire>,
    sql: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1ColumnWire {
    name: String,
    #[serde(rename = "type")]
    col_type: String,
    not_null: bool,
    default_value: Option<String>,
    pk: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1ForeignKeyWire {
    from: String,
    table: String,
    to: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1IndexWire {
    name: String,
    unique: bool,
    columns: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct D1RowsWire {
    table: String,
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    total: i64,
    page: i64,
    page_size: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawQueryWire {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotWire {
    id: String,
    database: String,
    note: String,
    created_at: String,
    size_bytes: i64,
}

impl From<SnapshotWire> for Snapshot {
    fn from(w: SnapshotWire) -> Self {
        Self {
            id: w.id,
            database: w.database,
            note: w.note,
            created_at: w.created_at,
            size_bytes: w.size_bytes,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotPageWire {
    snapshots: Vec<SnapshotWire>,
    /// One page is fetched per call (retention keeps the live set small);
    /// the cursor is decoded only so an unexpected shape never fails.
    #[allow(dead_code)]
    next_cursor: Option<String>,
}

impl SnapshotPageWire {
    fn snapshot_rows(self) -> Vec<Snapshot> {
        self.snapshots.into_iter().map(Snapshot::from).collect()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotDownloadWire {
    #[serde(flatten)]
    snapshot: SnapshotWire,
    download_url: String,
    expires_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoreWire {
    restored: SnapshotWire,
    pre_restore: SnapshotWire,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CreateSnapshot<'a> {
    note: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct R2BucketsWire {
    buckets: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct R2PreviewWire {
    bucket: String,
    prefix: String,
    folders: Vec<R2FolderWire>,
    objects: Vec<R2ObjectWire>,
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct R2FolderWire {
    name: String,
    prefix: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct R2ObjectWire {
    key: String,
    name: String,
    size: i64,
    last_modified: String,
    content_type: Option<String>,
    etag: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct R2FileWire {
    key: String,
    size: i64,
    truncated: bool,
    content_type: Option<String>,
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UploadWire {
    #[allow(dead_code)]
    ok: bool,
    #[allow(dead_code)]
    key: String,
    bytes: u64,
}

#[derive(Debug, Deserialize)]
struct MutationWire {
    #[allow(dead_code)]
    ok: bool,
    deleted: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DoClassesWire {
    classes: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DoInspectWire {
    #[allow(dead_code)]
    class_name: String,
    instances: Vec<DoInstanceWire>,
    #[allow(dead_code)]
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DoInstanceWire {
    id: String,
    scope: String,
    preview: Option<String>,
}

// ---------------------------------------------------------------------------
// D1
// ---------------------------------------------------------------------------

pub async fn d1_databases(
    noite: &NoitePlatform,
    project: &ProjectRef,
    label: &str,
) -> Result<Vec<String>, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/d1");
    let res = get(noite, project, &path, &[], READ, label).await?;
    Ok(decode::<D1Databases>(res).await?.databases)
}

pub async fn d1_tables(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    label: &str,
) -> Result<(String, Vec<D1Table>), PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/d1/{}/tables", encode(database));
    let res = get(noite, project, &path, &[], READ, label).await?;
    let wire: D1Tables = decode(res).await?;
    Ok((
        wire.database_id,
        wire.tables
            .into_iter()
            .map(|t| D1Table {
                name: t.name,
                row_count: t.row_count,
            })
            .collect(),
    ))
}

pub async fn d1_schema(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    table: &str,
    label: &str,
) -> Result<D1TableSchema, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!(
        "/v2/projects/{id}/data/d1/{}/tables/{}/schema",
        encode(database),
        encode(table)
    );
    let res = get(noite, project, &path, &[], READ, label).await?;
    let wire: D1SchemaWire = decode(res).await?;
    Ok(D1TableSchema {
        table: wire.table,
        columns: wire
            .columns
            .into_iter()
            .map(|c| D1Column {
                name: c.name,
                col_type: c.col_type,
                not_null: c.not_null,
                default_value: c.default_value,
                pk: c.pk,
            })
            .collect(),
        foreign_keys: wire
            .foreign_keys
            .into_iter()
            .map(|f| D1ForeignKey {
                from: f.from,
                table: f.table,
                to: f.to,
            })
            .collect(),
        indexes: wire
            .indexes
            .into_iter()
            .map(|i| D1Index {
                name: i.name,
                unique: i.unique,
                columns: i.columns,
            })
            .collect(),
        sql: wire.sql,
    })
}

/// The console's row body, forwarded as-is: Noite's `D1RowsBody` carries the
/// same snake_case `page`, `page_size`, `sort`, `filters`, `search`.
#[derive(Debug, Serialize)]
pub struct D1RowsQuery {
    pub page: i64,
    pub page_size: i64,
    pub sort: Option<D1SortQuery>,
    pub filters: Vec<D1FilterQuery>,
    pub search: String,
}

#[derive(Debug, Serialize)]
pub struct D1SortQuery {
    pub column: String,
    pub desc: bool,
}

#[derive(Debug, Serialize)]
pub struct D1FilterQuery {
    pub column: String,
    pub op: String,
    pub value: String,
}

pub async fn d1_rows(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    table: &str,
    body: &D1RowsQuery,
    label: &str,
) -> Result<D1Page, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!(
        "/v2/projects/{id}/data/d1/{}/tables/{}/rows",
        encode(database),
        encode(table)
    );
    let res = post_json(noite, project, &path, body, READ, label).await?;
    let wire: D1RowsWire = decode(res).await?;
    Ok(D1Page {
        table: wire.table,
        columns: wire.columns,
        rows: wire.rows,
        total: wire.total,
        page: wire.page,
        page_size: wire.page_size,
    })
}

#[derive(Debug, Serialize)]
pub struct D1WriteBody {
    pub op: String,
    pub table: String,
    #[serde(skip_serializing_if = "serde_json::Map::is_empty", default)]
    pub key: serde_json::Map<String, serde_json::Value>,
    #[serde(skip_serializing_if = "serde_json::Map::is_empty", default)]
    pub values: serde_json::Map<String, serde_json::Value>,
}

pub async fn d1_write(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    body: &D1WriteBody,
    label: &str,
) -> Result<(), PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/d1/{}/write", encode(database));
    let res = post_json(noite, project, &path, body, WRITE, label).await?;
    let _: MutationWire = decode(res).await?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct D1DeleteRowsBody {
    pub table: String,
    pub keys: Vec<serde_json::Map<String, serde_json::Value>>,
}

pub async fn d1_delete_rows(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    body: &D1DeleteRowsBody,
    label: &str,
) -> Result<u64, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/d1/{}/delete-rows", encode(database));
    let res = post_json(noite, project, &path, body, WRITE, label).await?;
    Ok(decode::<MutationWire>(res).await?.deleted)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RawQueryBody<'a> {
    sql: &'a str,
    max_rows: u64,
}

/// One raw statement. Noite needs `project:data:write` for this route (see
/// the module docs); the caller's read-only gate already ran Outer-side.
pub async fn d1_query(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    sql: &str,
    max_rows: u64,
    label: &str,
) -> Result<QueryPage, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/d1/{}/query", encode(database));
    let res = post_json(
        noite,
        project,
        &path,
        &RawQueryBody { sql, max_rows },
        WRITE,
        label,
    )
    .await?;
    let wire: RawQueryWire = decode(res).await?;
    Ok(QueryPage {
        columns: wire.columns,
        rows: wire.rows,
        truncated: wire.truncated,
    })
}

// ---------------------------------------------------------------------------
// D1 snapshots
// ---------------------------------------------------------------------------

fn snapshot_path(project: &ProjectRef, database: &str) -> Result<String, PlatformError> {
    Ok(format!(
        "/v2/projects/{}/data/d1/{}/snapshots",
        hosted_id(project)?,
        encode(database)
    ))
}

pub async fn snapshot_list(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    label: &str,
) -> Result<Vec<Snapshot>, PlatformError> {
    let path = snapshot_path(project, database)?;
    // One page is enough for the console list and the MCP tool: Noite's
    // retention (`backupsKeep`, default 7) keeps the live set far below 100.
    let res = get(
        noite,
        project,
        &path,
        &[("limit", "100".to_string())],
        READ,
        label,
    )
    .await?;
    let page: SnapshotPageWire = decode(res).await?;
    Ok(page.snapshot_rows())
}

pub async fn snapshot_create(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    note: Option<&str>,
    label: &str,
) -> Result<Snapshot, PlatformError> {
    let path = snapshot_path(project, database)?;
    let res = post_json(
        noite,
        project,
        &path,
        &CreateSnapshot { note },
        WRITE,
        label,
    )
    .await?;
    Ok(decode::<SnapshotWire>(res).await?.into())
}

pub async fn snapshot_download(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    snapshot_id: &str,
    label: &str,
) -> Result<SnapshotDownload, PlatformError> {
    let path = format!(
        "{}/{}",
        snapshot_path(project, database)?,
        encode(snapshot_id)
    );
    let res = get(noite, project, &path, &[], READ, label).await?;
    let wire: SnapshotDownloadWire = decode(res).await?;
    Ok(SnapshotDownload {
        snapshot: wire.snapshot.into(),
        download_url: wire.download_url,
        expires_at: wire.expires_at,
    })
}

/// Fetch a snapshot's `.sql` bytes from its one-hour presigned URL. The
/// presigned request carries no bearer (the signature is the credential).
pub async fn snapshot_bytes(
    noite: &NoitePlatform,
    download: &SnapshotDownload,
) -> Result<Vec<u8>, PlatformError> {
    let res = noite
        .http()
        .get(&download.download_url)
        .timeout(Duration::from_secs(180))
        .send()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    let res = super::noite::check_ok(res).await?;
    Ok(res
        .bytes()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?
        .to_vec())
}

pub async fn snapshot_restore(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    snapshot_id: &str,
    label: &str,
) -> Result<RestoreOutcome, PlatformError> {
    let path = format!(
        "{}/{}/restore",
        snapshot_path(project, database)?,
        encode(snapshot_id)
    );
    let res = post_empty(noite, project, &path, WRITE, label).await?;
    let wire: RestoreWire = decode(res).await?;
    Ok(RestoreOutcome {
        restored: wire.restored.into(),
        pre_restore: wire.pre_restore.into(),
    })
}

pub async fn snapshot_delete(
    noite: &NoitePlatform,
    project: &ProjectRef,
    database: &str,
    snapshot_id: &str,
    label: &str,
) -> Result<(), PlatformError> {
    let path = format!(
        "{}/{}",
        snapshot_path(project, database)?,
        encode(snapshot_id)
    );
    let grant = noite.mint_grant(project, WRITE, label).await?;
    let url = build_url(noite.api_base(), &path, &[]);
    let res = noite
        .http()
        .delete(&url)
        .bearer_auth(&grant.bearer)
        .header("idempotency-key", idempotency_key(label))
        .send()
        .await
        .map_err(|err| PlatformError::Transport(trim_transport(&err)))?;
    super::noite::check_ok(res).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// R2
// ---------------------------------------------------------------------------

pub async fn r2_buckets(
    noite: &NoitePlatform,
    project: &ProjectRef,
    label: &str,
) -> Result<Vec<R2Bucket>, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/r2");
    let res = get(noite, project, &path, &[], READ, label).await?;
    // Noite lists bucket names only (the deployed config's bucket_name); the
    // console's `binding` column has no separate source, so the name serves
    // both, exactly as Noite's DO listing names classes as their binding.
    Ok(decode::<R2BucketsWire>(res)
        .await?
        .buckets
        .into_iter()
        .map(|name| R2Bucket {
            binding: name.clone(),
            bucket: name,
        })
        .collect())
}

pub async fn r2_list(
    noite: &NoitePlatform,
    project: &ProjectRef,
    bucket: &str,
    prefix: Option<&str>,
    cursor: Option<&str>,
    label: &str,
) -> Result<R2Listing, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/r2/{}", encode(bucket));
    let mut query = Vec::new();
    if let Some(prefix) = prefix {
        query.push(("prefix", encode(prefix)));
    }
    if let Some(cursor) = cursor {
        query.push(("cursor", encode(cursor)));
    }
    let res = get(noite, project, &path, &query, READ, label).await?;
    let wire: R2PreviewWire = decode(res).await?;
    Ok(R2Listing {
        bucket: wire.bucket,
        prefix: wire.prefix,
        folders: wire
            .folders
            .into_iter()
            .map(|f| R2Folder {
                name: f.name,
                prefix: f.prefix,
            })
            .collect(),
        objects: wire
            .objects
            .into_iter()
            .map(|o| R2Object {
                key: o.key,
                name: o.name,
                size: o.size,
                last_modified: o.last_modified,
                content_type: o.content_type,
                etag: o.etag,
            })
            .collect(),
        next_cursor: wire.next_cursor,
    })
}

fn object_path(project: &ProjectRef, bucket: &str) -> Result<String, PlatformError> {
    Ok(format!(
        "/v2/projects/{}/data/r2/{}/object",
        hosted_id(project)?,
        encode(bucket)
    ))
}

pub async fn r2_file(
    noite: &NoitePlatform,
    project: &ProjectRef,
    bucket: &str,
    key: &str,
    label: &str,
) -> Result<R2File, PlatformError> {
    let path = object_path(project, bucket)?;
    let res = get(noite, project, &path, &[("key", encode(key))], READ, label).await?;
    let wire: R2FileWire = decode(res).await?;
    Ok(R2File {
        key: wire.key,
        size: wire.size,
        truncated: wire.truncated,
        content_type: wire.content_type,
        text: wire.text,
    })
}

pub async fn r2_raw(
    noite: &NoitePlatform,
    project: &ProjectRef,
    bucket: &str,
    key: &str,
    label: &str,
) -> Result<(Option<String>, Vec<u8>), PlatformError> {
    let path = format!("{}/raw", object_path(project, bucket)?);
    get_bytes(noite, project, &path, &[("key", encode(key))], READ, label).await
}

pub async fn r2_upload(
    noite: &NoitePlatform,
    project: &ProjectRef,
    bucket: &str,
    key: &str,
    content_type: Option<&str>,
    bytes: Vec<u8>,
    label: &str,
) -> Result<u64, PlatformError> {
    let path = object_path(project, bucket)?;
    let res = put_bytes(
        noite,
        project,
        &path,
        &[("key", encode(key))],
        bytes,
        content_type,
        WRITE,
        label,
    )
    .await?;
    Ok(decode::<UploadWire>(res).await?.bytes)
}

pub async fn r2_delete(
    noite: &NoitePlatform,
    project: &ProjectRef,
    bucket: &str,
    keys: &[String],
    label: &str,
) -> Result<u64, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/r2/{}/delete", encode(bucket));
    let body = serde_json::json!({ "keys": keys });
    let res = post_json(noite, project, &path, &body, WRITE, label).await?;
    Ok(decode::<MutationWire>(res).await?.deleted)
}

// ---------------------------------------------------------------------------
// Durable Objects (read-only inspection)
// ---------------------------------------------------------------------------

pub async fn do_classes(
    noite: &NoitePlatform,
    project: &ProjectRef,
    label: &str,
) -> Result<Vec<String>, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/do");
    let res = get(noite, project, &path, &[], READ, label).await?;
    Ok(decode::<DoClassesWire>(res).await?.classes)
}

pub async fn do_instances(
    noite: &NoitePlatform,
    project: &ProjectRef,
    class: &str,
    label: &str,
) -> Result<Vec<DoInstance>, PlatformError> {
    let id = hosted_id(project)?;
    let path = format!("/v2/projects/{id}/data/do/{}", encode(class));
    let res = get(noite, project, &path, &[], READ, label).await?;
    let wire: DoInspectWire = decode(res).await?;
    Ok(wire
        .instances
        .into_iter()
        .map(|i| DoInstance {
            id: i.id,
            scope: i.scope,
            preview: i.preview,
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

/// Platform refusal as an MCP tool error, matching the native code set.
pub fn tool_err(err: PlatformError) -> crate::mcp::error::ToolError {
    use crate::mcp::error::ToolError;
    match err {
        PlatformError::Api { status, message } => match status {
            404 => ToolError::not_found(message),
            400 | 422 => ToolError::invalid_argument(message),
            403 => ToolError::forbidden(message),
            429 => ToolError::rate_limited(message, 60),
            _ => {
                tracing::warn!(status, message = %message, "noite data route failed");
                ToolError::internal("the platform refused the request; try again in a minute")
            }
        },
        other => crate::mcp::tools::internal(anyhow!(other.to_string())),
    }
}

/// A mutating call's failure. A transport error means the server may have
/// applied the change after the response was lost; report that uncertainty
/// instead of inviting a blind retry (Noite does not dedupe these receipts).
pub fn tool_err_mutation(err: PlatformError) -> crate::mcp::error::ToolError {
    match err {
        PlatformError::Transport(_) => crate::mcp::error::ToolError::internal(
            "the platform did not confirm the write; it may have been applied — check the data before retrying",
        ),
        other => tool_err(other),
    }
}

/// See [`tool_err_mutation`] for the console/anyhow path.
pub fn anyhow_mutation(err: PlatformError) -> anyhow::Error {
    match err {
        PlatformError::Transport(_) => anyhow!(
            "the platform did not confirm the write; it may have been applied — check the data before retrying"
        ),
        other => anyhow!(other.to_string()),
    }
}

/// Platform refusal as a console D1 error, so handlers keep `d1_response`
/// and their audit rows untouched. `binding`/`table` name the addressed row
/// when the caller has one, so a 404 renders the native not-found shape.
pub fn d1_err(
    err: PlatformError,
    binding: Option<&str>,
    table: Option<&str>,
) -> crate::http::console_data::d1::D1Error {
    use crate::http::console_data::d1::D1Error;
    match &err {
        PlatformError::Api { status: 404, .. } => {
            if let Some(table) = table {
                D1Error::UnknownTable(table.to_string())
            } else if let Some(binding) = binding {
                D1Error::UnknownDatabase(binding.to_string())
            } else {
                D1Error::Unavailable(anyhow!(err.to_string()))
            }
        }
        PlatformError::Api {
            status: 400 | 422,
            message,
        } => D1Error::BadQuery(message.clone()),
        _ => D1Error::Unavailable(anyhow!(err.to_string())),
    }
}

/// A mutating console call's failure: transport becomes the uncertain-result
/// message, everything else maps like [`d1_err`].
pub fn d1_err_mutation(
    err: PlatformError,
    binding: Option<&str>,
    table: Option<&str>,
) -> crate::http::console_data::d1::D1Error {
    match &err {
        PlatformError::Transport(_) => {
            crate::http::console_data::d1::D1Error::Unavailable(anyhow_mutation(err))
        }
        _ => d1_err(err, binding, table),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_encode_segments_and_keys() {
        assert_eq!(encode("a b/c"), "a%20b%2Fc");
        let project = ProjectRef {
            app_id: "app".into(),
            slug: "s".into(),
            noite_project_id: Some("p1".into()),
        };
        assert_eq!(
            snapshot_path(&project, "DB").unwrap(),
            "/v2/projects/p1/data/d1/DB/snapshots"
        );
    }

    #[test]
    fn snapshot_wire_maps_every_field() {
        let wire: SnapshotWire = serde_json::from_value(serde_json::json!({
            "id": "s1",
            "database": "DB",
            "note": "n",
            "createdAt": "2026-12-09T00:00:00Z",
            "sizeBytes": 42
        }))
        .unwrap();
        let snap: Snapshot = wire.into();
        assert_eq!(snap.created_at, "2026-12-09T00:00:00Z");
        assert_eq!(snap.size_bytes, 42);
    }

    #[test]
    fn raw_query_wire_keeps_column_order_and_nulls() {
        let wire: RawQueryWire = serde_json::from_value(serde_json::json!({
            "columns": ["a", "b"],
            "rows": [["x", null]],
            "truncated": true
        }))
        .unwrap();
        assert_eq!(wire.columns, vec!["a", "b"]);
        assert_eq!(wire.rows, vec![vec![Some("x".into()), None]]);
        assert!(wire.truncated);
    }

    #[test]
    fn idempotency_keys_are_action_labeled_unique_and_bounded() {
        let a = idempotency_key("console:data:write");
        let b = idempotency_key("console:data:write");
        assert_ne!(a, b, "each action must carry its own key");
        assert!(
            a.starts_with("console:data:write:"),
            "label prefixes the key"
        );
        assert!(a.len() <= 128);
    }

    #[test]
    fn transport_failures_report_an_uncertain_mutation() {
        let err = PlatformError::Transport("connection reset".into());
        let tool = tool_err_mutation(err);
        assert!(tool.message.contains("did not confirm the write"));
        let console = d1_err_mutation(PlatformError::Transport("reset".into()), None, None);
        assert!(format!("{console:?}").contains("Unavailable"));
    }

    #[test]
    fn a_server_refusal_still_maps_to_its_code() {
        let err = PlatformError::Api {
            status: 404,
            message: "gone".into(),
        };
        assert!(tool_err_mutation(err).message.contains("gone"));
    }

    #[test]
    fn write_bodies_omit_empty_key_and_values() {
        let body = D1WriteBody {
            op: "insert".to_string(),
            table: "t".to_string(),
            key: serde_json::Map::new(),
            values: serde_json::Map::from_iter([(
                "note".to_string(),
                serde_json::Value::String("x".to_string()),
            )]),
        };
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value.get("op"), Some(&serde_json::json!("insert")));
        assert!(value.get("key").is_none(), "empty key must be omitted");
        assert_eq!(value["values"], serde_json::json!({"note": "x"}));
    }

    #[test]
    fn snapshot_download_flattens_the_view() {
        let wire: SnapshotDownloadWire = serde_json::from_value(serde_json::json!({
            "id": "s1",
            "database": "demo",
            "note": "n",
            "createdAt": "2026-12-09T00:00:00Z",
            "sizeBytes": 7,
            "downloadUrl": "http://example/dump.sql",
            "expiresAt": "2026-12-09T01:00:00Z"
        }))
        .unwrap();
        assert_eq!(wire.snapshot.id, "s1");
        assert_eq!(wire.download_url, "http://example/dump.sql");
    }

    #[test]
    fn d1_error_mapping_uses_the_addressed_row() {
        let not_found = || PlatformError::Api {
            status: 404,
            message: "gone".into(),
        };
        assert!(matches!(
            d1_err(not_found(), Some("DB"), None),
            crate::http::console_data::d1::D1Error::UnknownDatabase(b) if b == "DB"
        ));
        assert!(matches!(
            d1_err(not_found(), Some("DB"), Some("t")),
            crate::http::console_data::d1::D1Error::UnknownTable(t) if t == "t"
        ));
        assert!(matches!(
            d1_err(
                PlatformError::Api {
                    status: 400,
                    message: "bad".into()
                },
                None,
                None
            ),
            crate::http::console_data::d1::D1Error::BadQuery(m) if m == "bad"
        ));
    }
}
