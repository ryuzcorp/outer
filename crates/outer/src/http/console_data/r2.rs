//! Console R2 object browser backend.
//!
//! Ported from Noite `apps/runner/src/host/storage/r2.rs` @ 58a977a
//! (Apache-2.0): the `r2_encode`/`r2_decode` key form, the key/header
//! validators, and the read/write split are verbatim. Adapted to Outer:
//! reads use Outer's [`crate::store::s3::S3Backend`] with per-request scoped
//! credentials (`fleets/{slug}/`), writes and deletes shell out to `cello r2
//! put` / `cello r2 delete` with the same scoped env the deploy pipeline
//! uses, and the bucket allowlist comes from the app's declared
//! `r2_buckets` instead of the runner's app registry.
//!
//! Reads work on a sleeping fleet (S3 + bucket-direct cello calls need no
//! running node). Every write is audited (`r2_put`, `r2_delete`) and every
//! native write passes one admission choke point: a durable
//! [`crate::apps::data_intent`] row is armed before the `cello r2` child
//! starts, so a fenced app is refused and an unsettled remote write blocks a
//! later export certification. After preparation and a bounded-permit
//! handoff, a detached task owns the durable arm, the spool or delete argv,
//! the child deadline, the intent and its audit/measurement effects, so an
//! HTTP disconnect cannot interrupt the SQLx admission, cancel a running
//! write, or abandon its cleanup. Hosted apps keep their Noite path uncoupled.

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::Router;
use serde::{Deserialize, Serialize};

use super::console_app;
use crate::apps::migration::WriteDenied;
use crate::platform::data as pdata;

/// R2's own key bound (1..=1024 bytes).
const R2_MAX_KEY_BYTES: usize = 1024;
/// Largest upload the browser may send (spooled, never buffered twice).
const R2_UPLOAD_CAP: usize = 67_108_864;

/// Content types a browser renders as a document: served inline like the
/// rest, but under a sandbox, so a direct visit to the raw URL cannot run
/// the script an uploaded object might carry.
const SANDBOXED_R2_TYPES: &[&str] = &[
    "application/xhtml+xml",
    "application/xml",
    "image/svg+xml",
    "text/html",
    "text/xml",
];

pub fn routes() -> Router<super::AppState> {
    Router::new()
        .route("/api/console/apps/{slug}/data/r2/buckets", get(api_buckets))
        .route("/api/console/apps/{slug}/data/r2/list", get(api_list))
        .route("/api/console/apps/{slug}/data/r2/file", get(api_file))
        .route("/api/console/apps/{slug}/data/r2/raw", get(api_raw))
        .route("/api/console/apps/{slug}/data/r2/object", put(api_put))
        .route("/api/console/apps/{slug}/data/r2/delete", post(api_delete))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct R2Bucket {
    pub binding: String,
    pub bucket: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct R2Folder {
    pub name: String,
    pub prefix: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct R2Object {
    pub key: String,
    pub name: String,
    pub size: i64,
    pub last_modified: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
}

fn hex_digit(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        _ => (b'A' + value - 10) as char,
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `true` for a byte cello escapes when it stores a key.
fn r2_escapable(byte: u8) -> bool {
    if byte < 0x20 || byte == 0x7F || byte >= 0x80 {
        return true;
    }
    matches!(
        byte,
        b'%' | b'\\'
            | b'{'
            | b'}'
            | b'^'
            | b'`'
            | b'['
            | b']'
            | b'"'
            | b'<'
            | b'>'
            | b'~'
            | b'#'
            | b'|'
            | b'*'
            | b'?'
    )
}

/// The stored form of an R2 key: every escapable byte as `%XX`, an empty
/// segment as `%` (the docs' `photos/` → `r2/<bucket>/photos/%`).
pub fn r2_encode(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for (index, segment) in key.split('/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        if segment.is_empty() {
            out.push('%');
            continue;
        }
        for byte in segment.bytes() {
            if r2_escapable(byte) {
                out.push('%');
                out.push(hex_digit(byte >> 4));
                out.push(hex_digit(byte & 0x0F));
            } else {
                out.push(byte as char);
            }
        }
    }
    out
}

/// The stored form of a *folder prefix* for a listing. Unlike a key, its
/// trailing `/` is the parent separator, not an empty segment: `dir/` lists
/// `…/dir/`, while the key `dir/` would be stored as `…/dir/%`.
pub fn r2_encode_prefix(prefix: &str) -> String {
    if prefix.is_empty() {
        return String::new();
    }
    let trimmed = prefix.strip_suffix('/').unwrap_or(prefix);
    format!("{}/", r2_encode(trimmed))
}

/// One stored segment back to its key bytes. A lone `%` is the empty
/// segment cello wrote; a malformed escape (a key another tool wrote) is
/// kept literally rather than failing the whole page.
fn r2_decode_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The key a stored key names (the inverse of `r2_encode`).
pub fn r2_decode(stored: &str) -> String {
    let mut out = String::with_capacity(stored.len());
    for (index, segment) in stored.split('/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        if segment == "%" {
            continue;
        }
        out.push_str(&r2_decode_segment(segment));
    }
    out
}

/// A key the browser may write or delete: 1..=1024 bytes, no absolute path
/// and no `..` segment, no control character, and never starting with `-`.
/// A trailing `/` is legal — it is the folder marker. Keys travel
/// positionally to `cello r2 put` / `cello r2 delete`, and Cello
/// honors no `--` separator, so the leading-dash rule closes option
/// injection there.
pub fn r2_key_ok(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= R2_MAX_KEY_BYTES
        && !key.starts_with('/')
        && !key.starts_with('-')
        && !key.split('/').any(|segment| segment == "..")
        && !key.chars().any(char::is_control)
}

/// A folder prefix a listing may name: `""` (the bucket root) or a key that
/// passes `r2_key_ok` after its trailing `/` is normalized on.
pub fn r2_prefix_ok(prefix: &str) -> bool {
    prefix.is_empty() || r2_key_ok(prefix)
}

/// A content type (or any header value) that is safe to place in a command
/// argument and a response header.
pub fn r2_header_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value.bytes().all(|byte| (0x20..0x7F).contains(&byte))
}

/// Parse `r2_buckets` from the built wrangler config. Entries need a string
/// `binding` and `bucket_name`; both come from the app's own config, but
/// both are validated here before anything is listed through or passed to
/// cello — a `bucket_name` starting with `-` would otherwise parse as a
/// cello option.
pub fn r2_buckets(value: &serde_json::Value) -> anyhow::Result<Vec<R2Bucket>> {
    let Some(list) = value.get("r2_buckets") else {
        return Ok(Vec::new());
    };
    let list = list
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("r2_buckets must be an array, got {list}"))?;
    list.iter()
        .enumerate()
        .map(|(i, entry)| {
            let obj = entry
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("r2_buckets[{i}] must be an object"))?;
            let binding = obj
                .get("binding")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("r2_buckets[{i}] needs a string binding"))?;
            let bucket = obj
                .get("bucket_name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("r2_buckets[{i}] needs a string bucket_name"))?;
            validate_binding(binding).map_err(|e| anyhow::anyhow!("r2_buckets[{i}]: {e:#}"))?;
            validate_bucket_name(bucket).map_err(|e| anyhow::anyhow!("r2_buckets[{i}]: {e:#}"))?;
            Ok(R2Bucket {
                binding: binding.to_string(),
                bucket: bucket.to_string(),
            })
        })
        .collect()
}

/// A binding is passed nowhere, but it names the entry in the UI: JS
/// identifier shape, bounded.
pub(crate) fn validate_binding(binding: &str) -> anyhow::Result<()> {
    if binding.is_empty() || binding.len() > 64 {
        anyhow::bail!("binding must be 1..=64 characters");
    }
    if !binding
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        anyhow::bail!("binding {binding:?} must be letters, digits or `_`");
    }
    Ok(())
}

/// An R2 bucket name is passed positionally to `cello r2`, so it must never
/// parse as an option: lowercase letters, digits, dots and hyphens,
/// 1–63 characters, never starting with `-`.
pub(crate) fn validate_bucket_name(bucket: &str) -> anyhow::Result<()> {
    if bucket.is_empty() || bucket.len() > 63 {
        anyhow::bail!("bucket_name must be 1..=63 characters");
    }
    if bucket.starts_with('-') || bucket.starts_with('.') {
        anyhow::bail!("bucket_name {bucket:?} must not start with `-` or `.`");
    }
    if !bucket
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    {
        anyhow::bail!("bucket_name {bucket:?} must be lowercase letters, digits, `-` or `.`");
    }
    Ok(())
}

/// The S3 prefix one bucket lives under: `fleets/{slug}/r2/{bucket}/`.
/// Every object key is built by appending the encoded key to this, so a key
/// can never escape the bucket.
pub fn data_prefix(slug: &str, bucket: &str) -> String {
    format!("fleets/{slug}/r2/{bucket}/")
}

/// The full S3 key for a browser key: validated, encoded, and confined under
/// [`data_prefix`]. The single choke point for prefix confinement.
pub fn object_key(slug: &str, bucket: &R2Bucket, key: &str) -> anyhow::Result<String> {
    if !r2_key_ok(key) {
        anyhow::bail!("invalid key");
    }
    Ok(format!(
        "{}{}",
        data_prefix(slug, &bucket.bucket),
        r2_encode(key)
    ))
}

/// Look up the declared bucket behind a request bucket name. Anything not
/// declared is refused before a credential or cello ever sees it.
pub fn find_bucket<'a>(buckets: &'a [R2Bucket], name: &str) -> anyhow::Result<&'a R2Bucket> {
    buckets
        .iter()
        .find(|b| b.bucket == name)
        .ok_or_else(|| anyhow::anyhow!("unknown R2 bucket {name:?}"))
}

/// The exact argv for `cello r2 put`, built pure so tests pin it: key and
/// bucket travel positionally (both pre-validated, never starting with
/// `-`), and `--bucket` carries the fleet bucket URL.
pub fn cello_put_argv(
    bucket_url: &str,
    endpoint: &str,
    region: &str,
    bucket: &str,
    key: &str,
    spool: &str,
    content_type: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "r2".to_string(),
        "put".to_string(),
        bucket.to_string(),
        key.to_string(),
        "--path".to_string(),
        spool.to_string(),
    ];
    if let Some(ct) = content_type {
        args.push("--content-type".to_string());
        args.push(ct.to_string());
    }
    args.extend([
        "--bucket".to_string(),
        bucket_url.to_string(),
        "--endpoint".to_string(),
        endpoint.to_string(),
        "--region".to_string(),
        region.to_string(),
    ]);
    args
}

/// The exact argv for `cello r2 delete`, built pure so tests pin it.
pub fn cello_delete_argv(
    bucket_url: &str,
    endpoint: &str,
    region: &str,
    bucket: &str,
    keys: &[String],
) -> Vec<String> {
    let mut args = vec!["r2".to_string(), "delete".to_string(), bucket.to_string()];
    args.extend(keys.iter().cloned());
    args.extend([
        "--bucket".to_string(),
        bucket_url.to_string(),
        "--endpoint".to_string(),
        endpoint.to_string(),
        "--region".to_string(),
        region.to_string(),
    ]);
    args
}

/// The raw-download response: the stored media type, an inline filename, no
/// sniffing, and a `sandbox` CSP on the types a browser renders as a
/// document.
pub(crate) fn raw_response(content_type: Option<&str>, filename: &str, bytes: Vec<u8>) -> Response {
    let media = content_type.unwrap_or("application/octet-stream");
    let media = if r2_header_ok(media) {
        media.to_string()
    } else {
        "application/octet-stream".to_string()
    };
    let base = media.split(';').next().unwrap_or("").trim().to_lowercase();
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", media)
        .header(
            "content-disposition",
            format!("inline; filename=\"{}\"", filename.replace('"', "_")),
        )
        .header("x-content-type-options", "nosniff")
        .header("cache-control", "no-store");
    if SANDBOXED_R2_TYPES.contains(&base.as_str()) {
        builder = builder.header("content-security-policy", "sandbox");
    }
    builder
        .body(Body::from(bytes))
        .unwrap_or_else(|_| super::unavailable("download failed".to_string()))
}

/// Backend failures (S3/cello) answer 500 with the failure's detail in
/// `message` for the owner to act on, but `user_message` stays the friendly
/// constant the caller passes: raw store XML must never reach the UI.
fn status_for(msg: &str, user_message: &str) -> Response {
    if msg.contains("not found") || msg.contains("unknown R2 bucket") {
        super::missing(msg.to_string())
    } else if msg.contains("invalid") || msg.contains("bucket_name") || msg.contains("select 1 to")
    {
        super::bad_request(msg.to_string())
    } else if msg.contains("too large") {
        super::too_large(msg.to_string())
    } else {
        super::unavailable_friendly(msg.to_string(), user_message)
    }
}

/// A refused native mutation keeps its typed meaning: a fenced app is a 409
/// conflict (retrying cannot help until the move ends) and a vanished app is
/// a 404. Store failures stay on the generic backend path.
fn mutation_refusal(error: &anyhow::Error) -> Option<Response> {
    match error.downcast_ref::<WriteDenied>()? {
        WriteDenied::Migrating { .. } => Some(super::conflict(
            "this app is being moved; R2 mutations are refused until the operation ends",
        )),
        WriteDenied::UnknownApp(_) => Some(super::missing("app not found")),
        WriteDenied::Internal(_) => None,
    }
}

async fn api_buckets(
    Path(slug): Path<String>,
    headers: HeaderMap,
    State(state): State<super::AppState>,
) -> Response {
    let (_account, app, _) = match console_app(&state, &headers, &slug, Some("data_r2")).await {
        Ok(pair) => pair,
        Err(res) => return res,
    };
    match pdata::backend(&state.mcp, &app) {
        Err(err) => super::unavailable_friendly(
            format!("{err:#}"),
            "Couldn't load the buckets right now. Try again.",
        ),
        Ok(Some((noite, project))) => {
            return match pdata::r2_buckets(&noite, &project, pdata::LBL_CONSOLE_READ).await {
                Ok(buckets) => super::ok(serde_json::json!({
                    "buckets": buckets.iter().map(|b| serde_json::json!({
                        "binding": b.binding,
                        "bucket": b.bucket,
                    })).collect::<Vec<_>>(),
                })),
                Err(err) => super::unavailable_friendly(
                    format!("{err:#}"),
                    "Couldn't load the buckets right now. Try again.",
                ),
            };
        }
        Ok(None) => super::unavailable_friendly(
            "no hosted backend for this app".to_string(),
            "Couldn't load the buckets right now. Try again.",
        ),
    }
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    bucket: String,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KeyQuery {
    bucket: String,
    key: String,
}

#[derive(Debug, Deserialize)]
struct DeleteBody {
    bucket: String,
    keys: Vec<String>,
}

async fn api_list(
    Path(slug): Path<String>,
    headers: HeaderMap,
    State(state): State<super::AppState>,
    Query(query): Query<ListQuery>,
) -> Response {
    let (account, app, _) = match console_app(&state, &headers, &slug, Some("data_r2")).await {
        Ok(pair) => pair,
        Err(res) => return res,
    };
    let _ = account;
    match pdata::backend(&state.mcp, &app) {
        Err(err) => super::unavailable_friendly(
            format!("{err:#}"),
            "Couldn't list this bucket right now. Try again.",
        ),
        Ok(Some((noite, project))) => {
            let prefix = (!query.prefix.is_empty()).then_some(query.prefix.as_str());
            return match pdata::r2_list(
                &noite,
                &project,
                &query.bucket,
                prefix,
                query.cursor.as_deref(),
                pdata::LBL_CONSOLE_READ,
            )
            .await
            {
                Ok(listing) => super::ok(serde_json::json!({
                    "bucket": listing.bucket,
                    "prefix": listing.prefix,
                    "folders": listing.folders.iter().map(|f| serde_json::json!({
                        "name": f.name,
                        "prefix": f.prefix,
                    })).collect::<Vec<_>>(),
                    "objects": listing.objects.iter().map(|o| serde_json::json!({
                        "key": o.key,
                        "name": o.name,
                        "size": o.size,
                        "lastModified": o.last_modified,
                        "contentType": o.content_type,
                        "etag": o.etag,
                    })).collect::<Vec<_>>(),
                    "nextCursor": listing.next_cursor,
                })),
                Err(err) => status_for(
                    &format!("{err:#}"),
                    "Couldn't list this bucket right now. Try again.",
                ),
            };
        }
        Ok(None) => super::unavailable_friendly(
            "no hosted backend for this app".to_string(),
            "Couldn't list this bucket right now. Try again.",
        ),
    }
}

async fn api_file(
    Path(slug): Path<String>,
    headers: HeaderMap,
    State(state): State<super::AppState>,
    Query(query): Query<KeyQuery>,
) -> Response {
    let (_account, app, _) = match console_app(&state, &headers, &slug, Some("data_r2")).await {
        Ok(pair) => pair,
        Err(res) => return res,
    };
    match pdata::backend(&state.mcp, &app) {
        Err(err) => super::unavailable_friendly(
            format!("{err:#}"),
            "Couldn't open this object right now. Try again.",
        ),
        Ok(Some((noite, project))) => {
            return match pdata::r2_file(
                &noite,
                &project,
                &query.bucket,
                &query.key,
                pdata::LBL_CONSOLE_READ,
            )
            .await
            {
                Ok(file) => super::ok(serde_json::json!({
                    "key": file.key,
                    "size": file.size,
                    "truncated": file.truncated,
                    "contentType": file.content_type,
                    "text": file.text,
                })),
                Err(err) => status_for(
                    &format!("{err:#}"),
                    "Couldn't open this object right now. Try again.",
                ),
            };
        }
        Ok(None) => super::unavailable_friendly(
            "no hosted backend for this app".to_string(),
            "Couldn't open this object right now. Try again.",
        ),
    }
}

async fn api_raw(
    Path(slug): Path<String>,
    headers: HeaderMap,
    State(state): State<super::AppState>,
    Query(query): Query<KeyQuery>,
) -> Response {
    let (_account, app, _) = match console_app(&state, &headers, &slug, Some("data_r2")).await {
        Ok(pair) => pair,
        Err(res) => return res,
    };
    match pdata::backend(&state.mcp, &app) {
        Err(err) => super::unavailable_friendly(
            format!("{err:#}"),
            "Couldn't download this object right now. Try again.",
        ),
        Ok(Some((noite, project))) => {
            return match pdata::r2_raw(
                &noite,
                &project,
                &query.bucket,
                &query.key,
                pdata::LBL_CONSOLE_READ,
            )
            .await
            {
                Ok((content_type, bytes)) => {
                    let filename = query.key.rsplit('/').next().unwrap_or(&query.key);
                    raw_response(content_type.as_deref(), filename, bytes)
                }
                Err(err) => status_for(
                    &format!("{err:#}"),
                    "Couldn't download this object right now. Try again.",
                ),
            };
        }
        Ok(None) => super::unavailable_friendly(
            "no hosted backend for this app".to_string(),
            "Couldn't download this object right now. Try again.",
        ),
    }
}

/// Projected R2 bytes after one upload, or `None` when no fresh gauge
/// exists (the check stands down). A same-key replacement credits the
/// existing object's size, so rewriting in place at the cap is admitted.
fn r2_prospective_projected(
    measured: Option<u64>,
    upload_len: u64,
    existing_same_key: u64,
) -> Option<u64> {
    measured.map(|value| {
        value
            .saturating_add(upload_len)
            .saturating_sub(existing_same_key)
    })
}

/// Prospective R2 cap check for one hosted Console upload: the freshest
/// current-hour `r2_bytes` gauge plus this upload's net new bytes must
/// fit the owner's plan cap. Net new bytes credit a same-key replacement
/// by the existing object's size, so rewriting an object in place is not
/// charged twice. With no fresh gauge the check cannot know the current
/// bytes and stands down — the sweep's frozen flag remains the hard
/// enforcement (in-runtime writes are sweep-enforced either way).
async fn r2_prospective_refusal(
    state: &super::AppState,
    app: &crate::apps::App,
    noite: &crate::platform::NoitePlatform,
    project: &crate::platform::ProjectRef,
    bucket: &str,
    key: &str,
    upload_len: u64,
) -> Option<Response> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let measured =
        crate::platform::usage::fresh_gauge(&state.mcp.pool, &app.id, "r2_bytes", now_ms)
            .await
            .ok()
            .flatten()
            .map(|sample| sample.value);
    if measured.is_none() {
        return None;
    }
    let plan = crate::mcp::tools::plan_of(&state.mcp.pool, &app.owner_id)
        .await
        .unwrap_or_else(|_| "free".to_string());
    let cap = crate::limits::r2_cap_bytes(&plan);
    let existing: u64 = match pdata::r2_list(
        noite,
        project,
        bucket,
        Some(key),
        None,
        pdata::LBL_CONSOLE_READ,
    )
    .await
    {
        Ok(listing) => listing
            .objects
            .iter()
            .find(|object| object.key == key)
            .map(|object| object.size.max(0) as u64)
            .unwrap_or(0),
        Err(_) => 0,
    };
    let projected = r2_prospective_projected(measured, upload_len, existing).unwrap_or(0);
    if projected <= cap {
        return None;
    }
    let cap_mb = cap / 1_048_576;
    let upgrade_url = state.mcp.billing.upgrade_url(&app.owner_id, now_ms / 1000);
    Some(super::data_json(
        StatusCode::TOO_MANY_REQUESTS,
        serde_json::json!({
            "error": "quota_exceeded",
            "message": format!(
                "R2 storage cap exceeded: {projected} bytes would pass the {cap_mb} MB cap"
            ),
            "user_message": format!(
                "{} is over its R2 storage cap on your Outer {plan} plan, so this upload is refused until it drops back under — nothing is deleted. Free space here or upgrade to Pro for bigger caps.",
                app.slug
            ),
            "quota": "storage_bytes",
            "upgrade_url": upgrade_url,
        }),
    ))
}

async fn api_put(
    Path(slug): Path<String>,
    headers: HeaderMap,
    State(state): State<super::AppState>,
    Query(query): Query<KeyQuery>,
    body: Body,
) -> Response {
    let (account, app, admin) = match console_app(&state, &headers, &slug, None).await {
        Ok(pair) => pair,
        Err(res) => return res,
    };
    // Frozen apps refuse uploads at the storage cap; deletes stay allowed
    // (the escape hatch back under the cap).
    if let Some(res) = super::storage_frozen_refusal(&state.mcp, &app).await {
        return res;
    }
    // Prospective cap check, before anything is staged or uploaded: the
    // fresh current-hour R2 gauge plus this upload's net new bytes (with a
    // same-key replacement credited) must fit the plan cap — see
    // `r2_prospective_refusal`. The hourly sweep flag stays the hard
    // enforcement (in-runtime writes are sweep-enforced); this closes the
    // within-the-hour burst window on the Console path without trusting a
    // client-supplied length — the bytes are read first, then gated, then
    // uploaded.
    let bytes = match axum::body::to_bytes(body, R2_UPLOAD_CAP + 1).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return status_for(
                "upload too large: 64 MiB cap",
                "Couldn't upload right now. Try again.",
            );
        }
    };
    if bytes.len() > R2_UPLOAD_CAP {
        return status_for(
            "upload too large: 64 MiB cap",
            "Couldn't upload right now. Try again.",
        );
    }
    let hosted = match pdata::backend(&state.mcp, &app) {
        Ok(pair) => pair,
        Err(err) => {
            return super::unavailable_friendly(
                format!("{err:#}"),
                "Couldn't upload right now. Try again.",
            );
        }
    };
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match &hosted {
        Some((noite, project)) => {
            if let Some(res) = r2_prospective_refusal(
                &state,
                &app,
                noite,
                project,
                &query.bucket,
                &query.key,
                bytes.len() as u64,
            )
            .await
            {
                return res;
            }
            let outcome = pdata::r2_upload(
                noite,
                project,
                &query.bucket,
                &query.key,
                content_type.as_deref(),
                bytes.to_vec(),
                pdata::LBL_CONSOLE_WRITE,
            )
            .await
            .map(|uploaded| uploaded as usize)
            .map_err(pdata::anyhow_mutation);
            match outcome {
                Ok(size) => {
                    // Hosted bytes live on Noite, so the native counter is
                    // untouched; the audit shape is the shared one.
                    let summary = super::super::console::audit_summary(
                        &account,
                        &format!("r2_put {} {} ({} bytes)", query.bucket, query.key, size),
                        admin,
                    );
                    if let Err(res) = super::super::console::audit_mutation(
                        &state.mcp.pool,
                        &app.id,
                        &account,
                        "r2_put",
                        &summary,
                        "ok",
                        None,
                        0,
                        admin,
                    )
                    .await
                    {
                        return *res;
                    }
                    super::ok(serde_json::json!({"key": query.key, "size": size}))
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let summary = super::super::console::audit_summary(
                        &account,
                        &format!("r2_put {} {}", query.bucket, query.key),
                        admin,
                    );
                    super::super::console::audit_console_refusal(
                        &state.mcp.pool,
                        &app.id,
                        &account,
                        "r2_put",
                        &summary,
                        None,
                        0,
                        admin,
                    )
                    .await;
                    mutation_refusal(&err).unwrap_or_else(|| {
                        status_for(&msg, "Couldn't upload right now. Try again.")
                    })
                }
            }
        }
        None => super::unavailable_friendly(
            "no hosted backend for this app".to_string(),
            "Couldn't upload right now. Try again.",
        ),
    }
}

async fn api_delete(
    Path(slug): Path<String>,
    headers: HeaderMap,
    State(state): State<super::AppState>,
    body: axum::Json<DeleteBody>,
) -> Response {
    let (account, app, admin) = match console_app(&state, &headers, &slug, None).await {
        Ok(pair) => pair,
        Err(res) => return res,
    };
    let hosted = match pdata::backend(&state.mcp, &app) {
        Ok(pair) => pair,
        Err(err) => {
            return super::unavailable_friendly(
                format!("{err:#}"),
                "Couldn't delete right now. Try again.",
            );
        }
    };
    match &hosted {
        Some((noite, project)) => {
            let outcome = pdata::r2_delete(
                noite,
                project,
                &body.bucket,
                &body.keys,
                pdata::LBL_CONSOLE_WRITE,
            )
            .await
            .map(|deleted| deleted as usize)
            .map_err(pdata::anyhow_mutation);
            match outcome {
                Ok(count) => {
                    // Hosted deletes leave the native counter alone (their
                    // bytes are Noite's).
                    let summary = super::super::console::audit_summary(
                        &account,
                        &format!("r2_delete {} ({} keys)", body.bucket, count),
                        admin,
                    );
                    if let Err(res) = super::super::console::audit_mutation(
                        &state.mcp.pool,
                        &app.id,
                        &account,
                        "r2_delete",
                        &summary,
                        "ok",
                        None,
                        0,
                        admin,
                    )
                    .await
                    {
                        return *res;
                    }
                    super::ok(serde_json::json!({"deleted": count}))
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let summary = super::super::console::audit_summary(
                        &account,
                        &format!("r2_delete {}", body.bucket),
                        admin,
                    );
                    super::super::console::audit_console_refusal(
                        &state.mcp.pool,
                        &app.id,
                        &account,
                        "r2_delete",
                        &summary,
                        None,
                        0,
                        admin,
                    )
                    .await;
                    mutation_refusal(&err).unwrap_or_else(|| {
                        status_for(&msg, "Couldn't delete right now. Try again.")
                    })
                }
            }
        }
        None => super::unavailable_friendly(
            "no hosted backend for this app".to_string(),
            "Couldn't delete right now. Try again.",
        ),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Stored forms (the key form Cello 0.1.0 writes): `cello r2 put` for each key,
    /// then a raw `ListObjectsV2`. The encoder must reproduce them byte for
    /// byte, and the decoder must bring them back — a browser that lists S3
    /// directly depends on both. (Vectors from Noite @ 58a977a.)
    const VECTORS: [(&str, &str); 29] = [
        ("a//b", "a/%/b"),
        ("photos/", "photos/%"),
        ("a//", "a/%/%"),
        ("accent-é", "accent-%C3%A9"),
        ("back\\slash", "back%5Cslash"),
        ("brace{}", "brace%7B%7D"),
        ("brack[et]", "brack%5Bet%5D"),
        ("caret^", "caret%5E"),
        ("grave`x", "grave%60x"),
        ("hash#tag", "hash%23tag"),
        ("lt<gt>", "lt%3Cgt%3E"),
        ("percent%25", "percent%2525"),
        ("pic name+café (1).png", "pic name+caf%C3%A9 (1).png"),
        ("pipe|x", "pipe%7Cx"),
        ("q?mark", "q%3Fmark"),
        ("quote\"z", "quote%22z"),
        ("star*", "star%2A"),
        ("tilde~x", "tilde%7Ex"),
        ("deep/nested/x.txt", "deep/nested/x.txt"),
        // Left literal by cello.
        ("sp ace.txt", "sp ace.txt"),
        ("plus+sign", "plus+sign"),
        ("amp&and", "amp&and"),
        ("at@x", "at@x"),
        ("colon:y", "colon:y"),
        ("comma,x", "comma,x"),
        ("bang!", "bang!"),
        ("semi;x", "semi;x"),
        ("dollar$x", "dollar$x"),
        ("paren(1)", "paren(1)"),
    ];

    #[test]
    fn keys_encode_and_decode_the_way_cello_stores_them() {
        for (key, stored) in VECTORS {
            assert_eq!(r2_encode(key), stored, "encode {key}");
            assert_eq!(r2_decode(stored), key, "decode {stored}");
        }
    }

    #[test]
    fn listing_prefixes_keep_their_trailing_separator() {
        // A key `photos/` is stored as `photos/%`, but a *listing* of the
        // folder `photos/` must ask for `photos/` — the separator, not an
        // empty segment — or every object under it is missed.
        assert_eq!(r2_encode_prefix(""), "");
        assert_eq!(r2_encode_prefix("dir/"), "dir/");
        assert_eq!(r2_encode_prefix("e2e-probe/"), "e2e-probe/");
        assert_eq!(r2_encode_prefix("my docs/"), "my docs/");
        assert_eq!(r2_encode_prefix("café/"), "caf%C3%A9/");
        assert_eq!(r2_encode_prefix("a//"), "a/%/");
        assert_eq!(r2_encode_prefix("a//b/"), "a/%/b/");
        assert_eq!(r2_encode("photos/"), "photos/%");
    }

    #[test]
    fn malformed_escapes_stay_literal() {
        // Another tool wrote an object under a key cello cannot name; the page
        // still renders instead of failing.
        assert_eq!(r2_decode_segment("a%ZZ"), "a%ZZ");
        assert_eq!(r2_decode_segment("50%"), "50%");
    }

    #[test]
    fn write_keys_reject_traversal_absolute_and_control_characters() {
        assert!(r2_key_ok("dir/file.txt"));
        assert!(r2_key_ok("folder/"));
        assert!(r2_key_ok("a//b"), "an empty segment is legal to read");
        assert!(!r2_key_ok(""));
        assert!(!r2_key_ok("/etc/passwd"));
        assert!(!r2_key_ok("../escape"));
        assert!(!r2_key_ok("a/../b"));
        assert!(!r2_key_ok("a\nb"));
        assert!(!r2_key_ok(&"x".repeat(R2_MAX_KEY_BYTES + 1)));
        assert!(r2_key_ok(&"x".repeat(R2_MAX_KEY_BYTES)));
    }
    #[test]
    fn write_keys_reject_leading_dash_option_injection() {
        // Keys travel positionally to `cello r2 put` / `cello r2 delete`
        // (Cello honors no `--` separator): a leading `-` would parse
        // as an option. Dashes elsewhere are inert and stay legal.
        assert!(!r2_key_ok("-evil"));
        assert!(!r2_key_ok("-"));
        assert!(!r2_prefix_ok("-evil/"));
        assert!(r2_key_ok("a-b"));
        assert!(r2_key_ok("dir/-file"));
        let bucket = R2Bucket {
            binding: "F".to_string(),
            bucket: "files".to_string(),
        };
        assert!(object_key("my-app", &bucket, "-evil").is_err());
    }

    #[test]
    fn prefixes_allow_the_bucket_root_only_as_empty() {
        assert!(r2_prefix_ok(""));
        assert!(r2_prefix_ok("dir/"));
        assert!(r2_prefix_ok("a/b/"));
        assert!(!r2_prefix_ok("/abs/"));
        assert!(!r2_prefix_ok("../"));
        assert!(!r2_prefix_ok("a/../"));
    }

    #[test]
    fn content_types_reject_header_injection() {
        assert!(r2_header_ok("image/png"));
        assert!(!r2_header_ok("image/png\r\nx: y"));
        assert!(!r2_header_ok(""));
    }

    #[test]
    fn buckets_come_from_declared_r2_buckets() {
        let value = serde_json::json!({
            "r2_buckets": [
                {"binding": "FILES", "bucket_name": "files"},
                {"binding": "AVATARS", "bucket_name": "avatars"},
            ],
        });
        let buckets = r2_buckets(&value).unwrap();
        assert_eq!(
            buckets,
            vec![
                R2Bucket {
                    binding: "FILES".to_string(),
                    bucket: "files".to_string()
                },
                R2Bucket {
                    binding: "AVATARS".to_string(),
                    bucket: "avatars".to_string()
                },
            ]
        );
        assert!(r2_buckets(&serde_json::json!({})).unwrap().is_empty());
        assert!(find_bucket(&buckets, "files").is_ok());
        assert!(find_bucket(&buckets, "other").is_err());
    }

    #[test]
    fn bucket_entries_reject_option_injection_and_bad_shapes() {
        for bad in [
            serde_json::json!({"r2_buckets": [{"binding": "F", "bucket_name": "-evil"}]}),
            serde_json::json!({"r2_buckets": [{"binding": "F", "bucket_name": "UPPER"}]}),
            serde_json::json!({"r2_buckets": [{"binding": "has space", "bucket_name": "ok"}]}),
            serde_json::json!({"r2_buckets": [{"binding": "F"}]}),
            serde_json::json!({"r2_buckets": "nope"}),
        ] {
            assert!(r2_buckets(&bad).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn keys_never_escape_the_bucket_prefix() {
        let bucket = R2Bucket {
            binding: "F".to_string(),
            bucket: "files".to_string(),
        };
        let full = object_key("my-app", &bucket, "a/../b").unwrap_err();
        let _ = full;
        for key in ["a/b.txt", "photos/", "pic name+café (1).png", "a//b"] {
            let full = object_key("my-app", &bucket, key).unwrap();
            assert!(
                full.starts_with("fleets/my-app/r2/files/"),
                "escaped: {full}"
            );
            assert!(!full.contains("../"), "traversal: {full}");
        }
        assert!(object_key("my-app", &bucket, "../escape").is_err());
        assert!(object_key("my-app", &bucket, "/abs").is_err());
    }

    #[test]
    fn cello_argv_pins_bucket_url_and_positions() {
        let put = cello_put_argv(
            "s3://bucket/fleets/my-app",
            "https://ep",
            "auto",
            "files",
            "a/b.txt",
            "/tmp/spool",
            Some("image/png"),
        );
        assert_eq!(
            put,
            vec![
                "r2",
                "put",
                "files",
                "a/b.txt",
                "--path",
                "/tmp/spool",
                "--content-type",
                "image/png",
                "--bucket",
                "s3://bucket/fleets/my-app",
                "--endpoint",
                "https://ep",
                "--region",
                "auto",
            ]
        );
        let delete = cello_delete_argv(
            "s3://bucket/fleets/my-app",
            "https://ep",
            "auto",
            "files",
            &["a.txt".to_string(), "b.txt".to_string()],
        );
        assert_eq!(
            delete,
            vec![
                "r2",
                "delete",
                "files",
                "a.txt",
                "b.txt",
                "--bucket",
                "s3://bucket/fleets/my-app",
                "--endpoint",
                "https://ep",
                "--region",
                "auto",
            ]
        );
    }

    #[test]
    fn raw_serving_is_nosniff_and_sandboxes_documents() {
        let res = raw_response(Some("image/png"), "a.png", vec![1, 2, 3]);
        assert_eq!(res.headers()["x-content-type-options"], "nosniff");
        assert!(!res.headers().contains_key("content-security-policy"));
        for ct in ["text/html", "image/svg+xml", "application/xml", "text/xml"] {
            let res = raw_response(Some(ct), "a", vec![]);
            assert_eq!(
                res.headers()["content-security-policy"],
                "sandbox",
                "missing sandbox for {ct}"
            );
        }
        let res = raw_response(Some("evil\r\nx: y"), "a", vec![]);
        assert_eq!(res.headers()["content-type"], "application/octet-stream");
    }

    /// Backend failures (the live R2 501 whose XML names `NotImplemented`)
    /// keep their detail in `message` but show a friendly `user_message`:
    /// raw store XML must never reach the UI. Validation errors still show
    /// their own message.
    #[tokio::test]
    async fn backend_failures_show_a_friendly_user_message() {
        async fn body(res: Response) -> (StatusCode, serde_json::Value) {
            let status = res.status();
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap();
            let text = String::from_utf8(bytes.to_vec()).unwrap();
            (status, serde_json::from_str(&text).unwrap())
        }
        let xml = "s3 list fleets/demo/r2/files/ failed: HTTP 501 \
            <Code>NotImplemented</Code>\
            <Message>ListObjectsV2 search parameter X-Amz-Security-Token not implemented</Message>";
        let (status, json) = body(status_for(
            xml,
            "Couldn't list this bucket right now. Try again.",
        ))
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(json["message"].as_str().unwrap().contains("NotImplemented"));
        assert_eq!(
            json["user_message"],
            "Couldn't list this bucket right now. Try again."
        );
        assert!(!json["user_message"].as_str().unwrap().contains('<'));

        // Validation errors keep their own message as the user message.
        let (status, json) = body(status_for(
            "invalid prefix",
            "Couldn't list this bucket right now. Try again.",
        ))
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json["message"], "invalid prefix");
        assert_eq!(json["user_message"], "invalid prefix");
    }

    /// Prospective R2 gate arithmetic: a same-key replacement at the cap
    /// is admitted, a net-new upload over the cap projects past it, and
    /// an absent gauge stands the check down.
    #[test]
    fn prospective_projection_credits_same_key_and_stands_down_without_gauge() {
        let cap = 1_000_000u64;
        // At cap, replacing the same key with the same size: admitted.
        let at_cap = r2_prospective_projected(Some(cap), 400_000, 400_000).unwrap();
        assert_eq!(at_cap, cap);
        assert!(at_cap <= cap, "in-place rewrite at the cap must pass");
        // Over cap: net-new bytes past the cap project past it.
        let over = r2_prospective_projected(Some(cap), 400_001, 400_000).unwrap();
        assert_eq!(over, cap + 1);
        assert!(over > cap, "net-new byte over the cap must refuse");
        // New key (no existing credit) near the cap refuses too.
        assert!(r2_prospective_projected(Some(cap - 10), 100, 0).unwrap() > cap);
        // Absent gauge: no projection, the caller stands down.
        assert_eq!(r2_prospective_projected(None, 100, 0), None);
    }
}
